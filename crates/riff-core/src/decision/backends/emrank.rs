//! EMRank provider (decision-provider.md §5.1): the primary backend.
//!
//! EMRank serves the System One protocol natively, so everything
//! protocol-shaped lives in [`super::system_one`]. This file only supplies
//! what is EMRank-specific — endpoint, key file, model aliases, pool tuning —
//! and constructs the shared [`SystemOneClient`]. A second System One provider
//! needs the same ~30 lines, not a second client.
//!
//! Endpoint and models: `POST /v1/decisions`, `cloudflare/clef` for both
//! aliases (design 5, measured 2026-11-19: 1.2–1.5 s per cold call, correct on
//! the choice and batched-noul shapes; `jev-1.14.0` is no longer listed and
//! `clef-flash` misjudged the batch). Model IDs are pinned: `latest`
//! moves under the log, which would make `/decision` statistics
//! incomparable across an upgrade.

use std::sync::Arc;

use super::system_one::{NativeSystemOneTransport, SystemOneClient};
use crate::service_health::{self, ServiceKind};
use crate::settings::{DecisionModel, EmrankSettings};

/// Build the EMRank client from settings.
///
/// Reads the key file (trimmed), so this is called lazily on the first
/// decision, not at startup. Errors carry the path only, never the content.
pub fn from_settings(settings: &EmrankSettings) -> anyhow::Result<Arc<SystemOneClient>> {
    crate::net::install_crypto_provider();
    let api_key = super::super::read_api_key_file(settings.api_key_file())?;
    let client = build_client(settings.pool_idle_timeout_ms())?;
    Ok(SystemOneClient::with_transport(
        settings.url(),
        api_key,
        client,
        service_health::shared(ServiceKind::Emrank),
        Arc::new(NativeSystemOneTransport),
        // The probe must use a model this account can actually call; a
        // hardcoded placeholder id 404s and used to be recorded as "down".
        settings.model_id(DecisionModel::Fast),
    ))
}

/// The shared reqwest client: keep-alive pool sized for the decision traffic
/// (§5.2), a short connect budget so a dead endpoint fails inside the
/// critical-path deadline, and the `nyan/<version>` UA.
pub fn build_client(pool_idle_timeout_ms: u64) -> anyhow::Result<reqwest::Client> {
    let (connect_timeout, _) = ServiceKind::Emrank.default_timeouts();
    // A fixed API host: the proxy variables apply, NO_PROXY is honoured
    // (§5.2, external-search 4.6).
    crate::net::api_client_builder(&crate::net::ProcessEnv)?
        .connect_timeout(connect_timeout)
        .pool_idle_timeout(std::time::Duration::from_millis(pool_idle_timeout_ms))
        .pool_max_idle_per_host(4)
        .user_agent(super::system_one::user_agent())
        .build()
        .map_err(|error| anyhow::anyhow!("cannot build the EMRank client: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_settings_point_at_emrank_with_pinned_models() {
        let settings = EmrankSettings::default();
        assert_eq!(settings.url(), "https://emrank.tech/v1/decisions");
        assert_eq!(settings.api_key_file(), "$RIFF_HOME/keys/emrank");
        assert_eq!(
            settings.model_id(crate::settings::DecisionModel::Fast),
            "cloudflare/clef",
            "latest would move under the log"
        );
        assert_eq!(
            settings.model_id(crate::settings::DecisionModel::Accurate),
            "cloudflare/clef"
        );
        assert_eq!(settings.pool_idle_timeout_ms(), 90_000);
    }

    #[test]
    fn the_model_alias_table_is_overridable_per_alias() {
        let settings = EmrankSettings {
            models: Some(
                [("fast".to_string(), "typesafe/jev-1.15.0".to_string())]
                    .into_iter()
                    .collect(),
            ),
            ..Default::default()
        };
        assert_eq!(
            settings.model_id(crate::settings::DecisionModel::Fast),
            "typesafe/jev-1.15.0"
        );
        assert_eq!(
            settings.model_id(crate::settings::DecisionModel::Accurate),
            "cloudflare/clef",
            "unset alias keeps the built-in"
        );
    }

    #[test]
    fn building_without_a_key_file_fails_without_leaking_anything() {
        let settings = EmrankSettings {
            api_key_file: Some("/nonexistent/nyan/emrank-key".to_string()),
            ..Default::default()
        };
        let error = from_settings(&settings).unwrap_err();
        assert!(error.to_string().contains("/nonexistent/nyan/emrank-key"));
    }
}
