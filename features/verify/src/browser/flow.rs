//! Multi-step real-user interaction journey runner (`kind = "browser_flow"`).
//!
//! Enforces an absolute deadline across every step, final network settlement,
//! failure diagnostics/screenshot, and `cleanup_steps`; tracks visited URLs
//! for `[route_coverage]`; uses opaque screenshot slot names; and surfaces
//! cleanup failures explicitly instead of silently swallowing them.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::browser::actions::{
    FlowStep, VisualAuditConfig, assert_canvas_step, assert_rendered_text,
    capture_screenshot_artifact, capture_screenshot_png_bytes, check_selector_exists,
    evaluate_visual_check_cmd_async, execute_click, execute_fill, execute_press, execute_select,
    execute_wait_for, navigate_and_settle_tab, reload_and_settle_tab, run_dom_visual_audit,
    url_origin_key, wait_for_network_idle_strict, write_screenshot_artifact_bytes,
};
use crate::browser::observer::{
    ObserverConfig, SlowRequestRecord, inspect_page_health_with_assertions,
};
use crate::browser::pool::{
    BrowserPool, BrowserTab, PreparedProfile, ResolvedProfileSpec, ScreenshotPolicy, Viewport,
    close_tab_async, open_tab_async, resolve_target_url, validate_browser_url,
    validate_browser_url_not_cdp,
};
use crate::browser::report::BrowserProbeReport;

const TOP_SLOW_REQUESTS_PER_FLOW: usize = 10;

pub struct FlowRequest<'a> {
    pub probe_id: &'a str,
    pub base_url: Option<&'a str>,
    pub profile: Option<&'a ResolvedProfileSpec>,
    pub fresh_context: bool,
    pub steps: &'a [FlowStep],
    pub cleanup_steps: &'a [FlowStep],
    pub forbid_console_errors: bool,
    pub forbid_http_status_gte: Option<u16>,
    pub forbid_failed_requests: bool,
    pub ignore_url_patterns: &'a [String],
    pub visual_audit: VisualAuditConfig,
    pub screenshot_on: ScreenshotPolicy,
    pub viewport: Viewport,
    pub timeout: Duration,
    pub workspace_root: &'a Path,
    pub run_id: &'a str,
}

#[derive(Clone, Debug)]
pub enum FlowOutcome {
    Executed {
        report: Box<BrowserProbeReport>,
        artifacts: Vec<String>,
        detail_log: String,
    },
    Blocked {
        reason: String,
    },
}

pub struct StepArtifactContext<'a> {
    pub workspace_root: &'a Path,
    pub run_id: &'a str,
    pub probe_id: &'a str,
}

