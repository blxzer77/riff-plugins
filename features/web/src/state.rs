//! Web-feature session and provider-health state layered on `riff_core::state`.
//!
//! Uses millisecond short-locking: [`Session::load`] reads initial state under
//! a brief file lock and releases it before network I/O; per-call budgets are
//! atomically reserved against the session file in [`crate::web::budget`], and
//! [`Session::store`] merges candidates and health deltas under brief locks.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use riff_core::state::{
    CWD_WINDOW, HOST_SESSION_VARS, Locked, SESSION_RETENTION, SessionId, lock_file, lock_path,
    merge_by_key, peek_json, prune_state_dir, sessions_dir, set_private, short_hash, state_dir,
    unix_now, unix_now_ms,
};

/// Per-session state. Legacy fields (`decision_budget`, `probes`) from older
/// releases are ignored on load via `#[serde(default)]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    pub budget: crate::web::budget::Persisted,
    pub candidates: Vec<String>,
}

/// Shared health state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthState {
    pub providers: Vec<crate::web::provider_health::PersistedEntry>,
    pub services: Vec<crate::service_health::PersistedService>,
}

/// The state context of one command. Neither `sessions/<id>.json.lock` nor
/// `health.json.lock` is held across network I/O, allowing concurrent commands
/// in the same host session to run in parallel while budget reservations commit
/// atomically under sub-millisecond short locks.
pub struct Session {
    pub id: SessionId,
    path: PathBuf,
    loaded_candidates: Vec<String>,
    /// Health as installed at load, for telling this process's changes apart.
    loaded_health: HealthState,
}

impl Session {
    /// Briefly locks the session and health files, installs initial state into
    /// process registries, binds atomic short-lock budget updates to the session
    /// file, and drops all file locks before returning.
    pub fn load(id: SessionId) -> std::io::Result<Self> {
        let path = sessions_dir().join(format!("{}.json", id.as_str()));
        {
            let session = Locked::<SessionState>::open(path.clone())?;
            install_session(&session.value);
        }
        crate::web::budget::bind_session_file(Some(path.clone()));
        let loaded_candidates = crate::web::search::recent_candidate_list();
        {
            let health = Locked::<HealthState>::open(state_dir().join("health.json"))?;
            install_health(&health.value);
        }
        let loaded_health = capture_health();
        Ok(Self {
            id,
            path,
            loaded_candidates,
            loaded_health,
        })
    }

    /// Commits candidate updates and merges health deltas under brief locks.
    /// Budget counters have already been persisted atomically on each
    /// reservation/byte update, so concurrent sibling processes' budget spends
    /// are never overwritten.
    pub fn store(self) -> std::io::Result<()> {
        crate::web::budget::bind_session_file(None);
        let candidates = crate::web::search::recent_candidate_list();
        if candidates != self.loaded_candidates {
            let mut session = Locked::<SessionState>::open(self.path.clone())?;
            session.value.candidates = candidates;
            session.store()?;
        }
        let mut health = Locked::<HealthState>::open(state_dir().join("health.json"))?;
        health.value = merge_health(
            std::mem::take(&mut health.value),
            &self.loaded_health,
            capture_health(),
        );
        health.store()?;
        drop(health);
        prune_state_dir(&sessions_dir(), self.id.as_str(), SESSION_RETENTION);
        Ok(())
    }

    /// `riff web reset`: a fresh session, and cooldowns cleared for everyone.
    pub fn reset(self) -> std::io::Result<()> {
        crate::web::budget::bind_session_file(None);
        crate::web::reset_session();
        {
            let mut session = Locked::<SessionState>::open(self.path.clone())?;
            session.value = SessionState::default();
            session.store()?;
        }
        let mut health = Locked::<HealthState>::open(state_dir().join("health.json"))?;
        health.value = HealthState::default();
        health.store()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        crate::web::budget::bind_session_file(None);
    }
}

/// A read-only look at a session and the shared health, without the locks.
pub struct Peek {
    pub session: SessionState,
    pub health: HealthState,
}

pub fn peek(id: &SessionId) -> Peek {
    Peek {
        session: peek_json(&sessions_dir().join(format!("{}.json", id.as_str()))),
        health: peek_json(&state_dir().join("health.json")),
    }
}

