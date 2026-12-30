//! Ephemeral task-level acceptance contract overlay (`.riff/task-contract.toml`)
//! with monotonic tightening merge algebra.
//!
//! A task contract reuses the exact [`ContractSpec`] (`version = 1`) TOML
//! schema as `.riff/contract.toml`, is excluded from `workspace_digest` so
//! creating/updating/clearing it never invalidates verified receipts, and may
//! **only tighten**—never weaken—the repository baseline contract.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use riff_core::workspace::ensure_no_symlink_components;

use crate::contract::{BoundaryRules, CONTRACT_REL_PATH, ContractSpec, Criterion, parse_contract};
use crate::trust::{
    check_contract_lock, check_task_contract_lock, is_contract_human_locked,
    is_retired_globs_human_approved, is_task_contract_locked, unlock_task_contract,
};

pub const TASK_CONTRACT_REL_PATH: &str = ".riff/task-contract.toml";

pub fn task_contract_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(TASK_CONTRACT_REL_PATH)
}

/// Returns `true` if `.riff/task-contract.toml` exists on disk or currently
/// has an active hash lock in the `$RIFF_HOME` trust ledger.
pub fn task_contract_locked_or_present(workspace_root: &Path) -> bool {
    std::fs::symlink_metadata(task_contract_path(workspace_root)).is_ok()
        || check_task_contract_lock(workspace_root, None).is_err()
}

/// Parses `.riff/task-contract.toml` using the shared [`parse_contract`]
/// validator, rewriting error file references to `.riff/task-contract.toml`,
/// and hard-rejecting any `retired_globs` waiver (which requires a human-locked
/// baseline `.riff/contract.toml`).
pub fn parse_task_contract(text: &str) -> Result<ContractSpec, String> {
    let spec = parse_contract(text)
        .map_err(|err| err.replace(CONTRACT_REL_PATH, TASK_CONTRACT_REL_PATH))?;
    if !spec.boundaries.retired_globs.is_empty() {
        return Err(format!(
            "`{TASK_CONTRACT_REL_PATH}` cannot specify `retired_globs`: test retirement waivers require a human-locked baseline `{CONTRACT_REL_PATH}` (`riff contract lock --approve-retirement`)"
        ));
    }
    Ok(spec)
}

