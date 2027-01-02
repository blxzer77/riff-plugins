//! Diff-bound Delivery Gate (`riff verify gate --stage stop|pre-commit|ci`)
//! with partial-staging rejection on `pre-commit` and a dual bounded
//! loop-breaker on host `Stop` hooks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use riff_core::settings::{GateMode, ReviewMode};
use riff_core::state::{
    Locked, SESSION_RETENTION, SessionId, gates_dir, prune_state_dir, unix_now,
};
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event, workspace_id, workspace_name};
use riff_core::workspace::{
    RiskTier, WeakeningFinding, WorkspaceSnapshot, classify_risk_tier_with_diff, compute_digest,
    diff_against_base, ensure_no_symlink_components, glob_matches, resolve_workspace_root,
    scan_diff_for_test_weakening,
};

use crate::contract::{
    CONTRACT_REL_PATH, HOOK_INLINE_CMD_BUDGET, InlineCmdPolicy,
    contract_allows_trivial_docs_fast_path, evaluate_contract_with_policy, resolve_contract_toml,
};
use crate::evidence::{Verdict, VerifiedReceipt, load_verified_latest_receipt};
use crate::feedback::{FailurePacket, build_failure_packet, render_hook_reason};
use crate::harness::{
    HarnessSource, ProbeTier, VERIFY_REL_PATH, parse_manifest, read_resolved_file,
    resolve_verify_toml,
};
use crate::overlay::task_contract_locked_or_present;
use crate::review::{
    FindingSeverity, ReviewReceipt, ReviewVerdict, VerifiedReviewReceipt,
    load_verified_review_receipt, scan_high_risk_diff,
};
use crate::session_mutations::{
    read_session_telemetry_context, record_gate_outcome_in_session, resolve_telemetry_context,
};
use crate::trust::{
    TrustError, check_contract_lock, check_verify_trust, sibling_locked_contract_sha256,
    sibling_trusted_harness_sha256, trusted_harness_sha256,
};

/// Maximum UTF-8 byte length for hook-facing `Stop` / `PreCommit` reason strings
/// (well below host spilling thresholds such as Codex's 2,500-token hook cap).
pub const MAX_HOOK_REASON_BYTES: usize = 1_200;

const MAX_REASON_PATHS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateStage {
    Stop,
    PreCommit,
    Ci,
}

