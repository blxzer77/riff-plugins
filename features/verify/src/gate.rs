//! Diff-bound Delivery Gate (`riff verify gate --stage stop|pre-commit|ci`)
//! with partial-staging rejection on `pre-commit` and a dual bounded
//! loop-breaker on host `Stop` hooks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::settings::GateMode;
use riff_core::state::{
    Locked, SESSION_RETENTION, SessionId, gates_dir, prune_state_dir, unix_now,
};
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event, workspace_id};
use riff_core::workspace::{
    RiskTier, WeakeningFinding, classify_risk_tier_deterministic, compute_digest,
    diff_against_base, resolve_workspace_root, scan_diff_for_test_weakening,
};

use crate::contract::{contract_toml_path, evaluate_contract_with_receipt_error};
use crate::evidence::{Verdict, VerifiedReceipt, load_verified_latest_receipt};
use crate::harness::verify_toml_path;
use crate::trust::{TrustError, check_contract_lock, check_verify_trust, trusted_harness_sha256};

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
            updated_at: unix_now(),
        };
        let _ = locked.store();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateOptions {
    pub require_harness: bool,
    pub check_staging: bool,
}

impl Default for GateOptions {
    fn default() -> Self {
        Self {
            require_harness: false,
            check_staging: true,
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
        },
    )
}

