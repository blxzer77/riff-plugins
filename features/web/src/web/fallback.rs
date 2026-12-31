//! Ordered FetchProvider fallback after riff's own direct fetcher.
//!
//! riff fetches first. Only a named, retryable failure (403 / 429 / 451 /
//! timeout), a too-short JS shell, or a deterministic bot-challenge interstitial
//! moves on to providers, in `fetchFallback` order (default free-first:
//! `jina`, `tinyfish`, `firecrawl`, `parallel`, `exa`, `tavily`, `anysearch`,
//! `deepseek`), first success wins. SSRF and configuration denials (`denied_*`,
//! `proxy_unconfigured`) never reach a provider: the URL itself must not leave
//! the machine.

use std::time::{Duration, Instant};

use chrono::Utc;

use super::budget;
use super::fetcher::{FetchConfig, FetchError, FetchedPage, fetch_url};
use super::provider_health::{self, Capability};
use super::providers::{self, ProviderError, ProviderPage};
use super::snapshot::{self, Snapshot};
use crate::runtime::AbortController;
use crate::settings::WebSettings;

/// Bodies shorter than this look like empty JS shells or challenge stubs.
const MIN_BODY_CHARS: usize = 200;

/// Bot-challenge interstitials (Cloudflare, DataDome, PerimeterX, JS-required
/// gates) are compact; full documentation articles mentioning these vendors are
/// much longer and are never treated as challenges.
const CHALLENGE_MAX_CHARS: usize = 2500;

/// Strong multi-word lowercase signatures of an HTTP-200 bot-challenge wall.
const STRONG_CHALLENGE_SIGNATURES: &[&str] = &[
    "checking your browser before accessing",
    "please wait while we verify",
    "verify you are human",
    "are you a robot",
    "human verification",
    "enable javascript and cookies to continue",
    "javascript is required",
    "javascript must be enabled",
    "please enable javascript",
    "pardon our interruption",
    "unusual traffic from your computer",
    "cf-browser-verification",
    "_cf_chl_opt",
];

/// Zero-latency deterministic bot-challenge check for compact HTTP-200 responses.
pub fn looks_like_challenge_page(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.chars().take(CHALLENGE_MAX_CHARS + 1).count() >= CHALLENGE_MAX_CHARS {
        return false;
    }
    let lower = trimmed.to_lowercase();
    if STRONG_CHALLENGE_SIGNATURES
        .iter()
        .any(|sig| lower.contains(sig))
    {
        return true;
    }
    let has_moment_or_attention =
        lower.contains("just a moment") || lower.contains("attention required");
    let has_vendor_or_js = lower.contains("cloudflare")
        || lower.contains("ray id")
        || lower.contains("enable javascript")
        || lower.contains("checking your browser")
        || lower.contains("security check");
    has_moment_or_attention && has_vendor_or_js
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchChainFailure {
    pub direct: String,
    pub attempts: Vec<(String, String)>,
}

impl std::fmt::Display for FetchChainFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts = vec![format!("riff {}", self.direct)];
        parts.extend(
            self.attempts
                .iter()
                .map(|(provider, error)| format!("{provider} {error}")),
        );
        write!(f, "fetch_failed: {}", parts.join(", "))
    }
}

impl std::error::Error for FetchChainFailure {}

#[derive(Debug)]
pub struct FetchChainResult {
    pub snapshot: Snapshot,
    /// Why the direct fetch was not used; `None` when riff's direct page was served.
    pub direct_reason: Option<String>,
    /// A deterministic bot-challenge page triggered provider fallback and every
    /// provider failed, so the direct page was served instead of failing hard.
    pub challenge_fallback_failed: bool,
}

/// Direct fetch, then ordered provider fallback.
pub async fn fetch_chain(
    raw_url: &str,
    abort_controller: &AbortController,
    web: &WebSettings,
    config: &FetchConfig,
) -> Result<FetchChainResult, FetchChainFailure> {
    match fetch_url(raw_url, abort_controller, config).await {
        Ok(page) if page.text.chars().count() < MIN_BODY_CHARS => {
            fallback(raw_url, "content_too_short", abort_controller, web).await
        }
        Ok(page) if looks_like_challenge_page(&page.text) => {
            challenge_fallback(raw_url, page, abort_controller, web).await
        }
        Ok(page) => direct_snapshot(&page),
        Err(error) if should_fallback(&error) => {
            fallback(raw_url, &error.to_string(), abort_controller, web).await
        }
        Err(error) => Err(FetchChainFailure {
            direct: error.to_string(),
            attempts: Vec::new(),
        }),
    }
}