impl GateStage {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "stop" => Ok(GateStage::Stop),
            "pre-commit" | "pre_commit" => Ok(GateStage::PreCommit),
            "ci" => Ok(GateStage::Ci),
            other => Err(format!(
                "unknown gate stage `{other}` (expected `stop`, `pre-commit`, or `ci`)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            GateStage::Stop => "stop",
            GateStage::PreCommit => "pre-commit",
            GateStage::Ci => "ci",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GateSessionState {
    pub total_stop_blocks: u32,
    pub per_digest_blocks: BTreeMap<String, u32>,
    pub degraded: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub degraded_digests: BTreeSet<String>,
    #[serde(default)]
    pub continuity_nudges: u32,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub continuity_nudged_digests: BTreeSet<String>,
    pub updated_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum GateDecision {
    Allow {
        note: String,
    },
    Warn {
        reason: String,
    },
    DegradedAllow {
        warning: String,
    },
    Block {
        reason: String,
        reasons: Vec<String>,
    },
}

impl GateDecision {
    pub fn is_blocking(&self) -> bool {
        matches!(self, GateDecision::Block { .. })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct GateAttribution<'a> {
    host: Option<&'a str>,
    model: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
fn record_gate_event(
    workspace_root: &Path,
    digest: &str,
    session_override: Option<&str>,
    sid: &SessionId,
    attr: GateAttribution<'_>,
    verdict: &str,
    tags: Vec<String>,
    note: Option<String>,
) {
    let sess_ctx = resolve_telemetry_context(
        attr.host,
        attr.model,
        read_session_telemetry_context(workspace_root, session_override),
    );
    let is_block = verdict == "BLOCK";
    let is_cb = tags.iter().any(|t| t == "stop_gate_circuit_breaker");
    let is_weakening = tags.iter().any(|t| t == "test_weakening");
    record_gate_outcome_in_session(
        workspace_root,
        session_override,
        is_block,
        is_cb,
        is_weakening,
    );
    record_event(TelemetryEvent {
        timestamp_unix: unix_now(),
        kind: EventKind::GateCheck,
        workspace_hash: workspace_id(workspace_root),
        workspace_name: workspace_name(workspace_root),
        workspace_digest: Some(digest.to_string()),
        session_id: Some(sid.as_str().to_string()),
        turn_id: sess_ctx.turn_id,
        host: sess_ctx.host,
        model: sess_ctx.model,
        verdict: verdict.to_string(),
        skills: sess_ctx.skills,
        failed_items: Vec::new(),
        tags,
        duration_ms: None,
        note,
        ..Default::default()
    });
}

fn gate_state_path(session_id: &SessionId, workspace_root: &Path) -> PathBuf {
    let key = format!("{}-{}", session_id.as_str(), workspace_id(workspace_root));
    gates_dir().join(format!("{key}.json"))
}

pub fn clear_gate_blocks_on_pass(session_id: &SessionId, workspace_root: &Path) {
    let path = gate_state_path(session_id, workspace_root);
    if let Ok(mut locked) = Locked::<GateSessionState>::open(path) {
        locked.value = GateSessionState {
            total_stop_blocks: 0,
            per_digest_blocks: BTreeMap::new(),
            degraded: false,
            degraded_digests: BTreeSet::new(),
            continuity_nudges: 0,
            continuity_nudged_digests: BTreeSet::new(),
            updated_at: unix_now(),
        };
        let _ = locked.store();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateOptions {
    pub require_harness: bool,
    pub check_staging: bool,
    /// Three-state session mutation attribution:
    /// - `Some(true)`: session mutated workspace in the current turn
    /// - `Some(false)`: read-only session turn (`Stop` allows with `read_only_session`)
    /// - `None`: unknown / legacy fallback
    pub session_mutated: Option<bool>,
}

impl Default for GateOptions {
    fn default() -> Self {
        Self {
            require_harness: false,
            check_staging: true,
            session_mutated: None,
        }
    }
}

pub fn evaluate_gate(
    cwd: &Path,
    stage: GateStage,
    session_override: Option<&str>,
    require_harness: bool,
) -> GateDecision {
    evaluate_gate_with_options(
        cwd,
        stage,
        session_override,
        GateOptions {
            require_harness,
            check_staging: true,
            session_mutated: None,
        },
    )
}

pub fn evaluate_gate_with_options(
    cwd: &Path,
    stage: GateStage,
    session_override: Option<&str>,
    opts: GateOptions,
) -> GateDecision {
    evaluate_gate_with_attribution(cwd, stage, session_override, opts, None, None)
}

pub fn default_inline_cmd_policy_for_stage(stage: GateStage) -> InlineCmdPolicy {
    match stage {
        GateStage::Stop | GateStage::PreCommit => InlineCmdPolicy::Budget(HOOK_INLINE_CMD_BUDGET),
        GateStage::Ci => InlineCmdPolicy::Full,
    }
}

pub fn evaluate_gate_with_attribution(
    cwd: &Path,
    stage: GateStage,
    session_override: Option<&str>,
    opts: GateOptions,
    host_override: Option<&str>,
    model_override: Option<&str>,
) -> GateDecision {
    evaluate_gate_with_policy(
        cwd,
        stage,
        session_override,
        opts,
        host_override,
        model_override,
        default_inline_cmd_policy_for_stage(stage),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_gate_with_policy(
    cwd: &Path,
    stage: GateStage,
    session_override: Option<&str>,
    opts: GateOptions,
    host_override: Option<&str>,
    model_override: Option<&str>,
    inline_cmd_policy: InlineCmdPolicy,
) -> GateDecision {
    let attr = GateAttribution {
        host: host_override,
        model: model_override,
    };
    let require_harness = opts.require_harness;
    let workspace_root = resolve_workspace_root(cwd);
    let gate_cfg = riff_core::runtime::config()
        .and_then(|c| c.gate.clone())
        .unwrap_or_default();

    if gate_cfg.mode() == GateMode::Off && matches!(stage, GateStage::Stop | GateStage::PreCommit) {
        return GateDecision::Allow {
            note: "delivery gate mode is `off`".into(),
        };
    }

    let snapshot = match compute_digest(&workspace_root) {
        Ok(s) => s,
        Err(e) => {
            return GateDecision::Warn {
                reason: format!("cannot compute workspace digest: {e}"),
            };
        }
    };

    let local_verify_symlink_err =
        ensure_no_symlink_components(&workspace_root, Path::new(VERIFY_REL_PATH)).err();
    let resolved_verify = if local_verify_symlink_err.is_none() {
        resolve_verify_toml(&workspace_root)
    } else {
        None
    };
    let verify_source = resolved_verify.as_ref().map(|r| r.source);
    let (verify_bytes, verify_read_err) = match (&local_verify_symlink_err, &resolved_verify) {
        (Some(err), _) => (None, Some(err.clone())),
        (None, Some(resolved)) => {
            match read_resolved_file(&workspace_root, VERIFY_REL_PATH, resolved) {
                Ok(bytes) => (Some(bytes), None),
                Err(err) => (None, Some(err)),
            }
        }
        (None, None) => (None, None),
    };
    let prior_trusted_sha = trusted_harness_sha256(&workspace_root).or_else(|| {
        if verify_bytes.is_none() && snapshot.changed_paths.iter().any(|p| p == VERIFY_REL_PATH) {
            sibling_trusted_harness_sha256(&workspace_root)
        } else {
            None
        }
    });

    let local_contract_symlink =
        ensure_no_symlink_components(&workspace_root, Path::new(CONTRACT_REL_PATH)).is_err();
    let resolved_contract = if !local_contract_symlink {
        resolve_contract_toml(&workspace_root)
    } else {
        None
    };
    let contract_source = resolved_contract.as_ref().map(|r| r.source);
    let contract_bytes = resolved_contract
        .as_ref()
        .and_then(|r| read_resolved_file(&workspace_root, CONTRACT_REL_PATH, r).ok());
    let contract_locked_or_present = local_contract_symlink
        || contract_bytes.is_some()
        || check_contract_lock(&workspace_root, None).is_err()
        || (snapshot
            .changed_paths
            .iter()
            .any(|p| p == CONTRACT_REL_PATH)
            && sibling_locked_contract_sha256(&workspace_root).is_some())
        || task_contract_locked_or_present(&workspace_root);

    let mut cached_head_diff: Option<Option<String>> = None;

    let review_settings = riff_core::runtime::config()
        .and_then(|c| c.verify.as_ref().map(|v| v.review()))
        .unwrap_or_default();
    let baseline_risk = classify_risk_tier_with_diff(&snapshot.changed_paths, "");
    let risk_tier = if review_settings.mode() != ReviewMode::Off
        && !snapshot.changed_paths.is_empty()
        && !matches!(
            baseline_risk,
            RiskTier::TrivialDocs | RiskTier::SecurityOrConcurrency
        )
        && !review_settings.matches_risk_tier(baseline_risk)
    {
        let mut risk_diff =
            load_cached_head_diff(&mut cached_head_diff, &workspace_root, &snapshot)
                .unwrap_or_default()
                .to_string();
        if !snapshot.untracked_paths.is_empty() {
            crate::review::append_untracked_synthetic_diffs(
                &workspace_root,
                &snapshot.untracked_paths,
                &mut risk_diff,
            );
        }
        if risk_diff.is_empty() {
            baseline_risk
        } else {
            classify_risk_tier_with_diff(&snapshot.changed_paths, &risk_diff)
        }
    } else {
        baseline_risk
    };
    let review_applicable = review_settings.mode() != ReviewMode::Off
        && !snapshot.changed_paths.is_empty()
        && review_settings.matches_risk_tier(risk_tier);

    // Trust-aware harness activation:
    // - An untrusted `.riff/verify.toml` from a freshly cloned repo never blocks `Stop`
    //   hooks (avoiding nagging users/agents to blindly trust untrusted repos).
    // - Once trusted, modifying or deleting `.riff/verify.toml` keeps the gate active
    //   so deleting the harness cannot silently disable delivery verification.
    let source_suffix = |src: Option<HarnessSource>| -> String {
        match src {
            Some(s) if s != HarnessSource::Local => format!(" (source: {})", s.as_str()),
            _ => String::new(),
        }
    };
    let (verify_active, verify_trust_violation, expected_harness_sha) = if let Some(read_err) =
        verify_read_err
    {
        (true, Some(read_err), None)
    } else {
        match (verify_bytes.as_deref(), prior_trusted_sha) {
            (Some(bytes), prior_sha) => match check_verify_trust(&workspace_root, bytes) {
                Ok(sha) => (true, None, Some(sha)),
                Err(TrustError::UntrustedHarness { actual }) => {
                    if let Some(trusted) = prior_sha {
                        if actual != trusted {
                            (
                                true,
                                Some(format!(
                                    "{}{}",
                                    TrustError::ModifiedHarness { trusted, actual },
                                    source_suffix(verify_source)
                                )),
                                None,
                            )
                        } else {
                            (true, None, Some(trusted))
                        }
                    } else if require_harness || stage == GateStage::Ci {
                        (
                            true,
                            Some(format!(
                                "`.riff/verify.toml` is not trusted yet{}; inspect it and run `riff verify trust`",
                                source_suffix(verify_source)
                            )),
                            None,
                        )
                    } else {
                        (false, None, None)
                    }
                }
                Err(err) => (
                    true,
                    Some(format!("{err}{}", source_suffix(verify_source))),
                    None,
                ),
            },
            (None, Some(trusted_sha)) => (
                true,
                Some(format!(
                    "previously trusted `.riff/verify.toml` (sha256={}) was deleted from workspace",
                    &trusted_sha[..trusted_sha.len().min(12)]
                )),
                Some(trusted_sha),
            ),
            (None, None) => (false, None, None),
        }
    };

    // Read-only session attribution: on `Stop` ONLY, when this session performed
    // zero workspace mutations in the current turn (and no trusted harness was
    // tampered/deleted), allow immediately so unrelated dirty files never trigger
    // Stop loops or circuit breakers. `PreCommit` and `Ci` are NEVER skipped.
    if stage == GateStage::Stop
        && opts.session_mutated == Some(false)
        && verify_trust_violation.is_none()
    {
        if verify_active || contract_locked_or_present || require_harness || review_applicable {
            let sid = SessionId::resolve(
                session_override,
                &workspace_root,
                std::time::SystemTime::now(),
            );
            record_gate_event(
                &workspace_root,
                &snapshot.digest,
                session_override,
                &sid,
                attr,
                "ALLOW",
                vec![
                    "read_only_session".into(),
                    format!("stage:{}", stage.as_str()),
                ],
                None,
            );
        }
        return GateDecision::Allow {
            note: "read-only session: no workspace mutations in this turn".into(),
        };
    }

    // Unconfigured repositories (and untrusted harnesses on `Stop`) are never broken
    // by global host hooks unless `--require-harness` or `--stage ci` is requested.
    // On dirty git diffs, explicit test skip/ignore markers still block while heuristic
    // assertion-count drops downgrade to non-blocking `Warn` (no contract opts in).
    if !verify_active
        && !contract_locked_or_present
        && !require_harness
        && stage != GateStage::Ci
        && !review_applicable
    {
        if let Some(diff_text) =
            load_cached_head_diff(&mut cached_head_diff, &workspace_root, &snapshot)
        {
            let weakening = scan_diff_for_test_weakening(diff_text);
            let (blocking, advisory) = split_contractless_weakening(&weakening);
            if !blocking.is_empty() {
                return finalize_failure(
                    &workspace_root,
                    &snapshot.digest,
                    stage,
                    gate_cfg.mode(),
                    gate_cfg.max_stop_blocks_per_digest(),
                    gate_cfg.max_total_stop_blocks(),
                    session_override,
                    attr,
                    blocking,
                    Vec::new(),
                    None,
                    vec!["test_weakening".into()],
                );
            }
            if !advisory.is_empty() {
                return emit_advisory_warn(
                    &workspace_root,
                    &snapshot.digest,
                    stage,
                    session_override,
                    attr,
                    advisory,
                    vec!["assertion_reduction_warn".into()],
                );
            }
        }
        return GateDecision::Allow {
            note: if verify_bytes.is_some() {
                format!(
                    "`.riff/verify.toml`{} is untrusted; Stop gate inactive until `riff verify trust`",
                    source_suffix(verify_source)
                )
            } else {
                "no `.riff/verify.toml` or `.riff/contract.toml` in workspace".into()
            },
        };
    }

    // Clean workspace with no active contract requires no stop-hook block (unless a
    // previously trusted harness was deleted or tampered with).
    if stage == GateStage::Stop
        && snapshot.changed_paths.is_empty()
        && !contract_locked_or_present
        && verify_trust_violation.is_none()
    {
        return GateDecision::Allow {
            note: "workspace has no uncommitted changes".into(),
        };
    }

    // Docs-only fast path on `Stop`/`PreCommit` (never `Ci`), including repos with a
    // baseline `.riff/contract.toml` or `.riff/task-contract.toml` when contract lock
    // & boundaries pass, `docs_fast_path` is enabled (default `true`), no `.riff/**`
    // files changed, all changes are `TrivialDocs`, and no trusted `.riff/verify.toml`
    // probe explicitly targets a changed docs file via `when_changed`.
    let has_riff_path = snapshot
        .changed_paths
        .iter()
        .any(|p| p == ".riff" || p.starts_with(".riff/"));
    let review_enforces_docs = review_settings.mode() == ReviewMode::Enforce
        && review_settings.matches_risk_tier(RiskTier::TrivialDocs);
    if stage != GateStage::Ci
        && verify_trust_violation.is_none()
        && !snapshot.changed_paths.is_empty()
        && !has_riff_path
        && !review_enforces_docs
        && risk_tier == RiskTier::TrivialDocs
        && !(verify_active
            && any_probe_when_changed_matches(verify_bytes.as_deref(), &snapshot.changed_paths))
        && (!contract_locked_or_present || contract_allows_trivial_docs_fast_path(&snapshot))
    {
        let sid = SessionId::resolve(
            session_override,
            &workspace_root,
            std::time::SystemTime::now(),
        );
        record_gate_event(
            &workspace_root,
            &snapshot.digest,
            session_override,
            &sid,
            attr,
            "ALLOW",
            vec![
                "fast_path:trivial_docs".into(),
                format!("stage:{}", stage.as_str()),
            ],
            None,
        );
        return GateDecision::Allow {
            note: "only documentation paths changed (`fast_path:trivial_docs`)".into(),
        };
    }

    let mut reasons = Vec::new();
    let mut non_verdict_reasons = Vec::new();
    let mut tags = Vec::new();
    if let Some(src) = verify_source
        && src != HarnessSource::Local
    {
        tags.push(format!("harness_source:{}", src.as_str()));
    }
    if let Some(src) = contract_source
        && src != HarnessSource::Local
    {
        tags.push(format!("contract_source:{}", src.as_str()));
    }
    let mut advisory_warnings = Vec::new();
    let mut advisory_tags = Vec::new();

    if let Some(trust_err) = verify_trust_violation {
        tags.push("harness_trust_violation".into());
        non_verdict_reasons.push(trust_err.clone());
        reasons.push(trust_err);
    }

    // Pre-commit staging integrity guard (only enforced when `check_staging` is true,
    // i.e. from the real `.git/hooks/pre-commit` after Git finalizes the index; host
    // `PreToolUse` hooks run before `git add` / `git commit -a` executes and skip it).
    // Only same-file partial staging (`MM`) hard-blocks; unrelated unstaged tracked files
    // and untracked files emit non-blocking warnings so agents can commit their own files
    // cleanly without staging or stashing another session's work.
    if stage == GateStage::PreCommit && opts.check_staging && snapshot.is_git {
        if !snapshot.partially_staged_paths.is_empty() {
            tags.push("partial_staging".into());
            let msg = format!(
                "partially staged files ({}) differ between Git index and working tree; stage verified hunks (`git add <file>`) or stash unstaged edits and re-run `riff verify`",
                format_path_list(&snapshot.partially_staged_paths, MAX_REASON_PATHS)
            );
            non_verdict_reasons.push(msg.clone());
            reasons.push(msg);
        }
        let unrelated_unstaged: Vec<&String> = snapshot
            .unstaged_tracked_paths
            .iter()
            .filter(|p| !snapshot.partially_staged_paths.contains(p))
            .collect();
        if !unrelated_unstaged.is_empty() {
            advisory_tags.push("unstaged_files_warn".into());
            advisory_warnings.push(format!(
                "unstaged tracked changes remain in {} (not included in this commit)",
                format_path_list(&unrelated_unstaged, MAX_REASON_PATHS)
            ));
        }
        if !snapshot.untracked_paths.is_empty() {
            advisory_tags.push("untracked_files_warn".into());
            advisory_warnings.push(format!(
                "untracked files {} are present in the workspace (not included in this commit)",
                format_path_list(&snapshot.untracked_paths, MAX_REASON_PATHS)
            ));
        }
    }

    let verified_receipt = load_verified_latest_receipt(&workspace_root);
    let (receipt_opt, receipt_tamper_err) = match &verified_receipt {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(err) => (None, Some(err.as_str())),
    };

    let mut reported_missing_receipt = false;
    let mut reported_tampered_receipt = false;
    let mut reported_stale_receipt = false;
    let mut reported_failed_verdict = false;
    let mut failure_packet: Option<FailurePacket> = None;

    if verify_active || require_harness || stage == GateStage::Ci {
        match &verified_receipt {
            VerifiedReceipt::Missing => {
                reported_missing_receipt = true;
                tags.push("missing_evidence".into());
                let msg = match verify_source {
                    Some(src) if src != HarnessSource::Local => format!(
                        "no verification receipt at `.riff/evidence/latest.json` (active harness from `{}`); run `riff verify` before finishing or committing",
                        src.as_str()
                    ),
                    _ => "no verification receipt at `.riff/evidence/latest.json`; run `riff verify` before finishing or committing".to_string(),
                };
                non_verdict_reasons.push(msg.clone());
                reasons.push(msg);
            }
            VerifiedReceipt::Tampered(err) => {
                reported_tampered_receipt = true;
                tags.push("tampered_evidence".into());
                non_verdict_reasons.push(err.clone());
                reasons.push(err.clone());
            }
            VerifiedReceipt::Valid(rec) => {
                if let Some(ref exp_sha) = expected_harness_sha
                    && rec.harness_sha256 != *exp_sha
                {
                    reported_stale_receipt = true;
                    tags.push("stale_evidence".into());
                    let msg = "verification receipt was produced for an older `.riff/verify.toml`; re-run `riff verify`".to_string();
                    non_verdict_reasons.push(msg.clone());
                    reasons.push(msg);
                }
                if rec.workspace_digest != snapshot.digest {
                    reported_stale_receipt = true;
                    tags.push("stale_evidence".into());
                    let msg = format!(
                        "verification receipt is stale for current workspace edits (receipt={}, current={}); re-run `riff verify`",
                        short_digest(&rec.workspace_digest),
                        short_digest(&snapshot.digest)
                    );
                    non_verdict_reasons.push(msg.clone());
                    reasons.push(msg);
                }
                if rec.tier == Some(ProbeTier::Fast) {
                    tags.push("tier_fast_not_allowed_gate".into());
                    let msg = "fast-tier verification receipt (`--tier fast`) is for inner-loop iteration only and cannot satisfy delivery gates; run `riff verify` or `riff verify --tier full`".to_string();
                    non_verdict_reasons.push(msg.clone());
                    reasons.push(msg);
                }
                if stage == GateStage::Ci && rec.incremental {
                    tags.push("incremental_not_allowed_ci".into());
                    let msg = "incremental verification receipt is not accepted in CI; run `riff verify --full`".to_string();
                    non_verdict_reasons.push(msg.clone());
                    reasons.push(msg);
                }
                if rec.external_target {
                    tags.push("external_target_receipt".into());
                    let msg = "verification receipt targeted an external URL / skipped local services and cannot satisfy local delivery gates; re-run `riff verify` locally without `--target-url` or `RIFF_TARGET_URL`".to_string();
                    non_verdict_reasons.push(msg.clone());
                    reasons.push(msg);
                }
                if rec.verdict != Verdict::Pass {
                    reported_failed_verdict = true;
                    tags.push(format!(
                        "verdict_{}",
                        rec.verdict.as_str().to_ascii_lowercase()
                    ));
                    failure_packet = Some(build_failure_packet(rec, Some(&workspace_root)));
                    let failed: Vec<&str> = rec
                        .probes
                        .iter()
                        .filter(|p| !p.skipped && !p.passed)
                        .map(|p| p.id.as_str())
                        .collect();
                    reasons.push(format!(
                        "latest verification verdict is `{}` (failed probes: {}); fix the failure and re-run `riff verify`",
                        rec.verdict.as_str(),
                        format_path_list(&failed, MAX_REASON_PATHS)
                    ));
                }
            }
        }
    }

    if contract_locked_or_present {
        let report = evaluate_contract_with_policy(
            &snapshot,
            receipt_opt,
            receipt_tamper_err,
            true,
            inline_cmd_policy,
        );
        if !report.warnings.is_empty() {
            advisory_tags.push("hollow_tests_warn".into());
            advisory_warnings.extend(report.warnings.iter().cloned());
        }
        if !report.passed {
            let deduped_violations = compact_contract_violations(
                report.violations,
                reported_missing_receipt,
                reported_tampered_receipt,
                reported_stale_receipt,
                reported_failed_verdict,
                receipt_tamper_err,
            );
            let deduped_unmet =
                compact_unmet_criteria(report.unmet_criteria, reported_failed_verdict);
            if !report.weakening_findings.is_empty() {
                tags.push("test_weakening".into());
            }
            if !deduped_violations.is_empty() {
                tags.push("contract_violation".into());
                non_verdict_reasons.extend(deduped_violations.iter().cloned());
                reasons.extend(deduped_violations);
            }
            if !deduped_unmet.is_empty() {
                tags.push("criteria_unmet".into());
                non_verdict_reasons.extend(deduped_unmet.iter().cloned());
                reasons.extend(deduped_unmet);
            }
        }
    } else if let Some(diff_text) =
        load_cached_head_diff(&mut cached_head_diff, &workspace_root, &snapshot)
    {
        let weakening = scan_diff_for_test_weakening(diff_text);
        let (blocking, advisory) = split_contractless_weakening(&weakening);
        if !blocking.is_empty() {
            tags.push("test_weakening".into());
            non_verdict_reasons.extend(blocking.iter().cloned());
            reasons.extend(blocking);
        }
        if !advisory.is_empty() {
            advisory_tags.push("assertion_reduction_warn".into());
            advisory_warnings.extend(advisory);
        }
    }

    // Risk-gated independent review integration (zero overhead when `ReviewMode::Off`).
    if review_applicable {
        match review_settings.mode() {
            ReviewMode::Off => {}
            ReviewMode::Advisory => {
                evaluate_review_advisory(
                    &workspace_root,
                    &snapshot,
                    cached_head_diff.as_ref().and_then(Option::as_deref),
                    &mut advisory_warnings,
                    &mut advisory_tags,
                );
            }
            ReviewMode::Enforce => {
                if let Some((tag, msg)) = evaluate_review_enforce(&workspace_root, &snapshot) {
                    tags.push(tag);
                    non_verdict_reasons.push(msg.clone());
                    reasons.push(msg);
                }
            }
        }
    }

    // If a FAIL/BLOCKED receipt has zero failing probes (e.g. contract-only FAIL) and no
    // other gate reasons were collected, surface the receipt's own contract violations
    // and unmet criteria.
    if let Some(ref pkt) = failure_packet
        && pkt.items.is_empty()
        && non_verdict_reasons.is_empty()
        && let Some(rec) = receipt_opt
    {
        non_verdict_reasons.extend(rec.contract_violations.iter().cloned());
        non_verdict_reasons.extend(rec.unmet_criteria.iter().cloned());
    }

    if reasons.is_empty() {
        let sid = SessionId::resolve(
            session_override,
            &workspace_root,
            std::time::SystemTime::now(),
        );
        clear_gate_blocks_on_pass(&sid, &workspace_root);
        if !advisory_warnings.is_empty() {
            return emit_advisory_warn(
                &workspace_root,
                &snapshot.digest,
                stage,
                session_override,
                attr,
                advisory_warnings,
                advisory_tags,
            );
        }
        let mut allow_tags = vec![format!("stage:{}", stage.as_str())];
        let mut inherited_parts = Vec::new();
        if let Some(src) = verify_source
            && src != HarnessSource::Local
        {
            allow_tags.push(format!("harness_source:{}", src.as_str()));
            inherited_parts.push(format!("harness: {}", src.as_str()));
        }
        if let Some(src) = contract_source
            && src != HarnessSource::Local
        {
            allow_tags.push(format!("contract_source:{}", src.as_str()));
            inherited_parts.push(format!("contract: {}", src.as_str()));
        }
        record_gate_event(
            &workspace_root,
            &snapshot.digest,
            session_override,
            &sid,
            attr,
            "ALLOW",
            allow_tags,
            None,
        );
        let inherited_note = if inherited_parts.is_empty() {
            String::new()
        } else {
            format!(" ({})", inherited_parts.join(", "))
        };
        return GateDecision::Allow {
            note: format!(
                "fresh PASS verification receipt matches `{}`{inherited_note}",
                short_digest(&snapshot.digest)
            ),
        };
    }

    finalize_failure(
        &workspace_root,
        &snapshot.digest,
        stage,
        gate_cfg.mode(),
        gate_cfg.max_stop_blocks_per_digest(),
        gate_cfg.max_total_stop_blocks(),
        session_override,
        attr,
        reasons,
        non_verdict_reasons,
        failure_packet.as_ref(),
        tags,
    )
}

fn load_cached_head_diff<'a>(
    cache: &'a mut Option<Option<String>>,
    workspace_root: &Path,
    snapshot: &WorkspaceSnapshot,
) -> Option<&'a str> {
    cache
        .get_or_insert_with(|| {
            if snapshot.is_git && !snapshot.changed_paths.is_empty() {
                diff_against_base(workspace_root, "HEAD")
                    .ok()
                    .map(|(_, diff)| diff)
            } else {
                None
            }
        })
        .as_deref()
}

fn any_probe_when_changed_matches(verify_bytes: Option<&[u8]>, changed_paths: &[String]) -> bool {
    if changed_paths.is_empty() {
        return false;
    }
    let Some(bytes) = verify_bytes else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let Ok(manifest) = parse_manifest(text) else {
        return false;
    };
    let normalized: Vec<String> = changed_paths
        .iter()
        .map(|p| p.trim_start_matches("./").replace('\\', "/"))
        .collect();
    manifest.probes.iter().any(|probe| {
        let globs = probe.when_changed();
        !globs.is_empty()
            && globs
                .iter()
                .any(|pat| normalized.iter().any(|path| glob_matches(pat, path)))
    })
}

fn evaluate_review_advisory(
    workspace_root: &Path,
    snapshot: &WorkspaceSnapshot,
    cached_head_diff: Option<&str>,
    advisory_warnings: &mut Vec<String>,
    advisory_tags: &mut Vec<String>,
) {
    if let VerifiedReviewReceipt::Valid(rev) = load_verified_review_receipt(workspace_root)
        && rev.workspace_digest == snapshot.digest
    {
        if rev.total_findings() > 0 || rev.verdict != ReviewVerdict::Pass {
            advisory_tags.push("review_advisory".into());
            advisory_warnings.push(format_review_advisory_from_receipt(&rev));
        }
        return;
    }

    let mut diff_text = if let Some(diff) = cached_head_diff {
        diff.to_string()
    } else if snapshot.is_git {
        diff_against_base(workspace_root, "HEAD")
            .map(|(_, diff)| diff)
            .unwrap_or_default()
    } else {
        String::new()
    };
    crate::review::append_untracked_synthetic_diffs(
        workspace_root,
        &snapshot.untracked_paths,
        &mut diff_text,
    );

    let findings = scan_high_risk_diff(&diff_text);
    if findings.is_empty() {
        return;
    }
    advisory_tags.push("review_advisory".into());
    let first = &findings[0];
    let loc = match first.line {
        Some(line) => format!("{}:{line}", first.file),
        None => first.file.clone(),
    };
    let more = if findings.len() > 1 {
        format!(" (+{} more)", findings.len() - 1)
    } else {
        String::new()
    };
    advisory_warnings.push(format!(
        "high-risk review advisory ({} finding(s)): {} [{}] {}{more}; run `riff verify review`",
        findings.len(),
        loc,
        first.category,
        first.message
    ));
}

fn format_review_advisory_from_receipt(rev: &ReviewReceipt) -> String {
    let total = rev.total_findings();
    if let Some(first) = rev
        .external_findings
        .first()
        .or_else(|| rev.deterministic_findings.first())
    {
        let loc = match first.line {
            Some(line) => format!("{}:{line}", first.file),
            None => first.file.clone(),
        };
        let more = if total > 1 {
            format!(" (+{} more)", total - 1)
        } else {
            String::new()
        };
        format!(
            "high-risk review advisory ({}, {total} finding(s)): {} [{}] {}{more}",
            rev.verdict.as_str(),
            loc,
            first.category,
            first.message
        )
    } else if let Some(ref ext_sum) = rev.external_summary {
        format!(
            "high-risk review advisory ({}): {ext_sum}",
            rev.verdict.as_str()
        )
    } else {
        format!(
            "high-risk review advisory ({} for digest `{}`)",
            rev.verdict.as_str(),
            short_digest(&rev.workspace_digest)
        )
    }
}

fn evaluate_review_enforce(
    workspace_root: &Path,
    snapshot: &WorkspaceSnapshot,
) -> Option<(String, String)> {
    match load_verified_review_receipt(workspace_root) {
        VerifiedReviewReceipt::Valid(rev) => {
            if rev.workspace_digest != snapshot.digest {
                Some((
                    "review_stale".into(),
                    "high-risk changes require independent review; run `riff verify review` (existing review receipt is stale for current workspace edits)".into(),
                ))
            } else if rev.verdict == ReviewVerdict::Fail {
                Some((
                    "review_failed".into(),
                    "high-risk changes require independent review; run `riff verify review` (latest review verdict is FAIL)".into(),
                ))
            } else {
                None
            }
        }
        VerifiedReviewReceipt::Missing => Some((
            "review_required".into(),
            "high-risk changes require independent review; run `riff verify review`".into(),
        )),
        VerifiedReviewReceipt::Tampered(_) => Some((
            "review_tampered".into(),
            "high-risk changes require independent review; run `riff verify review` (review receipt is invalid or tampered)".into(),
        )),
    }
}

fn short_digest(raw: &str) -> String {
    let hex = raw.strip_prefix("ws-sha256:").unwrap_or(raw);
    hex.chars().take(12).collect()
}

fn shorten_hashes_in_text(text: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?:ws-sha256:)?([0-9a-f]{12})[0-9a-f]{52}\b").expect("hash shorten regex")
    });
    re.replace_all(text, "$1").into_owned()
}

fn format_path_list<S: AsRef<str>>(paths: &[S], max: usize) -> String {
    if paths.is_empty() {
        return "none".into();
    }
    let shown: Vec<String> = paths
        .iter()
        .take(max)
        .map(|p| format!("`{}`", p.as_ref()))
        .collect();
    if paths.len() > max {
        format!("{} (+ {} more)", shown.join(", "), paths.len() - max)
    } else {
        shown.join(", ")
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        return ".".repeat(max_bytes);
    }
    let limit = max_bytes - 3;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    format!("{}...", &s[..end])
}

fn compact_contract_violations(
    violations: Vec<String>,
    reported_missing: bool,
    reported_tampered: bool,
    reported_stale: bool,
    reported_verdict: bool,
    receipt_tamper_err: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut forbidden_paths = Vec::new();
    let mut outside_allowed_paths = Vec::new();

    for v in violations {
        if reported_missing && v.starts_with("no verified receipt ") {
            continue;
        }
        if reported_tampered && receipt_tamper_err.is_some_and(|err| v == err) {
            continue;
        }
        if reported_stale && v.starts_with("stale verification receipt:") {
            continue;
        }
        if reported_verdict && v.starts_with("latest verification verdict is ") {
            continue;
        }
        if let Some(rest) = v.strip_prefix("changed path `")
            && let Some((path, suffix)) = rest.split_once('`')
        {
            if suffix.starts_with(" matches forbidden_globs") {
                forbidden_paths.push(path.to_string());
                continue;
            }
            if suffix.starts_with(" is outside allowed_globs") {
                outside_allowed_paths.push(path.to_string());
                continue;
            }
        }
        out.push(v);
    }

    if !forbidden_paths.is_empty() {
        out.push(format!(
            "changed paths {} match forbidden_globs in `.riff/contract.toml`",
            format_path_list(&forbidden_paths, MAX_REASON_PATHS)
        ));
    }
    if !outside_allowed_paths.is_empty() {
        out.push(format!(
            "changed paths {} are outside allowed_globs in `.riff/contract.toml`",
            format_path_list(&outside_allowed_paths, MAX_REASON_PATHS)
        ));
    }
    out
}

fn compact_unmet_criteria(unmet: Vec<String>, reported_verdict: bool) -> Vec<String> {
    unmet
        .into_iter()
        .filter(|item| !(reported_verdict && item.starts_with("latest verification verdict is ")))
        .collect()
}

fn dedup_and_shorten_reasons(reasons: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in reasons {
        let shortened = shorten_hashes_in_text(&raw);
        if seen.insert(shortened.clone()) {
            out.push(shortened);
        }
    }
    out
}

fn split_contractless_weakening(weakening: &[WeakeningFinding]) -> (Vec<String>, Vec<String>) {
    let mut blocking = Vec::new();
    let mut advisory = Vec::new();
    for w in weakening {
        if w.kind == "assertion_reduction" {
            advisory.push(format!(
                "advisory assertion reduction in `{}`: {}",
                w.file, w.detail
            ));
        } else {
            blocking.push(format!("test weakening in `{}`: {}", w.file, w.detail));
        }
    }
    (blocking, advisory)
}

fn emit_advisory_warn(
    workspace_root: &Path,
    digest: &str,
    stage: GateStage,
    session_override: Option<&str>,
    attr: GateAttribution<'_>,
    warnings: Vec<String>,
    mut tags: Vec<String>,
) -> GateDecision {
    let clean = dedup_and_shorten_reasons(warnings);
    let raw_summary = clean.join("; ");
    let summary = if matches!(stage, GateStage::Stop | GateStage::PreCommit) {
        truncate_utf8_bytes(&raw_summary, MAX_HOOK_REASON_BYTES)
    } else {
        raw_summary
    };
    let sid = SessionId::resolve(
        session_override,
        workspace_root,
        std::time::SystemTime::now(),
    );
    tags.push(format!("stage:{}", stage.as_str()));
    record_gate_event(
        workspace_root,
        digest,
        session_override,
        &sid,
        attr,
        "WARN",
        tags,
        Some(summary.clone()),
    );
    GateDecision::Warn { reason: summary }
}

#[allow(clippy::too_many_arguments)]
fn finalize_failure(
    workspace_root: &Path,
    digest: &str,
    stage: GateStage,
    mode: GateMode,
    max_per_digest: u32,
    max_total: u32,
    session_override: Option<&str>,
    attr: GateAttribution<'_>,
    reasons: Vec<String>,
    non_verdict_reasons: Vec<String>,
    failure_packet: Option<&FailurePacket>,
    mut tags: Vec<String>,
) -> GateDecision {
    tags.push(format!("stage:{}", stage.as_str()));
    let reasons = dedup_and_shorten_reasons(reasons);
    let other_reasons = dedup_and_shorten_reasons(non_verdict_reasons);
    let summary = reasons.join("; ");
    let packet_hook_reason =
        failure_packet.map(|pkt| render_hook_reason(pkt, &other_reasons, MAX_HOOK_REASON_BYTES));
    let detail = packet_hook_reason.as_deref().unwrap_or(&summary);
    let sid = SessionId::resolve(
        session_override,
        workspace_root,
        std::time::SystemTime::now(),
    );

    if mode == GateMode::Warn && matches!(stage, GateStage::Stop | GateStage::PreCommit) {
        let reason = packet_hook_reason
            .unwrap_or_else(|| truncate_utf8_bytes(&summary, MAX_HOOK_REASON_BYTES));
        record_gate_event(
            workspace_root,
            digest,
            session_override,
            &sid,
            attr,
            "WARN",
            tags,
            Some(reason.clone()),
        );
        return GateDecision::Warn { reason };
    }

    // Dual bounded circuit-breaker applies ONLY to host `Stop` hooks;
    // `pre-commit` and `ci` remain strictly unconditional.
    if stage == GateStage::Stop {
        let state_path = gate_state_path(&sid, workspace_root);
        let stem = state_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        if let Ok(mut locked) = Locked::<GateSessionState>::open(state_path) {
            let already_degraded_for_digest = locked.value.degraded
                && (locked.value.degraded_digests.contains(digest)
                    || locked
                        .value
                        .per_digest_blocks
                        .get(digest)
                        .copied()
                        .unwrap_or(0)
                        > max_per_digest);

            if already_degraded_for_digest {
                let per_digest_now = locked
                    .value
                    .per_digest_blocks
                    .get(digest)
                    .copied()
                    .unwrap_or(max_per_digest.saturating_add(1));
                let total_now = locked.value.total_stop_blocks;
                locked.value.updated_at = unix_now();
                let _ = locked.store();
                drop(locked);
                prune_state_dir(&gates_dir(), &stem, SESSION_RETENTION);

                tags.push("circuit_breaker_repeat".into());
                let raw_warning = format!(
                    "riff delivery gate circuit-breaker active (digest={}, digest_blocks={per_digest_now}/{max_per_digest}, total_blocks={total_now}/{max_total}); turn stop allowed, `git commit` / CI remains blocked until `riff verify` passes: {detail}",
                    short_digest(digest)
                );
                let warning = truncate_utf8_bytes(&raw_warning, MAX_HOOK_REASON_BYTES);
                record_gate_event(
                    workspace_root,
                    digest,
                    session_override,
                    &sid,
                    attr,
                    "DEGRADED_ALLOW",
                    tags,
                    Some(warning.clone()),
                );
                return GateDecision::DegradedAllow { warning };
            }

            locked.value.total_stop_blocks = locked.value.total_stop_blocks.saturating_add(1);
            let digest_count = locked
                .value
                .per_digest_blocks
                .entry(digest.to_string())
                .or_insert(0);
            *digest_count = digest_count.saturating_add(1);
            let per_digest_now = *digest_count;
            let total_now = locked.value.total_stop_blocks;
            locked.value.updated_at = unix_now();

            if per_digest_now > max_per_digest || total_now > max_total {
                locked.value.degraded = true;
                locked.value.degraded_digests.insert(digest.to_string());
                let _ = locked.store();
                drop(locked);
                prune_state_dir(&gates_dir(), &stem, SESSION_RETENTION);

                tags.push("stop_gate_circuit_breaker".into());
                let raw_warning = format!(
                    "riff delivery gate circuit-breaker tripped (digest={}, digest_blocks={per_digest_now}/{max_per_digest}, total_blocks={total_now}/{max_total}); allowing turn stop so the session does not loop, but `git commit` / CI remains blocked until `riff verify` passes: {detail}",
                    short_digest(digest)
                );
                let warning = truncate_utf8_bytes(&raw_warning, MAX_HOOK_REASON_BYTES);
                record_gate_event(
                    workspace_root,
                    digest,
                    session_override,
                    &sid,
                    attr,
                    "DEGRADED_ALLOW",
                    tags,
                    Some(warning.clone()),
                );
                return GateDecision::DegradedAllow { warning };
            }
            let _ = locked.store();
        }
        prune_state_dir(&gates_dir(), &stem, SESSION_RETENTION);
    }

    let reason = if let Some(hook_reason) = packet_hook_reason {
        hook_reason
    } else {
        let raw_reason = if summary.contains("riff verify") {
            format!("riff delivery gate blocked: {summary}")
        } else {
            format!(
                "riff delivery gate blocked: {summary} (run `riff verify` to produce a fresh PASS receipt)"
            )
        };
        if matches!(stage, GateStage::Stop | GateStage::PreCommit) {
            truncate_utf8_bytes(&raw_reason, MAX_HOOK_REASON_BYTES)
        } else {
            raw_reason
        }
    };

    record_gate_event(
        workspace_root,
        digest,
        session_override,
        &sid,
        attr,
        "BLOCK",
        tags,
        Some(reason.clone()),
    );

    GateDecision::Block { reason, reasons }
}

/// Returns `true` when either a workspace blocker/escalation marker file
/// (`.riff/BLOCKED` or `.riff/ESCALATION`) exists or `assistant_text` contains
/// an explicit `BLOCKED` / escalation marker.
pub fn has_blocker_or_escalation_marker(
    workspace_root: &Path,
    assistant_text: Option<&str>,
) -> bool {
    for rel in [".riff/BLOCKED", ".riff/ESCALATION"] {
        if let Ok(path) = ensure_no_symlink_components(workspace_root, Path::new(rel))
            && path.is_file()
        {
            return true;
        }
    }
    if let Some(text) = assistant_text {
        static MARKER_RE: OnceLock<Regex> = OnceLock::new();
        let re = MARKER_RE.get_or_init(|| {
            Regex::new(
                r"(?m)(?:^|\b)(?:BLOCKED|NEEDS_HUMAN|NEED_HUMAN|ESCALATION\s+PACKET|ESCALATION:)(?:\b|$)",
            )
            .expect("blocker marker regex")
        });
        if re.is_match(text) {
            return true;
        }
    }
    false
}

/// Opt-in unattended continuity nudge (`RIFF_CONTINUITY_NUDGE=1`):
///
/// Only called when explicitly opted in by the caller. If `.riff/task-contract.toml`
/// exists with unmet criteria and no `BLOCKED` / escalation marker is present,
/// returns a concise continuation message **at most once per workspace digest**
/// while strictly respecting the per-session Stop circuit breaker.
pub fn evaluate_continuity_nudge(
    cwd: &Path,
    session_override: Option<&str>,
    assistant_text: Option<&str>,
) -> Option<String> {
    evaluate_continuity_nudge_with_policy(
        cwd,
        session_override,
        assistant_text,
        InlineCmdPolicy::Budget(HOOK_INLINE_CMD_BUDGET),
    )
}

pub fn evaluate_continuity_nudge_with_policy(
    cwd: &Path,
    session_override: Option<&str>,
    assistant_text: Option<&str>,
    inline_cmd_policy: InlineCmdPolicy,
) -> Option<String> {
    let workspace_root = resolve_workspace_root(cwd);
    let task_path = crate::overlay::task_contract_path(&workspace_root);
    if !task_path.is_file() {
        return None;
    }
    if has_blocker_or_escalation_marker(&workspace_root, assistant_text) {
        return None;
    }

    let snapshot = compute_digest(&workspace_root).ok()?;
    let verified = load_verified_latest_receipt(&workspace_root);
    let (receipt_opt, receipt_err) = match &verified {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(e) => (None, Some(e.as_str())),
    };
    let report =
        evaluate_contract_with_policy(&snapshot, receipt_opt, receipt_err, true, inline_cmd_policy);
    if report.passed {
        return None;
    }

    let unmet_sample: Vec<&str> = report
        .unmet_criteria
        .iter()
        .chain(report.violations.iter().filter(|v| {
            v.contains("no verified receipt")
                || v.contains("stale verification receipt")
                || v.contains("inline `cmd` criteria")
        }))
        .map(String::as_str)
        .take(2)
        .collect();
    if unmet_sample.is_empty() {
        return None;
    }

    let gate_cfg = riff_core::runtime::config()
        .and_then(|c| c.gate.clone())
        .unwrap_or_default();
    let max_total = gate_cfg.max_total_stop_blocks();
    let sid = SessionId::resolve(
        session_override,
        &workspace_root,
        std::time::SystemTime::now(),
    );
    let state_path = gate_state_path(&sid, &workspace_root);
    let mut locked = Locked::<GateSessionState>::open(state_path).ok()?;
    if locked.value.degraded
        || locked.value.total_stop_blocks >= max_total
        || locked
            .value
            .continuity_nudged_digests
            .contains(&snapshot.digest)
    {
        return None;
    }
    locked
        .value
        .continuity_nudged_digests
        .insert(snapshot.digest.clone());
    locked.value.continuity_nudges = locked.value.continuity_nudges.saturating_add(1);
    locked.value.total_stop_blocks = locked.value.total_stop_blocks.saturating_add(1);
    locked.value.updated_at = unix_now();
    let _ = locked.store();

    let raw = format!(
        "riff continuity nudge: `.riff/task-contract.toml` still has unmet criteria ({}). Continue working until all task criteria pass, or report `BLOCKED` with the reason if human input is needed.",
        unmet_sample.join("; ")
    );
    Some(truncate_utf8_bytes(&raw, MAX_HOOK_REASON_BYTES))
}

pub const PRE_COMMIT_MARKER: &str = "# riff-verify-pre-commit:v1";

pub fn resolve_git_pre_commit_hook_path(workspace_root: &Path) -> Result<PathBuf, String> {
    let git_dir_out = std::process::Command::new("git")
        .args([
            "-C",
            &workspace_root.to_string_lossy(),
            "rev-parse",
            "--git-common-dir",
        ])
        .output()
        .map_err(|e| format!("failed to query git dir: {e}"))?;
    if !git_dir_out.status.success() {
        return Err(format!(
            "{} is not a Git repository",
            workspace_root.display()
        ));
    }
    let raw_git_dir = String::from_utf8_lossy(&git_dir_out.stdout)
        .trim()
        .to_string();
    let git_dir = if Path::new(&raw_git_dir).is_absolute() {
        PathBuf::from(raw_git_dir)
    } else {
        workspace_root.join(raw_git_dir)
    };
    Ok(git_dir.join("hooks").join("pre-commit"))
}

pub fn check_git_pre_commit_hook_installable(
    workspace_root: &Path,
    force: bool,
) -> Result<(PathBuf, bool), String> {
    let hook_path = resolve_git_pre_commit_hook_path(workspace_root)?;
    if hook_path.exists() {
        let existing = std::fs::read_to_string(&hook_path).unwrap_or_default();
        if !existing.contains(PRE_COMMIT_MARKER) && !force {
            return Err(format!(
                "existing pre-commit hook at {} was not installed by riff (pass `--force` to replace)",
                hook_path.display()
            ));
        }
        return Ok((hook_path, existing.contains(PRE_COMMIT_MARKER)));
    }
    Ok((hook_path, false))
}

pub fn install_git_pre_commit_hook(workspace_root: &Path, force: bool) -> Result<PathBuf, String> {
    let (hook_path, _) = check_git_pre_commit_hook_installable(workspace_root, force)?;
    if let Some(hooks_dir) = hook_path.parent() {
        std::fs::create_dir_all(hooks_dir)
            .map_err(|e| format!("cannot create {}: {e}", hooks_dir.display()))?;
    }

    let script =
        format!("#!/bin/sh\n{PRE_COMMIT_MARKER}\nexec riff verify gate --stage pre-commit\n");
    std::fs::write(&hook_path, script)
        .map_err(|e| format!("cannot write {}: {e}", hook_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook_path, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot chmod {}: {e}", hook_path.display()))?;
    }
    Ok(hook_path)
}

// ════════════════════════════════════════════════════════════
// Risk-Stratified Auto-Merge Eligibility Evaluator
// ════════════════════════════════════════════════════════════

/// Default maximum total diff lines (`added + deleted`) eligible for auto-merge.
pub const DEFAULT_AUTO_MERGE_MAX_DIFF_LINES: usize = 400;

const REMOVED_GUARD_CATEGORIES: &[&str] = &[
    "removed_auth_guard",
    "removed_tenant_isolation",
    "removed_security_guard",
    "removed_error_or_timeout_guard",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AutoMergeDecision {
    AutoMergeEligible,
    HumanReviewRequired,
}

impl AutoMergeDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutoMergeEligible => "AUTO_MERGE_ELIGIBLE",
            Self::HumanReviewRequired => "HUMAN_REVIEW_REQUIRED",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoMergeOptions {
    pub base_ref: Option<String>,
    pub max_diff_lines: usize,
}

impl Default for AutoMergeOptions {
    fn default() -> Self {
        Self {
            base_ref: None,
            max_diff_lines: DEFAULT_AUTO_MERGE_MAX_DIFF_LINES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoMergeReport {
    pub eligible: bool,
    pub decision: AutoMergeDecision,
    pub workspace_digest: String,
    pub risk_tier: RiskTier,
    pub changed_files: Vec<String>,
    pub diff_lines: usize,
    pub max_diff_lines: usize,
    pub high_risk_findings: usize,
    pub removed_guard_findings: usize,
    pub reasons: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
}

/// Evaluates whether the current workspace diff qualifies for risk-stratified
/// automated / merge-queue merging (`AUTO_MERGE_ELIGIBLE`) or requires focused
/// human review (`HUMAN_REVIEW_REQUIRED`).
///
/// Strictly **fail-closed**: every eligibility condition must hold simultaneously:
/// 1. Trusted verification harness exists (`Local`, `Vault`, or `SiblingMain`).
/// 2. Verified latest receipt exists, matches current canonical `compute_digest`
///    and harness hash, has `Verdict::Pass`, is a full non-incremental run
///    (never `--tier fast`, never incremental/skipped probes, never external target),
///    and has zero failed or blocked probes.
/// 3. Effective acceptance contract (baseline + task overlay, if present/locked)
///    passes with zero violations and zero unmet criteria.
/// 4. Deterministic `scan_high_risk_diff` produces 0 `High` findings and 0
///    removed-guard findings (`removed_auth_guard`, `removed_tenant_isolation`,
///    `removed_security_guard`, `removed_error_or_timeout_guard`), and
///    `scan_diff_for_test_weakening` produces 0 findings.
/// 5. `classify_risk_tier_with_diff` is low-risk (`TrivialDocs` or `StandardCode`)
///    AND no changed file touches sensitive governance, CI, schema/migration, or
///    auth/security/crypto/policy paths.
/// 6. Non-empty, non-binary Git diff against `opts.base_ref` (default `"HEAD"`)
///    with total `added + deleted` lines `<= opts.max_diff_lines`.
pub fn evaluate_auto_merge_eligibility(
    workspace_root: &Path,
    opts: &AutoMergeOptions,
) -> AutoMergeReport {
    let workspace_root = resolve_workspace_root(workspace_root);
    let snapshot = match compute_digest(&workspace_root) {
        Ok(s) => s,
        Err(err) => {
            return AutoMergeReport {
                eligible: false,
                decision: AutoMergeDecision::HumanReviewRequired,
                workspace_digest: String::new(),
                risk_tier: RiskTier::SecurityOrConcurrency,
                changed_files: Vec::new(),
                diff_lines: 0,
                max_diff_lines: opts.max_diff_lines,
                high_risk_findings: 0,
                removed_guard_findings: 0,
                reasons: vec![format!("cannot compute workspace digest: {err}")],
                receipt_id: None,
            };
        }
    };

    let mut reasons = Vec::new();

    // 1. Harness exists (Local / Vault / SiblingMain) AND passes trust verification.
    let local_verify_symlink_err =
        ensure_no_symlink_components(&workspace_root, Path::new(VERIFY_REL_PATH)).err();
    let resolved_verify = if local_verify_symlink_err.is_none() {
        resolve_verify_toml(&workspace_root)
    } else {
        None
    };
    let expected_harness_sha = if let Some(err) = local_verify_symlink_err {
        reasons.push(err);
        None
    } else {
        match resolved_verify {
            None => {
                reasons.push(
                    "no verification harness found (`.riff/verify.toml` missing locally, in host vault, and in sibling main worktree)".into(),
                );
                None
            }
            Some(resolved) => {
                let source_suffix = if resolved.source != HarnessSource::Local {
                    format!(" (source: {})", resolved.source.as_str())
                } else {
                    String::new()
                };
                match read_resolved_file(&workspace_root, VERIFY_REL_PATH, &resolved) {
                    Err(err) => {
                        reasons.push(err);
                        None
                    }
                    Ok(bytes) => match check_verify_trust(&workspace_root, &bytes) {
                        Ok(sha) => Some(sha),
                        Err(err) => {
                            reasons.push(format!("{err}{source_suffix}"));
                            None
                        }
                    },
                }
            }
        }
    };

    // 2. Verified latest receipt exists, matches canonical digest & trusted harness,
    //    Verdict::Pass, full tier (never fast-only or incremental/skipped), zero failed/blocked probes.
    let verified_receipt = load_verified_latest_receipt(&workspace_root);
    let (receipt_opt, receipt_tamper_err) = match &verified_receipt {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(err) => (None, Some(err.as_str())),
    };
    let mut receipt_id: Option<String> = None;
    let mut reported_missing_receipt = false;
    let mut reported_tampered_receipt = false;
    let mut reported_stale_receipt = false;
    let mut reported_failed_verdict = false;

    match &verified_receipt {
        VerifiedReceipt::Missing => {
            reported_missing_receipt = true;
            reasons.push(
                "no verified receipt at `.riff/evidence/latest.json`; run `riff verify --tier full`".into(),
            );
        }
        VerifiedReceipt::Tampered(err) => {
            reported_tampered_receipt = true;
            reasons.push(err.clone());
        }
        VerifiedReceipt::Valid(rec) => {
            receipt_id = Some(rec.run_id.clone());
            if let Some(ref exp_sha) = expected_harness_sha
                && rec.harness_sha256 != *exp_sha
            {
                reported_stale_receipt = true;
                reasons.push(
                    "verification receipt was produced for a different `.riff/verify.toml`; re-run `riff verify --tier full`".into(),
                );
            }
            if rec.workspace_digest != snapshot.digest {
                reported_stale_receipt = true;
                reasons.push(format!(
                    "verification receipt is stale for current workspace edits (receipt={}, current={}); re-run `riff verify --tier full`",
                    short_digest(&rec.workspace_digest),
                    short_digest(&snapshot.digest)
                ));
            }
            if rec.verdict != Verdict::Pass {
                reported_failed_verdict = true;
                reasons.push(format!(
                    "latest verification verdict is `{}` (must be `PASS`)",
                    rec.verdict.as_str()
                ));
            }
            if rec.tier == Some(ProbeTier::Fast) {
                reasons.push(
                    "fast-tier verification receipt (`--tier fast`) cannot satisfy auto-merge; run `riff verify --tier full`".into(),
                );
            } else if rec.incremental {
                reasons.push(
                    "incremental/partial verification receipt cannot satisfy auto-merge; run `riff verify --tier full`".into(),
                );
            } else if rec.probes.iter().any(|p| p.skipped) {
                reasons.push(
                    "verification receipt skipped one or more probes; run `riff verify --tier full`"
                        .into(),
                );
            }
            if rec.external_target {
                reasons.push(
                    "external-target verification receipt cannot satisfy auto-merge; run `riff verify --tier full` locally".into(),
                );
            }
            if rec.probes.is_empty() {
                reasons.push("verification receipt executed zero probes".into());
            } else {
                let failed_or_blocked: Vec<&str> = rec
                    .probes
                    .iter()
                    .filter(|p| !p.skipped && (!p.passed || p.blocked))
                    .map(|p| p.id.as_str())
                    .collect();
                if !failed_or_blocked.is_empty() {
                    reasons.push(format!(
                        "verification receipt contains failed or blocked probe(s): {}",
                        format_path_list(&failed_or_blocked, MAX_REASON_PATHS)
                    ));
                }
            }
        }
    }

    // 3. Effective acceptance contract (baseline + task overlay, if present/locked) passes
    //    with zero violations and zero unmet criteria.
    let local_contract_symlink =
        ensure_no_symlink_components(&workspace_root, Path::new(CONTRACT_REL_PATH)).is_err();
    let resolved_contract = if !local_contract_symlink {
        resolve_contract_toml(&workspace_root)
    } else {
        None
    };
    let contract_bytes = resolved_contract
        .as_ref()
        .and_then(|r| read_resolved_file(&workspace_root, CONTRACT_REL_PATH, r).ok());
    let contract_locked_or_present = local_contract_symlink
        || contract_bytes.is_some()
        || check_contract_lock(&workspace_root, None).is_err()
        || (snapshot
            .changed_paths
            .iter()
            .any(|p| p == CONTRACT_REL_PATH)
            && sibling_locked_contract_sha256(&workspace_root).is_some())
        || task_contract_locked_or_present(&workspace_root);

    if contract_locked_or_present {
        let report = evaluate_contract_with_policy(
            &snapshot,
            receipt_opt,
            receipt_tamper_err,
            true,
            InlineCmdPolicy::Full,
        );
        if !report.passed || !report.violations.is_empty() || !report.unmet_criteria.is_empty() {
            let deduped_violations = compact_contract_violations(
                report.violations,
                reported_missing_receipt,
                reported_tampered_receipt,
                reported_stale_receipt,
                reported_failed_verdict,
                receipt_tamper_err,
            );
            let deduped_unmet =
                compact_unmet_criteria(report.unmet_criteria, reported_failed_verdict);
            let added_before = reasons.len();
            reasons.extend(deduped_violations);
            reasons.extend(deduped_unmet);
            if reasons.len() == added_before && !report.passed {
                reasons.push("effective acceptance contract did not pass".into());
            }
        }
    }

    // 4-6. Resolve diff against base ref, enforce non-empty & max_diff_lines cap,
    //      run deterministic high-risk / removed-guard / test-weakening scanners,
    //      and enforce low risk tier + sensitive-path denylist.
    let (changed_files, diff_text) = if !snapshot.is_git {
        reasons.push(
            "workspace is not a Git repository; auto-merge eligibility requires a Git diff against a base ref".into(),
        );
        (snapshot.changed_paths.clone(), String::new())
    } else {
        let base_ref = opts.base_ref.as_deref().unwrap_or("HEAD");
        match diff_against_base(&workspace_root, base_ref) {
            Err(err) => {
                reasons.push(format!("cannot compute diff against `{base_ref}`: {err}"));
                (snapshot.changed_paths.clone(), String::new())
            }
            Ok((files, mut diff)) => {
                if !snapshot.untracked_paths.is_empty() {
                    let uninspectable = find_uninspectable_untracked_paths(
                        &workspace_root,
                        &snapshot.untracked_paths,
                    );
                    if !uninspectable.is_empty() {
                        reasons.push(format!(
                            "untracked file(s) {} are binary, symlinked, or exceed static diff inspection cap; human review required",
                            format_path_list(&uninspectable, MAX_REASON_PATHS)
                        ));
                    }
                    crate::review::append_untracked_synthetic_diffs(
                        &workspace_root,
                        &snapshot.untracked_paths,
                        &mut diff,
                    );
                }
                if files.is_empty() {
                    reasons.push(format!(
                        "no changed files relative to `{base_ref}` (empty diff requires human review)"
                    ));
                }
                (files, diff)
            }
        }
    };

    let has_binary = diff_has_binary_changes(&diff_text);
    if has_binary {
        reasons.push("binary file diff detected; binary changes require human review".into());
    }

    let diff_lines = count_unified_diff_lines(&diff_text);
    if !changed_files.is_empty() && diff_lines == 0 && !has_binary && snapshot.is_git {
        reasons.push(
            "diff contains zero inspectable text line changes (e.g. mode-only, empty, or uninspectable file); human review required".into(),
        );
    }
    if diff_lines > opts.max_diff_lines {
        reasons.push(format!(
            "diff size ({diff_lines} added+deleted lines) exceeds auto-merge cap ({} lines)",
            opts.max_diff_lines
        ));
    }

    let review_findings = scan_high_risk_diff(&diff_text);
    let removed_guard_findings = review_findings
        .iter()
        .filter(|f| REMOVED_GUARD_CATEGORIES.contains(&f.category.as_str()))
        .count();
    let high_risk_findings = review_findings
        .iter()
        .filter(|f| f.severity == FindingSeverity::High)
        .count();

    if removed_guard_findings > 0
        && let Some(first) = review_findings
            .iter()
            .find(|f| REMOVED_GUARD_CATEGORIES.contains(&f.category.as_str()))
    {
        reasons.push(format!(
            "detected {removed_guard_findings} removed-guard finding(s) (e.g. `{}` [{}]: {})",
            first.file, first.category, first.message
        ));
    }
    if high_risk_findings > 0
        && let Some(first) = review_findings
            .iter()
            .find(|f| {
                f.severity == FindingSeverity::High
                    && !REMOVED_GUARD_CATEGORIES.contains(&f.category.as_str())
            })
            .or_else(|| {
                review_findings
                    .iter()
                    .find(|f| f.severity == FindingSeverity::High)
            })
    {
        reasons.push(format!(
            "detected {high_risk_findings} high-risk diff finding(s) (e.g. `{}` [{}]: {})",
            first.file, first.category, first.message
        ));
    }

    let weakening_findings = scan_diff_for_test_weakening(&diff_text);
    if !weakening_findings.is_empty() {
        let first = &weakening_findings[0];
        reasons.push(format!(
            "detected {} test-weakening finding(s) (e.g. `{}` [{}]: {})",
            weakening_findings.len(),
            first.file,
            first.kind,
            first.detail
        ));
    }

    let risk_tier = classify_risk_tier_with_diff(&changed_files, &diff_text);
    if !matches!(risk_tier, RiskTier::TrivialDocs | RiskTier::StandardCode) {
        reasons.push(format!(
            "risk tier is `{}` (auto-merge requires low-risk `trivial_docs` or `standard_code`)",
            risk_tier.as_str()
        ));
    }

    let sensitive_paths: Vec<String> = changed_files
        .iter()
        .filter_map(|p| auto_merge_sensitive_path_category(p).map(|cat| format!("{p} ({cat})")))
        .collect();
    if !sensitive_paths.is_empty() {
        reasons.push(format!(
            "changed files touch sensitive governance/infra/schema/security path(s): {}",
            format_path_list(&sensitive_paths, MAX_REASON_PATHS)
        ));
    }

    let reasons = dedup_and_shorten_reasons(reasons);
    let eligible = reasons.is_empty();
    let decision = if eligible {
        AutoMergeDecision::AutoMergeEligible
    } else {
        AutoMergeDecision::HumanReviewRequired
    };

    AutoMergeReport {
        eligible,
        decision,
        workspace_digest: snapshot.digest,
        risk_tier,
        changed_files,
        diff_lines,
        max_diff_lines: opts.max_diff_lines,
        high_risk_findings,
        removed_guard_findings,
        reasons,
        receipt_id,
    }
}

/// Renders a crisp, human- and PR-readable summary of an [`AutoMergeReport`].
pub fn render_auto_merge_report(report: &AutoMergeReport) -> String {
    let mut out = format!(
        "Auto-Merge Eligibility: {}\n  workspace_digest: {}\n  risk_tier:        {}\n  changed_files:    {} ({})\n  diff_lines:       {} / {}\n  findings:         {} high-risk, {} removed-guard\n",
        report.decision.as_str(),
        if report.workspace_digest.is_empty() {
            "none".to_string()
        } else {
            short_digest(&report.workspace_digest)
        },
        report.risk_tier.as_str(),
        report.changed_files.len(),
        format_path_list(&report.changed_files, MAX_REASON_PATHS),
        report.diff_lines,
        report.max_diff_lines,
        report.high_risk_findings,
        report.removed_guard_findings,
    );
    if let Some(ref rec_id) = report.receipt_id {
        out.push_str(&format!("  receipt_id:       {rec_id}\n"));
    }
    if !report.reasons.is_empty() {
        out.push_str("  reasons:\n");
        for reason in &report.reasons {
            out.push_str(&format!("    - {reason}\n"));
        }
    }
    out
}

fn diff_has_binary_changes(diff_text: &str) -> bool {
    diff_text.lines().any(|line| {
        (line.starts_with("Binary files ") && line.ends_with(" differ"))
            || line == "GIT binary patch"
    })
}

fn find_uninspectable_untracked_paths(
    workspace_root: &Path,
    untracked_paths: &[String],
) -> Vec<String> {
    const MAX_UNTRACKED_FILE_BYTES: u64 = 256 * 1024;
    const MAX_UNTRACKED_TOTAL_BYTES: usize = 512 * 1024;
    let mut remaining_budget = MAX_UNTRACKED_TOTAL_BYTES;
    let mut uninspectable = Vec::new();

    for rel in untracked_paths {
        if remaining_budget == 0 {
            uninspectable.push(rel.clone());
            continue;
        }
        let Ok(full) = ensure_no_symlink_components(workspace_root, Path::new(rel)) else {
            uninspectable.push(rel.clone());
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            uninspectable.push(rel.clone());
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_UNTRACKED_FILE_BYTES {
            uninspectable.push(rel.clone());
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            uninspectable.push(rel.clone());
            continue;
        };
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            uninspectable.push(rel.clone());
            continue;
        }
        remaining_budget = remaining_budget.saturating_sub(bytes.len());
    }
    uninspectable
}

fn parse_hunk_line_counts(header: &str) -> Option<(usize, usize)> {
    static HUNK_COUNTS_RE: OnceLock<Regex> = OnceLock::new();
    let re = HUNK_COUNTS_RE.get_or_init(|| {
        Regex::new(r"^@@\s+-\d+(?:,(\d+))?\s+\+\d+(?:,(\d+))?\s+@@").expect("hunk counts regex")
    });
    let caps = re.captures(header)?;
    let old_count = caps
        .get(1)
        .and_then(|m| m.as_str().parse::<usize>().ok())
        .unwrap_or(1);
    let new_count = caps
        .get(2)
        .and_then(|m| m.as_str().parse::<usize>().ok())
        .unwrap_or(1);
    Some((old_count, new_count))
}

fn count_unified_diff_lines(diff_text: &str) -> usize {
    let mut total = 0usize;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;

    for line in diff_text.lines() {
        if old_rem == 0 && new_rem == 0 {
            if let Some((old_c, new_c)) = parse_hunk_line_counts(line) {
                old_rem = old_c;
                new_rem = new_c;
            }
            continue;
        }
        if line.starts_with('\\') {
            continue;
        }
        if line.starts_with('+') && new_rem > 0 {
            total += 1;
            new_rem -= 1;
        } else if line.starts_with('-') && old_rem > 0 {
            total += 1;
            old_rem -= 1;
        } else if line.starts_with(' ') {
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
        } else if let Some((old_c, new_c)) = parse_hunk_line_counts(line) {
            old_rem = old_c;
            new_rem = new_c;
        } else {
            old_rem = 0;
            new_rem = 0;
        }
    }
    total
}

/// Returns a sensitive-path category when `path` touches governance, CI,
/// database migration/schema, or auth/security/crypto/policy paths that must
/// always require human review rather than automated merge.
fn auto_merge_sensitive_path_category(path: &str) -> Option<&'static str> {
    let norm = path
        .trim_start_matches("./")
        .replace('\\', "/")
        .to_ascii_lowercase();

    // 1. Riff governance, harness, contract, and policy files (`.riff/**`).
    if norm == ".riff" || norm.starts_with(".riff/") || norm.contains("/.riff/") {
        return Some("riff_governance");
    }

    // 2. GitHub / CI workflows, actions, and repository CODEOWNERS.
    if norm == ".github"
        || norm.starts_with(".github/")
        || norm.contains("/.github/")
        || norm == ".gitlab-ci.yml"
        || norm == "codeowners"
        || norm.ends_with("/codeowners")
    {
        return Some("ci_or_repo_governance");
    }

    let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    let file_name = segments.last().copied().unwrap_or("");
    let file_stem = file_name
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(file_name);
    let stem_words: Vec<&str> = file_stem
        .split(['_', '-', '.'])
        .filter(|w| !w.is_empty())
        .collect();

    // 3. Database migrations and schema definitions.
    if norm.ends_with(".sql")
        || segments
            .iter()
            .any(|seg| matches!(*seg, "migrations" | "migration" | "migrate"))
        || file_stem == "schema"
        || stem_words.first().copied() == Some("schema")
        || file_name.contains(".schema.")
    {
        return Some("database_migration_or_schema");
    }

    // 4. Auth, security, crypto, and policy paths (segment or token-delimited word).
    const SENSITIVE_KEYWORDS: &[&str] = &[
        "auth",
        "authn",
        "authz",
        "oauth",
        "security",
        "crypto",
        "policy",
        "policies",
        "rbac",
        "iam",
        "secrets",
        "credentials",
    ];
    if segments
        .iter()
        .take(segments.len().saturating_sub(1))
        .any(|seg| SENSITIVE_KEYWORDS.contains(seg))
        || stem_words
            .iter()
            .any(|word| SENSITIVE_KEYWORDS.contains(word))
    {
        return Some("auth_security_or_policy");
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{RunOptions, run_verification};
    use crate::trust::trust_verify_toml;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use std::process::Command;

    fn init_repo(dir: &Path) {
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@example.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(dir)
            .status()
            .unwrap();
        std::fs::write(dir.join("app.rs"), "pub fn add() -> i32 { 2 }\n").unwrap();
        let verify = r#"version = 1
[[probes]]
id = "check"
kind = "file"
path = "app.rs"
contains = ["pub fn add"]
"#;
        std::fs::create_dir_all(dir.join(".riff")).unwrap();
        std::fs::write(dir.join(".riff/verify.toml"), verify).unwrap();
        Command::new("git")
            .args(["add", "app.rs", ".riff/verify.toml"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    #[test]
    fn gate_enforces_fresh_digest_survives_git_add_rejects_partial_staging_and_trips_stop_loop_breaker()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-test");
        let ws = scratch_dir("gate-ws");
        init_repo(&ws);

        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // Dirty edit without running `riff verify` -> Stop gate blocks!
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 3 }\n").unwrap();
        let d1 = evaluate_gate(&ws, GateStage::Stop, Some("sess-1"), false);
        assert!(d1.is_blocking(), "{d1:?}");

        // Run `riff verify` -> PASS!
        let rec = run_verification(
            &ws,
            &RunOptions {
                probe_filter: None,
                session_override: Some("sess-1".into()),
                force_full: false,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(rec.verdict, Verdict::Pass);

        // Stop gate now allows!
        let d2 = evaluate_gate(&ws, GateStage::Stop, Some("sess-1"), false);
        assert!(matches!(d2, GateDecision::Allow { .. }), "{d2:?}");

        // Pre-commit BEFORE `git add` emits a non-blocking Warn for unstaged whole files
        // (same-file partial staging `MM` is what hard-blocks; see dedicated test below).
        let pre_unstaged = evaluate_gate(&ws, GateStage::PreCommit, Some("sess-1"), false);
        assert!(
            matches!(pre_unstaged, GateDecision::Warn { .. }),
            "{pre_unstaged:?}"
        );

        // Stage `app.rs` (`git add app.rs`) -> digest is invariant, AND pre-commit now ALLOWS!
        Command::new("git")
            .args(["add", "app.rs"])
            .current_dir(&ws)
            .status()
            .unwrap();
        let pre_staged = evaluate_gate(&ws, GateStage::PreCommit, Some("sess-1"), false);
        assert!(
            matches!(pre_staged, GateDecision::Allow { .. }),
            "{pre_staged:?}"
        );

        // Oscillating 5 distinct unverified edits trips `max_total_stop_blocks` (default 4)
        // on Stop hook, while PreCommit STILL blocks unconditionally!
        for n in 10..=14 {
            std::fs::write(
                ws.join("app.rs"),
                format!("pub fn add() -> i32 {{ {n} }}\n"),
            )
            .unwrap();
            let stop_dec = evaluate_gate(&ws, GateStage::Stop, Some("sess-osc"), false);
            if n <= 13 {
                assert!(stop_dec.is_blocking(), "iteration {n}: {stop_dec:?}");
            } else {
                assert!(
                    matches!(stop_dec, GateDecision::DegradedAllow { .. }),
                    "5th distinct unverified digest must trip total circuit-breaker: {stop_dec:?}"
                );
            }
        }
        let pre_after_trip = evaluate_gate(&ws, GateStage::PreCommit, Some("sess-osc"), false);
        assert!(
            pre_after_trip.is_blocking(),
            "pre-commit must remain unconditional even after stop circuit-breaker trips"
        );
    }

    #[test]
    fn gate_warns_not_blocks_on_assertion_reduction_without_contract_but_blocks_skips_and_locked_contracts()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-assert-warn");

        // 1. Unconfigured repo (no `.riff/verify.toml`, no `.riff/contract.toml`):
        let ws_plain = scratch_dir("gate-plain-ws");
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&ws_plain)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@example.com"])
            .current_dir(&ws_plain)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&ws_plain)
            .status()
            .unwrap();
        std::fs::create_dir_all(ws_plain.join("tests")).unwrap();
        std::fs::write(
            ws_plain.join("tests/test_calc.py"),
            "def test_add():\n    assert 1 + 1 == 2\n    assert 2 + 2 == 4\n    assert 3 + 3 == 6\n",
        )
        .unwrap();
        Command::new("git")
            .args(["add", "tests/test_calc.py"])
            .current_dir(&ws_plain)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&ws_plain)
            .status()
            .unwrap();

        // Refactor 3 repeated asserts into a table-driven loop with 1 assert -> Warn, not Block!
        std::fs::write(
            ws_plain.join("tests/test_calc.py"),
            "def test_add():\n    for a, b, c in [(1, 1, 2), (2, 2, 4), (3, 3, 6)]:\n        assert a + b == c\n",
        )
        .unwrap();
        let plain_stop = evaluate_gate(&ws_plain, GateStage::Stop, Some("s-plain"), false);
        assert!(
            matches!(plain_stop, GateDecision::Warn { .. }),
            "unconfigured repo must warn (not block) on assertion_reduction: {plain_stop:?}"
        );
        let plain_pre = evaluate_gate(&ws_plain, GateStage::PreCommit, Some("s-plain"), false);
        assert!(
            matches!(plain_pre, GateDecision::Warn { .. }),
            "unconfigured repo pre-commit must warn (not block) on assertion_reduction: {plain_pre:?}"
        );

        // Adding a skip marker in the same unconfigured repo MUST still block!
        std::fs::write(
            ws_plain.join("tests/test_calc.py"),
            "import pytest\n@pytest.mark.skip(reason=\"flaky\")\ndef test_add():\n    assert 1 + 1 == 2\n",
        )
        .unwrap();
        let plain_skip = evaluate_gate(&ws_plain, GateStage::Stop, Some("s-plain-skip"), false);
        assert!(
            plain_skip.is_blocking(),
            "added_test_skip must still block in unconfigured repo: {plain_skip:?}"
        );

        // 2. Verify-only repo (`.riff/verify.toml` trusted, NO `.riff/contract.toml`):
        let ws_verify = scratch_dir("gate-verify-only-ws");
        init_repo(&ws_verify);
        std::fs::create_dir_all(ws_verify.join("tests")).unwrap();
        std::fs::write(
            ws_verify.join("tests/test_calc.py"),
            "def test_add():\n    assert 1 + 1 == 2\n    assert 2 + 2 == 4\n    assert 3 + 3 == 6\n",
        )
        .unwrap();
        Command::new("git")
            .args(["add", "tests/test_calc.py"])
            .current_dir(&ws_verify)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "add test"])
            .current_dir(&ws_verify)
            .status()
            .unwrap();
        let verify_bytes = std::fs::read(ws_verify.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws_verify, &verify_bytes).unwrap();

        std::fs::write(
            ws_verify.join("tests/test_calc.py"),
            "def test_add():\n    for a, b, c in [(1, 1, 2), (2, 2, 4), (3, 3, 6)]:\n        assert a + b == c\n",
        )
        .unwrap();
        let rec = run_verification(
            &ws_verify,
            &RunOptions {
                probe_filter: None,
                session_override: Some("s-vonly".into()),
                force_full: false,
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            rec.verdict,
            Verdict::Pass,
            "verify-only repo without contract must not fail receipt on assertion_reduction: {rec:?}"
        );
        assert!(
            rec.weakening_findings
                .iter()
                .any(|f| f.kind == "assertion_reduction"),
            "advisory assertion_reduction should still be recorded in receipt: {rec:?}"
        );
        let vonly_stop = evaluate_gate(&ws_verify, GateStage::Stop, Some("s-vonly"), false);
        assert!(
            matches!(vonly_stop, GateDecision::Warn { .. }),
            "verify-only repo must warn (not block) on assertion_reduction: {vonly_stop:?}"
        );
        Command::new("git")
            .args(["add", "tests/test_calc.py"])
            .current_dir(&ws_verify)
            .status()
            .unwrap();
        let vonly_pre = evaluate_gate(&ws_verify, GateStage::PreCommit, Some("s-vonly"), false);
        assert!(
            matches!(vonly_pre, GateDecision::Warn { .. }),
            "verify-only repo pre-commit must warn (not block) on assertion_reduction: {vonly_pre:?}"
        );

        // 3. Adding explicit `.riff/contract.toml` with `forbid_assertion_reduction = true` MUST block!
        let contract = r#"version = 1
goal = "Strictly forbid assertion reduction"
[boundaries]
allowed_globs = ["tests/**"]
forbid_test_skips = true
forbid_assertion_reduction = true
"#;
        std::fs::write(ws_verify.join(".riff/contract.toml"), contract).unwrap();
        let contract_stop = evaluate_gate(&ws_verify, GateStage::Stop, Some("s-contract"), false);
        assert!(
            contract_stop.is_blocking(),
            "explicit contract with forbid_assertion_reduction = true must still block: {contract_stop:?}"
        );
    }

    #[test]
    fn precommit_warns_on_unrelated_dirty_files_blocks_same_file_partial_and_respects_gate_mode() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-frictionless");
        let ws = scratch_dir("gate-frictionless-ws");
        init_repo(&ws);
        std::fs::write(ws.join("other.rs"), "pub const X: i32 = 1;\n").unwrap();
        Command::new("git")
            .args(["add", "other.rs"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "add other"])
            .current_dir(&ws)
            .status()
            .unwrap();

        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // Modify `app.rs` (the file we intend to commit), leave `other.rs` unstaged, and add an untracked note.
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 3 }\n").unwrap();
        std::fs::write(ws.join("other.rs"), "pub const X: i32 = 2;\n").unwrap();
        std::fs::write(ws.join("scratch.txt"), "unrelated\n").unwrap();
        run_verification(&ws, &RunOptions::default()).unwrap();

        Command::new("git")
            .args(["add", "app.rs"])
            .current_dir(&ws)
            .status()
            .unwrap();

        // Unrelated unstaged tracked file + untracked file MUST warn (non-blocking), NOT block!
        let pre_unrelated = evaluate_gate(&ws, GateStage::PreCommit, Some("s1"), false);
        assert!(
            matches!(pre_unrelated, GateDecision::Warn { .. }),
            "unrelated unstaged/untracked files should warn without blocking pre-commit: {pre_unrelated:?}"
        );

        // Same-file partial staging (MM on `app.rs`) MUST still block!
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 4 }\n").unwrap();
        run_verification(&ws, &RunOptions::default()).unwrap();
        let pre_partial = evaluate_gate(&ws, GateStage::PreCommit, Some("s1"), false);
        assert!(
            pre_partial.is_blocking(),
            "same-file partially staged hunks must still block pre-commit: {pre_partial:?}"
        );

        // Skipping staging checks (used by host PreToolUse before `git add` / `git commit -a` runs)
        // allows the verified commit command to proceed.
        let pre_skip_staging = evaluate_gate_with_options(
            &ws,
            GateStage::PreCommit,
            Some("s1"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: None,
            },
        );
        assert!(
            matches!(pre_skip_staging, GateDecision::Allow { .. }),
            "check_staging=false should allow verified PreToolUse commit: {pre_skip_staging:?}"
        );

        // GateMode::Warn and GateMode::Off must apply to PreCommit, while Ci remains blocking.
        struct ResetCfg;
        impl Drop for ResetCfg {
            fn drop(&mut self) {
                riff_core::runtime::set_config(None);
            }
        }
        let _reset = ResetCfg;

        let warn_cfg: riff_core::settings::Config =
            serde_json::from_str(r#"{"gate":{"mode":"warn"}}"#).unwrap();
        riff_core::runtime::set_config(Some(warn_cfg));
        let pre_warn = evaluate_gate(&ws, GateStage::PreCommit, Some("s1"), false);
        assert!(
            matches!(pre_warn, GateDecision::Warn { .. }),
            "gate.mode=warn must downgrade PreCommit to Warn: {pre_warn:?}"
        );

        // Make workspace unverified so Ci must strictly block even under warn/off.
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 5 }\n").unwrap();
        assert!(evaluate_gate(&ws, GateStage::Ci, Some("s1"), false).is_blocking());

        let off_cfg: riff_core::settings::Config =
            serde_json::from_str(r#"{"gate":{"mode":"off"}}"#).unwrap();
        riff_core::runtime::set_config(Some(off_cfg));
        let pre_off = evaluate_gate(&ws, GateStage::PreCommit, Some("s1"), false);
        assert!(
            matches!(pre_off, GateDecision::Allow { .. }),
            "gate.mode=off must allow PreCommit: {pre_off:?}"
        );
        assert!(
            evaluate_gate(&ws, GateStage::Ci, Some("s1"), false).is_blocking(),
            "gate.mode=off must keep Ci blocking"
        );
    }

    #[test]
    fn readonly_session_allows_stop_only_while_precommit_ci_mutated_and_tampered_harness_block() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-readonly");
        let ws = scratch_dir("gate-readonly-ws");
        init_repo(&ws);
        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // Dirty unverified code edit from another session.
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 99 }\n").unwrap();

        // 1. Read-only session (`Some(false)`) allows Stop with `read_only_session` tag.
        let stop_ro = evaluate_gate_with_options(
            &ws,
            GateStage::Stop,
            Some("s-ro"),
            GateOptions {
                require_harness: false,
                check_staging: true,
                session_mutated: Some(false),
            },
        );
        assert!(
            matches!(stop_ro, GateDecision::Allow { .. }),
            "read-only session must allow Stop: {stop_ro:?}"
        );
        let events = riff_core::telemetry::read_events(None);
        assert!(
            events
                .iter()
                .any(|e| e.verdict == "ALLOW" && e.tags.iter().any(|t| t == "read_only_session")),
            "expected `read_only_session` telemetry tag: {events:?}"
        );

        // 2. PreCommit and Ci MUST NEVER skip even when `session_mutated == Some(false)`.
        let pre_ro = evaluate_gate_with_options(
            &ws,
            GateStage::PreCommit,
            Some("s-ro"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: Some(false),
            },
        );
        assert!(
            pre_ro.is_blocking(),
            "PreCommit must still enforce on read-only session: {pre_ro:?}"
        );
        let ci_ro = evaluate_gate_with_options(
            &ws,
            GateStage::Ci,
            Some("s-ro"),
            GateOptions {
                require_harness: false,
                check_staging: false,
                session_mutated: Some(false),
            },
        );
        assert!(
            ci_ro.is_blocking(),
            "Ci must still enforce on read-only session: {ci_ro:?}"
        );

        // 3. Mutated session (`Some(true)`) blocks Stop.
        let stop_mut = evaluate_gate_with_options(
            &ws,
            GateStage::Stop,
            Some("s-mut"),
            GateOptions {
                require_harness: false,
                check_staging: true,
                session_mutated: Some(true),
            },
        );
        assert!(
            stop_mut.is_blocking(),
            "mutated session must block Stop: {stop_mut:?}"
        );

        // 4. Tampered/deleted trusted harness STILL blocks Stop even for `Some(false)`.
        std::fs::remove_file(ws.join(".riff/verify.toml")).unwrap();
        let stop_tampered = evaluate_gate_with_options(
            &ws,
            GateStage::Stop,
            Some("s-ro"),
            GateOptions {
                require_harness: false,
                check_staging: true,
                session_mutated: Some(false),
            },
        );
        assert!(
            stop_tampered.is_blocking(),
            "deleted trusted harness must block Stop even when session_mutated == Some(false): {stop_tampered:?}"
        );
    }

    #[test]
    fn stop_circuit_breaker_deduplicates_repeat_logging_for_same_digest() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-cb-dedup");
        let ws = scratch_dir("gate-cb-dedup-ws");
        init_repo(&ws);
        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 7 }\n").unwrap();

        // Default max_stop_blocks_per_digest = 2:
        // Stops 1 & 2 block; Stop 3 trips (`stop_gate_circuit_breaker`);
        // Stops 4 & 5 repeat on the same digest and log `circuit_breaker_repeat` instead.
        assert!(evaluate_gate(&ws, GateStage::Stop, Some("s-cb"), false).is_blocking());
        assert!(evaluate_gate(&ws, GateStage::Stop, Some("s-cb"), false).is_blocking());
        assert!(matches!(
            evaluate_gate(&ws, GateStage::Stop, Some("s-cb"), false),
            GateDecision::DegradedAllow { .. }
        ));
        assert!(matches!(
            evaluate_gate(&ws, GateStage::Stop, Some("s-cb"), false),
            GateDecision::DegradedAllow { .. }
        ));
        assert!(matches!(
            evaluate_gate(&ws, GateStage::Stop, Some("s-cb"), false),
            GateDecision::DegradedAllow { .. }
        ));

        let events = riff_core::telemetry::read_events(None);
        let trip_count = events
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == "stop_gate_circuit_breaker"))
            .count();
        let repeat_count = events
            .iter()
            .filter(|e| e.tags.iter().any(|t| t == "circuit_breaker_repeat"))
            .count();
        assert_eq!(
            trip_count, 1,
            "same digest must log `stop_gate_circuit_breaker` only once: {events:?}"
        );
        assert_eq!(
            repeat_count, 2,
            "subsequent degraded stops on same digest must log `circuit_breaker_repeat`: {events:?}"
        );
    }