pub fn evaluate_gate_with_options(
    cwd: &Path,
    stage: GateStage,
    session_override: Option<&str>,
    opts: GateOptions,
) -> GateDecision {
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

    let verify_path = verify_toml_path(&workspace_root);
    let verify_bytes = std::fs::read(&verify_path).ok();
    let prior_trusted_sha = trusted_harness_sha256(&workspace_root);
    let contract_path = contract_toml_path(&workspace_root);
    let contract_bytes = std::fs::read(&contract_path).ok();
    let contract_locked_or_present =
        contract_bytes.is_some() || check_contract_lock(&workspace_root, None).is_err();

    // Trust-aware harness activation:
    // - An untrusted `.riff/verify.toml` from a freshly cloned repo never blocks `Stop`
    //   hooks (avoiding nagging users/agents to blindly trust untrusted repos).
    // - Once trusted, modifying or deleting `.riff/verify.toml` keeps the gate active
    //   so deleting the harness cannot silently disable delivery verification.
    let (verify_active, verify_trust_violation, expected_harness_sha) = match (
        verify_bytes.as_deref(),
        prior_trusted_sha,
    ) {
        (Some(bytes), _) => match check_verify_trust(&workspace_root, bytes) {
            Ok(sha) => (true, None, Some(sha)),
            Err(TrustError::UntrustedHarness { .. }) => {
                if require_harness || stage == GateStage::Ci {
                    (
                        true,
                        Some(
                            "`.riff/verify.toml` is not trusted yet; inspect it and run `riff verify trust`"
                                .to_string(),
                        ),
                        None,
                    )
                } else {
                    (false, None, None)
                }
            }
            Err(err) => (true, Some(err.to_string()), None),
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
    };

    // Unconfigured repositories (and untrusted harnesses on `Stop`) are never broken
    // by global host hooks unless `--require-harness` or `--stage ci` is requested.
    // On dirty git diffs, explicit test skip/ignore markers still block while heuristic
    // assertion-count drops downgrade to non-blocking `Warn` (no contract opts in).
    if !verify_active && !contract_locked_or_present && !require_harness && stage != GateStage::Ci {
        if snapshot.is_git
            && !snapshot.changed_paths.is_empty()
            && let Ok((_, diff_text)) = diff_against_base(&workspace_root, "HEAD")
        {
            let weakening = scan_diff_for_test_weakening(&diff_text);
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
                    blocking,
                    vec!["test_weakening".into()],
                );
            }
            if !advisory.is_empty() {
                return emit_advisory_warn(
                    &workspace_root,
                    &snapshot.digest,
                    stage,
                    session_override,
                    advisory,
                    vec!["assertion_reduction_warn".into()],
                );
            }
        }
        return GateDecision::Allow {
            note: if verify_bytes.is_some() {
                "`.riff/verify.toml` is untrusted; Stop gate inactive until `riff verify trust`"
                    .into()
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

    // Docs-only fast path when no contract requires probe criteria and only trivial docs changed.
    if !contract_locked_or_present
        && verify_trust_violation.is_none()
        && !snapshot.changed_paths.is_empty()
        && classify_risk_tier_deterministic(&snapshot.changed_paths) == RiskTier::TrivialDocs
        && stage != GateStage::Ci
    {
        return GateDecision::Allow {
            note: "only documentation paths changed (`trivial_docs`)".into(),
        };
    }

    let mut reasons = Vec::new();
    let mut tags = Vec::new();
    let mut advisory_warnings = Vec::new();
    let mut advisory_tags = Vec::new();

    if let Some(trust_err) = verify_trust_violation {
        tags.push("harness_trust_violation".into());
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
            reasons.push(format!(
                "partially staged files {:?} differ between Git index and working tree; stage all verified hunks (`git add`) or stash unstaged edits and re-run `riff verify`",
                snapshot.partially_staged_paths
            ));
        }
        let unrelated_unstaged: Vec<&String> = snapshot
            .unstaged_tracked_paths
            .iter()
            .filter(|p| !snapshot.partially_staged_paths.contains(p))
            .collect();
        if !unrelated_unstaged.is_empty() {
            advisory_tags.push("unstaged_files_warn".into());
            advisory_warnings.push(format!(
                "unstaged tracked changes remain in {:?} (not included in this commit)",
                unrelated_unstaged
            ));
        }
        if !snapshot.untracked_paths.is_empty() {
            advisory_tags.push("untracked_files_warn".into());
            advisory_warnings.push(format!(
                "untracked files {:?} are present in the workspace (not included in this commit)",
                snapshot.untracked_paths
            ));
        }
    }

    let verified_receipt = load_verified_latest_receipt(&workspace_root);
    let (receipt_opt, receipt_tamper_err) = match &verified_receipt {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(err) => (None, Some(err.as_str())),
    };

    if verify_active || require_harness || stage == GateStage::Ci {
        match &verified_receipt {
            VerifiedReceipt::Missing => {
                tags.push("missing_evidence".into());
                reasons.push(
                    "no verification receipt at `.riff/evidence/latest.json`; run `riff verify` before finishing or committing"
                        .into(),
                );
            }
            VerifiedReceipt::Tampered(err) => {
                tags.push("tampered_evidence".into());
                reasons.push(err.clone());
            }
            VerifiedReceipt::Valid(rec) => {
                if let Some(ref exp_sha) = expected_harness_sha
                    && rec.harness_sha256 != *exp_sha
                {
                    tags.push("stale_evidence".into());
                    reasons.push(
                        "verification receipt was produced for an older `.riff/verify.toml`; re-run `riff verify`"
                            .into(),
                    );
                }
                if rec.workspace_digest != snapshot.digest {
                    tags.push("stale_evidence".into());
                    reasons.push(format!(
                        "verification receipt is stale for current workspace edits (receipt={}, current={}); re-run `riff verify`",
                        &rec.workspace_digest[..rec.workspace_digest.len().min(22)],
                        &snapshot.digest[..snapshot.digest.len().min(22)]
                    ));
                }
                if rec.verdict != Verdict::Pass {
                    tags.push(format!(
                        "verdict_{}",
                        rec.verdict.as_str().to_ascii_lowercase()
                    ));
                    let failed: Vec<&str> = rec
                        .probes
                        .iter()
                        .filter(|p| !p.passed)
                        .map(|p| p.id.as_str())
                        .collect();
                    reasons.push(format!(
                        "latest verification verdict is `{}` (failed probes: {:?}); fix the failure and re-run `riff verify`",
                        rec.verdict.as_str(),
                        failed
                    ));
                }
            }
        }
    }

    if contract_locked_or_present {
        let report =
            evaluate_contract_with_receipt_error(&snapshot, receipt_opt, receipt_tamper_err, true);
        if !report.passed {
            tags.push("contract_violation".into());
            if !report.weakening_findings.is_empty() {
                tags.push("test_weakening".into());
            }
            reasons.extend(report.violations);
        }
    } else if snapshot.is_git
        && let Ok((_, diff_text)) = diff_against_base(&workspace_root, "HEAD")
    {
        let weakening = scan_diff_for_test_weakening(&diff_text);
        let (blocking, advisory) = split_contractless_weakening(&weakening);
        if !blocking.is_empty() {
            tags.push("test_weakening".into());
            reasons.extend(blocking);
        }
        if !advisory.is_empty() {
            advisory_tags.push("assertion_reduction_warn".into());
            advisory_warnings.extend(advisory);
        }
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
                advisory_warnings,
                advisory_tags,
            );
        }
        record_event(TelemetryEvent {
            timestamp_unix: unix_now(),
            kind: EventKind::GateCheck,
            workspace_hash: workspace_id(&workspace_root),
            workspace_digest: Some(snapshot.digest.clone()),
            session_id: Some(sid.as_str().to_string()),
            verdict: "ALLOW".into(),
            failed_items: Vec::new(),
            tags: vec![format!("stage:{}", stage.as_str())],
            duration_ms: None,
            note: None,
        });
        return GateDecision::Allow {
            note: format!(
                "fresh PASS verification receipt matches `{}`",
                &snapshot.digest[..snapshot.digest.len().min(22)]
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
        reasons,
        tags,
    )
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
    warnings: Vec<String>,
    mut tags: Vec<String>,
) -> GateDecision {
    let summary = warnings.join("; ");
    let sid = SessionId::resolve(
        session_override,
        workspace_root,
        std::time::SystemTime::now(),
    );
    tags.push(format!("stage:{}", stage.as_str()));
    record_event(TelemetryEvent {
        timestamp_unix: unix_now(),
        kind: EventKind::GateCheck,
        workspace_hash: workspace_id(workspace_root),
        workspace_digest: Some(digest.to_string()),
        session_id: Some(sid.as_str().to_string()),
        verdict: "WARN".into(),
        failed_items: Vec::new(),
        tags,
        duration_ms: None,
        note: Some(summary.clone()),
    });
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
    reasons: Vec<String>,
    mut tags: Vec<String>,
) -> GateDecision {
    tags.push(format!("stage:{}", stage.as_str()));
    let summary = reasons.join("; ");
    let sid = SessionId::resolve(
        session_override,
        workspace_root,
        std::time::SystemTime::now(),
    );

    if mode == GateMode::Warn && matches!(stage, GateStage::Stop | GateStage::PreCommit) {
        record_event(TelemetryEvent {
            timestamp_unix: unix_now(),
            kind: EventKind::GateCheck,
            workspace_hash: workspace_id(workspace_root),
            workspace_digest: Some(digest.to_string()),
            session_id: Some(sid.as_str().to_string()),
            verdict: "WARN".into(),
            failed_items: Vec::new(),
            tags,
            duration_ms: None,
            note: Some(summary.clone()),
        });
        return GateDecision::Warn { reason: summary };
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
                let _ = locked.store();
                drop(locked);
                prune_state_dir(&gates_dir(), &stem, SESSION_RETENTION);

                tags.push("stop_gate_circuit_breaker".into());
                let warning = format!(
                    "riff delivery gate circuit-breaker tripped (digest_blocks={per_digest_now}/{max_per_digest}, total_blocks={total_now}/{max_total}); allowing turn stop so the session does not loop, but `git commit` / CI remains blocked until `riff verify` passes: {summary}"
                );
                record_event(TelemetryEvent {
                    timestamp_unix: unix_now(),
                    kind: EventKind::GateCheck,
                    workspace_hash: workspace_id(workspace_root),
                    workspace_digest: Some(digest.to_string()),
                    session_id: Some(sid.as_str().to_string()),
                    verdict: "DEGRADED_ALLOW".into(),
                    failed_items: Vec::new(),
                    tags,
                    duration_ms: None,
                    note: Some(warning.clone()),
                });
                return GateDecision::DegradedAllow { warning };
            }
            let _ = locked.store();
        }
        prune_state_dir(&gates_dir(), &stem, SESSION_RETENTION);
    }

    record_event(TelemetryEvent {
        timestamp_unix: unix_now(),
        kind: EventKind::GateCheck,
        workspace_hash: workspace_id(workspace_root),
        workspace_digest: Some(digest.to_string()),
        session_id: Some(sid.as_str().to_string()),
        verdict: "BLOCK".into(),
        failed_items: Vec::new(),
        tags,
        duration_ms: None,
        note: Some(summary.clone()),
    });

    GateDecision::Block {
        reason: format!(
            "riff delivery gate blocked: {summary} (run `riff verify` to produce a fresh PASS receipt)"
        ),
        reasons,
    }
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
}
