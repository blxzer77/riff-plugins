//! Supervised fixed-worker multi-tab route sweeper (`kind = "browser_sweep"`).
//!
//! Spawns at most `max_tabs` (`1..=6`) supervised workers pulling from a
//! shared work queue (never spawning N unbounded tasks for N routes). Each
//! worker owns its active tab target ID and guarantees `Target.closeTarget`
//! executes before pulling the next route or exiting after a timeout/cancel,
//! invalidating the pool if any worker fails to unwind cleanly.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use riff_core::settings::BrowserSettings;

use crate::browser::actions::{
    VisualAuditConfig, capture_screenshot_artifact, capture_screenshot_png_bytes,
    evaluate_visual_check_cmd_async, execute_wait_for, navigate_and_settle_tab,
    run_dom_visual_audit, wait_for_network_idle_strict, write_screenshot_artifact_bytes,
};
use crate::browser::observer::{
    ObserverConfig, SlowRequestRecord, inspect_page_health_with_assertions, verify_canvas_non_blank,
};
use crate::browser::pool::{
    BrowserPool, PoolEndpoint, PreparedProfile, ResolvedProfileSpec, ScreenshotPolicy, Viewport,
    close_tab_async, open_tab_async, resolve_target_url, validate_browser_url,
    validate_browser_url_not_cdp,
};
use crate::browser::report::{BrowserProbeReport, RouteAuditEntry};

const TOP_SLOW_REQUESTS_PER_ROUTE: usize = 5;
const TOP_SLOW_REQUESTS_PER_PROBE: usize = 10;

pub struct SweepRequest<'a> {
    pub probe_id: &'a str,
    pub base_url: Option<&'a str>,
    pub profile: Option<&'a ResolvedProfileSpec>,
    pub routes: &'a [String],
    pub concurrency: usize,
    pub wait_ms: u64,
    pub network_idle_ms: u64,
    pub wait_for_selector: Option<&'a str>,
    pub min_text_len: usize,
    pub forbid_console_errors: bool,
    pub forbid_http_status_gte: Option<u16>,
    pub forbid_failed_requests: bool,
    pub ignore_url_patterns: &'a [String],
    pub forbid_text: &'a [String],
    pub expect_contains: &'a [String],
    pub check_canvas_non_blank: bool,
    pub visual_audit: VisualAuditConfig,
    pub screenshot_on: ScreenshotPolicy,
    pub viewport: Viewport,
    pub per_route_timeout: Duration,
    pub total_timeout: Duration,
    pub workspace_root: &'a Path,
    pub run_id: &'a str,
}

#[derive(Clone, Debug)]
pub enum SweepOutcome {
    Executed {
        report: Box<BrowserProbeReport>,
        artifacts: Vec<String>,
    },
    Blocked {
        reason: String,
    },
}

#[derive(Clone)]
struct SweepWorkerConfig {
    endpoint: PoolEndpoint,
    context_id: String,
    viewport: Viewport,
    settings: BrowserSettings,
    profile_origin: Option<String>,
    headers: BTreeMap<String, String>,
    observer_cfg: ObserverConfig,
    probe_id: String,
    run_id: String,
    workspace_root: std::path::PathBuf,
    wait_ms: u64,
    network_idle_ms: u64,
    wait_for_selector: Option<String>,
    min_text_len: usize,
    forbid_text: Vec<String>,
    expect_contains: Vec<String>,
    check_canvas: bool,
    visual_audit: VisualAuditConfig,
    extra_secrets: Vec<String>,
    screenshot_on: ScreenshotPolicy,
    per_route_timeout: Duration,
}

