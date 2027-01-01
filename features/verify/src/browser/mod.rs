//! Pure-Rust Headless Chrome DevTools Protocol (CDP) verification engine:
//!
//! - Shared single-process [`BrowserPool`] with immediate PGID RAII guard,
//!   per-profile isolated `BrowserContext`s, cached authentication, and
//!   structured host/port/flow authorization.
//! - Supervised fixed-worker multi-tab [`sweep::run_browser_sweep`] for fast
//!   full-site route auditing with console/network/blank-screen/canvas checks.
//! - Deadline-bounded [`flow::run_browser_flow`] for real-user interaction
//!   journeys with failure screenshots and explicit cleanup verification.
//! - Backward-compatible [`run_browser_dom_probe`] for existing `browser_dom`
//!   manifests.

pub mod actions;
pub mod cdp;
pub mod coverage;
pub mod flow;
pub mod observer;
pub mod pool;
pub mod report;
pub mod socks_bridge;
pub mod sweep;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use riff_core::settings::BrowserSettings;

pub use actions::{FlowStep, VisualAuditConfig};
pub use flow::{FlowOutcome, FlowRequest, run_browser_flow};
pub use observer::{FailedRequestRecord, HttpErrorRecord, ObserverConfig, SlowRequestRecord};
pub use pool::{
    BrowserBackendKind, BrowserPool, BrowserProfileSpec, PoolEndpoint, ProfileCookieSpec,
    ProfileLoginHttpSpec, ResolvedProfileSpec, ScreenshotPolicy, Viewport, find_chrome_binary,
    has_local_gui_display, parse_loopback_cdp_url, resolve_target_url, validate_browser_url,
    validate_browser_url_not_cdp,
};
pub use report::{
    BrowserAuditReport, BrowserProbeReport, RouteAuditEntry, RouteCoverageReport,
    persist_browser_report, scrub_text, write_private_file_atomic,
};
pub use sweep::{SweepOutcome, SweepRequest, run_browser_sweep};

use crate::browser::actions::{navigate_and_settle_tab, reload_and_settle_tab};
use crate::browser::pool::{close_tab_async, open_tab_async};

#[derive(Clone, Debug)]
pub enum BrowserOutcome {
    Executed {
        html: String,
        eval_result: Option<String>,
        post_reload_result: Option<String>,
        console_errors: Vec<String>,
    },
    Blocked {
        reason: String,
    },
}

pub struct BrowserProbeRequest<'a> {
    pub url: &'a str,
    pub wait_ms: u64,
    pub eval_js: Option<&'a str>,
    pub reload_after_eval: bool,
    pub post_reload_js: Option<&'a str>,
    pub timeout: Duration,
    pub scratch_dir: &'a Path,
}

/// Backward-compatible standalone entrypoint for `browser_dom` probes.
pub fn run_browser_dom_probe(req: &BrowserProbeRequest<'_>) -> Result<BrowserOutcome, String> {
    let settings = active_browser_settings();
    let mut pool = BrowserPool::new(req.scratch_dir.to_path_buf(), settings);
    run_browser_dom_on_pool(&mut pool, req)
}