/// Monotonic tightening merge algebra: overlays an ephemeral `task` contract
/// onto a repository `baseline` contract.
///
/// Invariants (task may ONLY tighten, NEVER weaken baseline):
/// - `allowed_globs`: path must satisfy BOTH baseline and task allowed glob sets
///   (encoded via `extra_allowed_globs` layers when both are non-empty).
/// - `forbidden_globs`: deduplicated union (order-preserving).
/// - `allow_test_modifications`: `baseline && task`.
/// - `forbid_test_skips`: `baseline || task`.
/// - `forbid_assertion_reduction`: `baseline || task`.
/// - `docs_fast_path`: `baseline.docs_fast_path_enabled() && task.docs_fast_path_enabled()`.
/// - `criteria`: union by `id`; shared `id` merges/unions required `probes`
///   without dropping any baseline probe.
/// - `base_ref`: preserves baseline `base_ref` if set (prevents narrowing diff window).
pub fn merge_contracts(baseline: &ContractSpec, task: &ContractSpec) -> ContractSpec {
    let goal = {
        let base_g = baseline.goal.trim();
        let task_g = task.goal.trim();
        if base_g == task_g || task_g.is_empty() {
            baseline.goal.clone()
        } else {
            format!("{base_g} [task: {task_g}]")
        }
    };

    let base_ref = baseline.base_ref.clone().or_else(|| task.base_ref.clone());

    let mut allowed_globs = dedup_preserve_order(&baseline.boundaries.allowed_globs);
    let mut extra_allowed_globs: Vec<Vec<String>> = Vec::new();
    for layer in &baseline.boundaries.extra_allowed_globs {
        push_unique_layer(&mut allowed_globs, &mut extra_allowed_globs, layer);
    }
    push_unique_layer(
        &mut allowed_globs,
        &mut extra_allowed_globs,
        &task.boundaries.allowed_globs,
    );
    for layer in &task.boundaries.extra_allowed_globs {
        push_unique_layer(&mut allowed_globs, &mut extra_allowed_globs, layer);
    }

    let mut forbidden_combined = baseline.boundaries.forbidden_globs.clone();
    forbidden_combined.extend(task.boundaries.forbidden_globs.iter().cloned());
    let forbidden_globs = dedup_preserve_order(&forbidden_combined);

    let boundaries = BoundaryRules {
        allowed_globs,
        extra_allowed_globs,
        forbidden_globs,
        // `retired_globs` is strictly baseline-only; never merge or widen from task overlay.
        retired_globs: baseline.boundaries.retired_globs.clone(),
        allow_test_modifications: baseline.boundaries.allow_test_modifications
            && task.boundaries.allow_test_modifications,
        forbid_test_skips: baseline.boundaries.forbid_test_skips
            || task.boundaries.forbid_test_skips,
        forbid_assertion_reduction: baseline.boundaries.forbid_assertion_reduction
            || task.boundaries.forbid_assertion_reduction,
        forbid_hollow_tests: baseline.boundaries.forbid_hollow_tests
            || task.boundaries.forbid_hollow_tests,
        docs_fast_path: Some(
            baseline.boundaries.docs_fast_path_enabled()
                && task.boundaries.docs_fast_path_enabled(),
        ),
    };

    let mut criteria: Vec<Criterion> = baseline
        .criteria
        .iter()
        .map(|c| Criterion {
            id: c.id.clone(),
            requirement: c.requirement.clone(),
            probes: c.all_probes(),
            probe: None,
            cmd: c.cmd.clone(),
            extra_cmds: c.extra_cmds.clone(),
            timeout_secs: c.timeout_secs,
        })
        .collect();

    for tc in &task.criteria {
        if let Some(existing) = criteria.iter_mut().find(|c| c.id == tc.id) {
            let mut merged_probes = existing.all_probes();
            merged_probes.extend(tc.all_probes());
            existing.probes = dedup_preserve_order(&merged_probes);
            existing.probe = None;

            for task_cmd in tc.all_cmds() {
                if existing.cmd.is_none() {
                    existing.cmd = Some(task_cmd.to_string());
                } else if existing.cmd.as_deref() != Some(task_cmd)
                    && !existing.extra_cmds.iter().any(|c| c == task_cmd)
                {
                    existing.extra_cmds.push(task_cmd.to_string());
                }
            }
            existing.timeout_secs = match (existing.timeout_secs, tc.timeout_secs) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };

            let task_req = tc.requirement.trim();
            let base_req = existing.requirement.trim();
            if !task_req.is_empty() && task_req != base_req && !base_req.contains(task_req) {
                existing.requirement = format!("{base_req}; [task] {task_req}");
            }
        } else {
            criteria.push(Criterion {
                id: tc.id.clone(),
                requirement: tc.requirement.clone(),
                probes: tc.all_probes(),
                probe: None,
                cmd: tc.cmd.clone(),
                extra_cmds: tc.extra_cmds.clone(),
                timeout_secs: tc.timeout_secs,
            });
        }
    }

    ContractSpec {
        version: baseline.version,
        goal,
        base_ref,
        boundaries,
        criteria,
    }
}

fn dedup_preserve_order(items: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out
}