fn direct_snapshot(page: &FetchedPage) -> Result<FetchChainResult, FetchChainFailure> {
    let snapshot = snapshot::save_direct(page).map_err(|error| FetchChainFailure {
        direct: format!("snapshot_error: {error}"),
        attempts: Vec::new(),
    })?;
    Ok(FetchChainResult {
        snapshot,
        direct_reason: None,
        challenge_fallback_failed: false,
    })
}

async fn challenge_fallback(
    raw_url: &str,
    page: FetchedPage,
    abort_controller: &AbortController,
    web: &WebSettings,
) -> Result<FetchChainResult, FetchChainFailure> {
    match fallback(raw_url, "challenge_page", abort_controller, web).await {
        Ok(result) => Ok(result),
        Err(failure) => {
            crate::runtime::log_for_debugging(&format!(
                "web fetch: serving direct page after challenge fallback failed ({failure})"
            ));
            let mut result = direct_snapshot(&page)?;
            result.challenge_fallback_failed = true;
            Ok(result)
        }
    }
}

async fn fallback(
    raw_url: &str,
    direct_reason: &str,
    abort_controller: &AbortController,
    web: &WebSettings,
) -> Result<FetchChainResult, FetchChainFailure> {
    let started = Instant::now();
    let deadline = Duration::from_millis(web.fetch().fallback_deadline_ms());
    let (providers, build_failures) = providers::configured_fetch_providers(web);
    let mut attempts: Vec<(String, String)> = Vec::new();
    for name in web.fallback_order() {
        if abort_controller.is_aborted() {
            attempts.push((name, "cancelled".to_string()));
            break;
        }
        if started.elapsed() >= deadline {
            attempts.push((name, "timeout".to_string()));
            break;
        }
        if let Some(failed) = build_failures.iter().find(|failed| failed.provider == name) {
            attempts.push((name, failed.error.code()));
            continue;
        }
        let Some(provider) = providers
            .iter()
            .find(|provider| provider.as_search().name() == name)
        else {
            continue;
        };
        let fetch_provider = match provider.as_fetch() {
            Ok(fetch_provider) => fetch_provider,
            Err(error) => {
                attempts.push((name, error.code()));
                continue;
            }
        };
        let guard = if provider_health::is_commercial_provider(&name) {
            let fingerprint = provider.fingerprint();
            match provider_health::acquire_permit(&name, Capability::Fetch, Some(&fingerprint)) {
                provider_health::PermitOutcome::Allowed(guard)
                | provider_health::PermitOutcome::Probe(guard) => Some(guard),
                provider_health::PermitOutcome::Skipped { reason, .. } => {
                    attempts.push((name, format!("{reason} (cooling down)")));
                    continue;
                }
            }
        } else {
            None
        };
        let max_calls = web.provider(&name).max_calls_per_session;
        if let Err(error) = budget::reserve_provider(&name, max_calls) {
            crate::runtime::log_for_debugging(&format!("web fetch fallback: {error}"));
            attempts.push((name, ProviderError::BudgetExhausted.code()));
            continue;
        }
        let remaining = deadline.saturating_sub(started.elapsed());
        // Bound each individual fallback provider so a stalled reader (e.g.
        // keyless Jina or TinyFish hanging on a Cloudflare wall) fails fast and
        // leaves budget for stealth providers behind it.
        let attempt_cap = match name.as_str() {
            "jina" => Duration::from_millis(5_000),
            "tinyfish" => Duration::from_millis(6_000),
            _ => Duration::from_millis(10_000),
        };
        let attempt_budget = remaining.min(attempt_cap);
        let fetched = tokio::time::timeout(
            attempt_budget,
            fetch_provider.fetch(raw_url.to_string(), attempt_budget),
        )
        .await
        .map_err(|_| ProviderError::Timeout)
        .and_then(|result| result);
        match fetched {
            Ok(page) => {
                // Reject upstream HTTP error pages (e.g. Jina `warning: Target URL
                // returned error 403` or Firecrawl `metadata.statusCode: 403`),
                // empty stubs, and bot-challenge interstitials so stealth providers
                // behind keyless L1 fallback get a chance without caching garbage
                // or penalizing the provider's account health.
                if page.status >= 400 {
                    drop(guard);
                    attempts.push((name, format!("target_http_{}", page.status)));
                    continue;
                }
                if page.content.trim().chars().count() < MIN_BODY_CHARS {
                    drop(guard);
                    attempts.push((name, "content_too_short".to_string()));
                    continue;
                }
                if looks_like_challenge_page(&page.content) {
                    drop(guard);
                    attempts.push((name, "challenge_page".to_string()));
                    continue;
                }
                if let Some(guard) = guard {
                    guard.record_success();
                }
                let snapshot =
                    save_provider_page(page, name.clone()).map_err(|error| FetchChainFailure {
                        direct: direct_reason.to_string(),
                        attempts: vec![(name.clone(), format!("snapshot_error: {error}"))],
                    })?;
                return Ok(FetchChainResult {
                    snapshot,
                    direct_reason: Some(direct_reason.to_string()),
                    challenge_fallback_failed: false,
                });
            }
            Err(error) => {
                let code = error.code();
                if let Some(guard) = guard {
                    guard.record_failure(&error);
                }
                attempts.push((name, code));
            }
        }
    }
    if attempts.is_empty() {
        let reason = if web.fallback_order().is_empty() {
            "fallback_disabled"
        } else {
            "none_configured"
        };
        attempts.push(("providers".to_string(), reason.to_string()));
    }
    Err(FetchChainFailure {
        direct: direct_reason.to_string(),
        attempts,
    })
}

