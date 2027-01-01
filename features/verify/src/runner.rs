//! End-to-end verification orchestrator (`riff verify [run]`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;

use riff_core::settings::VerifySettings;
use riff_core::state::{SessionId, unix_now};
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event, workspace_id, workspace_name};
use riff_core::workspace::{
    RiskTier, classify_risk_tier_with_diff, compute_digest, diff_against_base,
    ensure_no_symlink_components, resolve_workspace_root, scan_diff_for_test_weakening,
};

use crate::browser::coverage::run_route_coverage_check;
use crate::browser::{
    BrowserAuditReport, BrowserPool, BrowserProbeReport, BrowserProfileSpec,
    active_browser_settings, persist_browser_report, write_private_file_atomic,
};
use crate::contract::evaluate_contract;
use crate::evidence::{EvidenceReceipt, ProbeReceipt, Verdict, write_receipt};
use crate::gate::clear_gate_blocks_on_pass;
use crate::harness::{
    HarnessSource, ProbeSpec, ProbeTier, VERIFY_REL_PATH, VerifyManifest, is_loopback_host,
    parse_manifest, read_resolved_file, record_url_secret_components, resolve_harness_dir,
    resolve_verify_toml,
};
use crate::probe::{ProbeContext, execute_probe_with_raw_output};
use crate::process::{ManagedService, allocate_ephemeral_port, resolve_env_map_with_secrets};
use crate::scheduler::{
    ExecutionMode, ExecutionPlan, execute_phase1_waves, execute_phase2_waves_with,
    select_plan_with_options,
};
use crate::session_mutations::{
    read_session_telemetry_context, record_verify_outcome_in_session, resolve_telemetry_context,
};
use crate::trust::{TrustError, check_verify_trust};

#[derive(Debug, thiserror::Error)]
pub enum VerifyRunError {
    #[error("missing `.riff/verify.toml` in {0} (run `riff verify init` to create one)")]
    MissingHarness(String),
    #[error("{0}")]
    Trust(#[from] TrustError),
    #[error("{0}")]
    InvalidManifest(String),
    #[error("{0}")]
    Io(String),
}

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub probe_filter: Option<String>,
    pub session_override: Option<String>,
    pub host_override: Option<String>,
    pub model_override: Option<String>,
    pub force_full: bool,
    pub no_cache: bool,
    pub tier: Option<ProbeTier>,
    pub target_url: Option<String>,
    pub browser_mode_override: Option<riff_core::settings::BrowserMode>,
    pub cdp_url_override: Option<String>,
}

struct ScratchCleanup(std::path::PathBuf);

impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run_verification(cwd: &Path, opts: &RunOptions) -> Result<EvidenceReceipt, VerifyRunError> {
    let workspace_root = resolve_workspace_root(cwd);
    ensure_no_symlink_components(&workspace_root, Path::new(VERIFY_REL_PATH))
        .map_err(VerifyRunError::Io)?;
    let resolved_verify = resolve_verify_toml(&workspace_root)
        .ok_or_else(|| VerifyRunError::MissingHarness(workspace_root.display().to_string()))?;
    let verify_bytes = read_resolved_file(&workspace_root, VERIFY_REL_PATH, &resolved_verify)
        .map_err(VerifyRunError::Io)?;

    let harness_sha256 = check_verify_trust(&workspace_root, &verify_bytes)?;
    let verify_text = String::from_utf8(verify_bytes)
        .map_err(|e| VerifyRunError::InvalidManifest(format!("invalid UTF-8: {e}")))?;
    let manifest = parse_manifest(&verify_text).map_err(VerifyRunError::InvalidManifest)?;

    if let Some(ref only_id) = opts.probe_filter
        && !manifest.probes.iter().any(|p| p.id() == only_id)
    {
        return Err(VerifyRunError::InvalidManifest(format!(
            "unknown probe id `{only_id}` in `.riff/verify.toml`"
        )));
    }

    let pre_snap = compute_digest(&workspace_root).map_err(VerifyRunError::Io)?;
    let baseline_risk = classify_risk_tier_with_diff(&pre_snap.changed_paths, "");
    let mut cached_head_diff: Option<String> = None;
    let risk_tier = if !pre_snap.changed_paths.is_empty()
        && !matches!(
            baseline_risk,
            RiskTier::TrivialDocs | RiskTier::SecurityOrConcurrency
        ) {
        let mut risk_diff = if pre_snap.is_git {
            match diff_against_base(&workspace_root, "HEAD") {
                Ok((_, diff)) => {
                    cached_head_diff = Some(diff.clone());
                    diff
                }
                Err(_) => String::new(),
            }
        } else {
            String::new()
        };
        if !pre_snap.untracked_paths.is_empty() {
            crate::review::append_untracked_synthetic_diffs(
                &workspace_root,
                &pre_snap.untracked_paths,
                &mut risk_diff,
            );
        }
        if risk_diff.is_empty() {
            baseline_risk
        } else {
            classify_risk_tier_with_diff(&pre_snap.changed_paths, &risk_diff)
        }
    } else {
        baseline_risk
    };

    let run_id = format!(
        "{}-{}",
        Utc::now().format("%Y%m%dT%H%M%SZ"),
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let scratch_rel = Path::new(".riff/tmp").join(&run_id);
    let scratch_dir =
        ensure_no_symlink_components(&workspace_root, &scratch_rel).map_err(VerifyRunError::Io)?;
    std::fs::create_dir_all(&scratch_dir)
        .map_err(|e| VerifyRunError::Io(format!("cannot create {}: {e}", scratch_dir.display())))?;
    let _cleanup = ScratchCleanup(scratch_dir.clone());

    let default_timeout_secs = manifest.timeout_secs.unwrap_or_else(|| {
        riff_core::runtime::config()
            .and_then(|c| c.verify.as_ref().map(|v| v.default_timeout_secs()))
            .unwrap_or(120)
    });
    let default_timeout = Duration::from_secs(default_timeout_secs);

    let max_parallel = manifest
        .max_parallel_probes
        .or_else(|| {
            riff_core::runtime::config()
                .and_then(|c| c.verify.as_ref().map(|v| v.max_parallel_probes()))
        })
        .unwrap_or_else(|| VerifySettings::default().max_parallel_probes())
        .clamp(1, 4);

    let mut base_vars = BTreeMap::new();
    base_vars.insert("RIFF_VERIFY_RUN".into(), "1".into());
    base_vars.insert(
        "RIFF_VERIFY_SCRATCH".into(),
        scratch_dir.to_string_lossy().into_owned(),
    );
    base_vars.insert(
        "RIFF_WORKSPACE_ROOT".into(),
        workspace_root.to_string_lossy().into_owned(),
    );
    let resolved_harness_dir = resolve_harness_dir(&resolved_verify);
    if let Some(ref harness_dir) = resolved_harness_dir {
        base_vars.insert(
            "RIFF_HARNESS_DIR".into(),
            harness_dir.to_string_lossy().into_owned(),
        );
    }
    let shared_secrets: Mutex<Vec<String>> = Mutex::new(Vec::new());
    if let Some(ref target) = opts.target_url {
        let trimmed = target.trim();
        if !trimmed.is_empty() {
            {
                let mut guard = shared_secrets.lock().unwrap_or_else(|e| e.into_inner());
                record_url_secret_components(trimmed, &mut guard);
            }
            base_vars.insert("RIFF_TARGET_URL".into(), trimmed.to_string());
        }
    }

    // Determine skipped services BEFORE scheduling so transitive `auto_port_var`
    // helper services (e.g. a local DB only used by a skipped app) are excluded.
    let skipped_services: BTreeSet<String> = manifest
        .services
        .iter()
        .filter(|svc| {
            svc.skip_if_env_set.as_deref().is_some_and(|env_name| {
                let k = env_name.trim();
                base_vars.get(k).is_some_and(|v| !v.trim().is_empty())
                    || std::env::var(k).is_ok_and(|v| !v.trim().is_empty())
            })
        })
        .map(|svc| svc.name.clone())
        .collect();

    let target_from_cli = opts
        .target_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let target_from_env = std::env::var("RIFF_TARGET_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let target_url_active = target_from_cli.is_some() || target_from_env.is_some();
    let target_url_hint: Option<String> = if let Some(cli_url) = target_from_cli {
        // M5: Persist credential-free origin+path hint for accurate CLI repro commands.
        Some(sanitize_target_url_hint(cli_url))
    } else if target_from_env.is_some() {
        Some("$RIFF_TARGET_URL".into())
    } else {
        None
    };
    let external_target = target_url_active || !skipped_services.is_empty();
    let contacted_non_loopback_flag = AtomicBool::new(false);

    let plan = select_plan_with_options(
        &manifest,
        &pre_snap.changed_paths,
        opts.probe_filter.as_deref(),
        opts.force_full,
        opts.tier,
        &skipped_services,
    );
    if opts.tier == Some(ProbeTier::Fast) && plan.selected_indices.is_empty() {
        return Err(VerifyRunError::InvalidManifest(format!(
            "no `tier = \"fast\"` probes are declared in `.riff/verify.toml` (all {} probe(s) have `tier = \"full\"`); run `riff verify run --tier full` or mark fast probes with `tier = \"fast\"`",
            manifest.probes.len()
        )));
    }

    // Native host heavy-job slot pool (`$RIFF_HOME/state/heavy-job.lock` +
    // `heavy-job-slot-<n>.lock` when `verify.heavySlots > 1`) when any selected
    // probe is marked `heavy = true` or `RIFF_HEAVY_LOCK=1`.
    let any_selected_heavy = plan
        .selected_indices
        .iter()
        .any(|&idx| manifest.probes[idx].heavy());
    let env_heavy_lock = std::env::var("RIFF_HEAVY_LOCK")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    let _heavy_lock = if any_selected_heavy || env_heavy_lock {
        let heavy_slots = riff_core::runtime::config()
            .and_then(|c| c.verify.as_ref().map(|v| v.heavy_slots()))
            .unwrap_or_else(|| VerifySettings::default().heavy_slots());
        match riff_core::state::HeavyJobLock::acquire_slot(heavy_slots, |lock_path| {
            eprintln!(
                "riff verify: waiting for host heavy-job lock ({} slot(s), {})...",
                heavy_slots,
                lock_path.display()
            );
        }) {
            Ok(guard) => Some(guard),
            Err(e) => {
                return Err(VerifyRunError::Io(format!(
                    "cannot acquire host heavy-job lock: {e}"
                )));
            }
        }
    } else {
        None
    };

    if let Some(min_gb) = manifest.min_free_mem_gb
        && min_gb > 0
    {
        let max_wait = Duration::from_secs(30);
        let outcome = riff_core::state::wait_for_free_memory(
            min_gb,
            max_wait,
            |avail_gb, req_gb| {
                eprintln!(
                    "riff verify: available memory ({avail_gb} GiB) is below min_free_mem_gb ({req_gb} GiB); waiting up to {}s before launching...",
                    max_wait.as_secs()
                );
            },
        );
        if let riff_core::state::MemoryCheckOutcome::BelowThresholdProceeded {
            waited_ms,
            available_gb,
        } = outcome
        {
            eprintln!(
                "riff verify: warning: proceeding with {available_gb} GiB available (< {min_gb} GiB) after {}s wait",
                waited_ms / 1000
            );
        }
    }

    let required_service_set: BTreeSet<&str> =
        plan.required_services.iter().map(String::as_str).collect();

    // Snapshot `base_vars` BEFORE injecting random ephemeral `auto_port_var`
    // bindings so Phase 1 cached probes (which never depend on managed service
    // ports) compute stable env fingerprints even when services are declared.
    let cache_base_vars = base_vars.clone();

    // Allocate collision-free ephemeral loopback ports only for required,
    // non-skipped services so static-only and external-target runs pay zero port overhead.
    for svc in &manifest.services {
        if required_service_set.contains(svc.name.as_str())
            && !skipped_services.contains(svc.name.as_str())
            && let Some(ref port_var) = svc.auto_port_var
        {
            let port = allocate_ephemeral_port()
                .map_err(|e| VerifyRunError::Io(format!("cannot allocate loopback port: {e}")))?;
            base_vars.insert(port_var.clone(), port.to_string());
        }
    }
    let vars = {
        let mut guard = shared_secrets.lock().unwrap_or_else(|e| e.into_inner());
        resolve_env_map_with_secrets(&base_vars, &manifest.env, &mut guard)
    };

    let start = Instant::now();
    let ProbeRunOutput {
        mut probe_receipts,
        mut raw_probe_outputs,
        service_logs_tail,
        startup_failure,
        browser_reports,
        browser_backend,
        browser_version,
        cache_hits,
    } = execute_plan(
        &manifest,
        &plan,
        &skipped_services,
        &workspace_root,
        &scratch_dir,
        &run_id,
        &pre_snap.digest,
        &cache_base_vars,
        resolved_harness_dir.as_deref(),
        opts.no_cache,
        &vars,
        &shared_secrets,
        &contacted_non_loopback_flag,
        default_timeout,
        max_parallel,
        opts.browser_mode_override,
        opts.cdp_url_override.as_deref(),
    );

    if let Some((svc_name, err_msg)) = startup_failure {
        probe_receipts.insert(
            0,
            ProbeReceipt {
                id: format!("service:{svc_name}"),
                kind: "service_startup".into(),
                passed: false,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms: start.elapsed().as_millis() as u64,
                summary: err_msg,
                stderr_excerpt: service_logs_tail.get(&svc_name).cloned(),
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            },
        );
    }

    // Run mechanical `[route_coverage]` guard on full/audit runs (or when configured fast/always_run).
    let mut route_coverage_report = None;
    let mut skipped_route_coverage = false;
    if opts.probe_filter.is_none()
        && let Some(ref cov_spec) = manifest.route_coverage
    {
        let should_run_cov = if opts.tier == Some(ProbeTier::Fast) {
            cov_spec.always_run == Some(true) || cov_spec.effective_tier() == ProbeTier::Fast
        } else {
            opts.force_full
                || opts.tier == Some(ProbeTier::Full)
                || !plan.is_incremental()
                || cov_spec.always_run == Some(true)
                || cov_spec.effective_tier() == ProbeTier::Fast
        };
        if !should_run_cov {
            skipped_route_coverage = true;
        } else {
            let cov_start = Instant::now();
            let cov_pre_snap = compute_digest(&workspace_root).map_err(VerifyRunError::Io)?;
            let mut cov_secrets = Vec::new();
            let cov_res = run_route_coverage_check(
                cov_spec,
                &browser_reports,
                &workspace_root,
                &scratch_dir,
                &vars,
                &mut cov_secrets,
                default_timeout,
            );
            let cov_post_snap = compute_digest(&workspace_root).map_err(VerifyRunError::Io)?;
            if !cov_secrets.is_empty() {
                let mut guard = shared_secrets.lock().unwrap_or_else(|e| e.into_inner());
                for s in cov_secrets {
                    if !guard.contains(&s) {
                        guard.push(s);
                    }
                }
            }
            let cov_res = if cov_pre_snap.digest != cov_post_snap.digest {
                Err("route_coverage discovery_cmd mutated workspace files during verification; discovery commands must be strictly read-only".into())
            } else {
                cov_res
            };
            match cov_res {
                Ok(cov_rep) => {
                    let dur = cov_start.elapsed().as_millis() as u64;
                    if cov_rep.uncovered_routes.is_empty() {
                        probe_receipts.push(ProbeReceipt {
                            id: "route_coverage".into(),
                            kind: "route_coverage".into(),
                            passed: true,
                            blocked: false,
                            skipped: false,
                            skip_reason: None,
                            duration_ms: dur,
                            summary: format!(
                                "route_coverage: {}/{} discovered routes covered ({} ignored)",
                                cov_rep.covered_count,
                                cov_rep.discovered_count,
                                cov_rep.ignored_count
                            ),
                            stderr_excerpt: None,
                            artifacts: Vec::new(),
                            remediation: None,
                            max_duration_ms: None,
                            latency_budget_exceeded: false,
                        });
                    } else {
                        let missing = cov_rep.uncovered_routes.join(", ");
                        let detail = format!(
                            "uncovered routes ({}): {}\nAdd them to a `browser_sweep`/`browser_flow` probe or `[route_coverage].ignore_routes`.",
                            cov_rep.uncovered_routes.len(),
                            missing
                        );
                        raw_probe_outputs
                            .insert("route_coverage".into(), (String::new(), detail.clone()));
                        probe_receipts.push(ProbeReceipt {
                            id: "route_coverage".into(),
                            kind: "route_coverage".into(),
                            passed: false,
                            blocked: false,
                            skipped: false,
                            skip_reason: None,
                            duration_ms: dur,
                            summary: format!(
                                "route_coverage: {} uncovered route(s): {}",
                                cov_rep.uncovered_routes.len(),
                                missing
                            ),
                            stderr_excerpt: Some(detail),
                            artifacts: Vec::new(),
                            remediation: None,
                            max_duration_ms: None,
                            latency_budget_exceeded: false,
                        });
                    }
                    route_coverage_report = Some(cov_rep);
                }
                Err(e) => {
                    raw_probe_outputs.insert("route_coverage".into(), (String::new(), e.clone()));
                    probe_receipts.push(ProbeReceipt {
                        id: "route_coverage".into(),
                        kind: "route_coverage".into(),
                        passed: false,
                        blocked: false,
                        skipped: false,
                        skip_reason: None,
                        duration_ms: cov_start.elapsed().as_millis() as u64,
                        summary: e.clone(),
                        stderr_excerpt: Some(e),
                        artifacts: Vec::new(),
                        remediation: None,
                        max_duration_ms: None,
                        latency_budget_exceeded: false,
                    });
                }
            }
        }
    }

    let extra_secrets = shared_secrets
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());

    // H6: Also mark `external_target = true` whenever ANY executed browser probe
    // (including `browser_dom`, `browser_sweep`, `browser_flow`, and profile login URLs)
    // contacted a non-loopback host directly so remote audits never overwrite `latest.json`.
    let contacted_non_loopback = contacted_non_loopback_flag.load(Ordering::SeqCst)
        || browser_reports.iter().any(|rep| {
            rep.routes
                .iter()
                .flat_map(|r| std::iter::once(r.url.as_str()).chain(r.landed_url.as_deref()))
                .chain(rep.visited_urls.iter().map(String::as_str))
                .any(|u| {
                    url::Url::parse(u)
                        .ok()
                        .and_then(|parsed| parsed.host_str().map(|h| !is_loopback_host(h)))
                        .unwrap_or(false)
                })
        });
    let external_target = external_target || contacted_non_loopback;

    // C3: Scrub service logs on a 16 KiB tail BEFORE clamping to 4 KiB so secrets
    // straddling the 4 KiB window boundary never leak partial suffixes.
    let mut service_logs_tail: BTreeMap<String, String> = service_logs_tail
        .into_iter()
        .map(|(k, raw)| {
            let scrubbed = crate::browser::scrub_text(&raw, &extra_secrets);
            (k, tail_utf8_max_bytes(&scrubbed, 4096))
        })
        .collect();

    // Persist structured browser audit report when any browser probe or route coverage check ran.
    let audit_report = BrowserAuditReport {
        run_id: run_id.clone(),
        browser_backend: browser_backend.clone(),
        browser_version,
        probes: browser_reports,
        route_coverage: route_coverage_report,
    };
    if !audit_report.is_empty() {
        persist_browser_report(&workspace_root, &audit_report, &extra_secrets)
            .map_err(|e| VerifyRunError::Io(format!("cannot write browser report: {e}")))?;
    }

    // Compute post-run workspace snapshot (after services stop & flush, ignoring .riff/tmp and .riff/evidence).
    let post_snap = compute_digest(&workspace_root).map_err(VerifyRunError::Io)?;

    let any_failed = probe_receipts
        .iter()
        .any(|p| !p.skipped && !p.passed && !p.blocked);
    let any_blocked = probe_receipts.iter().any(|p| !p.skipped && p.blocked);
    let any_executed = probe_receipts.iter().any(|p| !p.skipped);
    let all_probes_passed = any_executed && !any_failed && !any_blocked;

    let is_tier_fast = opts.tier == Some(ProbeTier::Fast);
    let is_full_suite = opts.probe_filter.is_none();
    let is_delivery_run = is_full_suite && !is_tier_fast && !external_target;

    // Draft receipt used for contract evaluation so criteria -> probe checks can inspect this run's probes.
    // Precedence: FAIL beats BLOCKED (a real test/probe failure must never be masked as BLOCKED).
    let mut receipt = EvidenceReceipt {
        schema_version: 1,
        run_id: run_id.clone(),
        timestamp_utc: Utc::now().to_rfc3339(),
        timestamp_unix: unix_now(),
        workspace_root: workspace_root.display().to_string(),
        git_head: post_snap.git_head.clone(),
        git_tree: post_snap.git_tree.clone(),
        workspace_digest: post_snap.digest.clone(),
        harness_sha256,
        contract_sha256: None,
        risk_tier,
        verdict: if any_failed || !any_executed {
            Verdict::Fail
        } else if any_blocked {
            Verdict::Blocked
        } else if all_probes_passed {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
        incremental: plan.is_incremental() || skipped_route_coverage || is_tier_fast,
        tier: opts.tier,
        external_target,
        target_url_hint,
        skipped_services: skipped_services.iter().cloned().collect(),
        duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        probes: probe_receipts,
        service_logs_tail: BTreeMap::new(),
        weakening_findings: Vec::new(),
        contract_violations: Vec::new(),
        unmet_criteria: Vec::new(),
    };

    // Evaluate `.riff/contract.toml` (when present/locked) or zero-config diff anti-weakening.
    // On purely tool-blocked runs (zero failed probes), evaluate boundaries & anti-weakening
    // without letting "verdict is BLOCKED (must be PASS)" downgrade Verdict::Blocked to Fail.
    let require_criteria = is_full_suite && receipt.verdict != Verdict::Blocked;
    let contract_report = evaluate_contract(&post_snap, Some(&receipt), require_criteria);
    let contract_source = contract_report.contract_source;
    if contract_report.present {
        receipt.contract_sha256 = contract_report.locked_sha256;
        receipt.weakening_findings = contract_report.weakening_findings;
        if !contract_report.passed {
            receipt.contract_violations = contract_report.violations;
            receipt.unmet_criteria = contract_report.unmet_criteria;
            receipt.verdict = Verdict::Fail;
        }
    } else if post_snap.is_git {
        let diff_text = if post_snap.digest == pre_snap.digest {
            cached_head_diff.take().or_else(|| {
                diff_against_base(&workspace_root, "HEAD")
                    .ok()
                    .map(|(_, d)| d)
            })
        } else {
            diff_against_base(&workspace_root, "HEAD")
                .ok()
                .map(|(_, d)| d)
        };
        if let Some(diff_text) = diff_text {
            let weakening = scan_diff_for_test_weakening(&diff_text);
            if !weakening.is_empty() {
                let mut has_blocking_skip = false;
                for w in &weakening {
                    if w.kind != "assertion_reduction" {
                        has_blocking_skip = true;
                        receipt.contract_violations.push(format!(
                            "anti-weakening violation in `{}`: {}",
                            w.file, w.detail
                        ));
                    }
                }
                receipt.weakening_findings = weakening;
                if has_blocking_skip {
                    receipt.verdict = Verdict::Fail;
                }
            }
        }
    }

    if receipt.verdict != Verdict::Pass {
        receipt.service_logs_tail.append(&mut service_logs_tail);
    }

    // Always redact before both disk persistence AND returning to CLI stdout / MCP responses.
    let receipt = receipt.redacted_with_secrets(&extra_secrets);

    // Persist per-probe untruncated raw logs under `.riff/evidence/runs/<run_id>/probes/<sanitized_id>.log`
    // for probes that failed, blocked, or produced non-empty output so `build_failure_packet`
    // and `render_cli_summary` immediately discover `log_path`.
    persist_probe_logs(
        &workspace_root,
        &receipt,
        &raw_probe_outputs,
        &extra_secrets,
    );

    // Persist receipt:
    // - Partial `--probe` runs, explicit `--tier fast` inner-loop runs, AND
    //   external-target runs (`--target-url`, `RIFF_TARGET_URL`, or skipped
    //   local services) write ONLY under `runs/<run_id>/receipt.json` so none
    //   of them can overwrite `latest.json` or clear local delivery gates.
    if is_delivery_run {
        write_receipt(&workspace_root, &receipt)
            .map_err(|e| VerifyRunError::Io(format!("cannot write receipt: {e}")))?;
        if receipt.verdict == Verdict::Pass {
            let sid = SessionId::resolve(
                opts.session_override.as_deref(),
                &workspace_root,
                std::time::SystemTime::now(),
            );
            clear_gate_blocks_on_pass(&sid, &workspace_root);
        }
    } else {
        let bytes =
            serde_json::to_vec_pretty(&receipt).map_err(|e| VerifyRunError::Io(e.to_string()))?;
        let run_rel = Path::new(crate::evidence::EVIDENCE_DIR_REL)
            .join("runs")
            .join(&receipt.run_id)
            .join("receipt.json");
        let run_path =
            ensure_no_symlink_components(&workspace_root, &run_rel).map_err(VerifyRunError::Io)?;
        if let Some(parent) = run_path.parent() {
            riff_core::home::ensure_private_dir(parent).map_err(|e| {
                VerifyRunError::Io(format!("cannot create {}: {e}", parent.display()))
            })?;
        }
        write_private_file_atomic(&run_path, &bytes)
            .map_err(|e| VerifyRunError::Io(format!("cannot write run receipt: {e}")))?;
    }

    // Record local privacy-safe telemetry.
    let mut tags = vec![format!("risk:{}", risk_tier.as_str())];
    if resolved_verify.source != HarnessSource::Local {
        tags.push(format!(
            "harness_source:{}",
            resolved_verify.source.as_str()
        ));
    }
    if let Some(src) = contract_source
        && src != HarnessSource::Local
    {
        tags.push(format!("contract_source:{}", src.as_str()));
    }
    if let Some(ref backend) = browser_backend {
        tags.push(format!("browser:{backend}"));
    }
    if !is_full_suite {
        tags.push("partial_probe_run".into());
    }
    if external_target {
        tags.push("external_target".into());
    }
    if receipt.incremental {
        tags.push("incremental:true".into());
        tags.push(format!("skipped:{}", receipt.skipped_count()));
    }
    if cache_hits > 0 {
        tags.push(format!("cache_hits:{cache_hits}"));
    }
    if let Some(tier) = receipt.tier {
        tags.push(format!("tier:{}", tier.as_str()));
    }
    if !receipt.weakening_findings.is_empty() {
        tags.push("test_weakening".into());
    }
    if !receipt.contract_violations.is_empty() {
        tags.push("contract_violation".into());
    }
    if !receipt.unmet_criteria.is_empty() {
        tags.push("criteria_unmet".into());
    }
    let failed_items: Vec<String> = receipt
        .probes
        .iter()
        .filter(|p| !p.skipped && !p.passed)
        .map(|p| p.id.clone())
        .collect();

    let sess_ctx = resolve_telemetry_context(
        opts.host_override.as_deref(),
        opts.model_override.as_deref(),
        read_session_telemetry_context(&workspace_root, opts.session_override.as_deref()),
    );
    let passed = receipt.verdict == Verdict::Pass;
    let weakening_detected = !receipt.weakening_findings.is_empty();
    record_verify_outcome_in_session(
        &workspace_root,
        opts.session_override.as_deref(),
        passed,
        &failed_items,
        weakening_detected,
    );

    record_event(TelemetryEvent {
        timestamp_unix: receipt.timestamp_unix,
        kind: EventKind::VerifyRun,
        workspace_hash: workspace_id(&workspace_root),
        workspace_name: workspace_name(&workspace_root),
        workspace_digest: Some(receipt.workspace_digest.clone()),
        session_id: opts.session_override.clone(),
        turn_id: sess_ctx.turn_id,
        host: sess_ctx.host,
        model: sess_ctx.model,
        verdict: receipt.verdict.as_str().to_string(),
        skills: sess_ctx.skills,
        failed_items,
        tags,
        duration_ms: Some(receipt.duration_ms),
        note: None,
        ..Default::default()
    });

    Ok(receipt)
}

struct ProbeRunOutput {
    probe_receipts: Vec<ProbeReceipt>,
    raw_probe_outputs: BTreeMap<String, (String, String)>,
    service_logs_tail: BTreeMap<String, String>,
    startup_failure: Option<(String, String)>,
    browser_reports: Vec<BrowserProbeReport>,
    browser_backend: Option<String>,
    browser_version: Option<String>,
    cache_hits: usize,
}

fn collect_probe_outputs(
    entries: BTreeMap<usize, (ProbeReceipt, Option<(String, String)>)>,
) -> (Vec<ProbeReceipt>, BTreeMap<String, (String, String)>) {
    let mut receipts = Vec::with_capacity(entries.len());
    let mut raw_outputs = BTreeMap::new();
    for (_, (receipt, raw)) in entries {
        if let Some(streams) = raw {
            raw_outputs.insert(receipt.id.clone(), streams);
        }
        receipts.push(receipt);
    }
    (receipts, raw_outputs)
}

#[allow(clippy::too_many_arguments)]
fn execute_plan(
    manifest: &VerifyManifest,
    plan: &ExecutionPlan,
    skipped_services: &BTreeSet<String>,
    workspace_root: &Path,
    scratch_dir: &Path,
    run_id: &str,
    workspace_digest: &str,
    cache_base_vars: &BTreeMap<String, String>,
    harness_dir: Option<&Path>,
    no_cache: bool,
    vars: &BTreeMap<String, String>,
    shared_secrets: &Mutex<Vec<String>>,
    contacted_non_loopback: &AtomicBool,
    default_timeout: Duration,
    max_parallel: usize,
    browser_mode_override: Option<riff_core::settings::BrowserMode>,
    cdp_url_override: Option<&str>,
) -> ProbeRunOutput {
    let browser_profiles: BTreeMap<String, BrowserProfileSpec> = manifest
        .browser_profiles
        .iter()
        .map(|p| (p.name.clone(), p.clone()))
        .collect();

    // Phase 1 (`StaticParallel`): run stateless probes in bounded parallel
    // topological waves BEFORE starting any services.
    let cache_hits = AtomicUsize::new(0);
    let mut receipts_by_idx = execute_phase1_waves(&plan.phase1_waves, max_parallel, |idx| {
        let probe = &manifest.probes[idx];
        let cache_key = if !no_cache && probe.cache_enabled() {
            serde_json::to_string(probe).ok().and_then(|spec_json| {
                let env_fp = crate::cache::build_env_fingerprint(
                    probe,
                    &manifest.env,
                    cache_base_vars,
                    harness_dir,
                );
                crate::cache::probe_cache_key(
                    workspace_root,
                    &spec_json,
                    probe.cache_inputs(),
                    workspace_digest,
                    &env_fp,
                )
                .ok()
            })
        } else {
            None
        };

        if let Some(ref key) = cache_key
            && let Some(hit) = crate::cache::lookup(workspace_root, probe.id(), key)
        {
            cache_hits.fetch_add(1, Ordering::Relaxed);
            let summary = if hit.summary.starts_with("[cached] ") {
                hit.summary
            } else {
                format!("[cached] {}", hit.summary)
            };
            return (
                ProbeReceipt {
                    id: probe.id().to_string(),
                    kind: probe.kind_name().to_string(),
                    passed: true,
                    blocked: false,
                    skipped: false,
                    skip_reason: None,
                    duration_ms: 0,
                    summary,
                    stderr_excerpt: None,
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: probe.max_duration_ms(),
                    latency_budget_exceeded: false,
                },
                None,
            );
        }

        let mut empty_services = BTreeMap::new();
        let mut empty_cookie_jars = BTreeMap::new();
        let mut ctx = ProbeContext {
            workspace_root,
            scratch_dir,
            run_id,
            vars,
            services: &mut empty_services,
            skipped_services,
            cookie_jars: &mut empty_cookie_jars,
            browser_profiles: &browser_profiles,
            browser_pool: None,
            browser_reports: None,
            extra_secrets: Some(shared_secrets),
            contacted_non_loopback: Some(contacted_non_loopback),
            default_timeout,
        };
        let (receipt, raw) = execute_probe_with_raw_output(probe, &mut ctx);
        if let Some(ref key) = cache_key
            && receipt.passed
            && !receipt.blocked
            && !receipt.skipped
        {
            let secrets_snapshot = shared_secrets
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let _ = crate::cache::store(workspace_root, key, &receipt, &secrets_snapshot);
        }
        (receipt, raw)
    });
    let phase1_cache_hits = cache_hits.into_inner();

    // Record skipped probes at their exact manifest positions.
    // Probes skipped by explicit `--tier fast` are recorded with `passed = false`
    // so they can never satisfy required contract criteria.
    if !plan.skipped.is_empty() {
        let skipped_counts_as_passed = plan.mode != ExecutionMode::TierFast;
        let id_to_idx: BTreeMap<&str, usize> = manifest
            .probes
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id(), i))
            .collect();
        for skipped in &plan.skipped {
            if let Some(&idx) = id_to_idx.get(skipped.id.as_str()) {
                receipts_by_idx.insert(
                    idx,
                    (
                        ProbeReceipt {
                            id: skipped.id.clone(),
                            kind: skipped.kind.clone(),
                            passed: skipped_counts_as_passed,
                            blocked: false,
                            skipped: true,
                            skip_reason: Some(skipped.reason.clone()),
                            duration_ms: 0,
                            summary: format!("skipped: {}", skipped.reason),
                            stderr_excerpt: None,
                            artifacts: Vec::new(),
                            remediation: None,
                            max_duration_ms: None,
                            latency_budget_exceeded: false,
                        },
                        None,
                    ),
                );
            }
        }
    }

    // Phase 2 (`ServiceOrdered`): start ONLY required non-skipped services,
    // then run stateful/service-bound/browser probes on a single shared BrowserPool.
    let mut services: BTreeMap<String, ManagedService> = BTreeMap::new();
    if !plan.required_services.is_empty() {
        let required_set: BTreeSet<&str> =
            plan.required_services.iter().map(String::as_str).collect();
        for svc_spec in &manifest.services {
            if !required_set.contains(svc_spec.name.as_str())
                || skipped_services.contains(svc_spec.name.as_str())
            {
                continue;
            }
            let mut svc = match ManagedService::new(
                svc_spec.clone(),
                workspace_root.to_path_buf(),
                vars.clone(),
                scratch_dir,
            ) {
                Ok(s) => s,
                Err(e) => {
                    let tails = collect_service_tails(&mut services);
                    let (probe_receipts, raw_probe_outputs) =
                        collect_probe_outputs(receipts_by_idx);
                    return ProbeRunOutput {
                        probe_receipts,
                        raw_probe_outputs,
                        service_logs_tail: tails,
                        startup_failure: Some((svc_spec.name.clone(), e.to_string())),
                        browser_reports: Vec::new(),
                        browser_backend: None,
                        browser_version: None,
                        cache_hits: phase1_cache_hits,
                    };
                }
            };
            let mut svc_secrets = Vec::new();
            let start_res = svc.start_with_secrets(&mut svc_secrets);
            if !svc_secrets.is_empty() {
                let mut guard = shared_secrets.lock().unwrap_or_else(|e| e.into_inner());
                for s in svc_secrets {
                    if !guard.contains(&s) {
                        guard.push(s);
                    }
                }
            }
            if let Err(err) = start_res {
                let mut tails = collect_service_tails(&mut services);
                let this_tail = svc.log_tail(16_384);
                if !this_tail.is_empty() {
                    tails.insert(svc_spec.name.clone(), this_tail);
                }
                let (probe_receipts, raw_probe_outputs) = collect_probe_outputs(receipts_by_idx);
                return ProbeRunOutput {
                    probe_receipts,
                    raw_probe_outputs,
                    service_logs_tail: tails,
                    startup_failure: Some((svc_spec.name.clone(), err)),
                    browser_reports: Vec::new(),
                    browser_backend: None,
                    browser_version: None,
                    cache_hits: phase1_cache_hits,
                };
            }
            services.insert(svc_spec.name.clone(), svc);
        }
    }

    let cookie_jars: Mutex<BTreeMap<String, BTreeMap<String, String>>> =
        Mutex::new(BTreeMap::new());
    let mut browser_settings = active_browser_settings();
    if let Some(mode) = browser_mode_override {
        browser_settings.mode = Some(mode);
    }
    let explicit_cdp = match cdp_url_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(url) => {
            browser_settings.headed_cdp_url = Some(url.to_string());
            true
        }
        None => false,
    };
    let browser_state: Mutex<(BrowserPool, Vec<BrowserProbeReport>)> = Mutex::new((
        BrowserPool::new(scratch_dir.to_path_buf(), browser_settings)
            .with_explicit_cdp_required(explicit_cdp),
        Vec::new(),
    ));

    let phase2_results = execute_phase2_waves_with(
        &plan.phase2_waves,
        max_parallel,
        // Single-probe exclusive/stateful barrier wave (or `max_parallel == 1`):
        // retains full `&mut` access to `services`, `cookie_jars`, `browser_pool`,
        // and `browser_reports`.
        |idx| {
            let mut jars_guard = cookie_jars.lock().unwrap_or_else(|e| e.into_inner());
            let mut browser_guard = browser_state.lock().unwrap_or_else(|e| e.into_inner());
            let (ref mut pool, ref mut reports) = *browser_guard;
            let mut ctx = ProbeContext {
                workspace_root,
                scratch_dir,
                run_id,
                vars,
                services: &mut services,
                skipped_services,
                cookie_jars: &mut jars_guard,
                browser_profiles: &browser_profiles,
                browser_pool: Some(pool),
                browser_reports: Some(reports),
                extra_secrets: Some(shared_secrets),
                contacted_non_loopback: Some(contacted_non_loopback),
                default_timeout,
            };
            execute_probe_with_raw_output(&manifest.probes[idx], &mut ctx)
        },
        // Multi-probe disjoint-service wave: non-browser / non-cookie-jar probes
        // (HTTP, TCP, Command, File, Sqlite, Tla) execute lock-free in parallel
        // while any browser or cookie-jar probe in the wave safely coordinates
        // access to the shared `BrowserPool` / `cookie_jars`.
        |idx| {
            let probe = &manifest.probes[idx];
            let mut empty_services = BTreeMap::new();
            let needs_browser = matches!(
                probe,
                ProbeSpec::BrowserDom { .. }
                    | ProbeSpec::BrowserSweep { .. }
                    | ProbeSpec::BrowserFlow { .. }
            );
            let needs_cookie_jar = matches!(
                probe,
                ProbeSpec::Http {
                    cookie_jar: Some(_),
                    ..
                }
            );
            if needs_browser {
                let mut empty_jars = BTreeMap::new();
                let mut browser_guard = browser_state.lock().unwrap_or_else(|e| e.into_inner());
                let (ref mut pool, ref mut reports) = *browser_guard;
                let mut ctx = ProbeContext {
                    workspace_root,
                    scratch_dir,
                    run_id,
                    vars,
                    services: &mut empty_services,
                    skipped_services,
                    cookie_jars: &mut empty_jars,
                    browser_profiles: &browser_profiles,
                    browser_pool: Some(pool),
                    browser_reports: Some(reports),
                    extra_secrets: Some(shared_secrets),
                    contacted_non_loopback: Some(contacted_non_loopback),
                    default_timeout,
                };
                execute_probe_with_raw_output(probe, &mut ctx)
            } else if needs_cookie_jar {
                let mut jars_guard = cookie_jars.lock().unwrap_or_else(|e| e.into_inner());
                let mut ctx = ProbeContext {
                    workspace_root,
                    scratch_dir,
                    run_id,
                    vars,
                    services: &mut empty_services,
                    skipped_services,
                    cookie_jars: &mut jars_guard,
                    browser_profiles: &browser_profiles,
                    browser_pool: None,
                    browser_reports: None,
                    extra_secrets: Some(shared_secrets),
                    contacted_non_loopback: Some(contacted_non_loopback),
                    default_timeout,
                };
                execute_probe_with_raw_output(probe, &mut ctx)
            } else {
                let mut empty_jars = BTreeMap::new();
                let mut ctx = ProbeContext {
                    workspace_root,
                    scratch_dir,
                    run_id,
                    vars,
                    services: &mut empty_services,
                    skipped_services,
                    cookie_jars: &mut empty_jars,
                    browser_profiles: &browser_profiles,
                    browser_pool: None,
                    browser_reports: None,
                    extra_secrets: Some(shared_secrets),
                    contacted_non_loopback: Some(contacted_non_loopback),
                    default_timeout,
                };
                execute_probe_with_raw_output(probe, &mut ctx)
            }
        },
    );
    receipts_by_idx.extend(phase2_results);
    let (browser_pool, browser_reports) = browser_state
        .into_inner()
        .unwrap_or_else(|e| e.into_inner());
    if browser_pool.contacted_non_loopback() {
        contacted_non_loopback.store(true, Ordering::SeqCst);
    }
    let browser_backend = browser_pool.backend_kind().map(|k| k.as_str().to_string());
    let browser_version = browser_pool.browser_version().map(str::to_string);
    drop(browser_pool);

    let tails = collect_service_tails(&mut services);
    let (probe_receipts, raw_probe_outputs) = collect_probe_outputs(receipts_by_idx);
    ProbeRunOutput {
        probe_receipts,
        raw_probe_outputs,
        service_logs_tail: tails,
        startup_failure: None,
        browser_reports,
        browser_backend,
        browser_version,
        cache_hits: phase1_cache_hits,
    }
}

