//! Deterministic probe executor for all probe kinds: `command`, `http`
//! (with hop-by-hop loopback redirect checking & named session cookie jars),
//! `tcp`, `file`, `sqlite`, `restart_service`, `browser_dom`, `browser_sweep`,
//! `browser_flow`, and `tla`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use riff_core::workspace::ensure_confined_path;

use crate::browser::coverage::{MAX_ROUTES_PER_PROBE, load_routes_file_raw};
use crate::browser::{
    BrowserOutcome, BrowserPool, BrowserProbeReport, BrowserProbeRequest, BrowserProfileSpec,
    FlowOutcome, FlowRequest, FlowStep, ProfileCookieSpec, ProfileLoginHttpSpec,
    ResolvedProfileSpec, ScreenshotPolicy, SweepOutcome, SweepRequest, Viewport, VisualAuditConfig,
    active_browser_settings, run_browser_dom_on_pool, run_browser_dom_probe, run_browser_flow,
    run_browser_sweep,
};
use crate::evidence::ProbeReceipt;
use crate::harness::{
    ProbeSpec, interpolate_with_secrets, is_loopback_host, validate_loopback_url,
};
use crate::process::{
    ManagedService, build_loopback_http_client, resolve_env_map_with_secrets, run_argv_bounded,
    run_command_bounded, sanitize_filename_token, tcp_connect_loopback,
};

pub struct ProbeContext<'a> {
    pub workspace_root: &'a Path,
    pub scratch_dir: &'a Path,
    pub run_id: &'a str,
    pub vars: &'a BTreeMap<String, String>,
    pub services: &'a mut BTreeMap<String, ManagedService>,
    pub skipped_services: &'a BTreeSet<String>,
    pub cookie_jars: &'a mut BTreeMap<String, BTreeMap<String, String>>,
    pub browser_profiles: &'a BTreeMap<String, BrowserProfileSpec>,
    pub browser_pool: Option<&'a mut BrowserPool>,
    pub browser_reports: Option<&'a mut Vec<BrowserProbeReport>>,
    pub extra_secrets: Option<&'a Mutex<Vec<String>>>,
    pub contacted_non_loopback: Option<&'a AtomicBool>,
    pub default_timeout: Duration,
}

impl ProbeContext<'_> {
    fn mark_url_origin(&self, raw_url: &str) {
        if let Some(flag) = self.contacted_non_loopback
            && let Ok(parsed) = url::Url::parse(raw_url)
            && let Some(host) = parsed.host_str()
            && !is_loopback_host(host)
        {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn record_secrets(&self, secrets: Vec<String>) {
        if secrets.is_empty() {
            return;
        }
        if let Some(lock) = self.extra_secrets {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            for s in secrets {
                if !guard.contains(&s) {
                    guard.push(s);
                }
            }
        }
    }

    fn snapshot_secrets(&self) -> Vec<String> {
        if let Some(lock) = self.extra_secrets {
            lock.lock().unwrap_or_else(|e| e.into_inner()).clone()
        } else {
            Vec::new()
        }
    }

    fn interpolate(&self, input: &str, vars: &BTreeMap<String, String>) -> String {
        let mut local = Vec::new();
        let out = interpolate_with_secrets(input, vars, &mut local);
        self.record_secrets(local);
        out
    }

    fn resolve_env(&self, overrides: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut local = Vec::new();
        let out = resolve_env_map_with_secrets(self.vars, overrides, &mut local);
        self.record_secrets(local);
        out
    }

    /// Scrubs all known secrets BEFORE truncating excerpts so a secret spanning
    /// a truncation boundary (e.g. char 1020..1030) never leaks a prefix.
    fn scrub(&self, text: &str) -> String {
        if let Some(lock) = self.extra_secrets {
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            crate::browser::scrub_text(text, &guard)
        } else {
            crate::browser::scrub_text(text, &[])
        }
    }
}

pub fn execute_probe(spec: &ProbeSpec, ctx: &mut ProbeContext<'_>) -> ProbeReceipt {
    execute_probe_with_raw_output(spec, ctx).0
}

pub(crate) fn execute_probe_with_raw_output(
    spec: &ProbeSpec,
    ctx: &mut ProbeContext<'_>,
) -> (ProbeReceipt, Option<(String, String)>) {
    let start = Instant::now();
    let id = spec.id().to_string();
    let kind = spec.kind_name().to_string();

    let result = match spec {
        ProbeSpec::Command {
            cmd,
            cwd,
            env,
            expect_exit,
            stdout_contains,
            stdout_not_contains,
            stderr_not_contains,
            timeout_ms,
            ..
        } => exec_command(
            ctx,
            cmd,
            cwd.as_deref(),
            env,
            expect_exit.unwrap_or(0),
            stdout_contains,
            stdout_not_contains,
            stderr_not_contains,
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(ctx.default_timeout),
            &id,
        ),
        ProbeSpec::Http {
            url,
            method,
            headers,
            body,
            form,
            cookie_jar,
            follow_redirects,
            expect_status,
            body_contains,
            body_not_contains,
            json_pointer_equals,
            timeout_ms,
            ..
        } => exec_http(
            ctx,
            url,
            method.as_deref().unwrap_or("GET"),
            headers,
            body.as_deref(),
            form,
            cookie_jar.as_deref(),
            follow_redirects.unwrap_or(true),
            expect_status.unwrap_or(200),
            body_contains,
            body_not_contains,
            json_pointer_equals,
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(15)),
        ),
        ProbeSpec::Tcp {
            addr,
            send,
            expect_contains,
            timeout_ms,
            ..
        } => exec_tcp(
            ctx,
            addr,
            send.as_deref(),
            expect_contains.as_deref(),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(5)),
        ),
        ProbeSpec::File {
            path,
            exists,
            non_empty,
            contains,
            not_contains,
            json_pointer_equals,
            ..
        } => exec_file(
            ctx,
            path,
            exists.unwrap_or(true),
            non_empty.unwrap_or(false),
            contains,
            not_contains,
            json_pointer_equals,
        ),
        ProbeSpec::Sqlite {
            id,
            db_path,
            sql,
            expect_contains,
            expect_equals,
            ..
        } => exec_sqlite(
            ctx,
            id,
            db_path,
            sql,
            expect_contains,
            expect_equals.as_deref(),
        ),
        ProbeSpec::RestartService { service, .. } => exec_restart_service(ctx, service),
        ProbeSpec::BrowserDom {
            url,
            wait_ms,
            eval_js,
            reload_after_eval,
            post_reload_js,
            expect_contains,
            expect_not_contains,
            forbid_console_errors,
            timeout_ms,
            ..
        } => exec_browser_dom(
            ctx,
            url,
            wait_ms.unwrap_or(150),
            eval_js.as_deref(),
            reload_after_eval.unwrap_or(false),
            post_reload_js.as_deref(),
            expect_contains,
            expect_not_contains,
            forbid_console_errors.unwrap_or(true),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(20)),
        ),
        ProbeSpec::BrowserSweep {
            id,
            base_url,
            profile,
            routes,
            routes_file,
            concurrency,
            wait_ms,
            network_idle_ms,
            wait_for_selector,
            min_text_len,
            forbid_console_errors,
            forbid_http_status_gte,
            forbid_failed_requests,
            ignore_url_patterns,
            forbid_text,
            expect_contains,
            check_canvas_non_blank,
            max_request_ms,
            forbid_stuck_text,
            check_no_overlap,
            check_no_clipped_overflow,
            forbid_empty_cards,
            visual_check_cmd,
            screenshot_on,
            viewport_width,
            viewport_height,
            per_route_timeout_ms,
            timeout_ms,
            ..
        } => {
            let raw_visual_audit = VisualAuditConfig {
                max_request_ms: *max_request_ms,
                forbid_stuck_text: forbid_stuck_text.clone(),
                check_no_overlap: *check_no_overlap,
                check_no_clipped_overflow: *check_no_clipped_overflow,
                forbid_empty_cards: *forbid_empty_cards,
                visual_check_cmd: visual_check_cmd.clone(),
            };
            exec_browser_sweep(
                ctx,
                id,
                base_url.as_deref(),
                profile.as_deref(),
                routes,
                routes_file.as_deref(),
                *concurrency,
                wait_ms.unwrap_or(150),
                network_idle_ms.unwrap_or(250),
                wait_for_selector.as_deref(),
                min_text_len.unwrap_or(1),
                forbid_console_errors.unwrap_or(true),
                forbid_http_status_gte.or(Some(400)),
                forbid_failed_requests.unwrap_or(true),
                ignore_url_patterns,
                forbid_text,
                expect_contains,
                check_canvas_non_blank.unwrap_or(false),
                &raw_visual_audit,
                screenshot_on.unwrap_or(ScreenshotPolicy::Failure),
                *viewport_width,
                *viewport_height,
                per_route_timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(Duration::from_secs(12)),
                timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(ctx.default_timeout),
            )
        }
        ProbeSpec::BrowserFlow {
            id,
            base_url,
            profile,
            fresh_context,
            steps,
            cleanup_steps,
            forbid_console_errors,
            forbid_http_status_gte,
            forbid_failed_requests,
            ignore_url_patterns,
            max_request_ms,
            forbid_stuck_text,
            check_no_overlap,
            check_no_clipped_overflow,
            forbid_empty_cards,
            visual_check_cmd,
            screenshot_on,
            viewport_width,
            viewport_height,
            timeout_ms,
            ..
        } => {
            let raw_visual_audit = VisualAuditConfig {
                max_request_ms: *max_request_ms,
                forbid_stuck_text: forbid_stuck_text.clone(),
                check_no_overlap: *check_no_overlap,
                check_no_clipped_overflow: *check_no_clipped_overflow,
                forbid_empty_cards: *forbid_empty_cards,
                visual_check_cmd: visual_check_cmd.clone(),
            };
            exec_browser_flow(
                ctx,
                id,
                base_url.as_deref(),
                profile.as_deref(),
                fresh_context.unwrap_or(false),
                steps,
                cleanup_steps,
                forbid_console_errors.unwrap_or(true),
                forbid_http_status_gte.or(Some(400)),
                forbid_failed_requests.unwrap_or(true),
                ignore_url_patterns,
                &raw_visual_audit,
                screenshot_on.unwrap_or(ScreenshotPolicy::Failure),
                *viewport_width,
                *viewport_height,
                timeout_ms
                    .map(Duration::from_millis)
                    .unwrap_or(Duration::from_secs(45)),
            )
        }
        ProbeSpec::Tla {
            id,
            spec,
            config,
            workers,
            timeout_ms,
            ..
        } => exec_tla(
            ctx,
            id,
            spec,
            config,
            workers.unwrap_or(1),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(60)),
        ),
        ProbeSpec::Mutation {
            cmd,
            cwd,
            env,
            timeout_secs,
            timeout_ms,
            min_kill_rate,
            ..
        } => exec_mutation(
            ctx,
            cmd,
            cwd.as_deref(),
            env,
            *min_kill_rate,
            timeout_secs
                .map(Duration::from_secs)
                .or_else(|| timeout_ms.map(Duration::from_millis))
                .unwrap_or(ctx.default_timeout),
            &id,
        ),
    };

    let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let (mut receipt, raw) = match result {
        ProbeOutcome::Pass { summary } => (
            ProbeReceipt {
                id,
                kind,
                passed: true,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms,
                summary,
                stderr_excerpt: None,
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            },
            None,
        ),
        ProbeOutcome::PassWithArtifacts { summary, artifacts } => (
            ProbeReceipt {
                id,
                kind,
                passed: true,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms,
                summary,
                stderr_excerpt: None,
                artifacts,
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            },
            None,
        ),
        ProbeOutcome::Fail { summary, stderr } => (
            ProbeReceipt {
                id,
                kind,
                passed: false,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms,
                summary,
                stderr_excerpt: stderr.filter(|s| !s.trim().is_empty()),
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            },
            None,
        ),
        ProbeOutcome::FailWithRaw {
            summary,
            stderr,
            raw_stdout,
            raw_stderr,
        } => {
            let raw = (!raw_stdout.trim().is_empty() || !raw_stderr.trim().is_empty())
                .then_some((raw_stdout, raw_stderr));
            (
                ProbeReceipt {
                    id,
                    kind,
                    passed: false,
                    blocked: false,
                    skipped: false,
                    skip_reason: None,
                    duration_ms,
                    summary,
                    stderr_excerpt: stderr.filter(|s| !s.trim().is_empty()),
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                },
                raw,
            )
        }
        ProbeOutcome::FailWithArtifacts {
            summary,
            stderr,
            raw_stdout,
            raw_stderr,
            artifacts,
        } => {
            let raw = (!raw_stdout.trim().is_empty() || !raw_stderr.trim().is_empty())
                .then_some((raw_stdout, raw_stderr));
            (
                ProbeReceipt {
                    id,
                    kind,
                    passed: false,
                    blocked: false,
                    skipped: false,
                    skip_reason: None,
                    duration_ms,
                    summary,
                    stderr_excerpt: stderr.filter(|s| !s.trim().is_empty()),
                    artifacts,
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                },
                raw,
            )
        }
        ProbeOutcome::Blocked { reason } => (
            ProbeReceipt {
                id,
                kind,
                passed: false,
                blocked: true,
                skipped: false,
                skip_reason: None,
                duration_ms,
                summary: reason,
                stderr_excerpt: None,
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            },
            None,
        ),
    };

    if let Some(budget_ms) = spec.max_duration_ms() {
        receipt.max_duration_ms = Some(budget_ms);
        if !receipt.skipped && !receipt.blocked && duration_ms > budget_ms {
            receipt.latency_budget_exceeded = true;
            if receipt.passed {
                receipt.passed = false;
                receipt.summary = format!(
                    "latency budget exceeded ({duration_ms} ms > max_duration_ms {budget_ms} ms); {}",
                    receipt.summary
                );
            } else {
                receipt.summary = format!(
                    "{} [latency budget exceeded: {duration_ms} ms > {budget_ms} ms]",
                    receipt.summary
                );
            }
        }
    }

    if (!receipt.passed || receipt.blocked)
        && let Some(rem) = spec.remediation()
    {
        receipt.remediation = Some(ctx.scrub(&ctx.interpolate(rem, ctx.vars)));
    }

    (receipt, raw)
}