    #[test]
    fn baseline_contract_trivial_docs_fast_path_respects_opt_out_boundaries_and_ci() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-docs-fp");
        let ws = scratch_dir("gate-docs-fp-ws");
        init_repo(&ws);

        let contract = r#"version = 1
goal = "Baseline repo contract"

[boundaries]
allowed_globs = []
forbidden_globs = ["docs/secret/**"]

[[criteria]]
id = "C1"
requirement = "check probe passes"
probes = ["check"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), contract).unwrap();
        Command::new("git")
            .args(["add", ".riff/contract.toml"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "add contract"])
            .current_dir(&ws)
            .status()
            .unwrap();

        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // 1. Docs-only edit (`README.md`) with baseline contract allows Stop & PreCommit with `fast_path:trivial_docs`.
        std::fs::write(ws.join("README.md"), "# Updated docs\n").unwrap();
        let stop_docs = evaluate_gate(&ws, GateStage::Stop, Some("s-docs"), false);
        assert!(
            matches!(stop_docs, GateDecision::Allow { .. }),
            "baseline contract must allow trivial_docs on Stop: {stop_docs:?}"
        );
        let pre_docs = evaluate_gate(&ws, GateStage::PreCommit, Some("s-docs"), false);
        assert!(
            matches!(pre_docs, GateDecision::Allow { .. }),
            "baseline contract must allow trivial_docs on PreCommit: {pre_docs:?}"
        );
        let events = riff_core::telemetry::read_events(None);
        assert!(
            events
                .iter()
                .any(|e| e.tags.iter().any(|t| t == "fast_path:trivial_docs")),
            "expected `fast_path:trivial_docs` telemetry tag: {events:?}"
        );

        // 2. `Ci` NEVER takes the trivial_docs fast-path.
        assert!(
            evaluate_gate(&ws, GateStage::Ci, Some("s-docs"), false).is_blocking(),
            "Ci must still enforce full verification on docs changes"
        );

        // 3. `forbidden_globs` MUST still block even for `.md` files!
        std::fs::create_dir_all(ws.join("docs/secret")).unwrap();
        std::fs::write(ws.join("docs/secret/key.md"), "do not edit\n").unwrap();
        let forbidden = evaluate_gate(&ws, GateStage::Stop, Some("s-forb"), false);
        assert!(
            forbidden.is_blocking(),
            "forbidden_globs must still block docs fast-path: {forbidden:?}"
        );
        std::fs::remove_dir_all(ws.join("docs")).unwrap();

        // 4. Editing `.riff/*.md` must NOT take the docs fast-path.
        std::fs::write(ws.join(".riff/notes.md"), "internal\n").unwrap();
        let riff_doc = evaluate_gate(&ws, GateStage::Stop, Some("s-riff"), false);
        assert!(
            riff_doc.is_blocking(),
            "changes under .riff/** must never take trivial_docs fast-path: {riff_doc:?}"
        );
        std::fs::remove_file(ws.join(".riff/notes.md")).unwrap();

        // 5. Explicit `docs_fast_path = false` opt-out blocks docs-only edits.
        let strict_contract = r#"version = 1