/// Runs a `browser_dom` probe against a shared [`BrowserPool`].
///
/// Any `eval_js` or `post_reload_js` execution is treated as a mutating action
/// so non-loopback targets require `verify.browser.allowRemoteFlows = true`.
pub fn run_browser_dom_on_pool(
    pool: &mut BrowserPool,
    req: &BrowserProbeRequest<'_>,
) -> Result<BrowserOutcome, String> {
    let settings = pool.settings().clone();
    let executes_js = req.eval_js.is_some() || req.post_reload_js.is_some();
    let valid_url = validate_browser_url(req.url, &settings, executes_js)?;
    if !pool.ensure_started(req.timeout)? {
        return Ok(BrowserOutcome::Blocked {
            reason: pool.block_reason().to_string(),
        });
    }
    let _ = validate_browser_url_not_cdp(req.url, &settings, executes_js, pool.debug_port().ok())?;

    let context_id = pool.create_context()?;
    let endpoint = pool.endpoint()?;
    let viewport = Viewport::from_settings(None, None, &settings);

    let target_url = valid_url.to_string();
    let wait_ms = req.wait_ms;
    let eval_js = req.eval_js.map(str::to_string);
    let reload_after_eval = req.reload_after_eval;
    let post_reload_js = req.post_reload_js.map(str::to_string);
    let timeout = req.timeout;
    let ctx_for_run = context_id.clone();

    let (result, closed) = riff_core::runtime::block_on(async move {
        let deadline = tokio::time::Instant::now() + timeout;
        let open_budget = timeout.min(Duration::from_secs(10));
        let mut tab = match open_tab_async(
            &endpoint,
            Some(&ctx_for_run),
            &viewport,
            &settings,
            executes_js,
            None,
            &BTreeMap::new(),
            ObserverConfig {
                forbid_console_errors: true,
                // Preserve exact legacy `browser_dom` semantics: console/log errors only.
                forbid_http_status_gte: None,
                forbid_failed_requests: false,
                ignore_url_patterns: Vec::new(),
                max_request_ms: None,
            },
            open_budget,
        )
        .await
        {
            Ok(t) => t,
            Err(e) => return (Err(e), false),
        };

        let target_id = tab.target_id.clone();
        let run_res = tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            async {
                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                let _ = navigate_and_settle_tab(&mut tab, &target_url, wait_ms, 0, rem).await?;

                let eval_result = match eval_js {
                    Some(script) => {
                        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                        Some(
                            tab.conn
                                .evaluate_js_string_with_timeout(&script, rem, &mut tab.observer)
                                .await?,
                        )
                    }
                    None => None,
                };

                if reload_after_eval {
                    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let _ = reload_and_settle_tab(&mut tab, wait_ms, 0, rem).await?;
                }

                let post_reload_result = match post_reload_js {
                    Some(script) => {
                        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                        Some(
                            tab.conn
                                .evaluate_js_string_with_timeout(&script, rem, &mut tab.observer)
                                .await?,
                        )
                    }
                    None => None,
                };

                let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                let html = tab
                    .conn
                    .evaluate_js_string_with_timeout(
                        "document.documentElement ? document.documentElement.outerHTML : ''",
                        rem,
                        &mut tab.observer,
                    )
                    .await?;
                let drain_rem = deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .min(Duration::from_millis(200));
                if !drain_rem.is_zero() {
                    tab.conn
                        .drain_events_bounded(
                            Duration::from_millis(25),
                            drain_rem,
                            &mut tab.observer,
                        )
                        .await?;
                }

                Ok::<BrowserOutcome, String>(BrowserOutcome::Executed {
                    html,
                    eval_result,
                    post_reload_result,
                    console_errors: tab.observer.console_errors.clone(),
                })
            },
        )
        .await;

        let closed = close_tab_async(&endpoint, &target_id).await;
        let out = match run_res {
            Ok(inner) => inner,
            Err(_) => Err(format!(
                "browser_dom probe timed out after {}ms",
                timeout.as_millis()
            )),
        };
        (out, closed)
    });

    if !closed {
        pool.invalidate();
    } else {
        pool.dispose_context(&context_id);
    }
    result
}

/// Convenience helper for reading host `BrowserSettings` from active config.
pub fn active_browser_settings() -> BrowserSettings {
    riff_core::runtime::config()
        .and_then(|c| c.verify.as_ref().map(|v| v.browser()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::scratch_dir;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn real_headless_chrome_executes_dom_interactions_persists_local_storage_across_reload_and_catches_errors()
     {
        if find_chrome_binary().is_none() {
            return;
        }
        let html = r#"<!doctype html>
<html>
<body>
  <div id="status">empty</div>
  <script>
    const saved = localStorage.getItem("todo");
    if (saved) { document.getElementById("status").textContent = "saved:" + saved; }
  </script>
</body>
</html>"#;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut req_buf = [0u8; 1024];
                let _ = s.read(&mut req_buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let scratch = scratch_dir("cdp-test");
        let outcome = run_browser_dom_probe(&BrowserProbeRequest {
            url: &format!("http://127.0.0.1:{port}/"),
            wait_ms: 50,
            eval_js: Some("localStorage.setItem('todo', 'buy-milk'); 'stored'"),
            reload_after_eval: true,
            post_reload_js: Some("document.getElementById('status').textContent"),
            timeout: Duration::from_secs(30),
            scratch_dir: &scratch,
        })
        .unwrap();

        match outcome {
            BrowserOutcome::Executed {
                html,
                eval_result,
                post_reload_result,
                console_errors,
            } => {
                assert_eq!(eval_result.as_deref(), Some("stored"));
                assert_eq!(post_reload_result.as_deref(), Some("saved:buy-milk"));
                assert!(html.contains("saved:buy-milk"), "{html}");
                assert!(console_errors.is_empty(), "{console_errors:?}");
            }
            BrowserOutcome::Blocked { reason } => panic!("unexpected blocked: {reason}"),
        }
    }
}