enum ProbeOutcome {
    Pass {
        summary: String,
    },
    PassWithArtifacts {
        summary: String,
        artifacts: Vec<String>,
    },
    Fail {
        summary: String,
        stderr: Option<String>,
    },
    FailWithRaw {
        summary: String,
        stderr: Option<String>,
        raw_stdout: String,
        raw_stderr: String,
    },
    FailWithArtifacts {
        summary: String,
        stderr: Option<String>,
        raw_stdout: String,
        raw_stderr: String,
        artifacts: Vec<String>,
    },
    Blocked {
        reason: String,
    },
}

#[allow(clippy::too_many_arguments)]
fn exec_command(
    ctx: &ProbeContext<'_>,
    cmd: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    expect_exit: i32,
    stdout_contains: &[String],
    stdout_not_contains: &[String],
    stderr_not_contains: &[String],
    timeout: Duration,
    label: &str,
) -> ProbeOutcome {
    let merged_env = ctx.resolve_env(env);
    let expanded_cmd = ctx.interpolate(cmd, &merged_env);
    let run_cwd = match cwd {
        Some(rel) => {
            let expanded_rel = ctx.interpolate(rel, &merged_env);
            match ensure_confined_path(ctx.workspace_root, Path::new(&expanded_rel)) {
                Ok(p) => p,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: e,
                        stderr: None,
                    };
                }
            }
        }
        None => ctx.workspace_root.to_path_buf(),
    };

    let outcome = match run_command_bounded(
        &expanded_cmd,
        &run_cwd,
        &merged_env,
        ctx.scratch_dir,
        label,
        timeout,
    ) {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    let scrub_excerpt = |err: &str, out: &str| excerpt(&ctx.scrub(err), &ctx.scrub(out));

    if outcome.timed_out {
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "command timed out after {}ms: `{expanded_cmd}`",
                timeout.as_millis()
            ),
            stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
            raw_stdout: outcome.stdout,
            raw_stderr: outcome.stderr,
        };
    }

    let actual_exit = outcome.exit_code.unwrap_or(-1);
    if actual_exit != expect_exit {
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "exit code {actual_exit} != expected {expect_exit} for `{expanded_cmd}`"
            ),
            stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
            raw_stdout: outcome.stdout,
            raw_stderr: outcome.stderr,
        };
    }

    for needle in stdout_contains {
        let exp = ctx.interpolate(needle, &merged_env);
        if !outcome.stdout.contains(&exp) {
            return ProbeOutcome::FailWithRaw {
                summary: format!("stdout missing expected substring `{exp}`"),
                stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
                raw_stdout: outcome.stdout,
                raw_stderr: outcome.stderr,
            };
        }
    }
    for needle in stdout_not_contains {
        let exp = ctx.interpolate(needle, &merged_env);
        if outcome.stdout.contains(&exp) {
            return ProbeOutcome::FailWithRaw {
                summary: format!("stdout contained forbidden substring `{exp}`"),
                stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
                raw_stdout: outcome.stdout,
                raw_stderr: outcome.stderr,
            };
        }
    }
    for needle in stderr_not_contains {
        let exp = ctx.interpolate(needle, &merged_env);
        if outcome.stderr.contains(&exp) {
            return ProbeOutcome::FailWithRaw {
                summary: format!("stderr contained forbidden substring `{exp}`"),
                stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
                raw_stdout: outcome.stdout,
                raw_stderr: outcome.stderr,
            };
        }
    }

    ProbeOutcome::Pass {
        summary: format!("exit {actual_exit} (`{expanded_cmd}`)"),
    }
}

fn is_missing_mutation_tool(exit_code: Option<i32>, stderr: &str, stdout: &str) -> bool {
    if matches!(exit_code, Some(126 | 127)) {
        return true;
    }
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    combined.contains("command not found")
        || combined.contains("no such command:")
        || combined.contains("no such subcommand")
        || combined.contains("not recognized as an internal or external command")
        || combined.contains("no module named 'mutmut'")
        || combined.contains("no module named \"mutmut\"")
}

/// Parses a mutation kill rate in `0.0..=1.0` from standard mutation testing tool
/// output (`cargo-mutants`, `mutmut`, `stryker`, or explicit `kill_rate` / `mutation score`).
pub fn parse_mutation_kill_rate(output: &str) -> Option<f64> {
    use regex::Regex;
    use std::sync::OnceLock;

    let clean = strip_ansi(output);

    static LABELED_RATE_RE: OnceLock<Regex> = OnceLock::new();
    let labeled_re = LABELED_RATE_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:"?kill[_\s-]*rate"?|mutation\s+score)\s*[:=]\s*(\d+(?:\.\d+)?)\s*(%)?"#,
        )
        .expect("labeled kill rate regex")
    });
    if let Some(caps) = labeled_re.captures(&clean)
        && let Ok(val) = caps[1].parse::<f64>()
    {
        let is_pct = caps.get(2).is_some() || val > 1.0;
        let ratio = if is_pct { val / 100.0 } else { val };
        if (0.0..=1.0).contains(&ratio) {
            return Some(ratio);
        }
    }

    // `cargo-mutants` summary: e.g. `8 caught, 2 missed` (or `10 mutants tested: 8 caught, 2 missed`)
    static CAUGHT_RE: OnceLock<Regex> = OnceLock::new();
    static MISSED_RE: OnceLock<Regex> = OnceLock::new();
    let caught_re = CAUGHT_RE.get_or_init(|| Regex::new(r"(?i)\b(\d+)\s+caught\b").unwrap());
    let missed_re = MISSED_RE.get_or_init(|| Regex::new(r"(?i)\b(\d+)\s+missed\b").unwrap());
    if let (Some(c), Some(m)) = (caught_re.captures(&clean), missed_re.captures(&clean))
        && let (Ok(caught), Ok(missed)) = (c[1].parse::<u64>(), m[1].parse::<u64>())
    {
        let total = caught + missed;
        return Some(if total == 0 {
            1.0
        } else {
            caught as f64 / total as f64
        });
    }

    // `mutmut` / generic summary: `8 killed, 2 survived`
    static KILLED_RE: OnceLock<Regex> = OnceLock::new();
    static SURVIVED_RE: OnceLock<Regex> = OnceLock::new();
    let killed_re = KILLED_RE.get_or_init(|| Regex::new(r"(?i)\b(\d+)\s+killed\b").unwrap());
    let survived_re = SURVIVED_RE.get_or_init(|| Regex::new(r"(?i)\b(\d+)\s+survived\b").unwrap());
    if let (Some(k), Some(s)) = (killed_re.captures(&clean), survived_re.captures(&clean))
        && let (Ok(killed), Ok(survived)) = (k[1].parse::<u64>(), s[1].parse::<u64>())
    {
        let total = killed + survived;
        return Some(if total == 0 {
            1.0
        } else {
            killed as f64 / total as f64
        });
    }

    // Fraction form: `8/10 caught` or `8 / 10 mutants killed`
    static FRAC_RE: OnceLock<Regex> = OnceLock::new();
    let frac_re = FRAC_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(\d+)\s*/\s*(\d+)\s+(?:mutants?\s+)?(?:caught|killed)\b").unwrap()
    });
    if let Some(caps) = frac_re.captures(&clean)
        && let (Ok(num), Ok(den)) = (caps[1].parse::<u64>(), caps[2].parse::<u64>())
        && den > 0
        && num <= den
    {
        return Some(num as f64 / den as f64);
    }

    // Stryker summary row: `All files | 84.50 | ...`
    static STRYKER_RE: OnceLock<Regex> = OnceLock::new();
    let stryker_re = STRYKER_RE
        .get_or_init(|| Regex::new(r"(?i)All\s+files\s*\|\s*(\d+(?:\.\d+)?)\s*\|").unwrap());
    if let Some(caps) = stryker_re.captures(&clean)
        && let Ok(pct) = caps[1].parse::<f64>()
        && (0.0..=100.0).contains(&pct)
    {
        return Some(pct / 100.0);
    }

    None
}