goal = "No docs fast path"

[boundaries]
docs_fast_path = false

[[criteria]]
id = "C1"
requirement = "check probe passes"
probes = ["check"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), strict_contract).unwrap();
        Command::new("git")
            .args(["add", ".riff/contract.toml"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "opt out docs fast path"])
            .current_dir(&ws)
            .status()
            .unwrap();

        let opt_out = evaluate_gate(&ws, GateStage::Stop, Some("s-optout"), false);
        assert!(
            opt_out.is_blocking(),
            "docs_fast_path = false must disable trivial_docs fast-path: {opt_out:?}"
        );

        // 6. `allowed_globs` restriction MUST still block docs outside allowed scope even when `docs_fast_path` is true!
        let scoped_contract = r#"version = 1
goal = "Only src/** allowed"

[boundaries]
allowed_globs = ["src/**"]
docs_fast_path = true

[[criteria]]
id = "C1"
requirement = "check probe passes"
probes = ["check"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), scoped_contract).unwrap();
        Command::new("git")
            .args(["add", ".riff/contract.toml"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "scoped allowed_globs"])
            .current_dir(&ws)
            .status()
            .unwrap();
        let outside_allowed = evaluate_gate(&ws, GateStage::Stop, Some("s-scope"), false);
        assert!(
            outside_allowed.is_blocking(),
            "allowed_globs must still block docs outside allowed scope: {outside_allowed:?}"
        );

        // 7. Missing-evidence dedup check: when both verify.toml and contract.toml are active with no receipt,
        //    missing_evidence is reported once (not duplicated by contract.rs).
        let GateDecision::Block { reasons, .. } = outside_allowed else {
            panic!("expected Block");
        };
        let missing_mentions = reasons
            .iter()
            .filter(|r| r.contains("no verification receipt") || r.contains("no verified receipt"))
            .count();
        assert_eq!(
            missing_mentions, 1,
            "missing_evidence must not be duplicated between gate.rs and contract.rs: {reasons:?}"
        );
    }

    #[test]
    fn gate_dedups_stale_evidence_shortens_hashes_caps_paths_and_caps_hook_reason_bytes() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-hygiene");
        let ws = scratch_dir("gate-hygiene-ws");
        init_repo(&ws);

        let contract = r#"version = 1