fn persist_probe_logs(
    workspace_root: &Path,
    receipt: &EvidenceReceipt,
    raw_probe_outputs: &BTreeMap<String, (String, String)>,
    extra_secrets: &[String],
) {
    let run_rel = Path::new(crate::evidence::EVIDENCE_DIR_REL)
        .join("runs")
        .join(&receipt.run_id);
    let Ok(run_dir) = ensure_no_symlink_components(workspace_root, &run_rel) else {
        return;
    };
    for probe in &receipt.probes {
        if probe.skipped {
            continue;
        }
        let raw_entry = raw_probe_outputs.get(&probe.id);
        let has_output = raw_entry
            .is_some_and(|(out, err)| !out.trim().is_empty() || !err.trim().is_empty())
            || probe
                .stderr_excerpt
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        if probe.passed && !probe.blocked && !has_output {
            continue;
        }
        let status = if probe.blocked {
            "BLOCKED"
        } else if probe.passed {
            "PASS"
        } else {
            "FAIL"
        };
        let header = format!(
            "[{status}] {} ({}, {} ms)\nsummary: {}\n",
            probe.id, probe.kind, probe.duration_ms, probe.summary
        );
        let (stdout, stderr) = match raw_entry {
            Some((raw_out, raw_err)) => {
                let out_section = if raw_out.trim().is_empty() {
                    header
                } else {
                    format!("{header}\n{raw_out}")
                };
                (out_section, raw_err.as_str())
            }
            None => (
                header,
                probe
                    .stderr_excerpt
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(""),
            ),
        };
        let _ = crate::feedback::save_probe_log_with_secrets(
            &run_dir,
            &probe.id,
            &stdout,
            stderr,
            extra_secrets,
        );
    }
}