#[allow(clippy::too_many_arguments)]
fn exec_mutation(
    ctx: &ProbeContext<'_>,
    cmd: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    min_kill_rate: Option<f64>,
    timeout: Duration,
    label: &str,
) -> ProbeOutcome {
    let merged_env = ctx.resolve_env(env);
    let expanded_cmd = ctx.interpolate(cmd, &merged_env);
    let run_cwd = match cwd {
        Some(rel) => {
            let expanded_rel = ctx.interpolate(rel, &merged_env);
            match ensure_confined_path(ctx.workspace_root, Path::new(&expanded_rel)) {
                Ok(p) => p,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: e,
                        stderr: None,
                    };
                }
            }
        }
        None => ctx.workspace_root.to_path_buf(),
    };

    let outcome = match run_command_bounded(
        &expanded_cmd,
        &run_cwd,
        &merged_env,
        ctx.scratch_dir,
        label,
        timeout,
    ) {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Blocked {
                reason: format!("mutation probe `{label}` could not start `{expanded_cmd}`: {e}"),
            };
        }
    };

    let scrub_excerpt = |err: &str, out: &str| excerpt(&ctx.scrub(err), &ctx.scrub(out));

    if outcome.timed_out {
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "mutation probe timed out after {}ms: `{expanded_cmd}`",
                timeout.as_millis()
            ),
            stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
            raw_stdout: outcome.stdout,
            raw_stderr: outcome.stderr,
        };
    }

    if is_missing_mutation_tool(outcome.exit_code, &outcome.stderr, &outcome.stdout) {
        let code_str = outcome
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "unknown".into());
        return ProbeOutcome::Blocked {
            reason: format!(
                "mutation tool unavailable for `{expanded_cmd}` (exit {code_str}); install the configured runner (e.g. `cargo-mutants`, `mutmut`, or `stryker`) and re-run"
            ),
        };
    }

    let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
    let parsed_rate = parse_mutation_kill_rate(&combined);
    let actual_exit = outcome.exit_code.unwrap_or(-1);

    if let Some(threshold) = min_kill_rate {
        if let Some(rate) = parsed_rate {
            let pct = rate * 100.0;
            let req_pct = threshold * 100.0;
            if rate + f64::EPSILON >= threshold {
                return ProbeOutcome::Pass {
                    summary: format!(
                        "mutation kill rate {pct:.1}% >= {req_pct:.1}% (`{expanded_cmd}`)"
                    ),
                };
            }
            return ProbeOutcome::FailWithRaw {
                summary: format!(
                    "mutation kill rate {pct:.1}% < required {req_pct:.1}% (`{expanded_cmd}`)"
                ),
                stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
                raw_stdout: outcome.stdout,
                raw_stderr: outcome.stderr,
            };
        }
        if actual_exit == 0 {
            return ProbeOutcome::Pass {
                summary: format!("mutation exit 0 (no kill rate reported; `{expanded_cmd}`)"),
            };
        }
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "mutation probe failed with exit code {actual_exit} (unable to parse kill rate for `{expanded_cmd}`)"
            ),
            stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
            raw_stdout: outcome.stdout,
            raw_stderr: outcome.stderr,
        };
    }

    if actual_exit != 0 {
        let rate_note = parsed_rate
            .map(|r| format!("; kill rate {:.1}%", r * 100.0))
            .unwrap_or_default();
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "mutation probe exited with code {actual_exit}{rate_note} (`{expanded_cmd}`)"
            ),
            stderr: Some(scrub_excerpt(&outcome.stderr, &outcome.stdout)),
            raw_stdout: outcome.stdout,
            raw_stderr: outcome.stderr,
        };
    }

    let rate_note = parsed_rate
        .map(|r| format!(" (kill rate {:.1}%)", r * 100.0))
        .unwrap_or_default();
    ProbeOutcome::Pass {
        summary: format!("mutation exit 0{rate_note} (`{expanded_cmd}`)"),
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_http(
    ctx: &mut ProbeContext<'_>,
    raw_url: &str,
    method_str: &str,
    headers: &BTreeMap<String, String>,
    body: Option<&str>,
    form: &BTreeMap<String, String>,
    cookie_jar: Option<&str>,
    follow_redirects: bool,
    expect_status: u16,
    body_contains: &[String],
    body_not_contains: &[String],
    json_pointer_equals: &BTreeMap<String, Value>,
    timeout: Duration,
) -> ProbeOutcome {
    let expanded_url = ctx.interpolate(raw_url, ctx.vars);
    let mut current_url = match validate_loopback_url(&expanded_url) {
        Ok(u) => u,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: format!("HTTP client error: {e}"),
                stderr: None,
            };
        }
    };

    let mut current_method = method_str.to_ascii_uppercase();
    let initial_body = if !form.is_empty() {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in form {
            serializer.append_pair(k, &ctx.interpolate(v, ctx.vars));
        }
        Some((
            serializer.finish(),
            Some("application/x-www-form-urlencoded".to_string()),
        ))
    } else {
        body.map(|b| (ctx.interpolate(b, ctx.vars), None))
    };

    let mut include_payload = true;
    let mut hops = 0usize;

    let (status_code, resp_text) = loop {
        let method = match reqwest::Method::from_bytes(current_method.as_bytes()) {
            Ok(m) => m,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("invalid HTTP method `{current_method}`: {e}"),
                    stderr: None,
                };
            }
        };

        let mut req = client.request(method, current_url.clone());
        for (k, v) in headers {
            if !include_payload
                && (k.eq_ignore_ascii_case("content-type")
                    || k.eq_ignore_ascii_case("content-length"))
            {
                continue;
            }
            req = req.header(k.as_str(), ctx.interpolate(v, ctx.vars));
        }
        if let Some(jar_name) = cookie_jar
            && let Some(jar) = ctx.cookie_jars.get(jar_name)
            && !jar.is_empty()
        {
            let cookie_hdr = jar
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            req = req.header("cookie", cookie_hdr);
        }
        if include_payload && let Some((ref payload, ref ct)) = initial_body {
            if let Some(content_type) = ct
                && !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("content-type"))
            {
                req = req.header("content-type", content_type.as_str());
            }
            req = req.body(payload.clone());
        }

        let resp = match riff_core::runtime::block_on(async move { req.send().await }) {
            Ok(r) => r,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("HTTP {current_method} `{current_url}` failed: {e}"),
                    stderr: None,
                };
            }
        };

        if let Some(jar_name) = cookie_jar {
            let jar = ctx.cookie_jars.entry(jar_name.to_string()).or_default();
            for val in resp.headers().get_all("set-cookie") {
                if let Ok(raw_cookie) = val.to_str() {
                    let mut parts = raw_cookie.split(';');
                    if let Some(first_pair) = parts.next()
                        && let Some((ck, cv)) = first_pair.split_once('=')
                    {
                        let key = ck.trim().to_string();
                        let val = cv.trim().to_string();
                        let unquoted = val.trim_matches('"');
                        let expired_by_attr = parts.any(|attr| {
                            let a = attr.trim();
                            if let Some((ak, av)) = a.split_once('=') {
                                if ak.trim().eq_ignore_ascii_case("max-age") {
                                    return av.trim().parse::<i64>().is_ok_and(|n| n <= 0);
                                }
                                if ak.trim().eq_ignore_ascii_case("expires") {
                                    return av.contains("1970");
                                }
                            }
                            false
                        });
                        if unquoted.is_empty() || expired_by_attr {
                            jar.remove(&key);
                        } else {
                            jar.insert(key, val);
                        }
                    }
                }
            }
        }

        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        if follow_redirects
            && matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = location
        {
            hops += 1;
            if hops > 5 {
                return ProbeOutcome::Fail {
                    summary: format!("HTTP `{expanded_url}` exceeded 5 redirects"),
                    stderr: None,
                };
            }
            let next = match current_url.join(&loc) {
                Ok(u) => u,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: format!("invalid redirect Location `{loc}`: {e}"),
                        stderr: None,
                    };
                }
            };
            current_url = match validate_loopback_url(next.as_str()) {
                Ok(u) => u,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: format!("redirect blocked: {e}"),
                        stderr: None,
                    };
                }
            };
            if matches!(status, 301..=303) {
                if current_method != "HEAD" {
                    current_method = "GET".into();
                }
                include_payload = false;
            }
            continue;
        }

        let text = match riff_core::runtime::block_on(async move { resp.text().await }) {
            Ok(t) => t,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!(
                        "HTTP body read failed ({current_method} `{current_url}`): {e}"
                    ),
                    stderr: None,
                };
            }
        };
        break (status, text);
    };

    // Reuse build_loopback_http_client import cleanly (used by readiness checks)
    let _ = build_loopback_http_client;

    if status_code != expect_status {
        let clean_body = ctx.scrub(&resp_text);
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "HTTP status {status_code} != expected {expect_status} ({method_str} `{expanded_url}`)"
            ),
            stderr: Some(truncate_str(&clean_body, 1024)),
            raw_stdout: resp_text,
            raw_stderr: String::new(),
        };
    }

    for needle in body_contains {
        let exp = ctx.interpolate(needle, ctx.vars);
        if !resp_text.contains(&exp) {
            let clean_body = ctx.scrub(&resp_text);
            return ProbeOutcome::FailWithRaw {
                summary: format!("HTTP body missing `{exp}` ({method_str} `{expanded_url}`)"),
                stderr: Some(truncate_str(&clean_body, 1024)),
                raw_stdout: resp_text,
                raw_stderr: String::new(),
            };
        }
    }
    for needle in body_not_contains {
        let exp = ctx.interpolate(needle, ctx.vars);
        if resp_text.contains(&exp) {
            let clean_body = ctx.scrub(&resp_text);
            return ProbeOutcome::FailWithRaw {
                summary: format!(
                    "HTTP body contained forbidden `{exp}` ({method_str} `{expanded_url}`)"
                ),
                stderr: Some(truncate_str(&clean_body, 1024)),
                raw_stdout: resp_text,
                raw_stderr: String::new(),
            };
        }
    }

    if !json_pointer_equals.is_empty() {
        let parsed: Value = match serde_json::from_str(&resp_text) {
            Ok(v) => v,
            Err(e) => {
                return ProbeOutcome::FailWithRaw {
                    summary: format!("HTTP body is not valid JSON: {e}"),
                    stderr: Some(truncate_str(&resp_text, 1024)),
                    raw_stdout: resp_text,
                    raw_stderr: String::new(),
                };
            }
        };
        for (ptr, expected_val) in json_pointer_equals {
            let actual = parsed.pointer(ptr);
            if actual != Some(expected_val) {
                return ProbeOutcome::FailWithRaw {
                    summary: format!(
                        "JSON pointer `{ptr}` = {:?}, expected {expected_val}",
                        actual
                    ),
                    stderr: Some(truncate_str(&resp_text, 1024)),
                    raw_stdout: resp_text,
                    raw_stderr: String::new(),
                };
            }
        }
    }

    ProbeOutcome::Pass {
        summary: format!("HTTP {status_code} ({method_str} `{expanded_url}`)"),
    }
}

fn exec_tcp(
    ctx: &ProbeContext<'_>,
    addr: &str,
    send: Option<&str>,
    expect_contains: Option<&str>,
    timeout: Duration,
) -> ProbeOutcome {
    let expanded_addr = ctx.interpolate(addr, ctx.vars);
    let mut stream = match tcp_connect_loopback(&expanded_addr, timeout) {
        Ok(s) => s,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: format!("TCP connect `{expanded_addr}` failed: {e}"),
                stderr: None,
            };
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    if let Some(payload) = send {
        let data = ctx.interpolate(payload, ctx.vars);
        if let Err(e) = stream.write_all(data.as_bytes()) {
            return ProbeOutcome::Fail {
                summary: format!("TCP write to `{expanded_addr}` failed: {e}"),
                stderr: None,
            };
        }
    }

    if let Some(needle) = expect_contains {
        let exp = ctx.interpolate(needle, ctx.vars);
        let deadline = Instant::now() + timeout;
        let mut collected = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut read_err: Option<String> = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                read_err = Some(format!("timed out after {}ms", timeout.as_millis()));
                break;
            }
            let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_millis(200))));
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    collected.extend_from_slice(&chunk[..n]);
                    if String::from_utf8_lossy(&collected).contains(&exp) {
                        break;
                    }
                    if collected.len() >= 64 * 1024 {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        read_err = Some(e.to_string());
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&collected);
        if !text.contains(&exp) || (exp.is_empty() && read_err.is_some()) {
            let detail = match &read_err {
                Some(err) if text.is_empty() => err.clone(),
                Some(err) => format!("{err}; received: {}", truncate_str(&text, 512)),
                None => truncate_str(&text, 512),
            };
            return ProbeOutcome::FailWithRaw {
                summary: format!("TCP response from `{expanded_addr}` missing `{exp}`"),
                stderr: Some(detail),
                raw_stdout: text.into_owned(),
                raw_stderr: read_err.unwrap_or_default(),
            };
        }
    }

    ProbeOutcome::Pass {
        summary: format!("TCP connected (`{expanded_addr}`)"),
    }
}

