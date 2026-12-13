//! Web-feature session and provider-health state layered on `riff_core::state`.

use serde::{Deserialize, Serialize};

pub use riff_core::state::{
    CWD_WINDOW, HOST_SESSION_VARS, Locked, SESSION_RETENTION, SessionId, lock_file, lock_path,
    merge_by_key, peek_json, prune_state_dir, sessions_dir, set_private, short_hash, state_dir,
    unix_now, unix_now_ms,
};

/// Per-session state. Each module owns its field and converts to/from its
/// in-memory form.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    pub budget: crate::web::budget::Persisted,
    pub decision_budget: crate::decision::PersistedBudget,
    pub candidates: Vec<String>,
    pub probes: Vec<crate::decision::probe::PersistedProbe>,
}

/// Shared health state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthState {
    pub providers: Vec<crate::web::provider_health::PersistedEntry>,
    pub services: Vec<crate::service_health::PersistedService>,
}

/// The state of one command: the session's file and the shared health file,
/// both locked from [`Session::load`] until [`Session::store`] / drop.
pub struct Session {
    pub id: SessionId,
    session: Locked<SessionState>,
    /// Health as installed at load, for telling this process's changes apart.
    loaded_health: HealthState,
}

impl Session {
    /// Locks the session file and installs its counters and the shared health
    /// into the process registries.
    pub fn load(id: SessionId) -> std::io::Result<Self> {
        let session =
            Locked::<SessionState>::open(sessions_dir().join(format!("{}.json", id.as_str())))?;
        install_session(&session.value);
        let health = Locked::<HealthState>::open(state_dir().join("health.json"))?;
        install_health(&health.value);
        drop(health);
        let loaded_health = capture_health();
        Ok(Self {
            id,
            session,
            loaded_health,
        })
    }

    /// Writes the process registries back. Health is merged under its own
    /// lock: another session may have recorded outcomes meanwhile, so only
    /// the entries this process changed are written (`merge_health`).
    pub fn store(mut self) -> std::io::Result<()> {
        self.session.value = capture_session();
        self.session.store()?;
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
    pub fn reset(mut self) -> std::io::Result<()> {
        crate::web::reset_session();
        self.session.value = SessionState::default();
        self.session.store()?;
        let mut health = Locked::<HealthState>::open(state_dir().join("health.json"))?;
        health.value = HealthState::default();
        health.store()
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
    crate::decision::restore_session_budget(&state.decision_budget);
    crate::web::search::remember_candidates(state.candidates.clone());
    crate::decision::probe::restore(&state.probes);
}

fn capture_session() -> SessionState {
    SessionState {
        budget: crate::web::budget::persist(),
        decision_budget: crate::decision::persist_session_budget(),
        candidates: crate::web::search::recent_candidate_list(),
        probes: crate::decision::probe::persist(),
    }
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
            services: vec![entry("searxng", 100, 3), entry("rerank", 100, 1)],
        };
        let ours = HealthState {
            providers: Vec::new(),
            services: vec![entry("searxng", 90, 1), entry("emrank", 200, 2)],
        };
        let base = HealthState {
            providers: Vec::new(),
            services: vec![entry("searxng", 90, 1), entry("rerank", 100, 1)],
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
            get("searxng"),
            3,
            "untouched here, so the other session's value stays"
        );
        assert_eq!(get("rerank"), 1, "untouched by this process");
        assert_eq!(get("emrank"), 2, "new from this process");
    }

    #[test]
    fn a_stale_untouched_entry_never_overwrites_a_concurrent_change() {
        let service = |updated_at: u64, failures: u32| crate::service_health::PersistedService {
            kind: "searxng".to_string(),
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
}