fn collect_service_tails(
    services: &mut BTreeMap<String, ManagedService>,
) -> BTreeMap<String, String> {
    let mut tails = BTreeMap::new();
    for (name, svc) in services.iter_mut() {
        svc.stop();
        // Read 16 KiB here so secret scrubbing runs BEFORE final 4 KiB clamping (C3).
        let tail = svc.log_tail(16_384);
        if !tail.is_empty() {
            tails.insert(name.clone(), tail);
        }
    }
    tails
}

fn sanitize_target_url_hint(raw: &str) -> String {
    if let Ok(mut parsed) = url::Url::parse(raw) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        let s = parsed.to_string();
        if s.ends_with('/') && parsed.path() == "/" {
            return s.trim_end_matches('/').to_string();
        }
        return s;
    }
    raw.to_string()
}

fn tail_utf8_max_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use riff_core::telemetry::read_events;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    use crate::trust::{lock_contract_toml, trust_verify_toml};

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn init_git_repo(dir: &Path) {
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "test@example.com"]);
        git(dir, &["config", "user.name", "Test"]);
    }

    #[test]
    fn incremental_when_changed_depends_on_force_full_config_trigger_and_telemetry() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-inc");
        let ws = scratch_dir("runner-inc-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("shared")).unwrap();
        std::fs::create_dir_all(ws.join("backend")).unwrap();
        std::fs::create_dir_all(ws.join("frontend")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("shared/types.txt"), "v1\n").unwrap();
        std::fs::write(ws.join("backend/app.py"), "x = 1\n").unwrap();
        std::fs::write(ws.join("frontend/ui.js"), "const y = 1;\n").unwrap();

        let verify_toml = r#"
version = 1

[[probes]]
id = "build-shared"
kind = "command"
cmd = "printf built > \"${RIFF_VERIFY_SCRATCH}/shared.ok\""
when_changed = ["shared/**"]

[[probes]]
id = "backend-test"
kind = "command"
cmd = "test -f \"${RIFF_VERIFY_SCRATCH}/shared.ok\" && echo backend-ok"
when_changed = ["backend/**"]
depends_on = ["build-shared"]
stdout_contains = ["backend-ok"]

[[probes]]
id = "frontend-test"
kind = "command"
cmd = "echo frontend-ok"
when_changed = ["frontend/**"]
stdout_contains = ["frontend-ok"]

[[probes]]
id = "full-soak"
kind = "command"
cmd = "echo soak-ok"
tier = "full"
stdout_contains = ["soak-ok"]
"#;
        let contract_toml = r#"
version = 1
goal = "All probes or legitimately skipped unaffected probes satisfy contract criteria"

[[criteria]]
id = "C1"
requirement = "Backend and frontend criteria hold"
probes = ["backend-test", "frontend-test", "full-soak"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        std::fs::write(ws.join(".riff/contract.toml"), contract_toml).unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "init"]);
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();
        lock_contract_toml(&ws, contract_toml.as_bytes()).unwrap();

        // 1. Modify only `backend/app.py`:
        //    - `backend-test` matches and pulls in `build-shared` via `depends_on` (wave 0 -> wave 1).
        //    - `frontend-test` & `full-soak` are skipped as unaffected.
        //    - Contract criteria still PASS via `receipt.probe_passed`.
        std::fs::write(ws.join("backend/app.py"), "x = 2\n").unwrap();
        let inc_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(inc_rec.verdict, Verdict::Pass, "{inc_rec:#?}");
        assert!(inc_rec.incremental);
        assert_eq!(inc_rec.skipped_count(), 2);
        assert!(inc_rec.contract_violations.is_empty());
        assert!(inc_rec.unmet_criteria.is_empty());

        let ids: Vec<&str> = inc_rec.probes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["build-shared", "backend-test", "frontend-test", "full-soak"]
        );
        assert!(!inc_rec.probes[0].skipped);
        assert!(!inc_rec.probes[1].skipped);
        assert!(inc_rec.probes[2].skipped);
        assert!(inc_rec.probes[2].passed);
        assert!(inc_rec.probes[2].skip_reason.is_some());
        assert!(inc_rec.probes[3].skipped);
        assert!(inc_rec.probes[3].passed);
        assert!(inc_rec.probe_passed("frontend-test"));
        assert!(inc_rec.probe_passed("full-soak"));

        // Verify telemetry tagged `incremental:true` and `skipped:2`.
        let events = read_events(Some(&workspace_id(&ws)));
        let last = events.last().expect("telemetry event recorded");
        assert!(
            last.tags.iter().any(|t| t == "incremental:true"),
            "missing incremental:true tag: {:?}",
            last.tags
        );
        assert!(
            last.tags.iter().any(|t| t == "skipped:2"),
            "missing skipped:2 tag: {:?}",
            last.tags
        );

        // 2. `force_full: true` (`--full`) runs ALL 4 probes with zero skipped.
        let full_rec = run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(full_rec.verdict, Verdict::Pass, "{full_rec:#?}");
        assert!(!full_rec.incremental);
        assert_eq!(full_rec.skipped_count(), 0);
        assert!(full_rec.probes.iter().all(|p| !p.skipped && p.passed));

        // 3. Modifying `.riff/verify.toml` forces full run even when `force_full: false`.
        let updated_verify = format!("{verify_toml}\n# comment change\n");
        std::fs::write(ws.join(".riff/verify.toml"), &updated_verify).unwrap();
        trust_verify_toml(&ws, updated_verify.as_bytes()).unwrap();
        let cfg_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(cfg_rec.verdict, Verdict::Pass, "{cfg_rec:#?}");
        assert!(!cfg_rec.incremental);
        assert_eq!(cfg_rec.skipped_count(), 0);
    }

    #[test]
    fn on_demand_service_startup_starts_zero_services_for_static_only_changes() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-ondemand-svc");
        let ws = scratch_dir("runner-ondemand-svc-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("web")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        std::fs::write(ws.join("web/index.html"), "<h1>ok</h1>\n").unwrap();

        let marker = ws.join("svc_started.marker");
        let verify_toml = r#"
version = 1

[[services]]
name = "web"
command = "printf started > \"${RIFF_WORKSPACE_ROOT}/svc_started.marker\" && python3 -m http.server ${APP_PORT} --bind 127.0.0.1"
auto_port_var = "APP_PORT"
ready_url = "http://127.0.0.1:${APP_PORT}/"
ready_timeout_ms = 5000

[[probes]]
id = "static-check"
kind = "command"
cmd = "echo static-ok"
when_changed = ["src/**"]
stdout_contains = ["static-ok"]

[[probes]]
id = "web-http"
kind = "http"
url = "http://127.0.0.1:${APP_PORT}/"
when_changed = ["web/**"]
uses_services = ["web"]
expect_status = 200
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "init"]);
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();

        // Static-only change (`src/lib.rs`): `web-http` is skipped and `web` MUST NOT start!
        std::fs::write(ws.join("src/lib.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
        let static_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(static_rec.verdict, Verdict::Pass, "{static_rec:#?}");
        assert!(static_rec.incremental);
        assert_eq!(static_rec.skipped_count(), 1);
        assert!(
            !marker.exists(),
            "service `web` must NOT be started when only static probes match"
        );

        // Positive check ("nothing happened" needs a case where it happens):
        // Editing `web/index.html` selects `web-http`, so `web` MUST start and create the marker!
        std::fs::write(ws.join("web/index.html"), "<h1>updated</h1>\n").unwrap();
        let web_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(web_rec.verdict, Verdict::Pass, "{web_rec:#?}");
        assert!(!web_rec.incremental);
        assert_eq!(web_rec.skipped_count(), 0);
        assert!(
            marker.exists(),
            "service `web` must start when `web-http` is selected"
        );
    }

    #[test]
    fn two_phase_parallel_execution_speeds_up_static_probes_and_preserves_order() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-parallel");
        let ws = scratch_dir("runner-parallel-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        let order_log = ws.join("phase2_order.log");
        let make_manifest = |max_par: usize| -> String {
            format!(
                r#"
version = 1
max_parallel_probes = {max_par}

[[probes]]
id = "static-slow"
kind = "command"
cmd = "sleep 0.30 && printf p1 > \"${{RIFF_VERIFY_SCRATCH}}/p1.done\""

[[probes]]
id = "static-mid"
kind = "command"
cmd = "sleep 0.25 && printf p2 > \"${{RIFF_VERIFY_SCRATCH}}/p2.done\""

[[probes]]
id = "static-fast"
kind = "command"
cmd = "sleep 0.20 && printf p3 > \"${{RIFF_VERIFY_SCRATCH}}/p3.done\""

[[probes]]
id = "ordered-1"
kind = "command"
parallel = false
cmd = "test -f \"${{RIFF_VERIFY_SCRATCH}}/p1.done\" && test -f \"${{RIFF_VERIFY_SCRATCH}}/p2.done\" && test -f \"${{RIFF_VERIFY_SCRATCH}}/p3.done\" && printf 'ord1\n' >> \"${{RIFF_WORKSPACE_ROOT}}/phase2_order.log\""

[[probes]]
id = "ordered-2"
kind = "command"
parallel = false
cmd = "printf 'ord2\n' >> \"${{RIFF_WORKSPACE_ROOT}}/phase2_order.log\""
"#
            )
        };

        // Sequential baseline (`max_parallel_probes = 1`): 300 + 250 + 200 = >= 750ms.
        let seq_toml = make_manifest(1);
        std::fs::write(ws.join(".riff/verify.toml"), &seq_toml).unwrap();
        trust_verify_toml(&ws, seq_toml.as_bytes()).unwrap();
        let _ = std::fs::remove_file(&order_log);
        let seq_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(seq_rec.verdict, Verdict::Pass, "{seq_rec:#?}");
        assert_eq!(std::fs::read_to_string(&order_log).unwrap(), "ord1\nord2\n");

        // Parallel execution (`max_parallel_probes = 3`): ~300ms + tiny overhead.
        let par_toml = make_manifest(3);
        std::fs::write(ws.join(".riff/verify.toml"), &par_toml).unwrap();
        trust_verify_toml(&ws, par_toml.as_bytes()).unwrap();
        let _ = std::fs::remove_file(&order_log);
        let par_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(par_rec.verdict, Verdict::Pass, "{par_rec:#?}");
        assert_eq!(
            std::fs::read_to_string(&order_log).unwrap(),
            "ord1\nord2\n",
            "Phase 2 ServiceOrdered probes must execute strictly sequentially after Phase 1"
        );

        let expected_ids = vec![
            "static-slow",
            "static-mid",
            "static-fast",
            "ordered-1",
            "ordered-2",
        ];
        let seq_ids: Vec<&str> = seq_rec.probes.iter().map(|p| p.id.as_str()).collect();
        let par_ids: Vec<&str> = par_rec.probes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(seq_ids, expected_ids);
        assert_eq!(
            par_ids, expected_ids,
            "receipt probe order must strictly match manifest declaration order even when faster probes finish first"
        );

        assert!(
            seq_rec.duration_ms >= 700,
            "expected sequential run >= 700ms, got {}ms",
            seq_rec.duration_ms
        );
        assert!(
            par_rec.duration_ms + 200 < seq_rec.duration_ms,
            "expected parallel run ({}ms) to be >200ms faster than sequential ({}ms)",
            par_rec.duration_ms,
            seq_rec.duration_ms
        );
    }

    #[test]
    fn verify_run_telemetry_applies_explicit_and_env_host_model_overrides() {
        use riff_core::test_env::EnvVarGuard;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-host-model");
        let _riff = EnvVarGuard::unset("RIFF_SESSION");
        let _codex = EnvVarGuard::unset("CODEX_SESSION_ID");
        let _agy = EnvVarGuard::unset("ANTIGRAVITY_CONVERSATION_ID");
        let _host = EnvVarGuard::unset("RIFF_HOST");
        let _model = EnvVarGuard::unset("RIFF_MODEL");

        let ws = scratch_dir("runner-host-model-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let verify_toml = r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();

        // 1. Explicit `--host` / `--model` overrides (e.g. Pi extension without session_activity).
        let rec1 = run_verification(
            &ws,
            &RunOptions {
                session_override: Some("pi-sess-1".into()),
                host_override: Some("pi".into()),
                model_override: Some("tokenflow/gpt-6.3-astra".into()),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(rec1.verdict, Verdict::Pass);

        // 2. `RIFF_HOST` / `RIFF_MODEL` environment fallback when options are None.
        {
            let _env_h = EnvVarGuard::set("RIFF_HOST", "codex");
            let _env_m = EnvVarGuard::set("RIFF_MODEL", "gpt-6.3-astra");
            let rec2 = run_verification(&ws, &RunOptions::default()).unwrap();
            assert_eq!(rec2.verdict, Verdict::Pass);

            // 3. Explicit overrides take precedence over environment variables.
            let rec3 = run_verification(
                &ws,
                &RunOptions {
                    host_override: Some("claude-code".into()),
                    model_override: Some("claude-sonnet-4".into()),
                    ..RunOptions::default()
                },
            )
            .unwrap();
            assert_eq!(rec3.verdict, Verdict::Pass);
        }

        let events = read_events(Some(&workspace_id(&ws)));
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].host.as_deref(), Some("pi"));
        assert_eq!(events[0].model.as_deref(), Some("tokenflow/gpt-6.3-astra"));
        assert_eq!(events[1].host.as_deref(), Some("codex"));
        assert_eq!(events[1].model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(events[2].host.as_deref(), Some("claude-code"));
        assert_eq!(events[2].model.as_deref(), Some("claude-sonnet-4"));
    }

    #[test]
    fn verify_run_emits_criteria_unmet_for_probe_failure_and_contract_violation_for_boundary_breach()
     {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-criteria-split");
        let ws = scratch_dir("runner-criteria-split-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/app.txt"), "PASS\n").unwrap();

        let verify_toml = r#"
version = 1
[[probes]]
id = "unit-tests"
kind = "file"
path = "src/app.txt"
contains = ["PASS"]
"#;
        let contract_toml = r#"
version = 1
goal = "Separate probe-driven criteria_unmet from boundary contract_violation"

[boundaries]
allowed_globs = ["src/**"]
forbidden_globs = ["secrets/**"]

[[criteria]]
id = "C1"
requirement = "Unit tests pass"
probes = ["unit-tests"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        std::fs::write(ws.join(".riff/contract.toml"), contract_toml).unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "init"]);
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();
        lock_contract_toml(&ws, contract_toml.as_bytes()).unwrap();

        // 1. Failing probe with valid in-scope edit -> `criteria_unmet` ONLY (NOT `contract_violation`).
        std::fs::write(ws.join("src/app.txt"), "BROKEN\n").unwrap();
        let probe_fail = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(probe_fail.verdict, Verdict::Fail);
        assert!(
            probe_fail.contract_violations.is_empty(),
            "{:?}",
            probe_fail.contract_violations
        );
        assert!(
            probe_fail
                .unmet_criteria
                .iter()
                .any(|c| c.contains("unit-tests")),
            "{:?}",
            probe_fail.unmet_criteria
        );

        let events = read_events(Some(&workspace_id(&ws)));
        let e1 = events.last().expect("event 1");
        assert!(
            e1.tags.iter().any(|t| t == "criteria_unmet"),
            "expected criteria_unmet tag: {:?}",
            e1.tags
        );
        assert!(
            !e1.tags.iter().any(|t| t == "contract_violation"),
            "failing probe must NOT emit contract_violation: {:?}",
            e1.tags
        );

        // 2. Passing probe + boundary breach -> `contract_violation` ONLY (NOT `criteria_unmet`).
        std::fs::write(ws.join("src/app.txt"), "PASS\n").unwrap();
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        std::fs::write(ws.join("secrets/api.key"), "nope\n").unwrap();
        let boundary_fail = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(boundary_fail.verdict, Verdict::Fail);
        assert!(
            boundary_fail
                .contract_violations
                .iter()
                .any(|v| v.contains("secrets/api.key")),
            "{:?}",
            boundary_fail.contract_violations
        );
        assert!(
            boundary_fail.unmet_criteria.is_empty(),
            "{:?}",
            boundary_fail.unmet_criteria
        );

        let events = read_events(Some(&workspace_id(&ws)));
        let e2 = events.last().expect("event 2");
        assert!(
            e2.tags.iter().any(|t| t == "contract_violation"),
            "expected contract_violation tag: {:?}",
            e2.tags
        );
        assert!(
            !e2.tags.iter().any(|t| t == "criteria_unmet"),
            "boundary-only breach must NOT emit criteria_unmet: {:?}",
            e2.tags
        );

        // 3. Failing probe + boundary breach simultaneously -> BOTH tags emitted.
        std::fs::write(ws.join("src/app.txt"), "BROKEN\n").unwrap();
        let both_fail = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(both_fail.verdict, Verdict::Fail);
        assert!(!both_fail.contract_violations.is_empty());
        assert!(!both_fail.unmet_criteria.is_empty());

        let events = read_events(Some(&workspace_id(&ws)));
        let e3 = events.last().expect("event 3");
        assert!(e3.tags.iter().any(|t| t == "contract_violation"));
        assert!(e3.tags.iter().any(|t| t == "criteria_unmet"));
    }

    #[test]
    fn tier_fast_runs_only_fast_probes_errors_when_none_exist_and_heavy_lock_serializes() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-tier-heavy");
        let ws = scratch_dir("runner-tier-heavy-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        // 1. Mixed fast + full(heavy) manifest: --tier fast skips full probe & skips heavy lock!
        let mixed = r#"
version = 1

[[probes]]
id = "fast-check"
kind = "command"
cmd = "echo fast-ok"
tier = "fast"

[[probes]]
id = "heavy-full"
kind = "command"
cmd = "echo heavy-ok"
tier = "full"
heavy = true
"#;
        std::fs::write(ws.join(".riff/verify.toml"), mixed).unwrap();
        trust_verify_toml(&ws, mixed.as_bytes()).unwrap();

        // Hold heavy-job.lock externally: --tier fast MUST NOT block because heavy probe is skipped!
        let held = riff_core::state::HeavyJobLock::acquire(|_| {}).unwrap();
        let fast_rec = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Fast),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(fast_rec.verdict, Verdict::Pass);
        assert_eq!(fast_rec.tier, Some(ProbeTier::Fast));
        assert!(fast_rec.incremental);
        assert!(!fast_rec.probes[0].skipped);
        assert!(fast_rec.probes[1].skipped);
        assert!(
            !fast_rec.probes[1].passed,
            "skipped full probe under --tier fast must not be marked passed=true"
        );
        assert!(!fast_rec.probe_passed("heavy-full"));
        assert!(
            !crate::evidence::latest_receipt_path(&ws).exists(),
            "--tier fast must not write .riff/evidence/latest.json delivery receipt"
        );
        drop(held);

        // --tier full acquires heavy-job.lock, writes latest.json, and executes both probes.
        let full_rec = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(full_rec.verdict, Verdict::Pass);
        assert_eq!(full_rec.tier, Some(ProbeTier::Full));
        assert!(!full_rec.incremental);
        assert!(full_rec.probes.iter().all(|p| !p.skipped && p.passed));
        assert!(crate::evidence::latest_receipt_path(&ws).is_file());
        assert!(riff_core::state::heavy_job_lock_path().exists());

        // Subsequent --tier fast must NOT overwrite the existing full delivery receipt in latest.json.
        let fast_rec2 = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Fast),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_ne!(fast_rec2.run_id, full_rec.run_id);
        let latest = crate::evidence::read_latest_receipt(&ws).expect("full receipt preserved");
        assert_eq!(latest.run_id, full_rec.run_id);
        assert_eq!(latest.tier, Some(ProbeTier::Full));

        // 2. Manifest with ONLY `tier = "full"` probes informs user cleanly on `--tier fast`.
        let only_full = r#"