pub fn run_browser_sweep(
    pool: &mut BrowserPool,
    req: &SweepRequest<'_>,
    discovered_secrets: &mut Vec<String>,
) -> Result<SweepOutcome, String> {
    if req.routes.is_empty() {
        return Err(format!(
            "browser_sweep `{}` resolved zero routes to inspect",
            req.probe_id
        ));
    }
    if req.per_route_timeout.is_zero() || req.total_timeout.is_zero() {
        return Err(format!(
            "browser_sweep `{}` requires positive `per_route_timeout` and `total_timeout`",
            req.probe_id
        ));
    }

    let settings = pool.settings().clone();
    let effective_base = req
        .base_url
        .or_else(|| req.profile.and_then(|p| p.base_url.as_deref()));

    // Validate every resolved URL up front (preserving full query/hash targets).
    let mut resolved_targets: VecDeque<(usize, String, String)> =
        VecDeque::with_capacity(req.routes.len());
    for (idx, route) in req.routes.iter().enumerate() {
        let full_url = resolve_target_url(effective_base, route)?;
        let valid = validate_browser_url(&full_url, &settings, false)?;
        resolved_targets.push_back((idx, route.clone(), valid.to_string()));
    }
    let total_route_count = resolved_targets.len();

    if !pool.ensure_started(Duration::from_secs(30))? {
        return Ok(SweepOutcome::Blocked {
            reason: pool.block_reason().to_string(),
        });
    }
    let cdp_port = pool.debug_port().ok();
    for (_, _, full_url) in &resolved_targets {
        validate_browser_url_not_cdp(full_url, &settings, false, cdp_port)?;
    }

    let prepared: Option<PreparedProfile> = match req.profile {
        Some(spec) => Some(pool.prepare_profile(spec, &req.viewport, false, discovered_secrets)?),
        None => None,
    };

    let (context_id, owned_ephemeral_ctx, headers, profile_origin) = match prepared {
        Some(p) => (p.context_id, false, p.headers, p.origin_key),
        None => (pool.create_context()?, true, BTreeMap::new(), None),
    };

    let endpoint = pool.endpoint()?;
    let worker_count = req
        .concurrency
        .clamp(1, settings.max_parallel_tabs())
        .min(total_route_count.max(1));

    let profile_name = req
        .profile
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "anonymous".into());

    let cfg = Arc::new(SweepWorkerConfig {
        endpoint,
        context_id: context_id.clone(),
        viewport: req.viewport.clone(),
        settings: settings.clone(),
        profile_origin,
        headers,
        observer_cfg: ObserverConfig {
            forbid_console_errors: req.forbid_console_errors,
            forbid_http_status_gte: req.forbid_http_status_gte,
            forbid_failed_requests: req.forbid_failed_requests,
            ignore_url_patterns: req.ignore_url_patterns.to_vec(),
            max_request_ms: req.visual_audit.max_request_ms,
        },
        probe_id: req.probe_id.to_string(),
        run_id: req.run_id.to_string(),
        workspace_root: req.workspace_root.to_path_buf(),
        wait_ms: req.wait_ms,
        network_idle_ms: req.network_idle_ms,
        wait_for_selector: req.wait_for_selector.map(str::to_string),
        min_text_len: req.min_text_len,
        forbid_text: req.forbid_text.to_vec(),
        expect_contains: req.expect_contains.to_vec(),
        check_canvas: req.check_canvas_non_blank,
        visual_audit: req.visual_audit.clone(),
        extra_secrets: discovered_secrets.clone(),
        screenshot_on: req.screenshot_on,
        per_route_timeout: req.per_route_timeout,
    });

    let queue = Arc::new(Mutex::new(resolved_targets));
    let results: Arc<Mutex<Vec<(usize, RouteAuditEntry)>>> =
        Arc::new(Mutex::new(Vec::with_capacity(total_route_count)));
    let cancel = Arc::new(AtomicBool::new(false));
    let pool_poisoned = Arc::new(AtomicBool::new(false));
    let total_timeout = req.total_timeout;
    let start_all = Instant::now();

    let pool_poisoned_async = Arc::clone(&pool_poisoned);
    let run_outcome: Result<Vec<RouteAuditEntry>, String> = riff_core::runtime::block_on(
        async move {
            let global_deadline = tokio::time::Instant::now() + total_timeout;
            let mut join_set = tokio::task::JoinSet::new();

            for _ in 0..worker_count {
                let cfg = Arc::clone(&cfg);
                let queue = Arc::clone(&queue);
                let results = Arc::clone(&results);
                let cancel = Arc::clone(&cancel);
                let pool_poisoned = Arc::clone(&pool_poisoned_async);
                join_set.spawn(async move {
                    sweep_worker_loop(cfg, queue, results, cancel, pool_poisoned, global_deadline)
                        .await;
                });
            }

            // N2 + N3: Drain workers via `JoinSet::join_next` so completed handles
            // are never double-awaited, JoinErrors are propagated (never swallowed),
            // and grace-period draining only awaits remaining unfinished workers.
            let mut worker_errors: Vec<String> = Vec::new();
            let mut timed_out = false;
            loop {
                let rem = global_deadline.saturating_duration_since(tokio::time::Instant::now());
                if rem.is_zero() && !join_set.is_empty() {
                    timed_out = true;
                    break;
                }
                match tokio::time::timeout(rem, join_set.join_next()).await {
                    Ok(Some(Ok(()))) => {}
                    Ok(Some(Err(join_err))) => {
                        pool_poisoned_async.store(true, Ordering::SeqCst);
                        worker_errors.push(format!("sweep worker panicked/aborted: {join_err}"));
                    }
                    Ok(None) => break,
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                }
            }

            if timed_out {
                cancel.store(true, Ordering::SeqCst);
                let grace_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                loop {
                    let rem = grace_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if rem.is_zero() || join_set.is_empty() {
                        break;
                    }
                    match tokio::time::timeout(rem, join_set.join_next()).await {
                        Ok(Some(Ok(()))) => {}
                        Ok(Some(Err(_))) => {
                            pool_poisoned_async.store(true, Ordering::SeqCst);
                        }
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                if !join_set.is_empty() {
                    join_set.abort_all();
                    pool_poisoned_async.store(true, Ordering::SeqCst);
                }
                return Err(format!(
                    "browser_sweep timed out after {}ms",
                    total_timeout.as_millis()
                ));
            }

            if !worker_errors.is_empty() {
                return Err(worker_errors.join("; "));
            }

            let mut collected = std::mem::take(&mut *results.lock().await);
            collected.sort_by_key(|(idx, _)| *idx);

            // N3: Verify every requested route index `0..total_route_count` ran
            // uniquely so early exit or partial execution can NEVER pass.
            let complete = collected.len() == total_route_count
                && collected
                    .iter()
                    .enumerate()
                    .all(|(expected, (actual, _))| *actual == expected);
            if !complete {
                return Err(format!(
                    "browser_sweep incomplete: executed {}/{total_route_count} route(s) before timeout/abort",
                    collected.len()
                ));
            }
            Ok(collected.into_iter().map(|(_, e)| e).collect())
        },
    );

    if pool_poisoned.load(Ordering::SeqCst) {
        pool.invalidate();
    } else if owned_ephemeral_ctx {
        pool.dispose_context(&context_id);
    }

    let entries = run_outcome?;
    let total_routes = entries.len();
    let passed_routes = entries.iter().filter(|e| e.passed).count();
    let failed_routes = total_routes - passed_routes;

    // Order failure screenshots FIRST so byte-capped CLI/Hook FailurePackets
    // always surface failing pages before passing `screenshot_on = "always"` shots.
    let mut artifacts: Vec<String> = entries
        .iter()
        .filter(|e| !e.passed)
        .filter_map(|e| e.screenshot.clone())
        .collect();
    for e in entries.iter().filter(|e| e.passed) {
        if let Some(ref shot) = e.screenshot {
            artifacts.push(shot.clone());
        }
    }

    let (probe_slow_requests, probe_top_slow_requests, probe_visual_findings) =
        aggregate_sweep_telemetry(&entries, TOP_SLOW_REQUESTS_PER_PROBE);

    let report = BrowserProbeReport {
        probe_id: req.probe_id.to_string(),
        kind: "browser_sweep".into(),
        profile: profile_name,
        passed: total_routes == total_route_count && failed_routes == 0,
        duration_ms: start_all.elapsed().as_millis() as u64,
        total_routes,
        passed_routes,
        failed_routes,
        routes: entries,
        visited_urls: Vec::new(),
        flow_steps_completed: None,
        flow_steps_total: None,
        flow_error: None,
        cleanup_error: None,
        slow_requests: probe_slow_requests,
        top_slow_requests: probe_top_slow_requests,
        visual_findings: probe_visual_findings,
        artifacts: artifacts.clone(),
    };

    Ok(SweepOutcome::Executed {
        report: Box::new(report),
        artifacts,
    })
}

async fn sweep_worker_loop(
    cfg: Arc<SweepWorkerConfig>,
    queue: Arc<Mutex<VecDeque<(usize, String, String)>>>,
    results: Arc<Mutex<Vec<(usize, RouteAuditEntry)>>>,
    cancel: Arc<AtomicBool>,
    pool_poisoned: Arc<AtomicBool>,
    global_deadline: tokio::time::Instant,
) {
    loop {
        if cancel.load(Ordering::SeqCst)
            || pool_poisoned.load(Ordering::SeqCst)
            || tokio::time::Instant::now() >= global_deadline
        {
            break;
        }
        let next_item = { queue.lock().await.pop_front() };
        let Some((idx, route, url)) = next_item else {
            break;
        };

        let rem_global = global_deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem_global.is_zero() {
            break;
        }
        let route_budget = cfg.per_route_timeout.min(rem_global);
        let entry =
            sweep_single_route_supervised(&cfg, idx, &route, &url, route_budget, &pool_poisoned)
                .await;
        results.lock().await.push((idx, entry));
    }
}

async fn sweep_single_route_supervised(
    cfg: &SweepWorkerConfig,
    route_idx: usize,
    route: &str,
    url: &str,
    route_timeout: Duration,
    pool_poisoned: &AtomicBool,
) -> RouteAuditEntry {
    let start = Instant::now();
    // N8: Single absolute deadline across tab open, navigation, selector wait,
    // DOM inspection, and canvas check (never double-subtracting `start.elapsed()`).
    let route_deadline = tokio::time::Instant::now() + route_timeout;
    let open_budget = route_deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .min(Duration::from_secs(10));

    let mut tab = match open_tab_async(
        &cfg.endpoint,
        Some(&cfg.context_id),
        &cfg.viewport,
        &cfg.settings,
        false,
        cfg.profile_origin.as_deref(),
        &cfg.headers,
        cfg.observer_cfg.clone(),
        open_budget,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            pool_poisoned.store(true, Ordering::SeqCst);
            return RouteAuditEntry {
                route: route.to_string(),
                url: url.to_string(),
                landed_url: None,
                passed: false,
                duration_ms: start.elapsed().as_millis() as u64,
                failures: vec![format!("tab_open_failed: {e}")],
                console_errors: Vec::new(),
                http_errors: Vec::new(),
                failed_requests: Vec::new(),
                slow_requests: Vec::new(),
                top_slow_requests: Vec::new(),
                visual_findings: Vec::new(),
                screenshot: None,
            };
        }
    };

    let target_id = tab.target_id.clone();
    let mut failures = Vec::new();
    let mut visual_findings = Vec::new();
    let mut screenshot: Option<String> = None;
    let mut captured_png: Option<Vec<u8>> = None;
    let mut landed_url: Option<String> = None;
    let mut nav_ok = false;

    let rem_work = route_deadline.saturating_duration_since(tokio::time::Instant::now());
    let body_res = tokio::time::timeout(rem_work, async {
        let nav_rem = route_deadline.saturating_duration_since(tokio::time::Instant::now());
        match navigate_and_settle_tab(&mut tab, url, cfg.wait_ms, cfg.network_idle_ms, nav_rem)
            .await
        {
            Err(e) => failures.push(format!("navigation_error: {e}")),
            Ok(final_url) => {
                nav_ok = true;
                // N4: Record the actual post-redirect landed URL separately so
                // `/admin -> /login` never claims route coverage for `/admin`.
                if !final_url.is_empty() && final_url != "about:blank" {
                    landed_url = Some(final_url);
                }

                if let Some(ref sel) = cfg.wait_for_selector {
                    let sel_rem = route_deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .min(Duration::from_secs(6));
                    if let Err(e) =
                        execute_wait_for(&mut tab, Some(sel), None, None, None, sel_rem).await
                    {
                        failures.push(e);
                    } else if cfg.network_idle_ms > 0 {
                        // H10: Settle any lazy requests started while waiting for selector.
                        let idle_rem =
                            route_deadline.saturating_duration_since(tokio::time::Instant::now());
                        if !idle_rem.is_zero()
                            && let Err(e) = wait_for_network_idle_strict(
                                &mut tab,
                                cfg.network_idle_ms,
                                idle_rem,
                            )
                            .await
                        {
                            failures.push(e);
                        }
                    }
                }

                let rem_health = route_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .max(Duration::from_millis(500));
                match inspect_page_health_with_assertions(
                    &mut tab.conn,
                    &mut tab.observer,
                    &cfg.forbid_text,
                    &cfg.expect_contains,
                    rem_health,
                )
                .await
                {
                    Ok(snap) => {
                        if !snap.url.is_empty() && snap.url != "about:blank" {
                            landed_url = Some(snap.url);
                        }
                        if cfg.min_text_len > 0 && snap.text_len < cfg.min_text_len {
                            failures.push(format!(
                                "blank_screen: rendered text length {} < min_text_len {}",
                                snap.text_len, cfg.min_text_len
                            ));
                        }
                        if !snap.webgl_lost.is_empty() {
                            failures.push(format!(
                                "webgl_context_lost: {}",
                                snap.webgl_lost.join(", ")
                            ));
                        }
                        for matched in snap.matched_forbid {
                            failures.push(format!("forbid_text: page contained `{matched}`"));
                        }
                        for missing in snap.missing_expect {
                            failures.push(format!("missing_text: page missing `{missing}`"));
                        }
                    }
                    Err(e) => failures.push(format!("dom_inspect_error: {e}")),
                }

                if cfg.check_canvas {
                    let rem_canvas = route_deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .max(Duration::from_millis(500));
                    if let Err(e) =
                        verify_canvas_non_blank(&mut tab.conn, &mut tab.observer, None, rem_canvas)
                            .await
                    {
                        failures.push(e);
                    }
                }

                if cfg.visual_audit.has_dom_checks() {
                    let rem_vis = route_deadline
                        .saturating_duration_since(tokio::time::Instant::now())
                        .max(Duration::from_millis(500));
                    match run_dom_visual_audit(
                        &mut tab.conn,
                        &mut tab.observer,
                        &cfg.visual_audit,
                        rem_vis,
                    )
                    .await
                    {
                        Ok(findings) => {
                            failures.extend(findings.iter().cloned());
                            visual_findings.extend(findings);
                        }
                        Err(e) => {
                            let msg = format!("visual_audit_error: {e}");
                            failures.push(msg.clone());
                            visual_findings.push(msg);
                        }
                    }
                }
            }
        }

        failures.extend(tab.observer.collect_violations());
    })
    .await;

    if body_res.is_err() {
        failures.push(format!(
            "route_timeout: `{route}` exceeded {}ms",
            route_timeout.as_millis()
        ));
    }

    let effective_url = landed_url.clone().unwrap_or_else(|| url.to_string());

    if body_res.is_ok()
        && nav_ok
        && cfg.visual_audit.has_visual_cmd()
        && let Some(cmd) = cfg.visual_audit.visual_check_cmd.clone()
    {
        match capture_screenshot_png_bytes(&mut tab.conn, &mut tab.observer, Duration::from_secs(4))
            .await
        {
            Ok(bytes) => {
                captured_png = Some(bytes.clone());
                let cmd_budget = route_deadline
                    .saturating_duration_since(tokio::time::Instant::now())
                    .clamp(Duration::from_secs(1), Duration::from_secs(30));
                match evaluate_visual_check_cmd_async(
                    cmd,
                    bytes,
                    effective_url.clone(),
                    cfg.probe_id.clone(),
                    cfg.workspace_root.clone(),
                    cmd_budget,
                    cfg.extra_secrets.clone(),
                )
                .await
                {
                    Ok(Some(finding)) => {
                        failures.push(finding.clone());
                        visual_findings.push(finding);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        let msg = format!("visual_check_cmd_error: {e}");
                        failures.push(msg.clone());
                        visual_findings.push(msg);
                    }
                }
            }
            Err(err) => {
                let msg = format!("visual_check_cmd_screenshot_error: {err}");
                failures.push(msg.clone());
                visual_findings.push(msg);
            }
        }
    }

    let passed = failures.is_empty();
    let want_shot = match cfg.screenshot_on {
        ScreenshotPolicy::Always => true,
        ScreenshotPolicy::Failure => !passed,
        ScreenshotPolicy::Never => false,
    };
    if want_shot {
        let slot = format!("r{:04}", route_idx + 1);
        let shot_res = match captured_png.as_deref() {
            Some(bytes) => write_screenshot_artifact_bytes(
                bytes,
                &cfg.workspace_root,
                &cfg.run_id,
                &cfg.probe_id,
                &slot,
            ),
            None => {
                capture_screenshot_artifact(
                    &mut tab.conn,
                    &mut tab.observer,
                    &cfg.workspace_root,
                    &cfg.run_id,
                    &cfg.probe_id,
                    &slot,
                    Duration::from_secs(4),
                )
                .await
            }
        };
        match shot_res {
            Ok(rel) => screenshot = Some(rel),
            Err(err) => {
                failures.push(format!("screenshot_error: {err}"));
            }
        }
    }

    let console_errors = tab.observer.console_errors.clone();
    let http_errors = tab.observer.http_errors.clone();
    let failed_requests = tab.observer.failed_requests.clone();
    let slow_requests = tab.observer.slow_requests().to_vec();
    let top_slow_requests = tab.observer.top_slow_requests(TOP_SLOW_REQUESTS_PER_ROUTE);

    let closed = close_tab_async(&cfg.endpoint, &target_id).await;
    if !closed {
        pool_poisoned.store(true, Ordering::SeqCst);
    }

    RouteAuditEntry {
        route: route.to_string(),
        url: effective_url,
        landed_url,
        passed: failures.is_empty(),
        duration_ms: start.elapsed().as_millis() as u64,
        failures,
        console_errors,
        http_errors,
        failed_requests,
        slow_requests,
        top_slow_requests,
        visual_findings,
        screenshot,
    }
}