fn push_unique_layer(
    primary: &mut Vec<String>,
    extras: &mut Vec<Vec<String>>,
    raw_layer: &[String],
) {
    let layer = dedup_preserve_order(raw_layer);
    if layer.is_empty() {
        return;
    }
    if primary.is_empty() {
        *primary = layer;
    } else if *primary != layer && !extras.contains(&layer) {
        extras.push(layer);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveContractState {
    pub baseline_present: bool,
    pub baseline_sha256: Option<String>,
    pub baseline_human_locked: bool,
    pub baseline_retired_globs_approved: bool,
    pub task_overlay_present: bool,
    pub task_sha256: Option<String>,
    pub task_locked: bool,
    pub effective: Option<ContractSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveContractError {
    pub baseline_present: bool,
    pub baseline_sha256: Option<String>,
    pub task_overlay_present: bool,
    pub task_sha256: Option<String>,
    pub violations: Vec<String>,
}

/// Loads, lock-verifies, parses, and monotonically merges `.riff/contract.toml`
/// and optional `.riff/task-contract.toml` for `workspace_root`.
pub fn load_effective_contract(
    workspace_root: &Path,
) -> Result<EffectiveContractState, EffectiveContractError> {
    let mut violations = Vec::new();

    // 1. Baseline `.riff/contract.toml`
    let mut baseline_present = false;
    let mut baseline_sha256: Option<String> = None;
    let mut baseline_human_locked = false;
    let mut baseline_retired_globs_approved = false;
    let mut baseline_spec: Option<ContractSpec> = None;

    match read_confined_optional(workspace_root, CONTRACT_REL_PATH) {
        Err(err) => {
            baseline_present = true;
            violations.push(err);
        }
        Ok(raw_bytes) => match check_contract_lock(workspace_root, raw_bytes.as_deref()) {
            Err(err) => {
                baseline_present = true;
                violations.push(err.to_string());
            }
            Ok(sha) => {
                baseline_sha256 = sha;
                if let Some(bytes) = raw_bytes {
                    baseline_present = true;
                    baseline_human_locked = is_contract_human_locked(workspace_root, &bytes);
                    baseline_retired_globs_approved =
                        is_retired_globs_human_approved(workspace_root, &bytes);
                    match String::from_utf8(bytes) {
                        Err(e) => violations
                            .push(format!("`{CONTRACT_REL_PATH}` is not valid UTF-8: {e}")),
                        Ok(text) => match parse_contract(&text) {
                            Ok(spec) => baseline_spec = Some(spec),
                            Err(e) => violations.push(e),
                        },
                    }
                }
            }
        },
    }

    // 2. Ephemeral task overlay `.riff/task-contract.toml`
    let mut task_overlay_present = false;
    let mut task_sha256: Option<String> = None;
    let mut task_locked = false;
    let mut task_spec: Option<ContractSpec> = None;

    match read_confined_optional(workspace_root, TASK_CONTRACT_REL_PATH) {
        Err(err) => {
            task_overlay_present = true;
            violations.push(err);
        }
        Ok(raw_bytes) => match check_task_contract_lock(workspace_root, raw_bytes.as_deref()) {
            Err(err) => {
                task_overlay_present = true;
                violations.push(err.to_string());
            }
            Ok(sha) => {
                task_sha256 = sha;
                if let Some(bytes) = raw_bytes {
                    task_overlay_present = true;
                    task_locked = is_task_contract_locked(workspace_root, &bytes);
                    match String::from_utf8(bytes) {
                        Err(e) => violations.push(format!(
                            "`{TASK_CONTRACT_REL_PATH}` is not valid UTF-8: {e}"
                        )),
                        Ok(text) => match parse_task_contract(&text) {
                            Ok(spec) => task_spec = Some(spec),
                            Err(e) => violations.push(e),
                        },
                    }
                }
            }
        },
    }

    if !violations.is_empty() {
        return Err(EffectiveContractError {
            baseline_present,
            baseline_sha256,
            task_overlay_present,
            task_sha256,
            violations,
        });
    }

    let effective = match (baseline_spec, task_spec) {
        (Some(base), Some(task)) => Some(merge_contracts(&base, &task)),
        (Some(base), None) => Some(base),
        (None, Some(task)) => Some(task),
        (None, None) => None,
    };

    Ok(EffectiveContractState {
        baseline_present,
        baseline_sha256,
        baseline_human_locked,
        baseline_retired_globs_approved,
        task_overlay_present,
        task_sha256,
        task_locked,
        effective,
    })
}

fn read_confined_optional(workspace_root: &Path, rel: &str) -> Result<Option<Vec<u8>>, String> {
    let path = ensure_no_symlink_components(workspace_root, Path::new(rel))?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read `{rel}`: {e}")),
    }
}

/// Safely removes `.riff/task-contract.toml` (verifying no symlink components
/// along the path first) and clears its hash lock in `$RIFF_HOME`.
///
/// Returns `Ok(true)` if the file existed and was removed, or `Ok(false)` if
/// no file existed on disk (any stale ledger lock is still cleared).
pub fn clear_task_contract(workspace_root: &Path) -> Result<bool, String> {
    let path = ensure_no_symlink_components(workspace_root, Path::new(TASK_CONTRACT_REL_PATH))?;
    let removed = match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(format!(
                    "refusing to remove non-file `{TASK_CONTRACT_REL_PATH}`"
                ));
            }
            std::fs::remove_file(&path)
                .map_err(|e| format!("cannot remove `{TASK_CONTRACT_REL_PATH}`: {e}"))?;
            true
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("cannot inspect `{TASK_CONTRACT_REL_PATH}`: {e}")),
    };
    unlock_task_contract(workspace_root)
        .map_err(|e| format!("failed to clear task contract ledger lock: {e}"))?;
    Ok(removed)
}