version = 1

[[probes]]
id = "e2e"
kind = "command"
cmd = "true"
tier = "full"
"#;
        std::fs::write(ws.join(".riff/verify.toml"), only_full).unwrap();
        trust_verify_toml(&ws, only_full.as_bytes()).unwrap();
        let err = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Fast),
                ..RunOptions::default()
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("no `tier = \"fast\"` probes"),
            "{err}"
        );
    }

    #[test]
    fn tier_fast_never_satisfies_full_contract_criteria_or_skips_always_run_route_coverage() {
        use crate::gate::{GateStage, evaluate_gate};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-tier-fast-contract-cov");
        let ws = scratch_dir("runner-tier-fast-contract-cov-ws");
        init_git_repo(&ws);
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("app.txt"), "ok\n").unwrap();

        // Astra scenario: only fast probe + `[route_coverage]` (default tier = full) + contract requiring both.
        let verify_default_cov = r#"
version = 1

[route_coverage]
discovery_cmd = "printf '/home\n'"
ignore_routes = ["/home"]

[[probes]]
id = "fast-unit"
kind = "command"
cmd = "echo fast-ok"
tier = "fast"

[[probes]]
id = "full-e2e"
kind = "command"
cmd = "echo full-ok"
tier = "full"
"#;
        let contract = r#"