fn aggregate_sweep_telemetry(
    entries: &[RouteAuditEntry],
    top_limit: usize,
) -> (Vec<SlowRequestRecord>, Vec<SlowRequestRecord>, Vec<String>) {
    let mut slow: Vec<SlowRequestRecord> = entries
        .iter()
        .flat_map(|e| e.slow_requests.iter().cloned())
        .collect();
    slow.sort_by(|a, b| {
        b.duration_ms
            .cmp(&a.duration_ms)
            .then_with(|| a.url.cmp(&b.url))
            .then_with(|| a.method.cmp(&b.method))
    });
    slow.truncate(20);

    let mut top_slow: Vec<SlowRequestRecord> = entries
        .iter()
        .flat_map(|e| e.top_slow_requests.iter().cloned())
        .collect();
    top_slow.sort_by(|a, b| {
        b.duration_ms
            .cmp(&a.duration_ms)
            .then_with(|| a.url.cmp(&b.url))
            .then_with(|| a.method.cmp(&b.method))
    });
    top_slow.truncate(top_limit);

    let mut visual_findings: Vec<String> = Vec::new();
    for e in entries {
        for vf in &e.visual_findings {
            visual_findings.push(format!("[{}] {vf}", e.route));
        }
    }

    (slow, top_slow, visual_findings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_sweep_telemetry_ranks_slow_requests_and_prefixes_visual_findings() {
        let entries = vec![
            RouteAuditEntry {
                route: "/a".into(),
                url: "http://127.0.0.1:3000/a".into(),
                landed_url: None,
                passed: false,
                duration_ms: 500,
                failures: vec!["ui_overlap: x".into()],
                console_errors: Vec::new(),
                http_errors: Vec::new(),
                failed_requests: Vec::new(),
                slow_requests: vec![SlowRequestRecord {
                    url: "http://127.0.0.1:3000/a.glb".into(),
                    method: "GET".into(),
                    status: Some(200),
                    duration_ms: 320,
                }],
                top_slow_requests: vec![SlowRequestRecord {
                    url: "http://127.0.0.1:3000/a.glb".into(),
                    method: "GET".into(),
                    status: Some(200),
                    duration_ms: 320,
                }],
                visual_findings: vec!["ui_overlap: x".into()],
                screenshot: None,
            },
            RouteAuditEntry {
                route: "/b".into(),
                url: "http://127.0.0.1:3000/b".into(),
                landed_url: None,
                passed: false,
                duration_ms: 700,
                failures: vec!["stuck_text: Loading...".into()],
                console_errors: Vec::new(),
                http_errors: Vec::new(),
                failed_requests: Vec::new(),
                slow_requests: vec![SlowRequestRecord {
                    url: "http://127.0.0.1:3000/b.glb".into(),
                    method: "GET".into(),
                    status: Some(200),
                    duration_ms: 610,
                }],
                top_slow_requests: vec![SlowRequestRecord {
                    url: "http://127.0.0.1:3000/b.glb".into(),
                    method: "GET".into(),
                    status: Some(200),
                    duration_ms: 610,
                }],
                visual_findings: vec!["stuck_text: Loading...".into()],
                screenshot: None,
            },
        ];

        let (slow, top, vis) = aggregate_sweep_telemetry(&entries, 1);
        assert_eq!(slow.len(), 2);
        assert_eq!(slow[0].duration_ms, 610);
        assert_eq!(slow[1].duration_ms, 320);
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].duration_ms, 610);
        assert_eq!(
            vis,
            vec!["[/a] ui_overlap: x", "[/b] stuck_text: Loading..."]
        );
    }
}