#[cfg(test)]
pub fn write_session_for_tests(id: &SessionId, state: &SessionState) {
    let mut locked =
        Locked::<SessionState>::open(sessions_dir().join(format!("{}.json", id.as_str()))).unwrap();
    locked.value = state.clone();
    locked.store().unwrap();
}

#[cfg(test)]
pub fn write_health_for_tests(state: &HealthState) {
    let mut locked = Locked::<HealthState>::open(state_dir().join("health.json")).unwrap();
    locked.value = state.clone();
    locked.store().unwrap();
}

fn install_session(state: &SessionState) {
    crate::web::budget::restore(&state.budget);
    crate::web::search::remember_candidates(state.candidates.clone());
}

fn install_health(state: &HealthState) {
    crate::web::provider_health::restore(&state.providers);
    crate::service_health::restore(&state.services);
}

fn capture_health() -> HealthState {
    HealthState {
        providers: crate::web::provider_health::persist(),
        services: crate::service_health::persist(),
    }
}

fn merge_health(stored: HealthState, base: &HealthState, ours: HealthState) -> HealthState {
    HealthState {
        providers: merge_by_key(
            stored.providers,
            &base.providers,
            ours.providers,
            |e| e.key(),
            |e| e.updated_at,
        ),
        services: merge_by_key(
            stored.services,
            &base.services,
            ours.services,
            |e| e.kind.clone(),
            |e| e.updated_at,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newer_health_entries_win_and_untouched_ones_survive() {
        let entry =
            |kind: &str, updated_at: u64, failures: u32| crate::service_health::PersistedService {
                kind: kind.to_string(),
                down_until: Some(updated_at + 30),
                consecutive_failures: failures,
                last_failure: None,
                updated_at,
            };
        let stored = HealthState {
            providers: Vec::new(),
            services: vec![entry("rerank", 100, 3), entry("legacy_a", 100, 1)],
        };
        let ours = HealthState {
            providers: Vec::new(),
            services: vec![entry("rerank", 90, 1), entry("legacy_b", 200, 2)],
        };
        let base = HealthState {
            providers: Vec::new(),
            services: vec![entry("rerank", 90, 1), entry("legacy_a", 100, 1)],
        };
        let merged = merge_health(stored, &base, ours).services;
        let get = |kind: &str| {
            merged
                .iter()
                .find(|e| e.kind == kind)
                .unwrap()
                .consecutive_failures
        };
        assert_eq!(
            get("rerank"),
            3,
            "untouched here, so the other session's value stays"
        );
        assert_eq!(get("legacy_a"), 1, "untouched by this process");
        assert_eq!(get("legacy_b"), 2, "new from this process");
    }

    #[test]
    fn a_stale_untouched_entry_never_overwrites_a_concurrent_change() {
        let service = |updated_at: u64, failures: u32| crate::service_health::PersistedService {
            kind: "rerank".to_string(),
            down_until: None,
            consecutive_failures: failures,
            last_failure: None,
            updated_at,
        };
        for other in [100, 150] {
            let stored = HealthState {
                providers: Vec::new(),
                services: vec![service(other, 4)],
            };
            let base = HealthState {
                providers: Vec::new(),
                services: vec![service(100, 0)],
            };
            let ours = base.clone();
            let merged = merge_health(stored, &base, ours).services;
            assert_eq!(merged[0].consecutive_failures, 4, "other={other}");
        }
        let stored = HealthState {
            providers: Vec::new(),
            services: vec![service(150, 4)],
        };
        let base = HealthState {
            providers: Vec::new(),
            services: vec![service(100, 0)],
        };
        let ours = HealthState {
            providers: Vec::new(),
            services: vec![service(200, 1)],
        };
        assert_eq!(
            merge_health(stored, &base, ours).services[0].consecutive_failures,
            1
        );
    }

    #[test]
    fn legacy_session_json_with_retired_decision_fields_deserializes_cleanly() {
        let raw = r#"{
            "budget": {"searchCalls": 2, "fetchCalls": 1, "fetchBytes": 128, "providerCalls": {"exa": 2}},
            "decision_budget": {"calls": 5},
            "candidates": ["https://docs.rs/tokio"],
            "probes": [{"url": "https://docs.rs/tokio"}]
        }"#;
        let parsed: SessionState = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.budget.search_calls, 2);
        assert_eq!(parsed.candidates, vec!["https://docs.rs/tokio"]);
    }
}