fn exec_file(
    ctx: &ProbeContext<'_>,
    rel_path: &str,
    expect_exists: bool,
    non_empty: bool,
    contains: &[String],
    not_contains: &[String],
    json_pointer_equals: &BTreeMap<String, Value>,
) -> ProbeOutcome {
    let expanded = ctx.interpolate(rel_path, ctx.vars);
    let full = match ensure_confined_path(ctx.workspace_root, Path::new(&expanded)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    let exists = full.exists();
    if exists != expect_exists {
        return ProbeOutcome::Fail {
            summary: format!("file `{expanded}` exists={exists}, expected exists={expect_exists}"),
            stderr: None,
        };
    }
    if !expect_exists {
        return ProbeOutcome::Pass {
            summary: format!("file `{expanded}` absent as expected"),
        };
    }

    let bytes = match std::fs::read(&full) {
        Ok(b) => b,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: format!("cannot read `{expanded}`: {e}"),
                stderr: None,
            };
        }
    };
    if non_empty && bytes.is_empty() {
        return ProbeOutcome::Fail {
            summary: format!("file `{expanded}` is empty"),
            stderr: None,
        };
    }

    let text = String::from_utf8_lossy(&bytes);
    for needle in contains {
        let exp = ctx.interpolate(needle, ctx.vars);
        if !text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("file `{expanded}` missing `{exp}`"),
                stderr: None,
            };
        }
    }
    for needle in not_contains {
        let exp = ctx.interpolate(needle, ctx.vars);
        if text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("file `{expanded}` contains forbidden `{exp}`"),
                stderr: None,
            };
        }
    }
    if !json_pointer_equals.is_empty() {
        let parsed: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("file `{expanded}` is not valid JSON: {e}"),
                    stderr: None,
                };
            }
        };
        for (ptr, expected_val) in json_pointer_equals {
            let actual = parsed.pointer(ptr);
            if actual != Some(expected_val) {
                return ProbeOutcome::Fail {
                    summary: format!(
                        "file `{expanded}` JSON pointer `{ptr}` = {:?}, expected {expected_val}",
                        actual
                    ),
                    stderr: None,
                };
            }
        }
    }

    ProbeOutcome::Pass {
        summary: format!("file `{expanded}` verified ({} bytes)", bytes.len()),
    }
}

fn exec_sqlite(
    ctx: &ProbeContext<'_>,
    id: &str,
    db_path: &str,
    sql: &str,
    expect_contains: &[String],
    expect_equals: Option<&str>,
) -> ProbeOutcome {
    let expanded_db = ctx.interpolate(db_path, ctx.vars);
    let full_db = match ensure_confined_path(ctx.workspace_root, Path::new(&expanded_db)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };
    if !full_db.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("SQLite database `{expanded_db}` does not exist"),
            stderr: None,
        };
    }
    let expanded_sql = ctx.interpolate(sql, ctx.vars);
    if expanded_sql.trim_start().starts_with('.') {
        return ProbeOutcome::Fail {
            summary: format!(
                "SQLite dot-commands are forbidden in `sqlite` probes (`{}`)",
                truncate_str(expanded_sql.trim(), 60)
            ),
            stderr: None,
        };
    }

    // Prefer `sqlite3 -readonly -safe` when present; fall back to read-only Python 3
    // stdlib `sqlite3` URI mode (`?mode=ro` + `PRAGMA query_only = ON`) inside a
    // timeout-bounded process group.
    let outcome = if which_binary("sqlite3").is_some() {
        let args = vec![
            "-readonly".to_string(),
            "-safe".to_string(),
            "-cmd".to_string(),
            ".timeout 5000".to_string(),
            full_db.to_string_lossy().into_owned(),
            expanded_sql.clone(),
        ];
        run_argv_bounded(
            "sqlite3",
            &args,
            ctx.workspace_root,
            ctx.vars,
            ctx.scratch_dir,
            id,
            ctx.default_timeout,
        )
    } else if which_binary("python3").is_some() {
        let py = r#"
import sqlite3, sys
from urllib.parse import quote
db_uri = "file:" + quote(sys.argv[1], safe="/:") + "?mode=ro"
conn = sqlite3.connect(db_uri, uri=True, timeout=5.0)
conn.execute("PRAGMA query_only = ON")
sql = sys.argv[2]
parts = [p.strip() for p in sql.split(";") if p.strip()]
rows = []
for part in parts:
    cur = conn.execute(part)
    if cur.description is not None:
        rows = cur.fetchall()
for row in rows:
    print("|".join("" if v is None else str(v) for v in row))
"#;
        let args = vec![
            "-c".to_string(),
            py.to_string(),
            full_db.to_string_lossy().into_owned(),
            expanded_sql.clone(),
        ];
        run_argv_bounded(
            "python3",
            &args,
            ctx.workspace_root,
            ctx.vars,
            ctx.scratch_dir,
            id,
            ctx.default_timeout,
        )
    } else {
        return ProbeOutcome::Blocked {
            reason: "neither `sqlite3` nor `python3` available to query SQLite".into(),
        };
    };

    let out = match outcome {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    if out.timed_out {
        return ProbeOutcome::FailWithRaw {
            summary: format!(
                "SQLite query timed out after {}ms on `{expanded_db}`",
                ctx.default_timeout.as_millis()
            ),
            stderr: Some(excerpt(&out.stderr, &out.stdout)),
            raw_stdout: out.stdout,
            raw_stderr: out.stderr,
        };
    }

    if out.exit_code != Some(0) {
        return ProbeOutcome::FailWithRaw {
            summary: format!("SQLite query failed on `{expanded_db}`"),
            stderr: Some(excerpt(&out.stderr, &out.stdout)),
            raw_stdout: out.stdout,
            raw_stderr: out.stderr,
        };
    }

    let stdout = out.stdout.trim().to_string();
    if let Some(eq) = expect_equals {
        let exp = ctx.interpolate(eq, ctx.vars);
        if stdout != exp {
            return ProbeOutcome::FailWithRaw {
                summary: format!("SQLite result `{stdout}` != expected `{exp}`"),
                stderr: None,
                raw_stdout: out.stdout,
                raw_stderr: out.stderr,
            };
        }
    }
    for needle in expect_contains {
        let exp = ctx.interpolate(needle, ctx.vars);
        if !stdout.contains(&exp) {
            return ProbeOutcome::FailWithRaw {
                summary: format!("SQLite result `{stdout}` missing `{exp}`"),
                stderr: None,
                raw_stdout: out.stdout,
                raw_stderr: out.stderr,
            };
        }
    }

    ProbeOutcome::Pass {
        summary: format!("SQLite `{expanded_db}` -> `{}`", truncate_str(&stdout, 120)),
    }
}