goal = "Check message dedup and caps"

[boundaries]
allowed_globs = ["app.rs"]
forbidden_globs = ["bad/**"]

[[criteria]]
id = "C1"
requirement = "check passes"
probes = ["check"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), contract).unwrap();
        Command::new("git")
            .args(["add", ".riff/contract.toml"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "contract"])
            .current_dir(&ws)
            .status()
            .unwrap();

        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();
        run_verification(&ws, &RunOptions::default()).unwrap();

        // Now edit app.rs (making receipt stale) AND create 12 forbidden files with long names.
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 42 }\n").unwrap();
        std::fs::create_dir_all(ws.join("bad")).unwrap();
        for i in 0..12 {
            std::fs::write(
                ws.join(format!("bad/very_long_forbidden_module_filename_{i:02}.rs")),
                "pub fn bad() {}\n",
            )
            .unwrap();
        }

        let decision = evaluate_gate(&ws, GateStage::Stop, Some("s-hygiene"), false);
        let GateDecision::Block { reason, reasons } = decision else {
            panic!("expected Block, got: {decision:?}");
        };

        // 1. Stale receipt reported ONCE (not duplicated between gate.rs and contract.rs).
        let stale_mentions = reasons
            .iter()
            .filter(|r| r.to_ascii_lowercase().contains("stale"))
            .count();
        assert_eq!(
            stale_mentions, 1,
            "stale_evidence must not be duplicated between gate.rs and contract.rs: {reasons:?}"
        );

        // 2. No 64-char sha256 hashes remain in reason (all shortened to 12 chars).
        let long_hex = Regex::new(r"[0-9a-f]{20,}").unwrap();
        assert!(
            !long_hex.is_match(&reason),
            "hashes in gate reason must be shortened to 12 chars: {reason}"
        );

        // 3. Path lists capped at 5 with `(+ 7 more)`.
        assert!(
            reason.contains("(+ 7 more)"),
            "expected path list cap `(+ 7 more)` in reason: {reason}"
        );

        // 4. Hook reason strictly <= 1,200 bytes.
        assert!(
            reason.len() <= MAX_HOOK_REASON_BYTES,
            "Stop hook reason exceeded {MAX_HOOK_REASON_BYTES} bytes (got {}): {reason}",
            reason.len()
        );
    }

    #[test]
    fn gate_tags_criteria_unmet_for_failing_probe_and_contract_violation_for_boundary_or_missing_receipt()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-criteria-split");
        let ws = scratch_dir("gate-criteria-split-ws");
        init_repo(&ws);

        let contract = r#"version = 1