pub fn run_browser_flow(
    pool: &mut BrowserPool,
    req: &FlowRequest<'_>,
    discovered_secrets: &mut Vec<String>,
) -> Result<FlowOutcome, String> {
    if req.steps.is_empty() {
        return Err(format!(
            "browser_flow `{}` must declare at least one step",
            req.probe_id
        ));
    }
    if req.timeout.is_zero() {
        return Err(format!(
            "browser_flow `{}` requires a positive timeout",
            req.probe_id
        ));
    }

    let settings = pool.settings().clone();
    let effective_base = req
        .base_url
        .or_else(|| req.profile.and_then(|p| p.base_url.as_deref()));

    // H12: Re-validate interpolated steps & cleanup_steps at runtime so empty
    // `${env:...:-}` fallbacks can never turn assertions into vacuous no-ops.
    if let Some(base) = effective_base {
        validate_browser_url(base, &settings, true)?;
    }
    for (idx, step) in req.steps.iter().enumerate() {
        step.validate(&format!("browser_flow `{}` steps[{idx}]", req.probe_id))?;
        if let FlowStep::Goto { url, .. } = step {
            let full = resolve_target_url(effective_base, url)?;
            validate_browser_url(&full, &settings, true)?;
        }
    }
    for (idx, step) in req.cleanup_steps.iter().enumerate() {
        step.validate(&format!(
            "browser_flow `{}` cleanup_steps[{idx}]",
            req.probe_id
        ))?;
        if let FlowStep::Goto { url, .. } = step {
            let full = resolve_target_url(effective_base, url)?;
            validate_browser_url(&full, &settings, true)?;
        }
    }

    if !pool.ensure_started(Duration::from_secs(30))? {
        return Ok(FlowOutcome::Blocked {
            reason: pool.block_reason().to_string(),
        });
    }
    let cdp_port = pool.debug_port().ok();
    if let Some(base) = effective_base {
        validate_browser_url_not_cdp(base, &settings, true, cdp_port)?;
    }

    let prepared: Option<PreparedProfile> = match req.profile {
        Some(spec) => Some(pool.prepare_profile(
            spec,
            &req.viewport,
            req.fresh_context,
            discovered_secrets,
        )?),
        None => None,
    };

    let (context_id, dispose_ctx_on_exit, headers, profile_origin) = match prepared {
        Some(p) => (p.context_id, req.fresh_context, p.headers, p.origin_key),
        None => (pool.create_context()?, true, BTreeMap::new(), None),
    };

    let endpoint = pool.endpoint()?;
    let observer_cfg = ObserverConfig {
        forbid_console_errors: req.forbid_console_errors,
        forbid_http_status_gte: req.forbid_http_status_gte,
        forbid_failed_requests: req.forbid_failed_requests,
        ignore_url_patterns: req.ignore_url_patterns.to_vec(),
        max_request_ms: req.visual_audit.max_request_ms,
    };

    let profile_name = req
        .profile
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "anonymous".into());
    let steps = req.steps.to_vec();
    let cleanup_steps = req.cleanup_steps.to_vec();
    let base_owned = effective_base.map(str::to_string);
    let viewport = req.viewport.clone();
    let timeout = req.timeout;
    let visual_audit = req.visual_audit.clone();
    let extra_secrets = discovered_secrets.clone();
    let screenshot_on = req.screenshot_on;
    let workspace_root = req.workspace_root.to_path_buf();
    let run_id = req.run_id.to_string();
    let probe_id = req.probe_id.to_string();
    let ctx_for_run = context_id.clone();

    let start = Instant::now();
    let mut pool_poisoned = false;
    let run_result = riff_core::runtime::block_on(async move {
        let open_budget = timeout.min(Duration::from_secs(10));
        let mut tab = open_tab_async(
            &endpoint,
            Some(&ctx_for_run),
            &viewport,
            &settings,
            true,
            profile_origin.as_deref(),
            &headers,
            observer_cfg,
            open_budget,
        )
        .await?;

        let art_ctx = StepArtifactContext {
            workspace_root: &workspace_root,
            run_id: &run_id,
            probe_id: &probe_id,
        };

        let mut artifacts: Vec<String> = Vec::new();
        let mut step_log: Vec<String> = Vec::new();
        let mut visited_urls: Vec<String> = Vec::new();
        let mut visual_findings: Vec<String> = Vec::new();
        let mut captured_png: Option<Vec<u8>> = None;
        let completed;
        let mut steps_succeeded = false;
        let mut failure_msg: Option<String> = None;

        match run_steps_on_tab(
            &mut tab,
            &steps,
            base_owned.as_deref(),
            Some(&art_ctx),
            timeout,
        )
        .await
        {
            Ok(outcome) => {
                steps_succeeded = true;
                completed = outcome.completed;
                artifacts.extend(outcome.artifacts);
                step_log.extend(outcome.trace);
                visited_urls.extend(outcome.visited_urls);
                // Bounded post-flow network settle so late HTTP 500s triggered by the final
                // click/press are observed before declaring PASS.
                let settle_budget = timeout
                    .saturating_sub(start.elapsed())
                    .clamp(Duration::from_millis(400), Duration::from_secs(3));
                if let Err(idle_err) =
                    wait_for_network_idle_strict(&mut tab, 200, settle_budget).await
                {
                    failure_msg = Some(idle_err);
                }
            }
            Err(step_err) => {
                completed = step_err.completed;
                artifacts.extend(step_err.artifacts);
                step_log.extend(step_err.trace);
                visited_urls.extend(step_err.visited_urls);
                failure_msg = Some(step_err.message);
            }
        }

        // Run configured post-settle DOM visual & UX checks after main flow steps finish.
        if steps_succeeded && visual_audit.has_dom_checks() {
            let vis_budget = timeout
                .saturating_sub(start.elapsed())
                .clamp(Duration::from_millis(500), Duration::from_secs(6));
            match run_dom_visual_audit(&mut tab.conn, &mut tab.observer, &visual_audit, vis_budget)
                .await
            {
                Ok(findings) => {
                    for f in &findings {
                        step_log.push(format!("[visual] {f}"));
                    }
                    visual_findings.extend(findings);
                }
                Err(err) => {
                    let msg = format!("visual_audit_error: {err}");
                    step_log.push(format!("[visual] {msg}"));
                    visual_findings.push(msg);
                }
            }
        }

        // Run optional bounded external visual/VLM critic command after flow settle.
        if steps_succeeded
            && visual_audit.has_visual_cmd()
            && let Some(cmd) = visual_audit.visual_check_cmd.clone()
        {
            match capture_screenshot_png_bytes(
                &mut tab.conn,
                &mut tab.observer,
                Duration::from_secs(4),
            )
            .await
            {
                Ok(bytes) => {
                    captured_png = Some(bytes.clone());
                    let current_url = tab
                        .conn
                        .evaluate_js_string_with_timeout(
                            "window.location.href || ''",
                            Duration::from_secs(2),
                            &mut tab.observer,
                        )
                        .await
                        .ok()
                        .filter(|u| !u.is_empty() && u != "about:blank")
                        .or_else(|| visited_urls.last().cloned())
                        .or_else(|| base_owned.clone())
                        .unwrap_or_default();
                    let cmd_budget = timeout
                        .saturating_sub(start.elapsed())
                        .clamp(Duration::from_secs(1), Duration::from_secs(30));
                    match evaluate_visual_check_cmd_async(
                        cmd,
                        bytes,
                        current_url,
                        probe_id.clone(),
                        workspace_root.clone(),
                        cmd_budget,
                        extra_secrets.clone(),
                    )
                    .await
                    {
                        Ok(Some(finding)) => {
                            step_log.push(format!("[visual] {finding}"));
                            visual_findings.push(finding);
                        }
                        Ok(None) => {}
                        Err(err) => {
                            let msg = format!("visual_check_cmd_error: {err}");
                            step_log.push(format!("[visual] {msg}"));
                            visual_findings.push(msg);
                        }
                    }
                }
                Err(err) => {
                    let msg = format!("visual_check_cmd_screenshot_error: {err}");
                    step_log.push(format!("[visual] {msg}"));
                    visual_findings.push(msg);
                }
            }
        }

        if !visual_findings.is_empty() {
            let joined = visual_findings.join("\n");
            match &mut failure_msg {
                Some(existing) => {
                    existing.push_str("\nvisual audit findings:\n");
                    existing.push_str(&joined);
                }
                None => {
                    failure_msg = Some(format!(
                        "browser_flow `{probe_id}` observed {} visual finding(s):\n{joined}",
                        visual_findings.len()
                    ));
                }
            }
        }

        // Snapshot waterfall telemetry before `cleanup_steps` clears observer violations.
        let slow_requests = tab.observer.slow_requests().to_vec();
        let top_slow_requests = tab.observer.top_slow_requests(TOP_SLOW_REQUESTS_PER_FLOW);

        // Check white-box observer violations accumulated across main steps.
        let violations = tab.observer.collect_violations();
        if !violations.is_empty() {
            let joined = violations.join("\n");
            match &mut failure_msg {
                Some(existing) => {
                    existing.push_str("\nobserver violations:\n");
                    existing.push_str(&joined);
                }
                None => {
                    failure_msg = Some(format!(
                        "browser_flow `{probe_id}` observed {} runtime/network violation(s):\n{joined}",
                        violations.len()
                    ));
                }
            }
        }

        // Capture screenshot on failure or `always` with a short bounded diagnostic timeout.
        let want_final_shot = match screenshot_on {
            ScreenshotPolicy::Always => true,
            ScreenshotPolicy::Failure => failure_msg.is_some(),
            ScreenshotPolicy::Never => false,
        };
        if want_final_shot {
            let slot = if failure_msg.is_some() {
                format!("f{:03}", completed + 1)
            } else {
                "final".into()
            };
            let shot_res = match captured_png.as_deref() {
                Some(bytes) => write_screenshot_artifact_bytes(
                    bytes,
                    &workspace_root,
                    &run_id,
                    &probe_id,
                    &slot,
                ),
                None => {
                    capture_screenshot_artifact(
                        &mut tab.conn,
                        &mut tab.observer,
                        &workspace_root,
                        &run_id,
                        &probe_id,
                        &slot,
                        Duration::from_secs(4),
                    )
                    .await
                }
            };
            match shot_res {
                Ok(rel) => {
                    if failure_msg.is_some() {
                        // Put failure screenshot first so FailurePacket/Hook highlights it.
                        artifacts.insert(0, rel);
                    } else {
                        artifacts.push(rel);
                    }
                }
                Err(err) => {
                    step_log.push(format!("[warn] screenshot capture failed: {err}"));
                    // M1: Never silently ignore failed automatic screenshots on passing runs.
                    if failure_msg.is_none() {
                        failure_msg = Some(format!("screenshot_error: {err}"));
                    }
                }
            }
        }

        // Execute cleanup_steps under an explicit bounded budget and record cleanup
        // failures, settle timeouts, and cleanup network/console errors instead of swallowing them.
        let mut cleanup_error: Option<String> = None;
        if !cleanup_steps.is_empty() {
            tab.observer.clear_violations();
            let cleanup_budget =
                (timeout / 3).clamp(Duration::from_secs(5), Duration::from_secs(15));
            match run_steps_on_tab(
                &mut tab,
                &cleanup_steps,
                base_owned.as_deref(),
                None,
                cleanup_budget,
            )
            .await
            {
                Ok(clean_ok) => {
                    step_log.extend(clean_ok.trace.into_iter().map(|l| format!("[cleanup] {l}")));
                    // M6: Propagate cleanup network-idle timeout instead of discarding it.
                    if let Err(idle_err) =
                        wait_for_network_idle_strict(&mut tab, 150, Duration::from_secs(2)).await
                    {
                        cleanup_error = Some(format!("cleanup network settle failed: {idle_err}"));
                    }
                }
                Err(clean_err) => {
                    step_log.extend(
                        clean_err
                            .trace
                            .into_iter()
                            .map(|l| format!("[cleanup] {l}")),
                    );
                    cleanup_error = Some(clean_err.message);
                }
            }
            let cleanup_violations = tab.observer.collect_violations();
            if !cleanup_violations.is_empty() {
                let cv = cleanup_violations.join("; ");
                match &mut cleanup_error {
                    Some(existing) => {
                        existing.push_str("; cleanup observer: ");
                        existing.push_str(&cv);
                    }
                    None => cleanup_error = Some(format!("cleanup observer violations: {cv}")),
                }
            }
        }

        let closed = close_tab_async(&endpoint, &tab.target_id).await;
        Ok::<FlowAsyncOutput, String>(FlowAsyncOutput {
            completed,
            failure_msg,
            cleanup_error,
            artifacts,
            step_log,
            visited_urls,
            slow_requests,
            top_slow_requests,
            visual_findings,
            closed,
        })
    });

    let FlowAsyncOutput {
        completed,
        mut failure_msg,
        cleanup_error,
        artifacts,
        step_log,
        visited_urls,
        slow_requests,
        top_slow_requests,
        visual_findings,
        closed,
    } = match run_result {
        Ok(out) => out,
        Err(e) => {
            pool.invalidate();
            return Err(e);
        }
    };

    if !closed {
        pool_poisoned = true;
    }
    if pool_poisoned {
        pool.invalidate();
    } else if dispose_ctx_on_exit {
        pool.dispose_context(&context_id);
    }

    // If main steps passed but cleanup failed, fail the probe explicitly so leftover
    // dirty state cannot silently poison subsequent unattended runs.
    if failure_msg.is_none()
        && let Some(ref cerr) = cleanup_error
    {
        failure_msg = Some(format!("cleanup_failed: {cerr}"));
    }

    let passed = failure_msg.is_none();
    let report = BrowserProbeReport {
        probe_id: req.probe_id.to_string(),
        kind: "browser_flow".into(),
        profile: profile_name,
        passed,
        duration_ms: start.elapsed().as_millis() as u64,
        total_routes: 0,
        passed_routes: 0,
        failed_routes: 0,
        routes: Vec::new(),
        visited_urls,
        flow_steps_completed: Some(completed),
        flow_steps_total: Some(req.steps.len()),
        flow_error: failure_msg,
        cleanup_error,
        slow_requests,
        top_slow_requests,
        visual_findings,
        artifacts: artifacts.clone(),
    };

    Ok(FlowOutcome::Executed {
        report: Box::new(report),
        artifacts,
        detail_log: step_log.join("\n"),
    })
}