fn exec_restart_service(ctx: &mut ProbeContext<'_>, service_name: &str) -> ProbeOutcome {
    if ctx.skipped_services.contains(service_name) {
        return ProbeOutcome::Fail {
            summary: format!(
                "cannot restart service `{service_name}` because it was skipped via `skip_if_env_set`"
            ),
            stderr: None,
        };
    }
    let Some(svc) = ctx.services.get_mut(service_name) else {
        return ProbeOutcome::Fail {
            summary: format!("unknown service `{service_name}`"),
            stderr: None,
        };
    };
    let mut local_secrets = Vec::new();
    let res = svc.restart_with_secrets(&mut local_secrets);
    ctx.record_secrets(local_secrets);
    match res {
        Ok(()) => ProbeOutcome::Pass {
            summary: format!("service `{service_name}` stopped, respawned, and passed readiness"),
        },
        Err(e) => ProbeOutcome::Fail {
            summary: format!("service `{service_name}` failed to restart: {e}"),
            stderr: None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_browser_dom(
    ctx: &mut ProbeContext<'_>,
    raw_url: &str,
    wait_ms: u64,
    eval_js: Option<&str>,
    reload_after_eval: bool,
    post_reload_js: Option<&str>,
    expect_contains: &[String],
    expect_not_contains: &[String],
    forbid_console_errors: bool,
    timeout: Duration,
) -> ProbeOutcome {
    let mut local_secrets = Vec::new();
    let expanded_url = interpolate_with_secrets(raw_url, ctx.vars, &mut local_secrets);
    let expanded_eval = eval_js.map(|s| interpolate_with_secrets(s, ctx.vars, &mut local_secrets));
    let expanded_post =
        post_reload_js.map(|s| interpolate_with_secrets(s, ctx.vars, &mut local_secrets));
    let expanded_expect: Vec<String> = expect_contains
        .iter()
        .map(|s| interpolate_with_secrets(s, ctx.vars, &mut local_secrets))
        .collect();
    let expanded_forbid: Vec<String> = expect_not_contains
        .iter()
        .map(|s| interpolate_with_secrets(s, ctx.vars, &mut local_secrets))
        .collect();
    ctx.record_secrets(local_secrets);
    ctx.mark_url_origin(&expanded_url);

    // H12: Reject empty interpolated assertion needles so empty env fallbacks cannot false-PASS.
    if expanded_expect.iter().any(String::is_empty) || expanded_forbid.iter().any(String::is_empty)
    {
        return ProbeOutcome::Fail {
            summary: "browser_dom has empty `expect_contains` or `expect_not_contains` after interpolation (check env fallback)".into(),
            stderr: None,
        };
    }

    let req = BrowserProbeRequest {
        url: &expanded_url,
        wait_ms,
        eval_js: expanded_eval.as_deref(),
        reload_after_eval,
        post_reload_js: expanded_post.as_deref(),
        timeout,
        scratch_dir: ctx.scratch_dir,
    };
    let outcome = match ctx.browser_pool.as_deref_mut() {
        Some(pool) => run_browser_dom_on_pool(pool, &req),
        None => run_browser_dom_probe(&req),
    };
    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    match outcome {
        BrowserOutcome::Blocked { reason } => ProbeOutcome::Blocked { reason },
        BrowserOutcome::Executed {
            html,
            eval_result,
            post_reload_result,
            console_errors,
        } => {
            if forbid_console_errors && !console_errors.is_empty() {
                let err_text = console_errors.join("\n");
                return ProbeOutcome::FailWithRaw {
                    summary: format!(
                        "browser console/runtime reported {} error(s) on `{expanded_url}`",
                        console_errors.len()
                    ),
                    stderr: Some(err_text.clone()),
                    raw_stdout: String::new(),
                    raw_stderr: err_text,
                };
            }

            // When `reload_after_eval` is enabled, judge `expect_contains` /
            // `expect_not_contains` strictly on post-reload output & DOM so
            // pre-reload `eval_result` cannot mask lost client persistence.
            let combined_surface = if reload_after_eval {
                format!("{}\n{}", post_reload_result.as_deref().unwrap_or(""), html)
            } else {
                format!(
                    "{}\n{}\n{}",
                    eval_result.as_deref().unwrap_or(""),
                    post_reload_result.as_deref().unwrap_or(""),
                    html
                )
            };

            for exp in &expanded_expect {
                if !combined_surface.contains(exp.as_str()) {
                    let clean_surface = ctx.scrub(&combined_surface);
                    return ProbeOutcome::FailWithRaw {
                        summary: format!(
                            "rendered DOM/JS output on `{expanded_url}` missing `{exp}`"
                        ),
                        stderr: Some(truncate_str(&clean_surface, 1024)),
                        raw_stdout: combined_surface,
                        raw_stderr: String::new(),
                    };
                }
            }
            for exp in &expanded_forbid {
                if combined_surface.contains(exp.as_str()) {
                    let clean_surface = ctx.scrub(&combined_surface);
                    return ProbeOutcome::FailWithRaw {
                        summary: format!(
                            "rendered DOM/JS output on `{expanded_url}` contained forbidden `{exp}`"
                        ),
                        stderr: Some(truncate_str(&clean_surface, 1024)),
                        raw_stdout: combined_surface,
                        raw_stderr: String::new(),
                    };
                }
            }

            ProbeOutcome::Pass {
                summary: format!(
                    "browser_dom `{expanded_url}` passed{}",
                    if reload_after_eval {
                        " (including reload persistence)"
                    } else {
                        ""
                    }
                ),
            }
        }
    }
}

fn interpolate_flow_step(
    step: &FlowStep,
    vars: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
) -> FlowStep {
    let mut exp = |s: &str| interpolate_with_secrets(s, vars, secrets);
    match step {
        FlowStep::Goto {
            url,
            wait_ms,
            network_idle_ms,
            timeout_ms,
        } => FlowStep::Goto {
            url: exp(url),
            wait_ms: *wait_ms,
            network_idle_ms: *network_idle_ms,
            timeout_ms: *timeout_ms,
        },
        FlowStep::Click {
            selector,
            timeout_ms,
        } => FlowStep::Click {
            selector: exp(selector),
            timeout_ms: *timeout_ms,
        },
        FlowStep::Fill {
            selector,
            value,
            timeout_ms,
        } => FlowStep::Fill {
            selector: exp(selector),
            value: exp(value),
            timeout_ms: *timeout_ms,
        },
        FlowStep::Select {
            selector,
            value,
            timeout_ms,
        } => FlowStep::Select {
            selector: exp(selector),
            value: exp(value),
            timeout_ms: *timeout_ms,
        },
        FlowStep::Press {
            key,
            selector,
            timeout_ms,
        } => FlowStep::Press {
            key: exp(key),
            selector: selector.as_deref().map(&mut exp),
            timeout_ms: *timeout_ms,
        },
        FlowStep::WaitFor {
            selector,
            text,
            not_text,
            url_contains,
            timeout_ms,
        } => FlowStep::WaitFor {
            selector: selector.as_deref().map(&mut exp),
            text: text.as_deref().map(&mut exp),
            not_text: not_text.as_deref().map(&mut exp),
            url_contains: url_contains.as_deref().map(&mut exp),
            timeout_ms: *timeout_ms,
        },
        FlowStep::Reload {
            wait_ms,
            network_idle_ms,
            timeout_ms,
        } => FlowStep::Reload {
            wait_ms: *wait_ms,
            network_idle_ms: *network_idle_ms,
            timeout_ms: *timeout_ms,
        },
        FlowStep::AssertText { text, selector } => FlowStep::AssertText {
            text: exp(text),
            selector: selector.as_deref().map(&mut exp),
        },
        FlowStep::AssertNotText { text, selector } => FlowStep::AssertNotText {
            text: exp(text),
            selector: selector.as_deref().map(&mut exp),
        },
        FlowStep::AssertSelector { selector, visible } => FlowStep::AssertSelector {
            selector: exp(selector),
            visible: *visible,
        },
        FlowStep::AssertUrl {
            contains,
            equals,
            not_contains,
        } => FlowStep::AssertUrl {
            contains: contains.as_deref().map(&mut exp),
            equals: equals.as_deref().map(&mut exp),
            not_contains: not_contains.as_deref().map(&mut exp),
        },
        FlowStep::AssertCanvasNonBlank { selector } => FlowStep::AssertCanvasNonBlank {
            selector: selector.as_deref().map(&mut exp),
        },
        FlowStep::Eval {
            js,
            expect_contains,
            expect_equals,
        } => FlowStep::Eval {
            js: exp(js),
            expect_contains: expect_contains.as_deref().map(&mut exp),
            expect_equals: expect_equals.as_deref().map(&mut exp),
        },
        FlowStep::Screenshot { name } => FlowStep::Screenshot { name: exp(name) },
    }
}

fn resolve_browser_profile(
    spec: &BrowserProfileSpec,
    vars: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
) -> ResolvedProfileSpec {
    let base_url = spec
        .base_url
        .as_deref()
        .map(|u| interpolate_with_secrets(u, vars, secrets));
    let headers = spec
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), interpolate_with_secrets(v, vars, secrets)))
        .collect();
    let cookies = spec
        .cookies
        .iter()
        .map(|c| ProfileCookieSpec {
            name: c.name.clone(),
            value: interpolate_with_secrets(&c.value, vars, secrets),
            url: c
                .url
                .as_deref()
                .map(|u| interpolate_with_secrets(u, vars, secrets)),
            domain: c.domain.clone(),
            path: c.path.clone(),
            http_only: c.http_only,
            secure: c.secure,
        })
        .collect();
    let local_storage = spec
        .local_storage
        .iter()
        .map(|(k, v)| (k.clone(), interpolate_with_secrets(v, vars, secrets)))
        .collect();
    let login_http = spec.login_http.as_ref().map(|l| ProfileLoginHttpSpec {
        url: interpolate_with_secrets(&l.url, vars, secrets),
        method: l.method.clone(),
        headers: l
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), interpolate_with_secrets(v, vars, secrets)))
            .collect(),
        body: l
            .body
            .as_deref()
            .map(|b| interpolate_with_secrets(b, vars, secrets)),
        form: l
            .form
            .iter()
            .map(|(k, v)| (k.clone(), interpolate_with_secrets(v, vars, secrets)))
            .collect(),
        expect_status: l.expect_status,
        local_storage_from_json: l.local_storage_from_json.clone(),
        timeout_ms: l.timeout_ms,
    });
    let login_steps = spec
        .login_steps
        .iter()
        .map(|s| interpolate_flow_step(s, vars, secrets))
        .collect();

    ResolvedProfileSpec {
        name: spec.name.clone(),
        base_url,
        headers,
        cookies,
        local_storage,
        login_http,
        login_steps,
    }
}

/// Resolves [`VisualAuditConfig`] for a `BrowserSweep` or `BrowserFlow` probe,
/// interpolating `${VAR}` / `${env:...}` placeholders in `forbid_stuck_text`
/// and `visual_check_cmd` while preserving unknown runtime shell variables
/// (such as `${RIFF_SCREENSHOT_PATH}` or `$RIFF_ROUTE_URL`).
pub fn resolve_probe_visual_audit(
    spec: &ProbeSpec,
    vars: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
) -> Result<Option<VisualAuditConfig>, String> {
    match spec {
        ProbeSpec::BrowserSweep {
            id,
            max_request_ms,
            forbid_stuck_text,
            check_no_overlap,
            check_no_clipped_overflow,
            forbid_empty_cards,
            visual_check_cmd,
            ..
        } => resolve_visual_audit_config(
            "browser_sweep",
            id,
            &VisualAuditConfig {
                max_request_ms: *max_request_ms,
                forbid_stuck_text: forbid_stuck_text.clone(),
                check_no_overlap: *check_no_overlap,
                check_no_clipped_overflow: *check_no_clipped_overflow,
                forbid_empty_cards: *forbid_empty_cards,
                visual_check_cmd: visual_check_cmd.clone(),
            },
            vars,
            secrets,
        )
        .map(Some),
        ProbeSpec::BrowserFlow {
            id,
            max_request_ms,
            forbid_stuck_text,
            check_no_overlap,
            check_no_clipped_overflow,
            forbid_empty_cards,
            visual_check_cmd,
            ..
        } => resolve_visual_audit_config(
            "browser_flow",
            id,
            &VisualAuditConfig {
                max_request_ms: *max_request_ms,
                forbid_stuck_text: forbid_stuck_text.clone(),
                check_no_overlap: *check_no_overlap,
                check_no_clipped_overflow: *check_no_clipped_overflow,
                forbid_empty_cards: *forbid_empty_cards,
                visual_check_cmd: visual_check_cmd.clone(),
            },
            vars,
            secrets,
        )
        .map(Some),
        _ => Ok(None),
    }
}

fn resolve_visual_audit_config(
    probe_kind: &str,
    probe_id: &str,
    raw: &VisualAuditConfig,
    vars: &BTreeMap<String, String>,
    secrets: &mut Vec<String>,
) -> Result<VisualAuditConfig, String> {
    let expanded_stuck: Vec<String> = raw
        .forbid_stuck_text
        .iter()
        .map(|t| interpolate_with_secrets(t, vars, secrets))
        .collect();
    if expanded_stuck.iter().any(String::is_empty) {
        return Err(format!(
            "{probe_kind} `{probe_id}` has empty `forbid_stuck_text` entry after interpolation (check env fallback)"
        ));
    }
    let expanded_cmd = raw
        .visual_check_cmd
        .as_deref()
        .map(|cmd| interpolate_with_secrets(cmd, vars, secrets));
    if expanded_cmd
        .as_deref()
        .is_some_and(|cmd| cmd.trim().is_empty())
    {
        return Err(format!(
            "{probe_kind} `{probe_id}` has empty `visual_check_cmd` after interpolation (check env fallback)"
        ));
    }
    Ok(VisualAuditConfig {
        max_request_ms: raw.max_request_ms,
        forbid_stuck_text: expanded_stuck,
        check_no_overlap: raw.check_no_overlap,
        check_no_clipped_overflow: raw.check_no_clipped_overflow,
        forbid_empty_cards: raw.forbid_empty_cards,
        visual_check_cmd: expanded_cmd,
    })
}