goal = "Separate probe-driven criteria_unmet from boundary contract_violation"

[boundaries]
allowed_globs = ["app.rs"]
forbidden_globs = ["secrets/**"]

[[criteria]]
id = "C1"
requirement = "check probe passes"
probes = ["check"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), contract).unwrap();
        Command::new("git")
            .args(["add", ".riff/contract.toml"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "add contract"])
            .current_dir(&ws)
            .status()
            .unwrap();

        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // 1. Failing probe with valid in-scope edit -> gate STILL blocks, tags `criteria_unmet`, NOT `contract_violation`.
        std::fs::write(ws.join("app.rs"), "pub fn broken() -> i32 { 0 }\n").unwrap();
        let fail_rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(fail_rec.verdict, Verdict::Fail);

        let d_probe = evaluate_gate(&ws, GateStage::Stop, Some("s-probe"), false);
        let GateDecision::Block { reason, reasons } = d_probe else {
            panic!("failing probe must block gate, got: {d_probe:?}");
        };
        assert!(
            reason.contains("check"),
            "hook reason must include failing probe feedback: {reason}"
        );
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("requires passing probe `check`")),
            "block reasons should include unmet criterion: {reasons:?}"
        );
        let events = riff_core::telemetry::read_events(Some(&workspace_id(&ws)));
        let gate_ev1 = events
            .iter()
            .rev()
            .find(|e| e.kind == EventKind::GateCheck)
            .expect("gate event 1");
        assert!(
            gate_ev1.tags.iter().any(|t| t == "criteria_unmet"),
            "expected criteria_unmet tag: {:?}",
            gate_ev1.tags
        );
        assert!(
            !gate_ev1.tags.iter().any(|t| t == "contract_violation"),
            "failing probe must NOT tag contract_violation: {:?}",
            gate_ev1.tags
        );

        // 2. Passing probe + boundary breach (`forbidden_globs`) -> gate blocks and tags `contract_violation`, NOT `criteria_unmet`.
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 3 }\n").unwrap();
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        std::fs::write(ws.join("secrets/token.txt"), "secret\n").unwrap();
        let _ = run_verification(&ws, &RunOptions::default()).unwrap();

        let d_boundary = evaluate_gate(&ws, GateStage::Stop, Some("s-boundary"), false);
        assert!(d_boundary.is_blocking(), "{d_boundary:?}");
        let events = riff_core::telemetry::read_events(Some(&workspace_id(&ws)));
        let gate_ev2 = events
            .iter()
            .rev()
            .find(|e| e.kind == EventKind::GateCheck)
            .expect("gate event 2");
        assert!(
            gate_ev2.tags.iter().any(|t| t == "contract_violation"),
            "expected contract_violation tag: {:?}",
            gate_ev2.tags
        );
        assert!(
            !gate_ev2.tags.iter().any(|t| t == "criteria_unmet"),
            "boundary-only breach must NOT tag criteria_unmet: {:?}",
            gate_ev2.tags
        );

        // 3. Unmet-criteria-only (all harness probes pass, but contract requires an unrun probe) -> gate MUST still block with `criteria_unmet`.
        std::fs::remove_dir_all(ws.join("secrets")).unwrap();
        let missing_probe_contract = r#"version = 1
