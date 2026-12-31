//! Session-scoped web search/fetch budgets.
//!
//! When bound to an active session file ([`bind_session_file`]), every budget
//! check-and-increment opens a sub-millisecond exclusive file lock on
//! `state/sessions/<id>.json.lock`, atomically checks and commits the updated
//! counter on disk, and releases the file lock immediately before any network
//! I/O begins. Concurrent processes in one host session therefore run in full
//! parallel while never overspending per-session or per-provider caps.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::settings::{WebFetchSettings, WebSearchSettings};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BudgetError {
    SearchCalls { limit: u32 },
    FetchCalls { limit: u32 },
    FetchBytes { limit: u64 },
    ProviderCalls { provider: String, limit: u32 },
    ConcurrentDeadline,
}

impl std::fmt::Display for BudgetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SearchCalls { limit } => write!(
                f,
                "budget_exhausted: web search limit ({limit} per session) reached"
            ),
            Self::FetchCalls { limit } => write!(
                f,
                "budget_exhausted: web fetch limit ({limit} per session) reached"
            ),
            Self::FetchBytes { limit } => write!(
                f,
                "budget_exhausted: web fetch byte limit ({limit} per session) reached"
            ),
            Self::ProviderCalls { provider, limit } => write!(
                f,
                "budget_exhausted: {provider} provider limit ({limit} per session) reached"
            ),
            Self::ConcurrentDeadline => {
                f.write_str("budget_exhausted: web search concurrency deadline reached")
            }
        }
    }
}

impl std::error::Error for BudgetError {}

#[derive(Default)]
struct State {
    search_calls: u32,
    fetch_calls: u32,
    fetch_bytes: u64,
    provider_calls: HashMap<String, u32>,
    active_searches: u32,
    session_file: Option<PathBuf>,
}

impl State {
    fn to_persisted(&self) -> Persisted {
        Persisted {
            search_calls: self.search_calls,
            fetch_calls: self.fetch_calls,
            fetch_bytes: self.fetch_bytes,
            provider_calls: self
                .provider_calls
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
        }
    }

    fn apply_persisted(&mut self, persisted: &Persisted) {
        self.search_calls = persisted.search_calls;
        self.fetch_calls = persisted.fetch_calls;
        self.fetch_bytes = persisted.fetch_bytes;
        self.provider_calls = persisted
            .provider_calls
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect();
    }
}

struct SessionBudget {
    state: Mutex<State>,
    wake: tokio::sync::Notify,
}

fn shared() -> &'static Arc<SessionBudget> {
    static BUDGET: OnceLock<Arc<SessionBudget>> = OnceLock::new();
    BUDGET.get_or_init(|| {
        Arc::new(SessionBudget {
            state: Mutex::new(State::default()),
            wake: tokio::sync::Notify::new(),
        })
    })
}

pub(crate) fn bind_session_file(path: Option<PathBuf>) {
    let budget = shared();
    let mut state = budget
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.session_file = path;
}

fn mutate_budget<T>(
    state: &mut State,
    mutate: impl FnOnce(&mut Persisted) -> Result<T, BudgetError>,
) -> Result<T, BudgetError> {
    if let Some(path) = state.session_file.clone()
        && let Ok(mut locked) = crate::state::Locked::<crate::state::SessionState>::open(path)
    {
        let result = mutate(&mut locked.value.budget);
        state.apply_persisted(&locked.value.budget);
        if result.is_ok() {
            let _ = locked.store();
        }
        return result;
    }
    let mut persisted = state.to_persisted();
    let result = mutate(&mut persisted)?;
    state.apply_persisted(&persisted);
    Ok(result)
}

pub struct SearchPermit {
    budget: Arc<SessionBudget>,
}

impl Drop for SearchPermit {
    fn drop(&mut self) {
        if let Ok(mut state) = self.budget.state.lock() {
            state.active_searches = state.active_searches.saturating_sub(1);
        }
        self.budget.wake.notify_one();
    }
}

pub struct FetchPermit;

pub fn begin_fetch(settings: &WebFetchSettings) -> Result<FetchPermit, BudgetError> {
    let budget = shared();
    let mut state = budget
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let limit = settings.max_per_session();
    mutate_budget(&mut state, |persisted| {
        if persisted.fetch_calls >= limit {
            return Err(BudgetError::FetchCalls { limit });
        }
        persisted.fetch_calls += 1;
        Ok(FetchPermit)
    })
}

pub fn add_fetch_bytes(settings: &WebFetchSettings, bytes: u64) -> Result<(), BudgetError> {
    let budget = shared();
    let mut state = budget
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let limit = settings.max_bytes_per_session();
    mutate_budget(&mut state, |persisted| {
        let total = persisted.fetch_bytes.saturating_add(bytes);
        if total > limit {
            return Err(BudgetError::FetchBytes { limit });
        }
        persisted.fetch_bytes = total;
        Ok(())
    })
}