#[allow(clippy::too_many_arguments)]
fn exec_browser_sweep(
    ctx: &mut ProbeContext<'_>,
    id: &str,
    base_url: Option<&str>,
    profile_name: Option<&str>,
    inline_routes: &[String],
    routes_file: Option<&str>,
    concurrency: Option<usize>,
    wait_ms: u64,
    network_idle_ms: u64,
    wait_for_selector: Option<&str>,
    min_text_len: usize,
    forbid_console_errors: bool,
    forbid_http_status_gte: Option<u16>,
    forbid_failed_requests: bool,
    ignore_url_patterns: &[String],
    forbid_text: &[String],
    expect_contains: &[String],
    check_canvas_non_blank: bool,
    raw_visual_audit: &VisualAuditConfig,
    screenshot_on: ScreenshotPolicy,
    viewport_width: Option<u32>,
    viewport_height: Option<u32>,
    per_route_timeout: Duration,
    total_timeout: Duration,
) -> ProbeOutcome {
    let mut local_secrets = Vec::new();
    let expanded_base = base_url.map(|b| interpolate_with_secrets(b, ctx.vars, &mut local_secrets));
    let expanded_selector =
        wait_for_selector.map(|s| interpolate_with_secrets(s, ctx.vars, &mut local_secrets));
    let expanded_ignores: Vec<String> = ignore_url_patterns
        .iter()
        .map(|p| interpolate_with_secrets(p, ctx.vars, &mut local_secrets))
        .collect();
    let expanded_forbid: Vec<String> = forbid_text
        .iter()
        .map(|t| interpolate_with_secrets(t, ctx.vars, &mut local_secrets))
        .collect();
    let expanded_expect: Vec<String> = expect_contains
        .iter()
        .map(|t| interpolate_with_secrets(t, ctx.vars, &mut local_secrets))
        .collect();

    if expanded_forbid.iter().any(String::is_empty) || expanded_expect.iter().any(String::is_empty)
    {
        ctx.record_secrets(local_secrets);
        return ProbeOutcome::Fail {
            summary: format!(
                "browser_sweep `{id}` has empty `expect_contains` or `forbid_text` after interpolation (check env fallback)"
            ),
            stderr: None,
        };
    }

    let visual_audit = match resolve_visual_audit_config(
        "browser_sweep",
        id,
        raw_visual_audit,
        ctx.vars,
        &mut local_secrets,
    ) {
        Ok(cfg) => cfg,
        Err(summary) => {
            ctx.record_secrets(local_secrets);
            return ProbeOutcome::Fail {
                summary,
                stderr: None,
            };
        }
    };

    let mut routes: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_raw_route = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let key = if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with('/')
        {
            trimmed.to_string()
        } else {
            format!("/{trimmed}")
        };
        if seen.insert(key.clone()) {
            routes.push(key);
        }
    };
    for r in inline_routes {
        let exp = interpolate_with_secrets(r, ctx.vars, &mut local_secrets);
        push_raw_route(&exp);
    }
    if let Some(rf) = routes_file {
        let rf_exp = interpolate_with_secrets(rf, ctx.vars, &mut local_secrets);
        match load_routes_file_raw(ctx.workspace_root, &rf_exp) {
            Ok(file_routes) => {
                // N1: `routes_file` is NOT covered by `.riff/verify.toml`'s trust hash,
                // so parse entries strictly as plain relative route data — NEVER expand
                // `${env:...}` placeholders or allow cross-origin absolute URLs from it!
                for r in file_routes {
                    let trimmed = r.trim();
                    if trimmed.contains("${") {
                        ctx.record_secrets(local_secrets);
                        return ProbeOutcome::Fail {
                            summary: format!(
                                "routes_file `{rf_exp}` must contain plain route paths (placeholders like `${{...}}` are forbidden outside trusted `.riff/verify.toml`)"
                            ),
                            stderr: None,
                        };
                    }
                    if trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
                        ctx.record_secrets(local_secrets);
                        return ProbeOutcome::Fail {
                            summary: format!(
                                "routes_file `{rf_exp}` contains forbidden backslash or control character in route `{trimmed}`"
                            ),
                            stderr: None,
                        };
                    }
                    let lower = trimmed.to_ascii_lowercase();
                    if !trimmed.starts_with('/')
                        || trimmed.starts_with("//")
                        || lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || trimmed.contains("://")
                    {
                        ctx.record_secrets(local_secrets);
                        return ProbeOutcome::Fail {
                            summary: format!(
                                "routes_file `{rf_exp}` must contain relative route paths starting with `/` (absolute URLs are forbidden outside trusted `.riff/verify.toml`)"
                            ),
                            stderr: None,
                        };
                    }
                    push_raw_route(trimmed);
                }
            }
            Err(e) => {
                ctx.record_secrets(local_secrets);
                return ProbeOutcome::Fail {
                    summary: e,
                    stderr: None,
                };
            }
        }
    }
    if routes.len() > MAX_ROUTES_PER_PROBE {
        ctx.record_secrets(local_secrets);
        return ProbeOutcome::Fail {
            summary: format!(
                "browser_sweep `{id}` resolved {} routes (limit {MAX_ROUTES_PER_PROBE})",
                routes.len()
            ),
            stderr: None,
        };
    }

    let resolved_profile = match profile_name {
        Some(name) => {
            let Some(spec) = ctx.browser_profiles.get(name) else {
                ctx.record_secrets(local_secrets);
                return ProbeOutcome::Fail {
                    summary: format!("browser_sweep `{id}` references unknown profile `{name}`"),
                    stderr: None,
                };
            };
            Some(resolve_browser_profile(spec, ctx.vars, &mut local_secrets))
        }
        None => None,
    };
    let mut discovered_secrets = ctx.snapshot_secrets();
    for s in &local_secrets {
        if !discovered_secrets.contains(s) {
            discovered_secrets.push(s.clone());
        }
    }
    ctx.record_secrets(local_secrets);
    if let Some(ref b) = expanded_base {
        ctx.mark_url_origin(b);
    }
    if let Some(ref prof) = resolved_profile {
        if let Some(ref b) = prof.base_url {
            ctx.mark_url_origin(b);
        }
        if let Some(ref lh) = prof.login_http {
            ctx.mark_url_origin(&lh.url);
        }
    }
    for r in &routes {
        ctx.mark_url_origin(r);
    }

    let settings = ctx
        .browser_pool
        .as_deref()
        .map(|p| p.settings().clone())
        .unwrap_or_else(active_browser_settings);
    let viewport = Viewport::from_settings(viewport_width, viewport_height, &settings);
    let effective_concurrency = concurrency
        .unwrap_or_else(|| settings.max_parallel_tabs())
        .clamp(1, settings.max_parallel_tabs());

    let req = SweepRequest {
        probe_id: id,
        base_url: expanded_base.as_deref(),
        profile: resolved_profile.as_ref(),
        routes: &routes,
        concurrency: effective_concurrency,
        wait_ms,
        network_idle_ms,
        wait_for_selector: expanded_selector.as_deref(),
        min_text_len,
        forbid_console_errors,
        forbid_http_status_gte,
        forbid_failed_requests,
        ignore_url_patterns: &expanded_ignores,
        forbid_text: &expanded_forbid,
        expect_contains: &expanded_expect,
        check_canvas_non_blank,
        visual_audit,
        screenshot_on,
        viewport,
        per_route_timeout,
        total_timeout,
        workspace_root: ctx.workspace_root,
        run_id: ctx.run_id,
    };

    let outcome = match ctx.browser_pool.as_deref_mut() {
        Some(pool) => run_browser_sweep(pool, &req, &mut discovered_secrets),
        None => {
            let mut local_pool = BrowserPool::new(ctx.scratch_dir.to_path_buf(), settings);
            run_browser_sweep(&mut local_pool, &req, &mut discovered_secrets)
        }
    };
    ctx.record_secrets(discovered_secrets);

    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    match outcome {
        SweepOutcome::Blocked { reason } => ProbeOutcome::Blocked { reason },
        SweepOutcome::Executed { report, artifacts } => {
            let passed = report.passed;
            let total = report.total_routes;
            let passed_n = report.passed_routes;
            let failed_n = report.failed_routes;
            let profile_label = report.profile.clone();

            let mut detail_lines = Vec::new();
            for r in &report.routes {
                if r.passed {
                    detail_lines.push(format!("[PASS] {} ({}ms)", r.route, r.duration_ms));
                } else {
                    detail_lines.push(format!(
                        "[FAIL] {} ({}ms) {}",
                        r.route, r.duration_ms, r.url
                    ));
                    for f in &r.failures {
                        detail_lines.push(format!("  - {f}"));
                    }
                    if let Some(ref shot) = r.screenshot {
                        detail_lines.push(format!("  - screenshot: {shot}"));
                    }
                }
            }
            let full_log = detail_lines.join("\n");

            let failed_excerpt = report
                .routes
                .iter()
                .filter(|r| !r.passed)
                .take(5)
                .map(|r| {
                    let first_err = r.failures.first().map(String::as_str).unwrap_or("failed");
                    match &r.screenshot {
                        Some(shot) => format!("{} -> {} (shot: {})", r.route, first_err, shot),
                        None => format!("{} -> {}", r.route, first_err),
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");

            if let Some(reports) = ctx.browser_reports.as_deref_mut() {
                reports.push(*report);
            }

            if passed {
                let summary = format!(
                    "browser_sweep ({profile_label}) passed {passed_n}/{total} routes ({effective_concurrency} tabs)"
                );
                if artifacts.is_empty() {
                    ProbeOutcome::Pass { summary }
                } else {
                    ProbeOutcome::PassWithArtifacts { summary, artifacts }
                }
            } else {
                let scrubbed_excerpt = ctx.scrub(&failed_excerpt);
                ProbeOutcome::FailWithArtifacts {
                    summary: format!(
                        "browser_sweep ({profile_label}): {failed_n}/{total} route(s) failed"
                    ),
                    stderr: Some(truncate_str(&scrubbed_excerpt, 1024)),
                    raw_stdout: full_log,
                    raw_stderr: failed_excerpt,
                    artifacts,
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_browser_flow(
    ctx: &mut ProbeContext<'_>,
    id: &str,
    base_url: Option<&str>,
    profile_name: Option<&str>,
    fresh_context: bool,
    steps: &[FlowStep],
    cleanup_steps: &[FlowStep],
    forbid_console_errors: bool,
    forbid_http_status_gte: Option<u16>,
    forbid_failed_requests: bool,
    ignore_url_patterns: &[String],
    raw_visual_audit: &VisualAuditConfig,
    screenshot_on: ScreenshotPolicy,
    viewport_width: Option<u32>,
    viewport_height: Option<u32>,
    timeout: Duration,
) -> ProbeOutcome {
    let mut local_secrets = Vec::new();
    let expanded_base = base_url.map(|b| interpolate_with_secrets(b, ctx.vars, &mut local_secrets));
    let expanded_ignores: Vec<String> = ignore_url_patterns
        .iter()
        .map(|p| interpolate_with_secrets(p, ctx.vars, &mut local_secrets))
        .collect();
    let expanded_steps: Vec<FlowStep> = steps
        .iter()
        .map(|s| interpolate_flow_step(s, ctx.vars, &mut local_secrets))
        .collect();
    let expanded_cleanup: Vec<FlowStep> = cleanup_steps
        .iter()
        .map(|s| interpolate_flow_step(s, ctx.vars, &mut local_secrets))
        .collect();

    let visual_audit = match resolve_visual_audit_config(
        "browser_flow",
        id,
        raw_visual_audit,
        ctx.vars,
        &mut local_secrets,
    ) {
        Ok(cfg) => cfg,
        Err(summary) => {
            ctx.record_secrets(local_secrets);
            return ProbeOutcome::Fail {
                summary,
                stderr: None,
            };
        }
    };

    let resolved_profile = match profile_name {
        Some(name) => {
            let Some(spec) = ctx.browser_profiles.get(name) else {
                ctx.record_secrets(local_secrets);
                return ProbeOutcome::Fail {
                    summary: format!("browser_flow `{id}` references unknown profile `{name}`"),
                    stderr: None,
                };
            };
            Some(resolve_browser_profile(spec, ctx.vars, &mut local_secrets))
        }
        None => None,
    };
    let mut discovered_secrets = ctx.snapshot_secrets();
    for s in &local_secrets {
        if !discovered_secrets.contains(s) {
            discovered_secrets.push(s.clone());
        }
    }
    ctx.record_secrets(local_secrets);
    if let Some(ref b) = expanded_base {
        ctx.mark_url_origin(b);
    }
    if let Some(ref prof) = resolved_profile {
        if let Some(ref b) = prof.base_url {
            ctx.mark_url_origin(b);
        }
        if let Some(ref lh) = prof.login_http {
            ctx.mark_url_origin(&lh.url);
        }
    }
    for s in expanded_steps.iter().chain(expanded_cleanup.iter()) {
        if let FlowStep::Goto { url, .. } = s {
            ctx.mark_url_origin(url);
        }
    }

    let settings = ctx
        .browser_pool
        .as_deref()
        .map(|p| p.settings().clone())
        .unwrap_or_else(active_browser_settings);
    let viewport = Viewport::from_settings(viewport_width, viewport_height, &settings);

    let req = FlowRequest {
        probe_id: id,
        base_url: expanded_base.as_deref(),
        profile: resolved_profile.as_ref(),
        fresh_context,
        steps: &expanded_steps,
        cleanup_steps: &expanded_cleanup,
        forbid_console_errors,
        forbid_http_status_gte,
        forbid_failed_requests,
        ignore_url_patterns: &expanded_ignores,
        visual_audit,
        screenshot_on,
        viewport,
        timeout,
        workspace_root: ctx.workspace_root,
        run_id: ctx.run_id,
    };

    let outcome = match ctx.browser_pool.as_deref_mut() {
        Some(pool) => run_browser_flow(pool, &req, &mut discovered_secrets),
        None => {
            let mut local_pool = BrowserPool::new(ctx.scratch_dir.to_path_buf(), settings);
            run_browser_flow(&mut local_pool, &req, &mut discovered_secrets)
        }
    };
    ctx.record_secrets(discovered_secrets);

    let outcome = match outcome {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    match outcome {
        FlowOutcome::Blocked { reason } => ProbeOutcome::Blocked { reason },
        FlowOutcome::Executed {
            report,
            artifacts,
            detail_log,
        } => {
            let passed = report.passed;
            let completed = report.flow_steps_completed.unwrap_or(0);
            let total = report.flow_steps_total.unwrap_or(expanded_steps.len());
            let profile_label = report.profile.clone();
            let err_msg = report.flow_error.clone().unwrap_or_default();

            if let Some(reports) = ctx.browser_reports.as_deref_mut() {
                reports.push(*report);
            }

            if passed {
                let summary =
                    format!("browser_flow ({profile_label}) completed {completed}/{total} step(s)");
                if artifacts.is_empty() {
                    ProbeOutcome::Pass { summary }
                } else {
                    ProbeOutcome::PassWithArtifacts { summary, artifacts }
                }
            } else {
                let scrubbed_err = ctx.scrub(&err_msg);
                let first_line = scrubbed_err.lines().next().unwrap_or("flow step failed");
                ProbeOutcome::FailWithArtifacts {
                    summary: format!("browser_flow ({profile_label}): {first_line}"),
                    stderr: Some(truncate_str(&scrubbed_err, 1024)),
                    raw_stdout: detail_log,
                    raw_stderr: err_msg,
                    artifacts,
                }
            }
        }
    }
}

fn exec_tla(
    ctx: &ProbeContext<'_>,
    id: &str,
    spec: &str,
    config: &str,
    workers: u32,
    timeout: Duration,
) -> ProbeOutcome {
    let spec_rel = ctx.interpolate(spec, ctx.vars);
    let cfg_rel = ctx.interpolate(config, ctx.vars);
    let spec_path = match ensure_confined_path(ctx.workspace_root, Path::new(&spec_rel)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };
    let cfg_path = match ensure_confined_path(ctx.workspace_root, Path::new(&cfg_rel)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };
    if !spec_path.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("TLA+ spec `{spec_rel}` does not exist"),
            stderr: None,
        };
    }
    if !cfg_path.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("TLA+ config `{cfg_rel}` does not exist"),
            stderr: None,
        };
    }

    let jar = std::env::var("TLA2TOOLS")
        .ok()
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = std::path::PathBuf::from("/usr/local/share/java/tla2tools.jar");
            p.is_file().then_some(p)
        });

    let safe_id = sanitize_filename_token(id);
    let metadir = ctx.scratch_dir.join(format!("tlc-{safe_id}"));
    let (program, argv): (&str, Vec<String>) = if let Some(jar_path) =
        jar.filter(|_| which_binary("java").is_some())
    {
        (
            "java",
            vec![
                "-XX:+UseParallelGC".into(),
                "-cp".into(),
                jar_path.to_string_lossy().into_owned(),
                "tlc2.TLC".into(),
                "-workers".into(),
                workers.max(1).to_string(),
                "-cleanup".into(),
                "-metadir".into(),
                metadir.to_string_lossy().into_owned(),
                "-config".into(),
                cfg_path.to_string_lossy().into_owned(),
                spec_path.to_string_lossy().into_owned(),
            ],
        )
    } else if which_binary("tlc").is_some() {
        (
            "tlc",
            vec![
                "-workers".into(),
                workers.max(1).to_string(),
                "-cleanup".into(),
                "-metadir".into(),
                metadir.to_string_lossy().into_owned(),
                "-config".into(),
                cfg_path.to_string_lossy().into_owned(),
                spec_path.to_string_lossy().into_owned(),
            ],
        )
    } else {
        return ProbeOutcome::Blocked {
            reason: "TLA+ model checker (`java` + `tla2tools.jar`, or `tlc`) not installed".into(),
        };
    };

    let spec_dir = spec_path.parent().unwrap_or(ctx.workspace_root);
    match run_argv_bounded(
        program,
        &argv,
        spec_dir,
        ctx.vars,
        ctx.scratch_dir,
        id,
        timeout,
    ) {
        Err(e) => ProbeOutcome::Fail {
            summary: e,
            stderr: None,
        },
        Ok(out) => {
            if out.timed_out {
                return ProbeOutcome::FailWithRaw {
                    summary: format!("TLC timed out after {} ms", timeout.as_millis()),
                    stderr: Some(excerpt(&out.stderr, &out.stdout)),
                    raw_stdout: out.stdout,
                    raw_stderr: out.stderr,
                };
            }
            let combined = format!("{}\n{}", out.stdout, out.stderr);
            if out.exit_code == Some(0)
                && combined.contains("Model checking completed. No error has been found.")
            {
                ProbeOutcome::Pass {
                    summary: format!("TLC verified `{spec_rel}` with zero errors"),
                }
            } else {
                ProbeOutcome::FailWithRaw {
                    summary: format!("TLC failed on `{spec_rel}` (exit {:?})", out.exit_code),
                    stderr: Some(excerpt(&out.stderr, &out.stdout)),
                    raw_stdout: out.stdout,
                    raw_stderr: out.stderr,
                }
            }
        }
    }
}

fn which_binary(name: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let win_cand = dir.join(format!("{name}.{ext}"));
                if win_cand.is_file() {
                    return Some(win_cand);
                }
            }
        }
    }
    None
}

