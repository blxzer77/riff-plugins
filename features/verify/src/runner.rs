//! End-to-end verification orchestrator (`riff verify [run]`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::json;

use riff_core::decision::{
    Answer, DecisionPoint, DecisionProvider, DeterministicAnswer, Question, SafeAnswer, SafeSet,
};
use riff_core::runtime::AbortController;
use riff_core::state::{SessionId, unix_now};
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event, workspace_id};
use riff_core::workspace::{
    RiskTier, classify_risk_tier_deterministic, compute_digest, diff_against_base,
    ensure_no_symlink_components, resolve_workspace_root, scan_diff_for_test_weakening,
};

use crate::contract::evaluate_contract;
use crate::evidence::{EvidenceReceipt, ProbeReceipt, Verdict, write_receipt};
use crate::gate::clear_gate_blocks_on_pass;
use crate::harness::{VerifyManifest, parse_manifest, verify_toml_path};
use crate::probe::{ProbeContext, execute_probe};
use crate::process::{ManagedService, allocate_ephemeral_port, resolve_env_map};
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
}

struct ScratchCleanup(std::path::PathBuf);

impl Drop for ScratchCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn run_verification(cwd: &Path, opts: &RunOptions) -> Result<EvidenceReceipt, VerifyRunError> {
    let workspace_root = resolve_workspace_root(cwd);
    let manifest_path = verify_toml_path(&workspace_root);
    let verify_bytes = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(VerifyRunError::MissingHarness(
                workspace_root.display().to_string(),
            ));
        }
        Err(e) => {
            return Err(VerifyRunError::Io(format!(
                "cannot read {}: {e}",
                manifest_path.display()
            )));
        }
    };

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
    let risk_tier = classify_risk_with_decision(&pre_snap.changed_paths);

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
    // Allocate collision-free ephemeral loopback ports first so `[env]` can reference them.
    for svc in &manifest.services {
        if let Some(ref port_var) = svc.auto_port_var {
            let port = allocate_ephemeral_port()
                .map_err(|e| VerifyRunError::Io(format!("cannot allocate loopback port: {e}")))?;
            base_vars.insert(port_var.clone(), port.to_string());
        }
    }
    let vars = resolve_env_map(&base_vars, &manifest.env);

    let start = Instant::now();
    let ProbeRunOutput {
        mut probe_receipts,
        mut service_logs_tail,
        startup_failure,
    } = execute_services_and_probes(
        &manifest,
        &workspace_root,
        &scratch_dir,
        &vars,
        default_timeout,
        opts.probe_filter.as_deref(),
    );

    if let Some((svc_name, err_msg)) = startup_failure {
        probe_receipts.insert(
            0,
            ProbeReceipt {
                id: format!("service:{svc_name}"),
                kind: "service_startup".into(),
                passed: false,
                blocked: false,
                duration_ms: start.elapsed().as_millis() as u64,
                summary: err_msg,
                stderr_excerpt: service_logs_tail.get(&svc_name).cloned(),
            },
        );
    }

    // Compute post-run workspace snapshot (after services stop & flush, ignoring .riff/tmp and .riff/evidence).
    let post_snap = compute_digest(&workspace_root).map_err(VerifyRunError::Io)?;

    let any_failed = probe_receipts.iter().any(|p| !p.passed && !p.blocked);
    let any_blocked = probe_receipts.iter().any(|p| p.blocked);
    let all_probes_passed = !probe_receipts.is_empty() && !any_failed && !any_blocked;

    let is_full_suite = opts.probe_filter.is_none();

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
        verdict: if any_failed || probe_receipts.is_empty() {
            Verdict::Fail
        } else if any_blocked {
            Verdict::Blocked
        } else if all_probes_passed {
            Verdict::Pass
        } else {
            Verdict::Fail
        },
        duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
        probes: probe_receipts,
        service_logs_tail: BTreeMap::new(),
        weakening_findings: Vec::new(),
        contract_violations: Vec::new(),
    };

    // Evaluate `.riff/contract.toml` (when present/locked) or zero-config diff anti-weakening.
    // On purely tool-blocked runs (zero failed probes), evaluate boundaries & anti-weakening
    // without letting "verdict is BLOCKED (must be PASS)" downgrade Verdict::Blocked to Fail.
    let require_criteria = is_full_suite && receipt.verdict != Verdict::Blocked;
    let contract_report = evaluate_contract(&post_snap, Some(&receipt), require_criteria);
    if contract_report.present {
        receipt.contract_sha256 = contract_report.locked_sha256;
        receipt.weakening_findings = contract_report.weakening_findings;
        if !contract_report.passed {
            receipt.contract_violations = contract_report.violations;
            receipt.verdict = Verdict::Fail;
        }
    } else if post_snap.is_git
        && let Ok((_, diff_text)) = diff_against_base(&workspace_root, "HEAD")
    {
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

    if receipt.verdict != Verdict::Pass {
        receipt.service_logs_tail.append(&mut service_logs_tail);
    }

    // Always redact before both disk persistence AND returning to CLI stdout / MCP responses.
    let receipt = receipt.redacted();

    // Persist receipt: partial `--probe` runs write only under `runs/<run_id>/receipt.json`
    // so running one trivial probe can never overwrite `latest.json` to bypass delivery gates.
    if is_full_suite {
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
            let _ = riff_core::home::ensure_private_dir(parent);
        }
        let _ = std::fs::write(run_path, bytes);
    }

    // Record local privacy-safe telemetry.
    let mut tags = vec![format!("risk:{}", risk_tier.as_str())];
    if !is_full_suite {
        tags.push("partial_probe_run".into());
    }
    if !receipt.weakening_findings.is_empty() {
        tags.push("test_weakening".into());
    }
    if !receipt.contract_violations.is_empty() {
        tags.push("contract_violation".into());
    }
    let failed_items: Vec<String> = receipt
        .probes
        .iter()
        .filter(|p| !p.passed)
        .map(|p| p.id.clone())
        .collect();

    record_event(TelemetryEvent {
        timestamp_unix: receipt.timestamp_unix,
        kind: EventKind::VerifyRun,
        workspace_hash: workspace_id(&workspace_root),
        workspace_digest: Some(receipt.workspace_digest.clone()),
        session_id: opts.session_override.clone(),
        verdict: receipt.verdict.as_str().to_string(),
        failed_items,
        tags,
        duration_ms: Some(receipt.duration_ms),
        note: None,
    });

    Ok(receipt)
}