pub fn starter_task_contract(goal: &str) -> String {
    format!(
        r#"version = 1
goal = {goal:?}

[boundaries]
allowed_globs = []
forbidden_globs = []
allow_test_modifications = true
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "T1"
requirement = {goal:?}
probes = ["smoke"]
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    use crate::trust::{check_task_contract_lock, lock_task_contract};

    fn parse(src: &str) -> ContractSpec {
        parse_contract(src).unwrap()
    }

    #[test]
    fn merge_contracts_monotonically_tightens_every_field_and_never_weakens_baseline() {
        let baseline = parse(
            r#"
version = 1
goal = "Baseline security guarantees"
base_ref = "origin/main"

[boundaries]
allowed_globs = ["src/**", "tests/**"]
forbidden_globs = [".github/**", "migrations/**"]
allow_test_modifications = false
forbid_test_skips = true
forbid_assertion_reduction = true
docs_fast_path = false

[[criteria]]
id = "C1"
requirement = "Core tests pass"
probes = ["unit", "lint"]
"#,
        );

        // Adversarial task contract tries to weaken EVERY baseline rule while adding its own rules.
        let weakening_task = parse(
            r#"
version = 1
goal = "Task attempt to loosen baseline"
base_ref = "HEAD"

[boundaries]
allowed_globs = ["**"]
forbidden_globs = ["secrets/**"]
allow_test_modifications = true
forbid_test_skips = false
forbid_assertion_reduction = false
docs_fast_path = true

[[criteria]]
id = "C1"
requirement = "Task extra check"
probes = ["integration", "unit"]

[[criteria]]
id = "T2"
requirement = "New task criterion"
probes = ["task-smoke"]
"#,
        );

        let merged = merge_contracts(&baseline, &weakening_task);

        // 1. base_ref stays anchored to baseline (cannot narrow diff window)
        assert_eq!(merged.base_ref.as_deref(), Some("origin/main"));

        // 2. allowed_globs intersection: `**` in task CANNOT widen baseline `["src/**", "tests/**"]`
        assert!(merged.boundaries.is_path_allowed("src/lib.rs"));
        assert!(merged.boundaries.is_path_allowed("tests/unit.rs"));
        assert!(!merged.boundaries.is_path_allowed("docs/readme.md"));
        assert!(!merged.boundaries.is_path_allowed("Cargo.toml"));

        // 3. forbidden_globs is union (deduplicated)
        assert_eq!(
            merged.boundaries.forbidden_globs,
            vec![".github/**", "migrations/**", "secrets/**"]
        );

        // 4. Booleans strictly monotonic (cannot weaken)
        assert!(!merged.boundaries.allow_test_modifications);
        assert!(merged.boundaries.forbid_test_skips);
        assert!(merged.boundaries.forbid_assertion_reduction);
        assert!(!merged.boundaries.docs_fast_path_enabled());

        // 5. Criteria union by id; shared id `C1` merges probes without dropping baseline probes!
        assert_eq!(merged.criteria.len(), 2);
        assert_eq!(merged.criteria[0].id, "C1");
        assert_eq!(
            merged.criteria[0].probes,
            vec!["unit", "lint", "integration"]
        );
        assert!(merged.criteria[0].requirement.contains("Core tests pass"));
        assert!(merged.criteria[0].requirement.contains("Task extra check"));
        assert_eq!(merged.criteria[1].id, "T2");
        assert_eq!(merged.criteria[1].probes, vec!["task-smoke"]);
    }

    #[test]
    fn merge_contracts_allows_task_to_tighten_permissive_baseline() {
        let permissive_base = parse(
            r#"
version = 1
goal = "Baseline"

[boundaries]
allowed_globs = ["src/**"]
forbidden_globs = [".github/**"]
allow_test_modifications = true
forbid_test_skips = false
forbid_assertion_reduction = false
docs_fast_path = true

[[criteria]]
id = "C1"
requirement = "Smoke"
probes = ["smoke"]
"#,
        );

        let strict_task = parse(
            r#"
version = 1
goal = "Only touch auth"
base_ref = "main"

[boundaries]
allowed_globs = ["src/auth/**", "docs/**"]
forbidden_globs = [".github/**", "src/auth/legacy.rs"]
allow_test_modifications = false
forbid_test_skips = true
forbid_assertion_reduction = true
docs_fast_path = false

[[criteria]]
id = "C2"
requirement = "Auth probe"
probes = ["auth-e2e"]
"#,
        );

        let merged = merge_contracts(&permissive_base, &strict_task);

        // Allowed path must satisfy BOTH `["src/**"]` AND `["src/auth/**", "docs/**"]`
        assert!(merged.boundaries.is_path_allowed("src/auth/login.rs"));
        assert!(!merged.boundaries.is_path_allowed("src/other.rs"));
        assert!(!merged.boundaries.is_path_allowed("docs/guide.md"));

        // Deduplicated forbidden union
        assert_eq!(
            merged.boundaries.forbidden_globs,
            vec![".github/**", "src/auth/legacy.rs"]
        );

        // All tightening booleans applied
        assert!(!merged.boundaries.allow_test_modifications);
        assert!(merged.boundaries.forbid_test_skips);
        assert!(merged.boundaries.forbid_assertion_reduction);
        assert!(!merged.boundaries.docs_fast_path_enabled());

        // Baseline had no base_ref, so task's base_ref applies
        assert_eq!(merged.base_ref.as_deref(), Some("main"));

        // Empty task allowed_globs preserves baseline restriction
        let empty_globs_task = parse(
            r#"
version = 1
goal = "Empty globs"

[boundaries]
allowed_globs = []
"#,
        );
        let merged_empty = merge_contracts(&permissive_base, &empty_globs_task);
        assert!(merged_empty.boundaries.is_path_allowed("src/a.rs"));
        assert!(!merged_empty.boundaries.is_path_allowed("README.md"));

        // Empty baseline allowed_globs gets tightened by task allowed_globs
        let unconstrained_base = parse(
            r#"
version = 1
goal = "Open base"
"#,
        );
        let merged_tight = merge_contracts(&unconstrained_base, &strict_task);
        assert!(merged_tight.boundaries.is_path_allowed("src/auth/a.rs"));
        assert!(!merged_tight.boundaries.is_path_allowed("src/other.rs"));
    }

    #[test]
    fn clear_task_contract_removes_file_and_clears_ledger_lock() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("overlay-clear");
        let ws = scratch_dir("overlay-clear-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        let path = task_contract_path(&ws);
        let raw = starter_task_contract("Ship auth fix");
        std::fs::write(&path, &raw).unwrap();
        lock_task_contract(&ws, raw.as_bytes()).unwrap();
        assert!(task_contract_locked_or_present(&ws));

        let removed = clear_task_contract(&ws).unwrap();
        assert!(removed);
        assert!(!path.exists());
        assert!(!task_contract_locked_or_present(&ws));
        assert_eq!(check_task_contract_lock(&ws, None).unwrap(), None);

        // Idempotent when already absent
        assert!(!clear_task_contract(&ws).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn clear_task_contract_rejects_symlink_without_removing_or_unlocking() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("overlay-symlink");
        let ws = scratch_dir("overlay-symlink-ws");
        let outside = scratch_dir("overlay-symlink-outside");
        let victim = outside.join("victim.toml");
        std::fs::write(&victim, "keep me").unwrap();

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        lock_task_contract(&ws, b"version = 1\ngoal = \"locked\"\n").unwrap();
        std::os::unix::fs::symlink(&victim, task_contract_path(&ws)).unwrap();

        let err = clear_task_contract(&ws).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert!(victim.exists(), "symlink target must not be deleted");
        assert!(
            check_task_contract_lock(&ws, None).is_err(),
            "rejected symlink clear must not unlock ledger"
        );
    }

    #[test]
    fn parse_task_contract_rejects_retired_globs_and_merge_never_inherits_task_retired_globs() {
        let bad = r#"
version = 1
goal = "Try to waive test deletions"

[boundaries]
retired_globs = ["tests/**"]
"#;
        let err = parse_task_contract(bad).unwrap_err();
        assert!(err.contains("retired_globs"), "{err}");
        assert!(err.contains("task-contract.toml"), "{err}");

        // Even if merge_contracts is invoked directly with a forged task spec,
        // task `retired_globs` is ignored and baseline `retired_globs` is preserved.
        let base = parse(
            r#"
version = 1
goal = "Base"
[boundaries]
retired_globs = ["tests/legacy/**"]
"#,
        );
        let forged_task = parse(bad);
        let merged = merge_contracts(&base, &forged_task);
        assert_eq!(merged.boundaries.retired_globs, vec!["tests/legacy/**"]);
    }
}