pub async fn begin_search(
    settings: &WebSearchSettings,
    deadline: Duration,
) -> Result<SearchPermit, BudgetError> {
    let budget = Arc::clone(shared());
    let max_per_session = settings.max_per_session();
    let max_concurrent = settings.max_concurrent_searches();

    let acquire = async {
        loop {
            let notified = budget.wake.notified();
            let available = {
                let mut state = budget
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.active_searches < max_concurrent {
                    mutate_budget(&mut state, |persisted| {
                        if persisted.search_calls >= max_per_session {
                            return Err(BudgetError::SearchCalls {
                                limit: max_per_session,
                            });
                        }
                        persisted.search_calls += 1;
                        Ok(())
                    })?;
                    state.active_searches += 1;
                    true
                } else {
                    false
                }
            };
            if available {
                return Ok(SearchPermit {
                    budget: Arc::clone(&budget),
                });
            }
            notified.await;
        }
    };
    tokio::time::timeout(deadline, acquire)
        .await
        .map_err(|_| BudgetError::ConcurrentDeadline)?
}

pub fn reserve_provider(provider: &str, max_calls: Option<u32>) -> Result<(), BudgetError> {
    let Some(limit) = max_calls else {
        return Ok(());
    };
    let budget = shared();
    let mut state = budget
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    mutate_budget(&mut state, |persisted| {
        let calls = persisted
            .provider_calls
            .entry(provider.to_string())
            .or_default();
        if *calls >= limit {
            return Err(BudgetError::ProviderCalls {
                provider: provider.to_string(),
                limit,
            });
        }
        *calls += 1;
        Ok(())
    })
}

pub fn snapshot() -> (u32, u32, u64, HashMap<String, u32>) {
    let state = shared()
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    (
        state.search_calls,
        state.fetch_calls,
        state.fetch_bytes,
        state.provider_calls.clone(),
    )
}

/// The session counters as stored in `state/sessions/<id>.json`. Concurrency
/// (`active_searches`) is not persisted: it describes this process only.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Persisted {
    pub search_calls: u32,
    pub fetch_calls: u32,
    pub fetch_bytes: u64,
    pub provider_calls: BTreeMap<String, u32>,
}

pub fn persist() -> Persisted {
    let state = shared()
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.to_persisted()
}

pub fn restore(persisted: &Persisted) {
    let budget = shared();
    let mut state = budget
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.apply_persisted(persisted);
}

pub fn reset() {
    let budget = shared();
    let mut state = budget
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *state = State::default();
    budget.wake.notify_waiters();
}

// Each `#[tokio::test]` runs its own current_thread runtime while sharing the
// process-global `TEST_ENV_LOCK` with sync tests.
#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    fn test_lock() -> crate::test_env::TestEnvGuard<'static> {
        let guard = crate::test_env::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset();
        guard
    }

    #[tokio::test]
    async fn counts_calls_bytes_and_provider_limits() {
        let _lock = test_lock();
        let search = WebSearchSettings {
            max_per_session: Some(1),
            ..Default::default()
        };
        let permit = begin_search(&search, Duration::from_secs(1)).await.unwrap();
        assert_eq!(snapshot().0, 1);
        drop(permit);
        assert!(matches!(
            begin_search(&search, Duration::from_secs(1)).await,
            Err(BudgetError::SearchCalls { limit: 1 })
        ));

        let fetch = WebFetchSettings {
            max_bytes_per_session: Some(4),
            ..Default::default()
        };
        begin_fetch(&fetch).unwrap();
        add_fetch_bytes(&fetch, 4).unwrap();
        assert!(matches!(
            add_fetch_bytes(&fetch, 1),
            Err(BudgetError::FetchBytes { limit: 4 })
        ));
        assert!(matches!(reserve_provider("exa", Some(1)), Ok(())));
        assert!(matches!(
            reserve_provider("exa", Some(1)),
            Err(BudgetError::ProviderCalls { .. })
        ));
    }

    #[tokio::test]
    async fn third_search_waits_for_a_permit() {
        let _lock = test_lock();
        let settings = WebSearchSettings {
            max_concurrent_searches: Some(1),
            ..Default::default()
        };
        let first = begin_search(&settings, Duration::from_secs(1))
            .await
            .unwrap();
        let task = tokio::spawn(async move {
            let second = begin_search(&settings, Duration::from_secs(1))
                .await
                .unwrap();
            drop(second);
        });
        tokio::task::yield_now().await;
        drop(first);
        task.await.unwrap();
    }
}