struct ProbeRunOutput {
    probe_receipts: Vec<ProbeReceipt>,
    service_logs_tail: BTreeMap<String, String>,
    startup_failure: Option<(String, String)>,
}

fn execute_services_and_probes(
    manifest: &VerifyManifest,
    workspace_root: &Path,
    scratch_dir: &Path,
    vars: &BTreeMap<String, String>,
    default_timeout: Duration,
    probe_filter: Option<&str>,
) -> ProbeRunOutput {
    let mut services: BTreeMap<String, ManagedService> = BTreeMap::new();
    for svc_spec in &manifest.services {
        let mut svc = match ManagedService::new(
            svc_spec.clone(),
            workspace_root.to_path_buf(),
            vars.clone(),
            scratch_dir,
        ) {
            Ok(s) => s,
            Err(e) => {
                let tails = collect_service_tails(&mut services);
                return ProbeRunOutput {
                    probe_receipts: Vec::new(),
                    service_logs_tail: tails,
                    startup_failure: Some((svc_spec.name.clone(), e.to_string())),
                };
            }
        };
        if let Err(err) = svc.start() {
            let mut tails = collect_service_tails(&mut services);
            let this_tail = svc.log_tail(4096);
            if !this_tail.is_empty() {
                tails.insert(svc_spec.name.clone(), this_tail);
            }
            return ProbeRunOutput {
                probe_receipts: Vec::new(),
                service_logs_tail: tails,
                startup_failure: Some((svc_spec.name.clone(), err)),
            };
        }
        services.insert(svc_spec.name.clone(), svc);
    }

    let mut cookie_jars = BTreeMap::new();
    let mut receipts = Vec::new();
    {
        let mut ctx = ProbeContext {
            workspace_root,
            scratch_dir,
            vars,
            services: &mut services,
            cookie_jars: &mut cookie_jars,
            default_timeout,
        };
        for probe in &manifest.probes {
            if let Some(only) = probe_filter
                && probe.id() != only
            {
                continue;
            }
            receipts.push(execute_probe(probe, &mut ctx));
        }
    }

    let tails = collect_service_tails(&mut services);
    ProbeRunOutput {
        probe_receipts: receipts,
        service_logs_tail: tails,
        startup_failure: None,
    }
}

fn collect_service_tails(
    services: &mut BTreeMap<String, ManagedService>,
) -> BTreeMap<String, String> {
    let mut tails = BTreeMap::new();
    for (name, svc) in services.iter_mut() {
        svc.stop();
        let tail = svc.log_tail(4096);
        if !tail.is_empty() {
            tails.insert(name.clone(), tail);
        }
    }
    tails
}

const RISK_OPTIONS: [(&str, &str); 4] = [
    (
        "trivial_docs",
        "Only documentation or plain-text files changed",
    ),
    (
        "standard_code",
        "General application or library source code changed",
    ),
    (
        "stateful_or_migration",
        "Database schema, migrations, storage, or persistent state changed",
    ),
    (
        "security_or_concurrency",
        "Authentication, permissions, cryptography, locks, hooks, or process management changed",
    ),
];

fn classify_risk_with_decision(changed_paths: &[String]) -> RiskTier {
    let deterministic = classify_risk_tier_deterministic(changed_paths);
    if changed_paths.is_empty() {
        return deterministic;
    }
    let Some(cfg) = riff_core::runtime::config() else {
        return deterministic;
    };
    let provider = DecisionProvider::from_config(cfg.decision.clone());
    let question = Question::choice(
        "Classify the highest verification risk tier of state.changedPaths.",
        &RISK_OPTIONS,
    );
    let questions = BTreeMap::from([("tier".to_string(), question)]);
    let det_map = BTreeMap::from([(
        "tier".to_string(),
        DeterministicAnswer::Choice(deterministic.as_str().to_string()),
    )]);
    let safe = SafeSet::any().with(
        "tier",
        SafeAnswer::Choice(RISK_OPTIONS.iter().map(|(id, _)| id.to_string()).collect()),
    );
    let state = json!({ "changedPaths": changed_paths });
    let abort = AbortController::default();
    let outcome = riff_core::runtime::block_on(async move {
        provider
            .decide(
                DecisionPoint::VerifyRiskTier,
                state,
                questions,
                &det_map,
                &safe,
                &abort,
            )
            .await
    });
    riff_core::decision::log::log_outcome(DecisionPoint::VerifyRiskTier, &outcome);

    if let Some(Answer::Choice { choice, .. }) = outcome.answers().and_then(|a| a.get("tier")) {
        match choice.as_str() {
            "trivial_docs" => return RiskTier::TrivialDocs,
            "standard_code" => return RiskTier::StandardCode,
            "stateful_or_migration" => return RiskTier::StatefulOrMigration,
            "security_or_concurrency" => return RiskTier::SecurityOrConcurrency,
            _ => {}
        }
    }
    deterministic
}