goal = "Require unrun probe"

[boundaries]
allowed_globs = ["app.rs"]

[[criteria]]
id = "C2"
requirement = "Extra e2e probe passes"
probes = ["check", "missing-e2e"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), missing_probe_contract).unwrap();
        Command::new("git")
            .args(["add", ".riff/contract.toml"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "require missing-e2e"])
            .current_dir(&ws)
            .status()
            .unwrap();
        let _ = run_verification(&ws, &RunOptions::default()).unwrap();

        let d_missing_probe = evaluate_gate(&ws, GateStage::Stop, Some("s-unrun"), false);
        let GateDecision::Block { reasons, .. } = d_missing_probe else {
            panic!("missing criterion probe must block gate, got: {d_missing_probe:?}");
        };
        assert!(
            reasons.iter().any(|r| r.contains("missing-e2e")),
            "{reasons:?}"
        );
        let events = riff_core::telemetry::read_events(Some(&workspace_id(&ws)));
        let gate_ev3 = events
            .iter()
            .rev()
            .find(|e| e.kind == EventKind::GateCheck)
            .expect("gate event 3");
        assert!(gate_ev3.tags.iter().any(|t| t == "criteria_unmet"));
        assert!(!gate_ev3.tags.iter().any(|t| t == "contract_violation"));

        // 4. Contract-only repo with missing receipt -> gate blocks and tags `contract_violation`, NOT `criteria_unmet`.
        let ws_only = scratch_dir("gate-contract-only-ws");
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&ws_only)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@example.com"])
            .current_dir(&ws_only)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&ws_only)
            .status()
            .unwrap();
        std::fs::create_dir_all(ws_only.join(".riff")).unwrap();
        std::fs::write(ws_only.join("app.rs"), "pub fn x() {}\n").unwrap();
        std::fs::write(ws_only.join(".riff/contract.toml"), contract).unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&ws_only)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&ws_only)
            .status()
            .unwrap();
        std::fs::write(ws_only.join("app.rs"), "pub fn x() { let _ = 1; }\n").unwrap();

        let d_missing_rec = evaluate_gate(&ws_only, GateStage::Stop, Some("s-norec"), false);
        assert!(d_missing_rec.is_blocking(), "{d_missing_rec:?}");
        let events = riff_core::telemetry::read_events(Some(&workspace_id(&ws_only)));
        let gate_ev4 = events
            .iter()
            .rev()
            .find(|e| e.kind == EventKind::GateCheck)
            .expect("gate event 4");
        assert!(
            gate_ev4.tags.iter().any(|t| t == "contract_violation"),
            "missing receipt in contract-only repo must tag contract_violation: {:?}",
            gate_ev4.tags
        );
        assert!(!gate_ev4.tags.iter().any(|t| t == "criteria_unmet"));
    }

    #[test]
    fn linked_worktree_deleting_inherited_verify_toml_blocks_while_legacy_branch_without_harness_allows()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-wt-delete");
        let main_wt = scratch_dir("gate-wt-main");
        let wt_parent = scratch_dir("gate-wt-parent");
        let wt_no_receipt = wt_parent.join("wt-no-receipt");
        let wt_with_receipt = wt_parent.join("wt-with-receipt");
        let wt_legacy = wt_parent.join("wt-legacy");

        // Commit 1: legacy history with NO `.riff/verify.toml`.
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(main_wt.join("app.rs"), "pub fn add() -> i32 { 1 }\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "app.rs"])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "legacy without verify"])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["branch", "legacy-no-harness"])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        // Commit 2: add `.riff/verify.toml` on the main branch and trust ONLY `main_wt`.
        let verify = r#"version = 1
[[probes]]
id = "check"
kind = "file"
path = "app.rs"
contains = ["pub fn add"]
"#;
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        std::fs::write(main_wt.join(".riff/verify.toml"), verify).unwrap();
        assert!(
            Command::new("git")
                .args(["add", ".riff/verify.toml"])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "add verify harness"])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );
        let verify_bytes = std::fs::read(main_wt.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&main_wt, &verify_bytes).unwrap();

        // Create three linked worktrees:
        // 1. `wt_no_receipt`: trust-inherited from `main_wt`, no receipt written yet.
        // 2. `wt_with_receipt`: trust-inherited from `main_wt`, writes a receipt before deletion.
        // 3. `wt_legacy`: checked out on `legacy-no-harness` (never had `.riff/verify.toml`).
        for (branch, dest, base) in [
            ("feat/no-receipt", &wt_no_receipt, "HEAD"),
            ("feat/with-receipt", &wt_with_receipt, "HEAD"),
            ("feat/legacy", &wt_legacy, "legacy-no-harness"),
        ] {
            assert!(
                Command::new("git")
                    .args([
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        branch,
                        &dest.to_string_lossy(),
                        base,
                    ])
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        // (a1) Trust-inherited linked worktree BEFORE writing any receipt:
        // deleting `.riff/verify.toml` (`rm` and `git rm`) MUST block both Stop and PreCommit.
        std::fs::remove_file(wt_no_receipt.join(".riff/verify.toml")).unwrap();

        let stop_rm = evaluate_gate(&wt_no_receipt, GateStage::Stop, Some("wt1-rm-stop"), false);
        let GateDecision::Block { reasons, .. } = stop_rm else {
            panic!("rm .riff/verify.toml in inherited worktree must block Stop, got: {stop_rm:?}");
        };
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("was deleted from workspace")),
            "expected deletion reason: {reasons:?}"
        );

        let pre_rm = evaluate_gate(
            &wt_no_receipt,
            GateStage::PreCommit,
            Some("wt1-rm-pre"),
            false,
        );
        let GateDecision::Block { reasons, .. } = pre_rm else {
            panic!(
                "rm .riff/verify.toml in inherited worktree must block PreCommit, got: {pre_rm:?}"
            );
        };
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("was deleted from workspace")),
            "expected deletion reason: {reasons:?}"
        );

        let stop_rm_ro = evaluate_gate_with_options(
            &wt_no_receipt,
            GateStage::Stop,
            Some("wt1-rm-ro"),
            GateOptions {
                require_harness: false,
                check_staging: true,
                session_mutated: Some(false),
            },
        );
        assert!(
            stop_rm_ro.is_blocking(),
            "read-only Stop must still block when inherited .riff/verify.toml was deleted: {stop_rm_ro:?}"
        );

        // Staging the deletion (`git rm` state) must also block both Stop and PreCommit.
        assert!(
            Command::new("git")
                .args(["add", "-u", ".riff/verify.toml"])
                .current_dir(&wt_no_receipt)
                .status()
                .unwrap()
                .success()
        );
        let stop_git_rm = evaluate_gate(
            &wt_no_receipt,
            GateStage::Stop,
            Some("wt1-gitrm-stop"),
            false,
        );
        assert!(
            stop_git_rm.is_blocking(),
            "git rm .riff/verify.toml in inherited worktree must block Stop: {stop_git_rm:?}"
        );
        let pre_git_rm = evaluate_gate(
            &wt_no_receipt,
            GateStage::PreCommit,
            Some("wt1-gitrm-pre"),
            false,
        );
        assert!(
            pre_git_rm.is_blocking(),
            "git rm .riff/verify.toml in inherited worktree must block PreCommit: {pre_git_rm:?}"
        );

        // (a2) Trust-inherited linked worktree AFTER writing a receipt:
        // deleting `.riff/verify.toml` (`rm`, `git rm`, and even after committing the deletion)
        // MUST block both Stop and PreCommit via `latest_receipt_harness_sha256` fallback.
        let rec = run_verification(&wt_with_receipt, &RunOptions::default()).unwrap();
        assert_eq!(rec.verdict, Verdict::Pass);
        assert!(matches!(
            evaluate_gate(&wt_with_receipt, GateStage::Stop, Some("wt2-ok"), false),
            GateDecision::Allow { .. }
        ));

        std::fs::remove_file(wt_with_receipt.join(".riff/verify.toml")).unwrap();
        let stop_after_rec = evaluate_gate(
            &wt_with_receipt,
            GateStage::Stop,
            Some("wt2-rm-stop"),
            false,
        );
        let GateDecision::Block { reasons, .. } = stop_after_rec else {
            panic!("rm .riff/verify.toml after receipt must block Stop, got: {stop_after_rec:?}");
        };
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("was deleted from workspace")),
            "expected deletion reason: {reasons:?}"
        );

        let pre_after_rec = evaluate_gate(
            &wt_with_receipt,
            GateStage::PreCommit,
            Some("wt2-rm-pre"),
            false,
        );
        assert!(
            pre_after_rec.is_blocking(),
            "rm .riff/verify.toml after receipt must block PreCommit: {pre_after_rec:?}"
        );

        assert!(
            Command::new("git")
                .args(["add", "-u", ".riff/verify.toml"])
                .current_dir(&wt_with_receipt)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "drop verify"])
                .current_dir(&wt_with_receipt)
                .status()
                .unwrap()
                .success()
        );
        let stop_committed_del = evaluate_gate(
            &wt_with_receipt,
            GateStage::Stop,
            Some("wt2-committed-stop"),
            false,
        );
        assert!(
            stop_committed_del.is_blocking(),
            "committed deletion after receipt must still block Stop via latest_receipt_harness_sha256: {stop_committed_del:?}"
        );
        let pre_committed_del = evaluate_gate(
            &wt_with_receipt,
            GateStage::PreCommit,
            Some("wt2-committed-pre"),
            false,
        );
        assert!(
            pre_committed_del.is_blocking(),
            "committed deletion after receipt must still block PreCommit via latest_receipt_harness_sha256: {pre_committed_del:?}"
        );

        // (b) Linked worktree on a legacy branch that NEVER had `.riff/verify.toml`
        // (so `.riff/verify.toml` is NOT in `changed_paths`): MUST still be ALLOWED!
        assert!(!wt_legacy.join(".riff/verify.toml").exists());
        let legacy_stop_clean =
            evaluate_gate(&wt_legacy, GateStage::Stop, Some("wt3-clean-stop"), false);
        assert!(
            matches!(legacy_stop_clean, GateDecision::Allow { .. }),
            "legacy branch worktree (clean) must allow Stop: {legacy_stop_clean:?}"
        );
        let legacy_pre_clean = evaluate_gate(
            &wt_legacy,
            GateStage::PreCommit,
            Some("wt3-clean-pre"),
            false,
        );
        assert!(
            matches!(legacy_pre_clean, GateDecision::Allow { .. }),
            "legacy branch worktree (clean) must allow PreCommit: {legacy_pre_clean:?}"
        );

        std::fs::write(wt_legacy.join("app.rs"), "pub fn add() -> i32 { 42 }\n").unwrap();
        let legacy_stop_dirty =
            evaluate_gate(&wt_legacy, GateStage::Stop, Some("wt3-dirty-stop"), false);
        assert!(
            matches!(legacy_stop_dirty, GateDecision::Allow { .. }),
            "legacy branch worktree with ordinary edits must allow Stop: {legacy_stop_dirty:?}"
        );
        assert!(
            Command::new("git")
                .args(["add", "app.rs"])
                .current_dir(&wt_legacy)
                .status()
                .unwrap()
                .success()
        );
        let legacy_pre_dirty = evaluate_gate(
            &wt_legacy,
            GateStage::PreCommit,
            Some("wt3-dirty-pre"),
            false,
        );
        assert!(
            matches!(legacy_pre_dirty, GateDecision::Allow { .. }),
            "legacy branch worktree with ordinary staged edits must allow PreCommit: {legacy_pre_dirty:?}"
        );
    }

    #[test]
    fn tampered_inherited_harness_keeps_blocking_after_primary_worktree_removal() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-wt-tamper-after-prune");
        let main_wt = scratch_dir("gate-prune-main");
        let wt_parent = scratch_dir("gate-prune-parent");
        let wt_b = wt_parent.join("wt-b");
        let other_repo = scratch_dir("gate-prune-trigger");

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let verify = r#"version = 1
[[probes]]
id = "check"
kind = "file"
path = "app.rs"
contains = ["pub fn add"]
"#;
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        std::fs::write(main_wt.join("app.rs"), "pub fn add() -> i32 { 1 }\n").unwrap();
        std::fs::write(main_wt.join(".riff/verify.toml"), verify).unwrap();
        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "init"]] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/wt-b",
                    &wt_b.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        // 1. Trust ONLY primary worktree A; run verification in inherited worktree B so B
        //    records `latest_receipt_harness_sha256` without its own `verify_toml_sha256`.
        trust_verify_toml(&main_wt, verify.as_bytes()).unwrap();
        let rec = run_verification(&wt_b, &RunOptions::default()).unwrap();
        assert_eq!(rec.verdict, Verdict::Pass);

        // 2. Remove primary worktree A from disk and trigger a ledger write on an unrelated
        //    workspace so A's entry is pruned from `trusted_harnesses.json`.
        let main_wt_key = resolve_workspace_root(&main_wt)
            .to_string_lossy()
            .into_owned();
        std::fs::remove_dir_all(&main_wt).unwrap();
        assert!(!main_wt.exists());
        trust_verify_toml(&other_repo, b"version = 1\n").unwrap();
        let ledger: crate::trust::TrustLedger =
            riff_core::state::peek_json(&crate::trust::trust_ledger_path());
        assert!(
            !ledger.workspaces.contains_key(&main_wt_key),
            "primary worktree A should be pruned from trust ledger"
        );

        // 3. Now tamper `.riff/verify.toml` in worktree B (with NO `.riff/contract.toml`).
        //    Gate MUST keep blocking Stop, PreCommit, and read-only Stop!
        let tampered = r#"version = 1