version = 1
goal = "Full e2e and route coverage must pass"

[[criteria]]
id = "C1"
requirement = "Full e2e and route coverage pass"
probes = ["fast-unit", "full-e2e", "route_coverage"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_default_cov).unwrap();
        std::fs::write(ws.join(".riff/contract.toml"), contract).unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "init"]);
        trust_verify_toml(&ws, verify_default_cov.as_bytes()).unwrap();
        lock_contract_toml(&ws, contract.as_bytes()).unwrap();

        // 1. `--tier fast` skips `full-e2e` and `route_coverage`, marks `incremental = true`,
        //    fails contract criteria (unmet_criteria), and does NOT write `latest.json`.
        let fast_rec = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Fast),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(fast_rec.tier, Some(ProbeTier::Fast));
        assert!(fast_rec.incremental);
        assert_eq!(fast_rec.verdict, Verdict::Fail);
        assert!(!fast_rec.probe_passed("full-e2e"));
        assert!(!fast_rec.probe_passed("route_coverage"));
        assert!(
            fast_rec
                .unmet_criteria
                .iter()
                .any(|u| u.contains("full-e2e")),
            "{:?}",
            fast_rec.unmet_criteria
        );
        assert!(
            fast_rec
                .unmet_criteria
                .iter()
                .any(|u| u.contains("route_coverage")),
            "{:?}",
            fast_rec.unmet_criteria
        );
        assert!(!crate::evidence::latest_receipt_path(&ws).exists());
        assert!(evaluate_gate(&ws, GateStage::Ci, Some("s-fast-ci"), false).is_blocking());
        assert!(evaluate_gate(&ws, GateStage::Stop, Some("s-fast-stop"), false).is_blocking());

        // 2. Carbon scenario: manifest with ONLY fast probes + default-full `[route_coverage]`
        //    still marks `incremental = true` via `skipped_route_coverage` and never satisfies `gate --stage ci`.
        let verify_only_fast_plus_cov = r#"