struct FlowAsyncOutput {
    completed: usize,
    failure_msg: Option<String>,
    cleanup_error: Option<String>,
    artifacts: Vec<String>,
    step_log: Vec<String>,
    visited_urls: Vec<String>,
    slow_requests: Vec<SlowRequestRecord>,
    top_slow_requests: Vec<SlowRequestRecord>,
    visual_findings: Vec<String>,
    closed: bool,
}

pub struct StepsRunSuccess {
    pub completed: usize,
    pub artifacts: Vec<String>,
    pub trace: Vec<String>,
    pub visited_urls: Vec<String>,
}

pub struct StepsRunFailure {
    pub completed: usize,
    pub message: String,
    pub artifacts: Vec<String>,
    pub trace: Vec<String>,
    pub visited_urls: Vec<String>,
}

pub async fn run_steps_on_tab(
    tab: &mut BrowserTab,
    steps: &[FlowStep],
    base_url: Option<&str>,
    art_ctx: Option<&StepArtifactContext<'_>>,
    total_timeout: Duration,
) -> Result<StepsRunSuccess, StepsRunFailure> {
    let deadline = tokio::time::Instant::now() + total_timeout;
    let mut artifacts = Vec::new();
    let mut trace = Vec::new();
    let mut visited_urls = Vec::new();
    let mut completed = 0usize;
    let mut shot_seq = 0usize;
    let mut expected_origin: Option<String> = tab.profile_origin.clone().or_else(|| {
        base_url
            .and_then(|b| url::Url::parse(b).ok())
            .map(|u| url_origin_key(&u))
    });

    for (idx, step) in steps.iter().enumerate() {
        let step_num = idx + 1;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(StepsRunFailure {
                completed,
                message: format!("flow timed out before step {step_num} ({})", step.label()),
                artifacts,
                trace,
                visited_urls,
            });
        }

        let step_res = tokio::time::timeout(
            remaining,
            execute_single_step(
                tab,
                step,
                base_url,
                art_ctx,
                step_num,
                &mut shot_seq,
                &mut expected_origin,
                remaining,
            ),
        )
        .await;

        match step_res {
            Ok(Ok((maybe_shot, maybe_url))) => {
                completed += 1;
                if let Some(u) = maybe_url
                    && !u.is_empty()
                    && !visited_urls.contains(&u)
                {
                    visited_urls.push(u);
                }
                if let Some(shot) = maybe_shot {
                    trace.push(format!("[ok] step {step_num}: {} -> {shot}", step.label()));
                    artifacts.push(shot);
                } else {
                    trace.push(format!("[ok] step {step_num}: {}", step.label()));
                }
            }
            Ok(Err(err)) => {
                let current_url = inspect_page_health_with_assertions(
                    &mut tab.conn,
                    &mut tab.observer,
                    &[],
                    &[],
                    Duration::from_secs(2),
                )
                .await
                .map(|s| s.url)
                .unwrap_or_default();
                let msg = if current_url.is_empty() {
                    format!("step {step_num} ({}) failed: {err}", step.label())
                } else {
                    format!(
                        "step {step_num} ({}) failed on `{current_url}`: {err}",
                        step.label()
                    )
                };
                trace.push(format!("[FAIL] {msg}"));
                return Err(StepsRunFailure {
                    completed,
                    message: msg,
                    artifacts,
                    trace,
                    visited_urls,
                });
            }
            Err(_) => {
                let msg = format!(
                    "step {step_num} ({}) exceeded flow deadline ({}ms)",
                    step.label(),
                    total_timeout.as_millis()
                );
                trace.push(format!("[FAIL] {msg}"));
                return Err(StepsRunFailure {
                    completed,
                    message: msg,
                    artifacts,
                    trace,
                    visited_urls,
                });
            }
        }
    }

    Ok(StepsRunSuccess {
        completed,
        artifacts,
        trace,
        visited_urls,
    })
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_step(
    tab: &mut BrowserTab,
    step: &FlowStep,
    base_url: Option<&str>,
    art_ctx: Option<&StepArtifactContext<'_>>,
    step_num: usize,
    shot_seq: &mut usize,
    expected_origin: &mut Option<String>,
    budget: Duration,
) -> Result<(Option<String>, Option<String>), String> {
    match step {
        FlowStep::Goto {
            url,
            wait_ms,
            network_idle_ms,
            timeout_ms,
        } => {
            let full = resolve_target_url(base_url, url)?;
            let valid = validate_browser_url_not_cdp(
                &full,
                &tab.settings,
                tab.is_mutating_flow,
                Some(tab.debug_port),
            )?;
            // Bind `expected_origin` to the explicitly requested Goto origin so a
            // cross-origin redirect cannot silently accept subsequent `fill` credentials.
            *expected_origin = Some(url_origin_key(&valid));
            let step_timeout = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(15))
                .min(budget);
            let final_url = navigate_and_settle_tab(
                tab,
                valid.as_str(),
                wait_ms.unwrap_or(100),
                network_idle_ms.unwrap_or(200),
                step_timeout,
            )
            .await?;
            Ok((None, Some(final_url)))
        }
        FlowStep::Click {
            selector,
            timeout_ms,
        } => {
            let t = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(6))
                .min(budget);
            execute_click(tab, selector, t).await?;
            tab.observer.touch_network_activity();
            Ok((None, None))
        }
        FlowStep::Fill {
            selector,
            value,
            timeout_ms,
        } => {
            let t = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(6))
                .min(budget);
            execute_fill(tab, selector, value, expected_origin.as_deref(), t).await?;
            tab.observer.touch_network_activity();
            Ok((None, None))
        }
        FlowStep::Select {
            selector,
            value,
            timeout_ms,
        } => {
            let t = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(6))
                .min(budget);
            execute_select(tab, selector, value, t).await?;
            tab.observer.touch_network_activity();
            Ok((None, None))
        }
        FlowStep::Press {
            key,
            selector,
            timeout_ms,
        } => {
            let t = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(6))
                .min(budget);
            execute_press(tab, key, selector.as_deref(), t).await?;
            tab.observer.touch_network_activity();
            Ok((None, None))
        }
        FlowStep::WaitFor {
            selector,
            text,
            not_text,
            url_contains,
            timeout_ms,
        } => {
            let t = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(8))
                .min(budget);
            execute_wait_for(
                tab,
                selector.as_deref(),
                text.as_deref(),
                not_text.as_deref(),
                url_contains.as_deref(),
                t,
            )
            .await?;
            Ok((None, None))
        }
        FlowStep::Reload {
            wait_ms,
            network_idle_ms,
            timeout_ms,
        } => {
            let t = timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(15))
                .min(budget);
            let final_url = reload_and_settle_tab(
                tab,
                wait_ms.unwrap_or(100),
                network_idle_ms.unwrap_or(200),
                t,
            )
            .await?;
            Ok((None, Some(final_url)))
        }
        FlowStep::AssertText { text, selector } => {
            assert_rendered_text(tab, selector.as_deref(), text, true, budget).await?;
            Ok((None, None))
        }
        FlowStep::AssertNotText { text, selector } => {
            assert_rendered_text(tab, selector.as_deref(), text, false, budget).await?;
            Ok((None, None))
        }
        FlowStep::AssertSelector { selector, visible } => {
            check_selector_exists(tab, selector, visible.unwrap_or(true), budget).await?;
            Ok((None, None))
        }
        FlowStep::AssertUrl {
            contains,
            equals,
            not_contains,
        } => {
            let snap = inspect_page_health_with_assertions(
                &mut tab.conn,
                &mut tab.observer,
                &[],
                &[],
                budget,
            )
            .await?;
            if let Some(eq) = equals
                && snap.url != *eq
            {
                return Err(format!(
                    "assertion_failed: url `{}` != expected `{eq}`",
                    snap.url
                ));
            }
            if let Some(sub) = contains
                && !snap.url.contains(sub)
            {
                return Err(format!(
                    "assertion_failed: url `{}` missing `{sub}`",
                    snap.url
                ));
            }
            if let Some(forbid) = not_contains
                && snap.url.contains(forbid)
            {
                return Err(format!(
                    "assertion_failed: url `{}` contained forbidden `{forbid}`",
                    snap.url
                ));
            }
            Ok((None, Some(snap.url)))
        }
        FlowStep::AssertCanvasNonBlank { selector } => {
            assert_canvas_step(
                &mut tab.conn,
                &mut tab.observer,
                selector.as_deref(),
                budget,
            )
            .await?;
            Ok((None, None))
        }
        FlowStep::Eval {
            js,
            expect_contains,
            expect_equals,
        } => {
            let res = tab
                .conn
                .evaluate_js_string_with_timeout(js, budget, &mut tab.observer)
                .await?;
            if let Some(eq) = expect_equals
                && res != *eq
            {
                return Err(format!(
                    "assertion_failed: eval result did not equal expected value (actualLen={})",
                    res.len()
                ));
            }
            if let Some(sub) = expect_contains
                && !res.contains(sub)
            {
                return Err(format!(
                    "assertion_failed: eval result did not contain expected substring (actualLen={})",
                    res.len()
                ));
            }
            Ok((None, None))
        }
        FlowStep::Screenshot { name: _ } => {
            if let Some(ctx) = art_ctx {
                *shot_seq += 1;
                // Always use an opaque step-indexed filename so interpolated secrets never enter paths.
                let slot = format!("s{step_num:03}-{:02}", *shot_seq);
                let rel = capture_screenshot_artifact(
                    &mut tab.conn,
                    &mut tab.observer,
                    ctx.workspace_root,
                    ctx.run_id,
                    ctx.probe_id,
                    &slot,
                    budget.min(Duration::from_secs(10)),
                )
                .await?;
                Ok((Some(rel), None))
            } else {
                Ok((None, None))
            }
        }
    }
}