pub const EXCERPT_HEAD_CHARS: usize = 200;
pub const EXCERPT_TAIL_CHARS: usize = 1_200;

/// Strips ANSI terminal escape sequences (CSI `\x1b\[[0-9;?]*[ -/]*[@-~]`,
/// OSC `\x1b]...(\x07|\x1b\\)`, DCS/SOS/PM/APC strings, and standard 2-byte /
/// charset-designation ESC sequences) while preserving all non-escape UTF-8 text.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes.contains(&0x1B) {
        return input.to_string();
    }

    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut chunk_start = 0usize;

    while i < len {
        if bytes[i] != 0x1B {
            i += 1;
            continue;
        }

        // Flush preceding plain UTF-8 chunk (`i` is guaranteed to be a UTF-8 char boundary
        // because 0x1B is ASCII < 0x80 and every resume index below lands on a char boundary).
        if chunk_start < i {
            out.push_str(&input[chunk_start..i]);
        }

        i += 1; // consume ESC (0x1B)
        if i >= len {
            chunk_start = i;
            break;
        }

        match bytes[i] {
            // CSI: ESC '[' param(0x30..=0x3F)* intermediate(0x20..=0x2F)* final(0x40..=0x7E)
            b'[' => {
                i += 1;
                while i < len && (0x30..=0x3F).contains(&bytes[i]) {
                    i += 1;
                }
                while i < len && (0x20..=0x2F).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x40..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
            }
            // OSC: ESC ']' ... (BEL | ST)
            b']' => {
                i += 1;
                while i < len {
                    match bytes[i] {
                        0x07 => {
                            i += 1;
                            break;
                        }
                        0x1B if i + 1 < len && bytes[i + 1] == b'\\' => {
                            i += 2;
                            break;
                        }
                        // Guard against malformed/unterminated OSC swallowing subsequent log lines.
                        b'\n' => break,
                        _ => i += 1,
                    }
                }
            }
            // DCS ('P'), SOS ('X'), PM ('^'), APC ('_'): terminated by ST (`ESC \`)
            b'P' | b'X' | b'^' | b'_' => {
                i += 1;
                while i < len {
                    if bytes[i] == 0x1B && i + 1 < len && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    if bytes[i] == b'\n' {
                        break;
                    }
                    i += 1;
                }
            }
            // nF sequences (e.g. charset designation `ESC ( B`)
            0x20..=0x2F => {
                i += 1;
                while i < len && (0x20..=0x2F).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x30..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
            }
            // Standard 2-byte Fe/Fp/Fs ESC sequences (e.g. `ESC M`, `ESC c`, `ESC =`)
            0x30..=0x7E => {
                i += 1;
            }
            // Standalone/malformed ESC before control or UTF-8 byte: drop only ESC.
            _ => {}
        }

        chunk_start = i;
    }

    if chunk_start < len {
        out.push_str(&input[chunk_start..]);
    }
    out
}