version = 1

[route_coverage]
discovery_cmd = "printf '/home\n'"
ignore_routes = ["/home"]

[[probes]]
id = "fast-unit"
kind = "command"
cmd = "echo fast-ok"
tier = "fast"
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_only_fast_plus_cov).unwrap();
        trust_verify_toml(&ws, verify_only_fast_plus_cov.as_bytes()).unwrap();
        let fast_cov_skip = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Fast),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert!(fast_cov_skip.incremental);
        assert!(
            !fast_cov_skip.probe_passed("route_coverage")
                && !fast_cov_skip
                    .probes
                    .iter()
                    .any(|p| p.id == "route_coverage"),
            "{:#?}",
            fast_cov_skip.probes
        );
        assert!(!crate::evidence::latest_receipt_path(&ws).exists());
        assert!(evaluate_gate(&ws, GateStage::Ci, Some("s-carbon-ci"), false).is_blocking());

        // 3. `[route_coverage]` with `always_run = true` MUST run even under `--tier fast`!
        let verify_always_cov = r#"
version = 1

[route_coverage]
discovery_cmd = "printf '/home\n'"
ignore_routes = ["/home"]
always_run = true

[[probes]]
id = "fast-unit"
kind = "command"
cmd = "echo fast-ok"
tier = "fast"
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_always_cov).unwrap();
        trust_verify_toml(&ws, verify_always_cov.as_bytes()).unwrap();
        let fast_always = run_verification(
            &ws,
            &RunOptions {
                tier: Some(ProbeTier::Fast),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert!(
            fast_always
                .probes
                .iter()
                .any(|p| p.id == "route_coverage" && !p.skipped && p.passed),
            "route_coverage with always_run=true must run under --tier fast: {:#?}",
            fast_always.probes
        );
    }

    #[test]
    fn linked_worktree_without_local_riff_inherits_sibling_main_verify_contract_and_gate() {
        use crate::contract::resolve_contract_toml;
        use crate::gate::{GateDecision, GateStage, evaluate_gate};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-sibling-main-wt");
        let main_wt = scratch_dir("runner-sib-main");
        let wt_parent = scratch_dir("runner-sib-wts");
        let wt1 = wt_parent.join("feat-zero-touch");

        init_git_repo(&main_wt);
        std::fs::create_dir_all(main_wt.join("src")).unwrap();
        std::fs::write(
            main_wt.join("src/app.rs"),
            "pub fn status() -> &'static str { \"PASS\" }\n",
        )
        .unwrap();
        git(&main_wt, &["add", "src/app.rs"]);
        git(&main_wt, &["commit", "-q", "-m", "init"]);

        // Clean-git setup: exclude `.riff/` via `.git/info/exclude`, never commit `.riff/`.
        let exclude_path = main_wt.join(".git/info/exclude");
        std::fs::write(&exclude_path, ".riff/\n").unwrap();

        let verify_toml = r#"
version = 1
[[probes]]
id = "app-check"
kind = "file"
path = "src/app.rs"
contains = ["PASS"]
"#;
        let contract_toml = r#"
version = 1
goal = "Only edit src/** and keep app-check passing"

[boundaries]
allowed_globs = ["src/**"]

[[criteria]]
id = "C1"
requirement = "app-check probe passes"
probes = ["app-check"]

[[criteria]]
id = "C2"
requirement = "inline check sees worktree file"
cmd = "grep -q PASS src/app.rs"
"#;
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        std::fs::write(main_wt.join(".riff/verify.toml"), verify_toml).unwrap();
        std::fs::write(main_wt.join(".riff/contract.toml"), contract_toml).unwrap();
        trust_verify_toml(&main_wt, verify_toml.as_bytes()).unwrap();
        lock_contract_toml(&main_wt, contract_toml.as_bytes()).unwrap();

        // Create linked worktree with ZERO local `.riff/` files!
        git(
            &main_wt,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/zero-touch",
                &wt1.to_string_lossy(),
            ],
        );
        assert!(!wt1.join(".riff").exists());

        // 1. Resolution finds both `verify.toml` and `contract.toml` via SiblingMain.
        assert_eq!(
            resolve_verify_toml(&wt1).unwrap().source,
            HarnessSource::SiblingMain
        );
        assert_eq!(
            resolve_contract_toml(&wt1).unwrap().source,
            HarnessSource::SiblingMain
        );

        // 2. Make an edit in wt1: Stop gate blocks automatically before `riff verify`,
        //    clearly reporting `sibling_main` inheritance.
        std::fs::write(
            wt1.join("src/app.rs"),
            "pub fn status() -> &'static str { \"PASS v2\" }\n",
        )
        .unwrap();
        let before = evaluate_gate(&wt1, GateStage::Stop, Some("sib-s1"), false);
        let GateDecision::Block { reasons, .. } = before else {
            panic!("expected Stop gate to block before verification, got: {before:?}");
        };
        assert!(
            reasons.iter().any(|r| r.contains("sibling_main")),
            "expected sibling_main hint in gate reasons: {reasons:?}"
        );

        // 3. `run_verification` in wt1 executes probes + inherited locked contract
        //    (including inline `cmd`!) and passes cleanly.
        let rec = run_verification(
            &wt1,
            &RunOptions {
                session_override: Some("sib-s1".into()),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(rec.verdict, Verdict::Pass);
        assert!(rec.contract_sha256.is_some());
        assert!(rec.contract_violations.is_empty());
        assert!(rec.unmet_criteria.is_empty());

        let events = read_events(Some(&workspace_id(&wt1)));
        let verify_ev = events
            .iter()
            .rev()
            .find(|e| e.kind == EventKind::VerifyRun)
            .expect("verify event");
        assert!(
            verify_ev
                .tags
                .iter()
                .any(|t| t == "harness_source:sibling_main"),
            "{:?}",
            verify_ev.tags
        );
        assert!(
            verify_ev
                .tags
                .iter()
                .any(|t| t == "contract_source:sibling_main"),
            "{:?}",
            verify_ev.tags
        );

        // 4. Stop gate now ALLOWS and reports inherited `sibling_main` source.
        let after = evaluate_gate(&wt1, GateStage::Stop, Some("sib-s1"), false);
        let GateDecision::Allow { note } = after else {
            panic!("expected Stop gate Allow after PASS, got: {after:?}");
        };
        assert!(note.contains("sibling_main"), "note={note}");

        // 5. Out-of-bounds edit in wt1 violates inherited SiblingMain contract!
        std::fs::write(wt1.join("README.md"), "oops outside src\n").unwrap();
        let bad = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(bad.verdict, Verdict::Fail);
        assert!(
            bad.contract_violations
                .iter()
                .any(|v| v.contains("README.md")),
            "{:?}",
            bad.contract_violations
        );
    }

    #[test]
    fn probe_cache_hits_across_runs_and_sibling_worktree_busts_on_edit_and_never_caches_failures() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-probe-cache");

        let main_wt = scratch_dir("runner-cache-main");
        let wt_parent = scratch_dir("runner-cache-wts");
        let wt1 = wt_parent.join("feat-cache");
        let counter_dir = scratch_dir("runner-cache-counter");
        let counter_file = counter_dir.join("runs.log");
        let uncached_counter = counter_dir.join("uncached.log");

        init_git_repo(&main_wt);
        std::fs::create_dir_all(main_wt.join("src")).unwrap();
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        std::fs::write(
            main_wt.join("src/lib.rs"),
            "pub const STATE: &str = \"GOOD_V1\";\n",
        )
        .unwrap();
        std::fs::write(main_wt.join("README.md"), "# initial\n").unwrap();

        let verify_toml = format!(
            r#"version = 1

[[probes]]
id = "cached-unit"
kind = "command"
cmd = "printf 'x\n' >> '{}' && grep -q 'GOOD' src/lib.rs && echo unit-ok"
cache = true
inputs = ["src/**"]
always_run = true
stdout_contains = ["unit-ok"]

[[probes]]
id = "uncached-check"
kind = "command"
cmd = "printf 'u\n' >> '{}' && echo uncached-ok"
always_run = true
stdout_contains = ["uncached-ok"]
"#,
            counter_file.display(),
            uncached_counter.display()
        );
        let contract_toml = r#"version = 1
goal = "Cached probe receipts must satisfy contract criteria"

[[criteria]]
id = "C1"
requirement = "cached-unit passes"
probes = ["cached-unit"]
"#;
        std::fs::write(main_wt.join(".riff/verify.toml"), &verify_toml).unwrap();
        std::fs::write(main_wt.join(".riff/contract.toml"), contract_toml).unwrap();
        git(&main_wt, &["add", "."]);
        git(&main_wt, &["commit", "-q", "-m", "init"]);
        trust_verify_toml(&main_wt, verify_toml.as_bytes()).unwrap();
        lock_contract_toml(&main_wt, contract_toml.as_bytes()).unwrap();

        git(
            &main_wt,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/cache",
                &wt1.to_string_lossy(),
            ],
        );
        trust_verify_toml(&wt1, verify_toml.as_bytes()).unwrap();

        let count_lines = |p: &Path| -> usize {
            std::fs::read_to_string(p)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        // 1. Cold run in main_wt: executes both commands and caches `cached-unit`.
        let r1 = run_verification(&main_wt, &RunOptions::default()).unwrap();
        assert_eq!(r1.verdict, Verdict::Pass, "{r1:#?}");
        assert!(r1.contract_violations.is_empty());
        assert!(r1.unmet_criteria.is_empty());
        assert_eq!(count_lines(&counter_file), 1);
        assert_eq!(count_lines(&uncached_counter), 1);
        assert!(!r1.probes[0].summary.starts_with("[cached] "));

        // 2. Second run in main_wt: `cached-unit` hits cache (<50ms, "[cached] "),
        //    never re-spawns command, and still satisfies contract criteria!
        //    `uncached-check` (cache omitted -> default false) MUST re-execute!
        let r2 = run_verification(&main_wt, &RunOptions::default()).unwrap();
        assert_eq!(r2.verdict, Verdict::Pass, "{r2:#?}");
        assert!(r2.contract_violations.is_empty());
        assert!(r2.unmet_criteria.is_empty());
        assert_eq!(count_lines(&counter_file), 1, "cached-unit must not re-run");
        assert_eq!(
            count_lines(&uncached_counter),
            2,
            "uncached-check must always re-run"
        );
        assert!(
            r2.probes[0].duration_ms < 50,
            "expected <50ms cache hit, got {}ms",
            r2.probes[0].duration_ms
        );
        assert_eq!(r2.probes[0].duration_ms, 0);
        assert!(
            r2.probes[0].summary.starts_with("[cached] "),
            "got summary: {}",
            r2.probes[0].summary
        );

        // 3. Sibling git worktree with README.md edited (src/** unchanged):
        //    `cached-unit` STILL hits the shared host repo cache!
        std::fs::write(
            wt1.join("README.md"),
            "# docs changed in sibling worktree\n",
        )
        .unwrap();
        let r_wt = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(r_wt.verdict, Verdict::Pass, "{r_wt:#?}");
        assert_eq!(
            count_lines(&counter_file),
            1,
            "sibling worktree with identical src/** must hit shared probe cache"
        );
        assert!(r_wt.probes[0].duration_ms < 50);
        assert!(r_wt.probes[0].summary.starts_with("[cached] "));

        // 4. Edit 1 byte in `wt1/src/lib.rs`: busts cache immediately and re-executes!
        std::fs::write(
            wt1.join("src/lib.rs"),
            "pub const STATE: &str = \"GOOD_V2\";\n",
        )
        .unwrap();
        let r_bust = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(r_bust.verdict, Verdict::Pass, "{r_bust:#?}");
        assert_eq!(
            count_lines(&counter_file),
            2,
            "1-byte edit in src/** must bust cache and re-run"
        );
        assert!(!r_bust.probes[0].summary.starts_with("[cached] "));

        // 5. `--no-cache` (`no_cache: true`) bypasses cache and re-executes!
        let r_nocache = run_verification(
            &wt1,
            &RunOptions {
                no_cache: true,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(r_nocache.verdict, Verdict::Pass, "{r_nocache:#?}");
        assert_eq!(
            count_lines(&counter_file),
            3,
            "--no-cache must bypass cache and re-run"
        );
        assert!(!r_nocache.probes[0].summary.starts_with("[cached] "));

        // 6. Failing probe is NEVER cached (re-runs on every invocation).
        std::fs::write(
            wt1.join("src/lib.rs"),
            "pub const STATE: &str = \"BROKEN\";\n",
        )
        .unwrap();
        let f1 = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(f1.verdict, Verdict::Fail);
        assert_eq!(count_lines(&counter_file), 4);
        let f2 = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(f2.verdict, Verdict::Fail);
        assert_eq!(
            count_lines(&counter_file),
            5,
            "failing probes must NEVER be cached"
        );
    }

    #[test]
    fn probe_cache_empty_inputs_falls_back_to_full_workspace_digest() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-cache-ws-fallback");
        let ws = scratch_dir("runner-cache-ws-fallback-repo");
        let counter_dir = scratch_dir("runner-cache-ws-fallback-cnt");
        let counter_file = counter_dir.join("runs.log");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("README.md"), "# v1\n").unwrap();
        let verify_toml = format!(
            r#"version = 1

[[probes]]
id = "full-key-probe"
kind = "command"
cmd = "printf 'x\n' >> '{}' && echo ok"
cache = true
stdout_contains = ["ok"]
"#,
            counter_file.display()
        );
        std::fs::write(ws.join(".riff/verify.toml"), &verify_toml).unwrap();
        git(&ws, &["add", "."]);
        git(&ws, &["commit", "-q", "-m", "init"]);
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();

        let count_lines = || {
            std::fs::read_to_string(&counter_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        let r1 = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(r1.verdict, Verdict::Pass);
        assert_eq!(count_lines(), 1);

        // Unchanged workspace -> cache hit!
        let r2 = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(r2.verdict, Verdict::Pass);
        assert_eq!(count_lines(), 1);
        assert!(r2.probes[0].summary.starts_with("[cached] "));

        // Any non-excluded file change (README.md) alters workspace_digest -> busts cache!
        std::fs::write(ws.join("README.md"), "# v2\n").unwrap();
        let r3 = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(r3.verdict, Verdict::Pass);
        assert_eq!(count_lines(), 2);
        assert!(!r3.probes[0].summary.starts_with("[cached] "));
    }

    struct RuntimeConfigGuard(Option<riff_core::settings::Config>);

    impl RuntimeConfigGuard {
        fn install(cfg: Option<riff_core::settings::Config>) -> Self {
            let prev = riff_core::runtime::config().map(|c| (*c).clone());
            riff_core::runtime::set_config(cfg);
            Self(prev)
        }
    }

    impl Drop for RuntimeConfigGuard {
        fn drop(&mut self) {
            riff_core::runtime::set_config(self.0.take());
        }
    }

    #[test]
    fn heavy_slots_config_allows_concurrent_heavy_runs_up_to_configured_limit() {
        use std::sync::mpsc;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-heavy-slots");
        let _cfg = RuntimeConfigGuard::install(Some(riff_core::settings::Config {
            verify: Some(VerifySettings {
                heavy_slots: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        }));

        let ws = scratch_dir("runner-heavy-slots-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let verify_toml = r#"version = 1

[[probes]]
id = "heavy-check"
kind = "command"
cmd = "echo heavy-ok"
heavy = true
stdout_contains = ["heavy-ok"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();

        // 1. Hold slot 0 externally -> with `heavy_slots = 2`, `run_verification`
        //    must immediately acquire slot 1 and succeed without blocking!
        let slot0 = riff_core::state::HeavyJobLock::acquire_slot(2, |_| {
            panic!("slot 0 should be free");
        })
        .unwrap();
        assert_eq!(slot0.slot(), 0);

        let rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(rec.verdict, Verdict::Pass, "{rec:#?}");

        // 2. Hold BOTH slots (0 and 1) externally -> `run_verification` must block
        //    until one slot is released, then proceed and succeed!
        let slot1 = riff_core::state::HeavyJobLock::acquire_slot(2, |_| {
            panic!("slot 1 should be free");
        })
        .unwrap();
        assert_eq!(slot1.slot(), 1);

        let ws_clone = ws.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = run_verification(&ws_clone, &RunOptions::default());
            let _ = done_tx.send(res);
        });

        assert!(
            done_rx.recv_timeout(Duration::from_millis(180)).is_err(),
            "heavy verification must wait while all 2 configured heavy_slots are held"
        );

        drop(slot1);
        let delayed = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("heavy verification should proceed once a slot is freed")
            .unwrap();
        assert_eq!(delayed.verdict, Verdict::Pass, "{delayed:#?}");

        drop(slot0);
        handle.join().unwrap();
    }

    #[test]
    fn phase2_disjoint_service_probes_execute_in_parallel_faster_than_sequential() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("runner-phase2-par");
        let ws = scratch_dir("runner-phase2-par-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        let server_py = ws.join("slow_server.py");
        std::fs::write(
            &server_py,
            r#"import http.server, socketserver, sys, time
port = int(sys.argv[1])
label = sys.argv[2]

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/slow":
            time.sleep(0.35)
        body = f"{label}:ok\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass

class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True

with Server(("127.0.0.1", port), Handler) as httpd:
    httpd.serve_forever()
"#,
        )
        .unwrap();

        let make_manifest = |max_par: usize| -> String {
            format!(
                r#"version = 1
max_parallel_probes = {max_par}

[[services]]
name = "svc-a"
command = "python3 \"${{RIFF_WORKSPACE_ROOT}}/slow_server.py\" ${{PORT_A}} svc-a"
auto_port_var = "PORT_A"
ready_url = "http://127.0.0.1:${{PORT_A}}/health"
ready_timeout_ms = 5000

[[services]]
name = "svc-b"
command = "python3 \"${{RIFF_WORKSPACE_ROOT}}/slow_server.py\" ${{PORT_B}} svc-b"
auto_port_var = "PORT_B"
ready_url = "http://127.0.0.1:${{PORT_B}}/health"
ready_timeout_ms = 5000

[[probes]]
id = "probe-a"
kind = "http"
url = "http://127.0.0.1:${{PORT_A}}/slow"
uses_services = ["svc-a"]
expect_status = 200
body_contains = ["svc-a:ok"]

[[probes]]
id = "probe-b"
kind = "http"
url = "http://127.0.0.1:${{PORT_B}}/slow"
uses_services = ["svc-b"]
expect_status = 200
body_contains = ["svc-b:ok"]

[[probes]]
id = "restart-a"
kind = "restart_service"
service = "svc-a"

[[probes]]
id = "probe-a-after"
kind = "http"
url = "http://127.0.0.1:${{PORT_A}}/health"
uses_services = ["svc-a"]
expect_status = 200
body_contains = ["svc-a:ok"]
"#
            )
        };

        // Sequential baseline (`max_parallel_probes = 1`): two 350ms slow HTTP probes run back-to-back (>= 700ms).
        let seq_toml = make_manifest(1);
        std::fs::write(ws.join(".riff/verify.toml"), &seq_toml).unwrap();
        trust_verify_toml(&ws, seq_toml.as_bytes()).unwrap();
        let seq_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(seq_rec.verdict, Verdict::Pass, "{seq_rec:#?}");

        // Parallel Phase-2 wave (`max_parallel_probes = 2`): disjoint `svc-a` & `svc-b` run concurrently (~350ms).
        let par_toml = make_manifest(2);
        std::fs::write(ws.join(".riff/verify.toml"), &par_toml).unwrap();
        trust_verify_toml(&ws, par_toml.as_bytes()).unwrap();
        let par_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(par_rec.verdict, Verdict::Pass, "{par_rec:#?}");

        let expected_ids = vec!["probe-a", "probe-b", "restart-a", "probe-a-after"];
        let seq_ids: Vec<&str> = seq_rec.probes.iter().map(|p| p.id.as_str()).collect();
        let par_ids: Vec<&str> = par_rec.probes.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(seq_ids, expected_ids);
        assert_eq!(
            par_ids, expected_ids,
            "receipt probe order must strictly match manifest declaration order"
        );

        // Measure the Phase-2 slow wave duration directly via wall clock difference
        // between sequential and parallel runs (ignoring service startup jitter by
        // comparing total run times: sequential incurs +350ms extra probe time).
        assert!(
            seq_rec.probes[0].duration_ms >= 300 && seq_rec.probes[1].duration_ms >= 300,
            "expected both slow HTTP probes >= 300ms, got {:?}",
            seq_rec.probes
        );
        assert!(
            par_rec.duration_ms + 150 < seq_rec.duration_ms,
            "expected parallel Phase-2 run ({}ms) to beat sequential run ({}ms) by >150ms",
            par_rec.duration_ms,
            seq_rec.duration_ms
        );
    }
}