fn save_provider_page(page: ProviderPage, provider: String) -> Result<Snapshot, std::io::Error> {
    snapshot::save_provider(snapshot::ProviderSnapshotInput {
        url: page.url.clone(),
        final_url: page.final_url,
        status: page.status,
        content_type: page.content_type,
        fetched_at: Utc::now(),
        fetched_by: provider,
        text: page.content,
        provider_format: page.format,
        freshness: page.freshness,
    })
}

fn should_fallback(error: &FetchError) -> bool {
    matches!(
        error,
        FetchError::HttpStatus(403 | 429 | 451) | FetchError::Timeout
    )
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::web::test_support::{Route, key_file, only_mocked_providers, serve};

    fn long_page() -> String {
        format!(
            "<html><body><h1>Real page</h1><p>{}</p></body></html>",
            "content ".repeat(60)
        )
    }

    fn web(providers: Value, order: Value) -> WebSettings {
        serde_json::from_value(json!({
            "providers": only_mocked_providers(providers),
            "fetchFallback": order,
            "fetch": {"fallbackDeadlineMs": 3000},
        }))
        .unwrap()
    }

    fn provider_json(origin: &str) -> Value {
        json!({"enabled": true, "baseUrl": origin, "apiKeyFile": key_file()})
    }

    fn test_lock() -> (
        crate::test_env::TestEnvGuard<'static>,
        std::sync::MutexGuard<'static, ()>,
    ) {
        let env = crate::test_env::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        budget::reset();
        let health = provider_health::test_lock();
        (env, health)
    }

    fn firecrawl_ok() -> Route {
        Route::new(
            200,
            "application/json",
            json!({"data":{"markdown": format!("# From firecrawl\n{}", "provider text ".repeat(30)),
                           "metadata":{"statusCode":200,"contentType":"text/html"}}}).to_string(),
        )
    }

    async fn chain(url: &str, web: &WebSettings) -> Result<FetchChainResult, FetchChainFailure> {
        fetch_chain(
            url,
            &AbortController::default(),
            web,
            &FetchConfig::for_local_mock(),
        )
        .await
    }

    #[test]
    fn only_named_fetch_failures_trigger_provider_fallback() {
        for status in [403, 429, 451] {
            assert!(should_fallback(&FetchError::HttpStatus(status)));
        }
        assert!(should_fallback(&FetchError::Timeout));
        for error in [
            FetchError::HttpStatus(404),
            FetchError::HttpStatus(500),
            FetchError::DeniedPrivateNetwork,
            FetchError::DeniedHost,
            FetchError::DeniedPort(8443),
            FetchError::DeniedScheme,
            FetchError::ProxyUnconfigured,
            FetchError::TooLarge,
            FetchError::TooManyRedirects,
            FetchError::ContentTypeDenied("image/png".into()),
            FetchError::Cancelled,
        ] {
            assert!(!should_fallback(&error), "{error}");
        }
    }

    #[test]
    fn deterministic_challenge_detection_catches_walls_without_false_positives() {
        let cf_wall = format!(
            "Just a moment...\nChecking your browser before accessing example.com.\n{}",
            "Ray ID: 8a1b2c3d4e. ".repeat(15)
        );
        assert!(looks_like_challenge_page(&cf_wall));

        // Normal short documentation page is NOT a challenge.
        let normal_short = "Short interstitial content block explaining CLI flags. ".repeat(8);
        assert!(!looks_like_challenge_page(&normal_short));

        // Long documentation article discussing Cloudflare is NOT a challenge.
        let long_cf_doc = format!(
            "# Cloudflare Workers Documentation\nJust a moment while we explain Ray ID headers.\n{}",
            "Technical reference content for edge workers. ".repeat(80)
        );
        assert!(!looks_like_challenge_page(&long_cf_doc));
    }

    #[tokio::test]
    async fn a_good_direct_page_never_touches_a_provider() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/ok", Route::html(&long_page()))]).await;
        let provider = serve(vec![("/scrape", firecrawl_ok())]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider.origin)}),
            json!(["firecrawl"]),
        );
        let result = chain(&site.url("/ok"), &settings).await.unwrap();
        assert_eq!(result.snapshot.metadata.fetched_by, "riff");
        assert_eq!(result.direct_reason, None);
        assert!(provider.seen().is_empty());
    }

    #[tokio::test]
    async fn keyless_jina_reader_works_as_first_fetch_fallback() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "denied"))]).await;
        let jina = serve(vec![(
            "/reader",
            Route::new(
                200,
                "application/json",
                json!({
                    "code": 200,
                    "data": {
                        "url": site.url("/blocked"),
                        "title": "From Jina",
                        "content": "# From Jina\n".to_string() + &"clean markdown ".repeat(30)
                    }
                })
                .to_string(),
            ),
        )])
        .await;
        let settings = web(
            json!({"jina": {"enabled": true, "baseUrl": jina.origin}}),
            json!(["jina"]),
        );
        let result = chain(&site.url("/blocked"), &settings).await.unwrap();
        assert_eq!(result.snapshot.metadata.fetched_by, "jina");
        assert_eq!(result.direct_reason.as_deref(), Some("http_403"));
        assert_eq!(jina.hits("/reader"), 1);
    }

    #[tokio::test]
    async fn jina_upstream_403_or_challenge_advances_to_next_stealth_provider() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "denied"))]).await;
        let jina = serve(vec![(
            "/reader",
            Route::new(
                200,
                "application/json",
                json!({
                    "code": 200,
                    "data": {
                        "url": site.url("/blocked"),
                        "title": "Just a moment...",
                        "content": "Just a moment...\nChecking your browser before accessing example.com. Ray ID: 123",
                        "warning": "Target URL returned error 403: Forbidden"
                    }
                })
                .to_string(),
            ),
        )])
        .await;
        let firecrawl = serve(vec![("/scrape", firecrawl_ok())]).await;
        let settings = web(
            json!({
                "jina": {"enabled": true, "baseUrl": jina.origin},
                "firecrawl": provider_json(&firecrawl.origin),
            }),
            json!(["jina", "firecrawl"]),
        );
        let result = chain(&site.url("/blocked"), &settings).await.unwrap();
        assert_eq!(result.snapshot.metadata.fetched_by, "firecrawl");
        assert_eq!(jina.hits("/reader"), 1);
        assert_eq!(firecrawl.hits("/scrape"), 1);
    }

    #[tokio::test]
    async fn a_403_falls_back_in_order_and_the_first_success_stops_the_chain() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "denied"))]).await;
        let first = serve(vec![(
            "/extract",
            Route::new(500, "application/json", "{}"),
        )])
        .await;
        let second = serve(vec![("/scrape", firecrawl_ok())]).await;
        let third = serve(vec![(
            "/contents",
            Route::new(200, "application/json", "{}"),
        )])
        .await;
        let settings = web(
            json!({
                "anysearch": provider_json(&first.origin),
                "firecrawl": provider_json(&second.origin),
                "exa": provider_json(&third.origin),
            }),
            json!(["anysearch", "firecrawl", "exa"]),
        );
        let result = chain(&site.url("/blocked"), &settings).await.unwrap();
        assert_eq!(result.snapshot.metadata.fetched_by, "firecrawl");
        assert_eq!(result.direct_reason.as_deref(), Some("http_403"));
        assert_eq!(first.seen().len(), 1);
        assert_eq!(second.seen().len(), 1);
        assert!(third.seen().is_empty());
    }

    #[tokio::test]
    async fn timeout_429_451_short_and_challenge_bodies_all_fall_back() {
        let (_env, _health) = test_lock();
        let challenge_html = format!(
            "<html><body><h1>Just a moment...</h1><p>Checking your browser before accessing the site.</p><p>{}</p></body></html>",
            "Cloudflare Ray ID verification notice. ".repeat(8)
        );
        let site = serve(vec![
            ("/limited", Route::new(429, "text/html", "slow")),
            ("/legal", Route::new(451, "text/html", "legal")),
            (
                "/slow",
                Route::text("late").delayed(Duration::from_millis(900)),
            ),
            (
                "/shell",
                Route::html("<html><body><div id=app></div></body></html>"),
            ),
            ("/challenge", Route::html(&challenge_html)),
        ])
        .await;
        let provider = serve(vec![("/scrape", firecrawl_ok())]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider.origin)}),
            json!(["firecrawl"]),
        );
        let mut config = FetchConfig::for_local_mock();
        config.timeout = Duration::from_millis(200);
        for (path, reason) in [
            ("/limited", "http_429"),
            ("/legal", "http_451"),
            ("/slow", "timeout"),
            ("/shell", "content_too_short"),
            ("/challenge", "challenge_page"),
        ] {
            let result = fetch_chain(
                &site.url(path),
                &AbortController::default(),
                &settings,
                &config,
            )
            .await
            .unwrap();
            assert_eq!(result.direct_reason.as_deref(), Some(reason), "{path}");
            assert_eq!(result.snapshot.metadata.fetched_by, "firecrawl", "{path}");
        }
        assert_eq!(provider.seen().len(), 5);
    }

    #[tokio::test]
    async fn a_failed_challenge_fallback_still_serves_the_direct_page() {
        let (_env, _health) = test_lock();
        let challenge_html = format!(
            "<html><body><h1>Just a moment...</h1><p>Checking your browser before accessing the site.</p><p>{}</p></body></html>",
            "Cloudflare Ray ID verification notice. ".repeat(8)
        );
        let site = serve(vec![("/page", Route::html(&challenge_html))]).await;
        let provider = serve(vec![("/scrape", Route::new(500, "application/json", "{}"))]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider.origin)}),
            json!(["firecrawl"]),
        );
        let result = chain(&site.url("/page"), &settings).await.unwrap();
        assert_eq!(result.snapshot.metadata.fetched_by, "riff");
        assert!(result.challenge_fallback_failed);
        assert_eq!(provider.seen().len(), 1);
    }

    #[tokio::test]
    async fn ssrf_and_config_denials_never_reach_a_provider() {
        let (_env, _health) = test_lock();
        let provider = serve(vec![("/scrape", firecrawl_ok())]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider.origin)}),
            json!(["firecrawl"]),
        );
        let production = FetchConfig::from_settings(&settings);
        for target in [
            "https://127.0.0.1/",
            "https://localhost./x",
            "https://[::1]/",
            "https://169.254.169.254/latest",
            "https://intranet/",
            "https://example.com:8443/",
            "ftp://example.com/",
        ] {
            let failure = fetch_chain(target, &AbortController::default(), &settings, &production)
                .await
                .unwrap_err();
            assert!(failure.attempts.is_empty(), "{target}: {failure}");
            assert!(failure.direct.starts_with("denied_"));
        }
        assert!(provider.seen().is_empty());
    }

    #[tokio::test]
    async fn every_failure_is_named_in_order() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "no"))]).await;
        let quota = serve(vec![("/scrape", Route::new(402, "application/json", "{}"))]).await;
        let limited = serve(vec![(
            "/extract",
            Route::new(429, "application/json", "{}"),
        )])
        .await;
        let settings = web(
            json!({
                "firecrawl": provider_json(&quota.origin),
                "anysearch": provider_json(&limited.origin),
                "brave": {"enabled": true, "apiKeyFile": key_file()},
                "serper": {"enabled": true, "apiKeyFile": key_file()},
            }),
            json!(["firecrawl", "brave", "serper", "anysearch", "exa"]),
        );
        let failure = chain(&site.url("/blocked"), &settings).await.unwrap_err();
        assert_eq!(failure.direct, "http_403");
        assert_eq!(
            failure.attempts,
            vec![
                ("firecrawl".to_string(), "quota_exhausted".to_string()),
                ("brave".to_string(), "unsupported".to_string()),
                ("serper".to_string(), "unsupported".to_string()),
                ("anysearch".to_string(), "rate_limited".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn no_configured_provider_is_reported_not_silent() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "no"))]).await;
        let settings = web(json!({}), json!(["firecrawl"]));
        let failure = chain(&site.url("/blocked"), &settings).await.unwrap_err();
        assert_eq!(
            failure.attempts,
            vec![("providers".to_string(), "none_configured".to_string())]
        );
        let settings = web(json!({}), json!([]));
        let failure = chain(&site.url("/blocked"), &settings).await.unwrap_err();
        assert_eq!(
            failure.attempts,
            vec![("providers".to_string(), "fallback_disabled".to_string())]
        );
    }

    #[tokio::test]
    async fn provider_session_budget_skips_a_spent_provider() {
        let (_env, _health) = test_lock();
        budget::reset();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "no"))]).await;
        let first = serve(vec![("/scrape", firecrawl_ok())]).await;
        let second = serve(vec![(
            "/extract",
            Route::new(
                200,
                "application/json",
                json!({"content": "anysearch page ".repeat(30)}).to_string(),
            ),
        )])
        .await;
        let mut settings = web(
            json!({
                "firecrawl": {"enabled": true, "baseUrl": first.origin, "apiKeyFile": key_file(), "maxCallsPerSession": 1},
                "anysearch": provider_json(&second.origin),
            }),
            json!(["firecrawl", "anysearch"]),
        );
        settings.fetch_via = None;
        let one = chain(&site.url("/blocked"), &settings).await.unwrap();
        assert_eq!(one.snapshot.metadata.fetched_by, "firecrawl");
        let two = chain(&site.url("/blocked"), &settings).await.unwrap();
        assert_eq!(two.snapshot.metadata.fetched_by, "anysearch");
        assert_eq!(first.seen().len(), 1);
        budget::reset();
    }

    #[tokio::test]
    async fn acceptance_12_fetch_403_and_404_do_not_cool_down_but_401_does() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "no"))]).await;

        let provider_403 =
            serve(vec![("/scrape", Route::new(403, "application/json", "{}"))]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider_403.origin)}),
            json!(["firecrawl"]),
        );
        let _ = chain(&site.url("/blocked"), &settings).await.unwrap_err();
        assert!(!provider_health::is_hard_cooling_down_at(
            "firecrawl",
            Capability::Fetch,
            Instant::now()
        ));

        let provider_401 =
            serve(vec![("/scrape", Route::new(401, "application/json", "{}"))]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider_401.origin)}),
            json!(["firecrawl"]),
        );
        let _ = chain(&site.url("/blocked"), &settings).await.unwrap_err();
        assert!(provider_health::is_hard_cooling_down_at(
            "firecrawl",
            Capability::Fetch,
            Instant::now()
        ));
        assert!(provider_health::is_hard_cooling_down_at(
            "firecrawl",
            Capability::Search,
            Instant::now()
        ));
    }

    #[tokio::test]
    async fn acceptance_11_fetch_success_does_not_clear_the_search_key() {
        let (_env, _health) = test_lock();
        let site = serve(vec![("/blocked", Route::new(403, "text/html", "no"))]).await;
        let provider = serve(vec![("/scrape", firecrawl_ok())]).await;
        let settings = web(
            json!({"firecrawl": provider_json(&provider.origin)}),
            json!(["firecrawl"]),
        );
        provider_health::record_failure_at(
            "firecrawl",
            Capability::Search,
            &ProviderError::RateLimited,
            Instant::now(),
        );
        let result = chain(&site.url("/blocked"), &settings).await.unwrap();
        assert_eq!(result.snapshot.metadata.fetched_by, "firecrawl");
        assert!(provider_health::is_soft_cooling_down_at(
            "firecrawl",
            Capability::Search,
            Instant::now()
        ));
        assert!(!provider_health::is_soft_cooling_down_at(
            "firecrawl",
            Capability::Fetch,
            Instant::now()
        ));
    }
}
