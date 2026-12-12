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
    RiskTier, classify_risk_tier_deterministic, compute_digest, diff_against_base,
    resolve_workspace_root, scan_diff_for_test_weakening,
};

use crate::contract::{contract_toml_path, evaluate_contract};
use crate::evidence::{Verdict, read_latest_receipt};
use crate::harness::verify_toml_path;
use crate::trust::check_contract_lock;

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

pub fn evaluate_gate(
    cwd: &Path,
    stage: GateStage,
    session_override: Option<&str>,
    require_harness: bool,
) -> GateDecision {
    let workspace_root = resolve_workspace_root(cwd);
    let gate_cfg = riff_core::runtime::config()
        .and_then(|c| c.gate.clone())
        .unwrap_or_default();

    if gate_cfg.mode() == GateMode::Off && stage == GateStage::Stop {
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

    let has_verify = verify_toml_path(&workspace_root).is_file();
    let contract_path = contract_toml_path(&workspace_root);
    let contract_bytes = std::fs::read(&contract_path).ok();
    let contract_locked_or_present =
        contract_bytes.is_some() || check_contract_lock(&workspace_root, None).is_err();

    // Unconfigured repositories are never broken by global host hooks unless
    // `--require-harness` or `--stage ci` is requested, though diff-level test
    // weakening is still inspected on dirty git diffs.
    if !has_verify && !contract_locked_or_present && !require_harness && stage != GateStage::Ci {
        if snapshot.is_git
            && !snapshot.changed_paths.is_empty()
            && let Ok((_, diff_text)) = diff_against_base(&workspace_root, "HEAD")
        {
            let weakening = scan_diff_for_test_weakening(&diff_text);
            if !weakening.is_empty() {
                let details: Vec<String> = weakening
                    .iter()
                    .map(|w| format!("test weakening in `{}`: {}", w.file, w.detail))
                    .collect();
                return finalize_failure(
                    &workspace_root,
                    &snapshot.digest,
                    stage,
                    gate_cfg.mode(),
                    gate_cfg.max_stop_blocks_per_digest(),
                    gate_cfg.max_total_stop_blocks(),
                    session_override,
                    details,
                    vec!["test_weakening".into()],
                );
            }
        }
        return GateDecision::Allow {
            note: "no `.riff/verify.toml` or `.riff/contract.toml` in workspace".into(),
        };
    }

    // Clean workspace with no active contract requires no stop-hook block.
    if stage == GateStage::Stop && snapshot.changed_paths.is_empty() && !contract_locked_or_present
    {
        return GateDecision::Allow {
            note: "workspace has no uncommitted changes".into(),
        };
    }

    // Docs-only fast path when no contract requires probe criteria and only trivial docs changed.
    if !contract_locked_or_present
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

    // Pre-commit partial-staging & untracked-file integrity guard: ensures the
    // tree being committed is 100% identical to the verified working tree.
    if stage == GateStage::PreCommit && snapshot.is_git {
        if !snapshot.partially_staged_paths.is_empty() {
            tags.push("partial_staging".into());
            reasons.push(format!(
                "partially staged files {:?} differ between Git index and working tree; stage all verified hunks (`git add`) or stash unstaged edits and re-run `riff verify`",
                snapshot.partially_staged_paths
            ));
        } else if !snapshot.unstaged_tracked_paths.is_empty() {
            tags.push("partial_staging".into());
            reasons.push(format!(
                "unstaged tracked changes remain in {:?}; a partial commit would diverge from the verified working tree (stage all verified files or stash unstaged edits and re-run `riff verify`)",
                snapshot.unstaged_tracked_paths
            ));
        }
        if !snapshot.untracked_paths.is_empty() {
            tags.push("untracked_verified_files".into());
            reasons.push(format!(
                "untracked files {:?} were part of the verified workspace digest but are not staged for commit; `git add` them or ignore/remove temporary files and re-run `riff verify`",
                snapshot.untracked_paths
            ));
        }
    }

    let receipt = read_latest_receipt(&workspace_root);

    if has_verify || require_harness || stage == GateStage::Ci {
        match &receipt {
            None => {
                tags.push("missing_evidence".into());
                reasons.push(
                    "no verification receipt at `.riff/evidence/latest.json`; run `riff verify` before finishing or committing"
                        .into(),
                );
            }
            Some(rec) => {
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
        let report = evaluate_contract(&snapshot, receipt.as_ref(), has_verify);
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
        if !weakening.is_empty() {
            tags.push("test_weakening".into());
            for w in weakening {
                reasons.push(format!("test weakening in `{}`: {}", w.file, w.detail));
            }
        }
    }

    if reasons.is_empty() {
        let sid = SessionId::resolve(
            session_override,
            &workspace_root,
            std::time::SystemTime::now(),
        );
        clear_gate_blocks_on_pass(&sid, &workspace_root);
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

    if mode == GateMode::Warn && stage == GateStage::Stop {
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

pub fn install_git_pre_commit_hook(workspace_root: &Path, force: bool) -> Result<PathBuf, String> {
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
    let hooks_dir = git_dir.join("hooks");
    std::fs::create_dir_all(&hooks_dir)
        .map_err(|e| format!("cannot create {}: {e}", hooks_dir.display()))?;
    let hook_path = hooks_dir.join("pre-commit");

    if hook_path.exists() {
        let existing = std::fs::read_to_string(&hook_path).unwrap_or_default();
        if !existing.contains(PRE_COMMIT_MARKER) && !force {
            return Err(format!(
                "existing pre-commit hook at {} was not installed by riff (pass `--force` to replace)",
                hook_path.display()
            ));
        }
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
            },
        )
        .unwrap();
        assert_eq!(rec.verdict, Verdict::Pass);

        // Stop gate now allows!
        let d2 = evaluate_gate(&ws, GateStage::Stop, Some("sess-1"), false);
        assert!(matches!(d2, GateDecision::Allow { .. }), "{d2:?}");

        // Pre-commit BEFORE `git add` must BLOCK because `app.rs` is unstaged!
        let pre_unstaged = evaluate_gate(&ws, GateStage::PreCommit, Some("sess-1"), false);
        assert!(pre_unstaged.is_blocking(), "{pre_unstaged:?}");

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
}