/// Strips ANSI escapes and slices `input` to `head_chars` + omission marker +
/// `tail_chars` on UTF-8 char boundaries. Returns the ANSI-stripped text intact
/// when its character count is `<= head_chars + tail_chars`.
pub fn head_tail_excerpt(input: &str, head_chars: usize, tail_chars: usize) -> String {
    let clean = strip_ansi(input);
    let total_chars = clean.chars().count();
    let keep_limit = head_chars.saturating_add(tail_chars);
    if total_chars <= keep_limit {
        return clean;
    }

    let head_end_byte = if head_chars == 0 {
        0
    } else {
        clean
            .char_indices()
            .nth(head_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(clean.len())
    };
    let tail_start_byte = if tail_chars == 0 {
        clean.len()
    } else {
        clean
            .char_indices()
            .nth(total_chars - tail_chars)
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    };

    let omitted = total_chars - keep_limit;
    format!(
        "{}\n... [omitted {omitted} chars] ...\n{}",
        &clean[..head_end_byte],
        &clean[tail_start_byte..]
    )
}

fn excerpt(stderr: &str, stdout: &str) -> String {
    let err_clean = strip_ansi(stderr);
    let err_trimmed = err_clean.trim();
    let out_clean = strip_ansi(stdout);
    let out_trimmed = out_clean.trim();

    let combined: std::borrow::Cow<'_, str> = match (err_trimmed.is_empty(), out_trimmed.is_empty())
    {
        (true, true) => return String::new(),
        (false, true) => std::borrow::Cow::Borrowed(err_trimmed),
        (true, false) => std::borrow::Cow::Borrowed(out_trimmed),
        (false, false) => {
            // Keep stdout followed by stderr so both `cargo test`/`pytest`
            // (short progress/warnings on stderr + failure summary on stdout)
            // and compiler/runtime crashes (traceback on stderr) preserve
            // their high-signal tail inside the 1,200-char tail window.
            std::borrow::Cow::Owned(format!("[stdout]\n{out_trimmed}\n[stderr]\n{err_trimmed}"))
        }
    };

    head_tail_excerpt(&combined, EXCERPT_HEAD_CHARS, EXCERPT_TAIL_CHARS)
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::scratch_dir;

    #[test]
    fn strip_ansi_removes_csi_osc_and_charset_sequences_while_preserving_utf8() {
        let raw = concat!(
            "\x1b]0;测试标题\x07",
            "\x1b[1;31mFAILED\x1b[0m ",
            "\x1b]8;;file:///src/auth.rs\x1b\\src/auth.rs\x1b]8;;\x1b\\: ",
            "\x1b[38;5;196m断言失败\x1b[0m ",
            "\x1b[38;2;255;0;0m🚀\x1b[?25h\x1b[2K\x1b[0 q\x1b(B",
            "\x1b]8;;https://example.com\x07docs\x1b]8;;\x07"
        );
        assert_eq!(strip_ansi(raw), "FAILED src/auth.rs: 断言失败 🚀docs");

        // Plain text without ESC passes through identically.
        assert_eq!(strip_ansi("plain ascii + 中文"), "plain ascii + 中文");

        // Malformed / truncated sequences never panic and never swallow next lines or UTF-8.
        assert_eq!(strip_ansi("prefix\x1b[31你好"), "prefix你好");
        assert_eq!(
            strip_ansi("\x1b]0;unterminated\nAssertionError: boom\x1b"),
            "\nAssertionError: boom"
        );
        assert_eq!(strip_ansi("tail\x1b[31"), "tail");
    }

    #[test]
    fn excerpt_returns_input_intact_up_to_1400_chars_after_ansi_stripping() {
        let exact_1400 = "a".repeat(1_400);
        assert_eq!(excerpt(&exact_1400, ""), exact_1400);

        // Raw length > 1400 due to ANSI codes, but visible length <= 1400 -> intact.
        let colored_1350 = format!("\x1b[31m{}\x1b[0m", "x".repeat(1_350));
        assert_eq!(excerpt(&colored_1350, ""), "x".repeat(1_350));
        let colored_with_many_codes = "\x1b[32m.\x1b[0m".repeat(1_000);
        assert!(colored_with_many_codes.len() > 1_400);
        assert_eq!(excerpt(&colored_with_many_codes, ""), ".".repeat(1_000));

        // 1,401 chars -> omitted 1 chars with exact head(200) and tail(1200).
        let over_by_one = format!("{}M{}", "H".repeat(200), "T".repeat(1_200));
        let out = excerpt(&over_by_one, "");
        assert_eq!(
            out,
            format!(
                "{}\n... [omitted 1 chars] ...\n{}",
                "H".repeat(200),
                "T".repeat(1_200)
            )
        );
    }

    #[test]
    fn excerpt_preserves_head_and_final_assertion_error_on_10kb_log() {
        let header = "\x1b[1m============================= test session starts ==============================\x1b[0m\nplatform linux -- Python 3.12, pytest-8.3\n";
        let middle = "tests/test_ok.py::test_case_passing PASSED [ 50%]\n".repeat(200);
        let footer = concat!(
            "\x1b[31m=================================== FAILURES ===================================\x1b[0m\n",
            "_______________________________ test_login_token _______________________________\n",
            "E       AssertionError: expected status 200, got 401\n",
            "\x1b[1;31mFAILED tests/test_auth.py::test_login_token - AssertionError: expected status 200, got 401\x1b[0m\n",
            "1 failed, 200 passed in 2.41s\n"
        );
        let huge_log = format!("{header}{middle}{footer}");
        assert!(huge_log.len() > 10_000);

        let res = excerpt("", &huge_log);
        assert!(!res.contains('\x1b'), "ANSI codes must be stripped: {res}");
        assert!(
            res.starts_with("============================= test session starts"),
            "head must be preserved: {res}"
        );
        assert!(
            res.contains("\n... [omitted ") && res.contains(" chars] ...\n"),
            "omission marker missing: {res}"
        );
        assert!(
            res.contains("FAILED tests/test_auth.py::test_login_token - AssertionError: expected status 200, got 401"),
            "final assertion summary must be preserved: {res}"
        );
        assert!(
            res.ends_with("1 failed, 200 passed in 2.41s"),
            "final summary line must be preserved: {res}"
        );

        // `cargo test` pattern: short stderr compiler banner + 10KB stdout ending in failure.
        let cargo_stderr = "\x1b[32m   Compiling\x1b[0m demo v0.1.0\n    Finished `test` profile\n";
        let cargo_res = excerpt(cargo_stderr, &huge_log);
        assert!(!cargo_res.contains('\x1b'));
        assert!(
            cargo_res.contains("FAILED tests/test_auth.py::test_login_token"),
            "stdout failure must survive short stderr banner: {cargo_res}"
        );
        assert!(cargo_res.contains("Compiling demo v0.1.0"));
    }

    #[test]
    fn excerpt_handles_multibyte_utf8_boundaries_safely() {
        // Mix 2-byte, 3-byte, and 4-byte UTF-8 chars across 200 / 1200 char boundaries.
        let head_part = "é中🚀".repeat(66) + "AB"; // 200 chars
        let mid_part = "测试🎉".repeat(1_200); // 3,600 chars
        let tail_part = "错Ω🔥".repeat(400); // 1,200 chars
        let raw = format!("\x1b[33m{head_part}{mid_part}\x1b[31m{tail_part}\x1b[0m");

        let res = excerpt(&raw, "");
        assert!(!res.contains('\x1b'));
        assert_eq!(
            res,
            format!("{head_part}\n... [omitted 3600 chars] ...\n{tail_part}")
        );
    }

    #[test]
    fn execute_probe_command_failure_strips_ansi_and_preserves_tail_assertion() {
        let ws = scratch_dir("probe-excerpt-e2e");
        let scratch = ws.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let manifest = crate::harness::parse_manifest(
            r#"version = 1
[[probes]]
id = "pytest-sim"
kind = "command"
cmd = '''python3 -c 'import sys; print("\x1b[32mHEAD_MARKER\x1b[0m"); print("ok line\n" * 400); print("\x1b[31mFINAL_ASSERTION_ERROR: expected 42 got 0\x1b[0m"); sys.exit(1)' '''
timeout_ms = 10000
"#,
        )
        .expect("valid test manifest");

        let vars = BTreeMap::new();
        let mut services = BTreeMap::new();
        let skipped_services = BTreeSet::new();
        let mut cookie_jars = BTreeMap::new();
        let browser_profiles = BTreeMap::new();
        let mut ctx = ProbeContext {
            workspace_root: &ws,
            scratch_dir: &scratch,
            run_id: "test-run",
            vars: &vars,
            services: &mut services,
            skipped_services: &skipped_services,
            cookie_jars: &mut cookie_jars,
            browser_profiles: &browser_profiles,
            browser_pool: None,
            browser_reports: None,
            extra_secrets: None,
            contacted_non_loopback: None,
            default_timeout: Duration::from_secs(10),
        };

        let receipt = execute_probe(&manifest.probes[0], &mut ctx);
        assert!(!receipt.passed);
        let ex = receipt.stderr_excerpt.expect("stderr_excerpt present");
        assert!(!ex.contains('\x1b'), "ANSI escaped leaked: {ex}");
        assert!(ex.contains("HEAD_MARKER"), "head lost: {ex}");
        assert!(ex.contains("[omitted "), "omission marker missing: {ex}");
        assert!(
            ex.contains("FINAL_ASSERTION_ERROR: expected 42 got 0"),
            "tail assertion lost: {ex}"
        );
    }

    #[test]
    fn mutation_probe_parses_kill_rates_blocks_missing_tools_and_enforces_thresholds() {
        assert!((parse_mutation_kill_rate("Mutation score: 87.5%").unwrap() - 0.875).abs() < 1e-6);
        assert!((parse_mutation_kill_rate("kill_rate: 0.75").unwrap() - 0.75).abs() < 1e-6);
        assert!(
            (parse_mutation_kill_rate("10 mutants tested: 8 caught, 2 missed").unwrap() - 0.8)
                .abs()
                < 1e-6
        );
        assert!((parse_mutation_kill_rate("3 killed, 1 survived").unwrap() - 0.75).abs() < 1e-6);
        assert!((parse_mutation_kill_rate("9/10 caught").unwrap() - 0.9).abs() < 1e-6);
        assert!(
            (parse_mutation_kill_rate("All files | 91.25 | 100 |").unwrap() - 0.9125).abs() < 1e-6
        );

        let ws = scratch_dir("probe-mutation-e2e");
        let scratch = ws.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let manifest = crate::harness::parse_manifest(
            r#"version = 1
[[probes]]
id = "mut-pass"
kind = "mutation"
cmd = "printf '10 mutants tested: 9 caught, 1 missed\n'; exit 2"
min_kill_rate = 0.8

[[probes]]
id = "mut-fail"
kind = "mutation"
cmd = "printf '10 mutants tested: 5 caught, 5 missed\n'; exit 2"
min_kill_rate = 0.8
remediation = "Strengthen assertions for missed mutants."

[[probes]]
id = "mut-missing"
kind = "mutation"
cmd = "riff_nonexistent_mutation_tool_xyz --in-diff"
remediation = "Install cargo-mutants."
"#,
        )
        .unwrap();

        let vars = BTreeMap::new();
        let mut services = BTreeMap::new();
        let skipped_services = BTreeSet::new();
        let mut cookie_jars = BTreeMap::new();
        let browser_profiles = BTreeMap::new();
        let mut ctx = ProbeContext {
            workspace_root: &ws,
            scratch_dir: &scratch,
            run_id: "mut-run",
            vars: &vars,
            services: &mut services,
            skipped_services: &skipped_services,
            cookie_jars: &mut cookie_jars,
            browser_profiles: &browser_profiles,
            browser_pool: None,
            browser_reports: None,
            extra_secrets: None,
            contacted_non_loopback: None,
            default_timeout: Duration::from_secs(10),
        };

        let r_pass = execute_probe(&manifest.probes[0], &mut ctx);
        assert!(r_pass.passed, "{r_pass:?}");
        assert!(r_pass.summary.contains("90.0%"), "{r_pass:?}");
        assert!(r_pass.remediation.is_none());

        let r_fail = execute_probe(&manifest.probes[1], &mut ctx);
        assert!(!r_fail.passed && !r_fail.blocked, "{r_fail:?}");
        assert!(
            r_fail.summary.contains("50.0% < required 80.0%"),
            "{r_fail:?}"
        );
        assert_eq!(
            r_fail.remediation.as_deref(),
            Some("Strengthen assertions for missed mutants.")
        );

        let r_missing = execute_probe(&manifest.probes[2], &mut ctx);
        assert!(!r_missing.passed && r_missing.blocked, "{r_missing:?}");
        assert!(r_missing.summary.contains("unavailable"), "{r_missing:?}");
        assert_eq!(
            r_missing.remediation.as_deref(),
            Some("Install cargo-mutants.")
        );
    }

    #[test]
    fn max_duration_ms_budget_fails_slow_probe_and_attaches_remediation() {
        let ws = scratch_dir("probe-latency-budget");
        let scratch = ws.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();

        let manifest = crate::harness::parse_manifest(
            r#"version = 1
[[probes]]
id = "slow-unit"
kind = "command"
cmd = "sleep 0.08 && echo ok"
max_duration_ms = 20
remediation = "Profile slow-unit and remove blocking sleep."
"#,
        )
        .unwrap();

        let vars = BTreeMap::new();
        let mut services = BTreeMap::new();
        let skipped_services = BTreeSet::new();
        let mut cookie_jars = BTreeMap::new();
        let browser_profiles = BTreeMap::new();
        let mut ctx = ProbeContext {
            workspace_root: &ws,
            scratch_dir: &scratch,
            run_id: "lat-run",
            vars: &vars,
            services: &mut services,
            skipped_services: &skipped_services,
            cookie_jars: &mut cookie_jars,
            browser_profiles: &browser_profiles,
            browser_pool: None,
            browser_reports: None,
            extra_secrets: None,
            contacted_non_loopback: None,
            default_timeout: Duration::from_secs(10),
        };

        let receipt = execute_probe(&manifest.probes[0], &mut ctx);
        assert!(!receipt.passed, "{receipt:?}");
        assert!(receipt.latency_budget_exceeded, "{receipt:?}");
        assert_eq!(receipt.max_duration_ms, Some(20));
        assert!(
            receipt.summary.contains("latency budget exceeded"),
            "{receipt:?}"
        );
        assert_eq!(
            receipt.remediation.as_deref(),
            Some("Profile slow-unit and remove blocking sleep.")
        );
    }
}