[[probes]]
id = "check"
kind = "command"
cmd = "true"
"#;
        std::fs::write(wt_b.join(".riff/verify.toml"), tampered).unwrap();

        for (stage, sess) in [
            (GateStage::Stop, "wt-b-tamper-stop"),
            (GateStage::PreCommit, "wt-b-tamper-pre"),
        ] {
            let decision = evaluate_gate(&wt_b, stage, Some(sess), false);
            let GateDecision::Block { reasons, .. } = decision else {
                panic!(
                    "tampered inherited .riff/verify.toml after primary worktree removal must block {stage:?}, got: {decision:?}"
                );
            };
            assert!(
                reasons
                    .iter()
                    .any(|r| r.contains("changed since it was trusted")),
                "expected ModifiedHarness reason for {stage:?}: {reasons:?}"
            );
        }

        let ro_stop = evaluate_gate_with_options(
            &wt_b,
            GateStage::Stop,
            Some("wt-b-tamper-ro"),
            GateOptions {
                require_harness: false,
                check_staging: true,
                session_mutated: Some(false),
            },
        );
        assert!(
            ro_stop.is_blocking(),
            "read-only Stop must still block on tampered inherited harness: {ro_stop:?}"
        );
    }

    #[test]
    fn gate_defensively_blocks_tier_fast_receipts_across_stop_pre_commit_and_ci() {
        use crate::evidence::{EvidenceReceipt, ProbeReceipt, write_receipt};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-tier-fast-block");
        let ws = scratch_dir("gate-tier-fast-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let verify = r#"version = 1
[[probes]]
id = "fast-unit"
kind = "command"
cmd = "echo ok"
tier = "fast"
"#;
        std::fs::write(ws.join("app.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(ws.join(".riff/verify.toml"), verify).unwrap();
        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "init"]] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let sha = trust_verify_toml(&ws, verify.as_bytes()).unwrap();
        std::fs::write(ws.join("app.rs"), "pub fn a() { let _ = 1; }\n").unwrap();
        let snap = compute_digest(&ws).unwrap();

        // Simulate a `latest.json` receipt stamped with `tier: Some(ProbeTier::Fast)`
        // (even with `incremental: false` and `verdict: Pass`).
        let fast_receipt = EvidenceReceipt {
            schema_version: 1,
            run_id: "fast-run-1".into(),
            timestamp_utc: "2026-12-30T00:00:00Z".into(),
            timestamp_unix: unix_now(),
            workspace_root: ws.display().to_string(),
            git_head: snap.git_head.clone(),
            git_tree: snap.git_tree.clone(),
            workspace_digest: snap.digest.clone(),
            harness_sha256: sha,
            contract_sha256: None,
            risk_tier: RiskTier::StandardCode,
            verdict: Verdict::Pass,
            incremental: false,
            tier: Some(ProbeTier::Fast),
            external_target: false,
            target_url_hint: None,
            skipped_services: Vec::new(),
            duration_ms: 10,
            probes: vec![ProbeReceipt {
                id: "fast-unit".into(),
                kind: "command".into(),
                passed: true,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms: 10,
                summary: "ok".into(),
                stderr_excerpt: None,
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            }],
            service_logs_tail: BTreeMap::new(),
            weakening_findings: Vec::new(),
            contract_violations: Vec::new(),
            unmet_criteria: Vec::new(),
        };
        write_receipt(&ws, &fast_receipt).unwrap();

        for (stage, sess) in [
            (GateStage::Stop, "s-tf-stop"),
            (GateStage::PreCommit, "s-tf-pre"),
            (GateStage::Ci, "s-tf-ci"),
        ] {
            let decision = evaluate_gate(&ws, stage, Some(sess), false);
            let GateDecision::Block { reasons, .. } = decision else {
                panic!("tier=fast receipt must block {stage:?}, got: {decision:?}");
            };
            assert!(
                reasons.iter().any(|r| r.contains("--tier fast")),
                "expected --tier fast block reason for {stage:?}: {reasons:?}"
            );
        }
    }

    #[test]
    fn slow_inline_cmd_exceeding_hook_budget_blocks_delivery_gate_quickly() {
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("gate-inline-budget");
        let ws = scratch_dir("gate-inline-budget-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(ws.join("app.rs"), "pub fn a() {}\n").unwrap();
        for args in [vec!["add", "."], vec!["commit", "-q", "-m", "init"]] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let task_toml = r#"
version = 1
goal = "Ensure slow inline cmd fails closed inside bounded hooks"
[[criteria]]
id = "T1"
requirement = "slow check"
cmd = "sleep 5; false"
"#;
        std::fs::write(ws.join(".riff/task-contract.toml"), task_toml).unwrap();
        crate::trust::lock_task_contract(&ws, task_toml.as_bytes()).unwrap();
        std::fs::write(ws.join("app.rs"), "pub fn a() { let _ = 1; }\n").unwrap();

        let started = std::time::Instant::now();
        let decision = evaluate_gate_with_policy(
            &ws,
            GateStage::Stop,
            Some("s-inline-budget"),
            GateOptions::default(),
            None,
            None,
            InlineCmdPolicy::Budget(std::time::Duration::from_millis(200)),
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "gate exceeded 1s on 200ms inline cmd budget: {elapsed:?}"
        );
        let GateDecision::Block { reason, reasons } = decision else {
            panic!("expected Block on exhausted hook budget, got: {decision:?}");
        };
        assert!(
            reason.contains("exceeded hook budget")
                && reasons.iter().any(|r| r.contains("exceeded hook budget")),
            "reason={reason:?} reasons={reasons:?}"
        );
    }

    #[test]
    fn auto_merge_eligible_for_low_risk_fully_verified_diff_and_fails_closed_on_empty_or_stale() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("auto-merge-eligible-happy");
        let ws = scratch_dir("auto-merge-eligible-ws");
        init_repo(&ws);
        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // 1. Clean repo (empty diff vs HEAD) must fail closed even with a passing receipt.
        let clean_rec = run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(clean_rec.verdict, Verdict::Pass);
        let empty_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!empty_report.eligible);
        assert_eq!(
            empty_report.decision,
            AutoMergeDecision::HumanReviewRequired
        );
        assert!(
            empty_report
                .reasons
                .iter()
                .any(|r| r.contains("no changed files")),
            "expected empty diff reason: {:?}",
            empty_report.reasons
        );

        // 2. Make a small, low-risk edit and run full verification -> AUTO_MERGE_ELIGIBLE!
        std::fs::write(
            ws.join("app.rs"),
            "pub fn add() -> i32 { 2 + 1 }\npub fn double(x: i32) -> i32 { x * 2 }\n",
        )
        .unwrap();
        let full_rec = run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(full_rec.verdict, Verdict::Pass);

        let report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(report.eligible, "expected eligible, got: {report:?}");
        assert_eq!(report.decision, AutoMergeDecision::AutoMergeEligible);
        assert_eq!(report.risk_tier, RiskTier::StandardCode);
        assert_eq!(report.changed_files, vec!["app.rs".to_string()]);
        assert_eq!(report.diff_lines, 3);
        assert_eq!(report.max_diff_lines, DEFAULT_AUTO_MERGE_MAX_DIFF_LINES);
        assert_eq!(report.high_risk_findings, 0);
        assert_eq!(report.removed_guard_findings, 0);
        assert!(report.reasons.is_empty());
        assert_eq!(report.receipt_id.as_deref(), Some(full_rec.run_id.as_str()));

        // Verify SCREAMING_SNAKE_CASE decision serialization and human rendering.
        let report_json = serde_json::to_value(&report).unwrap();
        assert_eq!(report_json["decision"], "AUTO_MERGE_ELIGIBLE");
        assert_eq!(report_json["eligible"], true);
        let rendered = render_auto_merge_report(&report);
        assert!(rendered.contains("AUTO_MERGE_ELIGIBLE"), "{rendered}");
        assert!(rendered.contains("standard_code"), "{rendered}");

        // 3. Commit the change and evaluate with explicit `base_ref = Some("HEAD~1")` -> still eligible!
        for git_args in [vec!["add", "app.rs"], vec!["commit", "-q", "-m", "feat"]] {
            assert!(
                Command::new("git")
                    .args(&git_args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let committed_report = evaluate_auto_merge_eligibility(
            &ws,
            &AutoMergeOptions {
                base_ref: Some("HEAD~1".into()),
                max_diff_lines: DEFAULT_AUTO_MERGE_MAX_DIFF_LINES,
            },
        );
        assert!(
            committed_report.eligible,
            "committed diff with matching digest must be eligible: {committed_report:?}"
        );

        // 4. Edit file after verify (stale digest) -> HUMAN_REVIEW_REQUIRED!
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 999 }\n").unwrap();
        let stale_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!stale_report.eligible);
        assert_eq!(
            stale_report.decision,
            AutoMergeDecision::HumanReviewRequired
        );
        assert!(
            stale_report.reasons.iter().any(|r| r.contains("stale")),
            "expected stale receipt reason: {:?}",
            stale_report.reasons
        );
        let stale_json = serde_json::to_value(&stale_report).unwrap();
        assert_eq!(stale_json["decision"], "HUMAN_REVIEW_REQUIRED");
        let stale_rendered = render_auto_merge_report(&stale_report);
        assert!(
            stale_rendered.contains("HUMAN_REVIEW_REQUIRED"),
            "{stale_rendered}"
        );
        assert!(stale_rendered.contains("reasons:"), "{stale_rendered}");
    }

    #[test]
    fn auto_merge_rejects_fast_only_receipt_unmet_contract_and_test_weakening() {
        use crate::evidence::{EvidenceReceipt, ProbeReceipt, write_receipt};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("auto-merge-fast-contract");
        let ws = scratch_dir("auto-merge-fast-ws");
        init_repo(&ws);
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::write(
            ws.join("tests/test_math.py"),
            "def test_ok():\n    assert 1 + 1 == 2\n",
        )
        .unwrap();
        for git_args in [
            vec!["add", "tests/test_math.py"],
            vec!["commit", "-q", "-m", "add test"],
        ] {
            assert!(
                Command::new("git")
                    .args(&git_args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        let sha = trust_verify_toml(&ws, &verify_bytes).unwrap();

        // Low-risk edit with a fast-only receipt -> HUMAN_REVIEW_REQUIRED!
        std::fs::write(ws.join("app.rs"), "pub fn add() -> i32 { 4 }\n").unwrap();
        let snap = compute_digest(&ws).unwrap();
        let fast_rec = EvidenceReceipt {
            schema_version: 1,
            run_id: "fast-only-run".into(),
            timestamp_utc: "2027-01-01T00:00:00Z".into(),
            timestamp_unix: unix_now(),
            workspace_root: ws.display().to_string(),
            git_head: snap.git_head.clone(),
            git_tree: snap.git_tree.clone(),
            workspace_digest: snap.digest.clone(),
            harness_sha256: sha,
            contract_sha256: None,
            risk_tier: RiskTier::StandardCode,
            verdict: Verdict::Pass,
            incremental: false,
            tier: Some(ProbeTier::Fast),
            external_target: false,
            target_url_hint: None,
            skipped_services: Vec::new(),
            duration_ms: 5,
            probes: vec![ProbeReceipt {
                id: "check".into(),
                kind: "file".into(),
                passed: true,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms: 5,
                summary: "ok".into(),
                stderr_excerpt: None,
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            }],
            service_logs_tail: BTreeMap::new(),
            weakening_findings: Vec::new(),
            contract_violations: Vec::new(),
            unmet_criteria: Vec::new(),
        };
        write_receipt(&ws, &fast_rec).unwrap();

        let fast_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!fast_report.eligible);
        assert_eq!(fast_report.decision, AutoMergeDecision::HumanReviewRequired);
        assert!(
            fast_report
                .reasons
                .iter()
                .any(|r| r.contains("--tier fast")),
            "expected fast-tier rejection reason: {:?}",
            fast_report.reasons
        );

        // Add a failing task contract criterion alongside a passing full receipt -> HUMAN_REVIEW_REQUIRED!
        let task_toml = r#"version = 1
goal = "Must satisfy inline criterion"
[[criteria]]
id = "C1"
requirement = "always fails"
cmd = "false"
"#;
        std::fs::write(ws.join(".riff/task-contract.toml"), task_toml).unwrap();
        crate::trust::lock_task_contract(&ws, task_toml.as_bytes()).unwrap();
        let mut full_pass = fast_rec.clone();
        full_pass.run_id = "full-run-with-unmet-contract".into();
        full_pass.tier = Some(ProbeTier::Full);
        write_receipt(&ws, &full_pass).unwrap();

        let unmet_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!unmet_report.eligible);
        assert_eq!(
            unmet_report.decision,
            AutoMergeDecision::HumanReviewRequired
        );
        assert!(
            unmet_report
                .reasons
                .iter()
                .any(|r| r.contains("C1") || r.contains("contract")),
            "expected unmet contract criterion reason: {:?}",
            unmet_report.reasons
        );
        crate::overlay::clear_task_contract(&ws).unwrap();

        // Test weakening (added pytest.mark.skip) -> HUMAN_REVIEW_REQUIRED!
        std::fs::write(
            ws.join("tests/test_math.py"),
            "import pytest\n@pytest.mark.skip(reason=\"flaky\")\ndef test_ok():\n    assert 1 + 1 == 2\n",
        )
        .unwrap();
        let snap2 = compute_digest(&ws).unwrap();
        let mut weak_rec = full_pass;
        weak_rec.run_id = "weak-run".into();
        weak_rec.workspace_digest = snap2.digest;
        write_receipt(&ws, &weak_rec).unwrap();

        let weak_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!weak_report.eligible);
        assert_eq!(weak_report.decision, AutoMergeDecision::HumanReviewRequired);
        assert!(
            weak_report
                .reasons
                .iter()
                .any(|r| r.contains("test-weakening")),
            "expected test-weakening reason: {:?}",
            weak_report.reasons
        );
    }

    #[test]
    fn auto_merge_rejects_removed_auth_guard_and_removed_timeout_guard() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("auto-merge-removed-guard");
        let ws = scratch_dir("auto-merge-guard-ws");
        init_repo(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(
            ws.join("src/service.rs"),
            "pub fn handle(req: &str) {\n    require_auth(req);\n    run_query(req);\n}\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("src/client.rs"),
            "pub fn fetch(url: &str) {\n    with_timeout(5, || call_api(url));\n}\n",
        )
        .unwrap();
        for git_args in [
            vec!["add", "src/service.rs", "src/client.rs"],
            vec!["commit", "-q", "-m", "add service and client"],
        ] {
            assert!(
                Command::new("git")
                    .args(&git_args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // 1. Remove `require_auth(req)` -> HUMAN_REVIEW_REQUIRED with removed_guard_findings >= 1!
        std::fs::write(
            ws.join("src/service.rs"),
            "pub fn handle(req: &str) {\n    run_query(req);\n}\n",
        )
        .unwrap();
        let rec = run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(rec.verdict, Verdict::Pass);

        let report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!report.eligible);
        assert_eq!(report.decision, AutoMergeDecision::HumanReviewRequired);
        assert!(
            report.removed_guard_findings >= 1,
            "expected removed_guard_findings >= 1: {report:?}"
        );
        assert!(
            report.high_risk_findings >= 1,
            "expected high_risk_findings >= 1: {report:?}"
        );
        assert!(
            report
                .reasons
                .iter()
                .any(|r| r.contains("removed_auth_guard")),
            "expected removed_auth_guard reason: {:?}",
            report.reasons
        );

        // 2. Restore service.rs and remove Medium-severity timeout guard in client.rs -> STILL HUMAN_REVIEW_REQUIRED!
        Command::new("git")
            .args(["checkout", "--", "src/service.rs"])
            .current_dir(&ws)
            .status()
            .unwrap();
        std::fs::write(
            ws.join("src/client.rs"),
            "pub fn fetch(url: &str) {\n    call_api(url);\n}\n",
        )
        .unwrap();
        let rec2 = run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        assert_eq!(rec2.verdict, Verdict::Pass);

        let timeout_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!timeout_report.eligible);
        assert_eq!(
            timeout_report.decision,
            AutoMergeDecision::HumanReviewRequired
        );
        assert!(
            timeout_report.removed_guard_findings >= 1,
            "removed timeout guard must count in removed_guard_findings: {timeout_report:?}"
        );
        assert!(
            timeout_report
                .reasons
                .iter()
                .any(|r| r.contains("removed_error_or_timeout_guard")),
            "expected removed_error_or_timeout_guard reason: {:?}",
            timeout_report.reasons
        );
    }

    #[test]
    fn auto_merge_rejects_sensitive_paths_and_oversized_diffs() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("auto-merge-sensitive-and-size");
        let ws = scratch_dir("auto-merge-sens-ws");
        init_repo(&ws);
        let verify_bytes = std::fs::read(ws.join(".riff/verify.toml")).unwrap();
        trust_verify_toml(&ws, &verify_bytes).unwrap();

        // 1. `.github/workflows/ci.yml` edit -> HUMAN_REVIEW_REQUIRED!
        std::fs::create_dir_all(ws.join(".github/workflows")).unwrap();
        std::fs::write(
            ws.join(".github/workflows/ci.yml"),
            "name: ci\non: [push]\n",
        )
        .unwrap();
        run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        let gh_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!gh_report.eligible);
        assert_eq!(gh_report.decision, AutoMergeDecision::HumanReviewRequired);
        assert!(
            gh_report
                .reasons
                .iter()
                .any(|r| r.contains(".github/workflows/ci.yml")),
            "expected .github/workflows reason: {:?}",
            gh_report.reasons
        );
        std::fs::remove_dir_all(ws.join(".github")).unwrap();

        // 2. `.riff/` helper edit -> HUMAN_REVIEW_REQUIRED!
        std::fs::write(ws.join(".riff/helper.sh"), "#!/bin/sh\necho hi\n").unwrap();
        run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        let riff_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!riff_report.eligible);
        assert_eq!(riff_report.decision, AutoMergeDecision::HumanReviewRequired);
        assert!(
            riff_report
                .reasons
                .iter()
                .any(|r| r.contains(".riff/helper.sh")),
            "expected .riff/ sensitive path reason: {:?}",
            riff_report.reasons
        );
        std::fs::remove_file(ws.join(".riff/helper.sh")).unwrap();

        // 3. Oversized diff (> 400 added+deleted lines) -> HUMAN_REVIEW_REQUIRED!
        let mut big = String::from("pub fn add() -> i32 { 2 }\n");
        for n in 0..405 {
            big.push_str(&format!("pub const N_{n}: i32 = {n};\n"));
        }
        std::fs::write(ws.join("app.rs"), big).unwrap();
        run_verification(
            &ws,
            &RunOptions {
                force_full: true,
                tier: Some(ProbeTier::Full),
                ..RunOptions::default()
            },
        )
        .unwrap();
        let big_report = evaluate_auto_merge_eligibility(&ws, &AutoMergeOptions::default());
        assert!(!big_report.eligible);
        assert_eq!(big_report.decision, AutoMergeDecision::HumanReviewRequired);
        assert!(big_report.diff_lines > DEFAULT_AUTO_MERGE_MAX_DIFF_LINES);
        assert!(
            big_report
                .reasons
                .iter()
                .any(|r| r.contains("exceeds auto-merge cap")),
            "expected oversized diff reason: {:?}",
            big_report.reasons
        );

        // Raising max_diff_lines above diff_lines makes the same low-risk verified diff eligible!
        let custom_cap = evaluate_auto_merge_eligibility(
            &ws,
            &AutoMergeOptions {
                base_ref: None,
                max_diff_lines: 500,
            },
        );
        assert!(
            custom_cap.eligible,
            "raising max_diff_lines should make low-risk diff eligible: {custom_cap:?}"
        );
    }
}
