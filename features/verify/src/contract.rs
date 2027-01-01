//! Acceptance Contract (`.riff/contract.toml`): Spec-to-Proof boundary
//! convergence, file-scope enforcement, anti-test-weakening, and criteria
//! mapping to live probe receipts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use riff_core::workspace::{
    RiskTier, WeakeningFinding, WorkspaceSnapshot, classify_risk_tier_deterministic,
    diff_against_base, ensure_no_symlink_components, glob_matches, is_test_path,
    scan_diff_for_hollow_tests, scan_diff_for_test_weakening_with_retired, validate_git_ref,
};

use crate::evidence::{EvidenceReceipt, Verdict};
use crate::harness::{
    HarnessSource, ResolvedFile, is_path_tracked_in_index_or_head, parse_manifest,
    read_resolved_file, resolve_verify_toml, resolve_workspace_riff_file,
};
use crate::overlay::{
    EffectiveContractError, EffectiveContractState, TASK_CONTRACT_REL_PATH, merge_contracts,
    parse_task_contract,
};
use crate::probe::strip_ansi;
use crate::process::run_command_bounded;
use crate::trust::{
    TrustError, check_contract_lock, check_task_contract_lock, is_contract_human_locked,
    is_retired_globs_human_approved, is_task_contract_locked, sibling_locked_contract_sha256,
};

pub use crate::overlay::clear_task_contract;

pub const CONTRACT_REL_PATH: &str = ".riff/contract.toml";
pub const VAULT_CONTRACT_FILENAME: &str = "contract.toml";

pub fn contract_toml_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(CONTRACT_REL_PATH)
}

/// Resolves the active `contract.toml` for `workspace_root` using strict
/// precedence: Local > Vault > SiblingMain.
pub fn resolve_contract_toml(workspace_root: &Path) -> Option<ResolvedFile> {
    resolve_workspace_riff_file(workspace_root, CONTRACT_REL_PATH, VAULT_CONTRACT_FILENAME)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceContract {
    pub version: u32,
    pub goal: String,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub boundaries: BoundaryRules,
    #[serde(default)]
    pub criteria: Vec<Criterion>,
}

pub type ContractSpec = AcceptanceContract;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryRules {
    #[serde(default)]
    pub allowed_globs: Vec<String>,
    /// Additional `allowed_globs` constraint layers accumulated when merging
    /// overlays; a path must match every non-empty layer (logical intersection).
    #[serde(skip)]
    pub extra_allowed_globs: Vec<Vec<String>>,
    #[serde(default)]
    pub forbidden_globs: Vec<String>,
    /// Human-locked waiver globs exempting deleted/retired tests from
    /// `forbid_assertion_reduction`. Honored ONLY from a verified human-locked
    /// baseline `.riff/contract.toml` (`riff contract lock`) and hard-rejected
    /// in `.riff/task-contract.toml`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retired_globs: Vec<String>,
    #[serde(default = "default_true")]
    pub allow_test_modifications: bool,
    #[serde(default = "default_true")]
    pub forbid_test_skips: bool,
    #[serde(default = "default_true")]
    pub forbid_assertion_reduction: bool,
    /// When `true`, newly added hollow tests (zero assertions, presence-only
    /// assertions alone, or tautologies) hard-block contract checks instead of
    /// emitting non-blocking warnings. Allowed in `.riff/contract.toml` and
    /// monotonically tightened in `.riff/task-contract.toml`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub forbid_hollow_tests: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_fast_path: Option<bool>,
}

impl BoundaryRules {
    pub fn docs_fast_path_enabled(&self) -> bool {
        self.docs_fast_path.unwrap_or(true)
    }

    /// Returns `true` when `rel` satisfies every non-empty allowed-glob layer
    /// (both `allowed_globs` and every merged `extra_allowed_globs` layer).
    pub fn is_path_allowed(&self, rel: &str) -> bool {
        self.first_failing_allowed_layer(rel).is_none()
    }

    /// Returns the first non-empty allowed-glob layer that `rel` fails to
    /// match, or `None` when `rel` satisfies all layers.
    pub fn first_failing_allowed_layer(&self, rel: &str) -> Option<&[String]> {
        if !self.allowed_globs.is_empty()
            && !self.allowed_globs.iter().any(|pat| glob_matches(pat, rel))
        {
            return Some(self.allowed_globs.as_slice());
        }
        for layer in &self.extra_allowed_globs {
            if !layer.is_empty() && !layer.iter().any(|pat| glob_matches(pat, rel)) {
                return Some(layer.as_slice());
            }
        }
        None
    }
}

impl Default for BoundaryRules {
    fn default() -> Self {
        Self {
            allowed_globs: Vec::new(),
            extra_allowed_globs: Vec::new(),
            forbidden_globs: Vec::new(),
            retired_globs: Vec::new(),
            allow_test_modifications: true,
            forbid_test_skips: true,
            forbid_assertion_reduction: true,
            forbid_hollow_tests: false,
            docs_fast_path: None,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Criterion {
    pub id: String,
    #[serde(alias = "must")]
    pub requirement: String,
    #[serde(default, alias = "verified_by", skip_serializing_if = "Vec::is_empty")]
    pub probes: Vec<String>,
    /// Optional single probe id shorthand (`probe = "unit"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<String>,
    /// Optional inline shell verification command (`cmd = "..."`) allowing
    /// standalone task/acceptance contracts in repos without `.riff/verify.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cmd: Option<String>,
    /// Additional inline commands preserved during monotonic overlay merges.
    #[serde(skip)]
    pub extra_cmds: Vec<String>,
    /// Optional timeout in seconds for inline `cmd` criteria (default 60s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl Criterion {
    /// Returns all unique probe IDs referenced by `probes` and singular `probe`.
    pub fn all_probes(&self) -> Vec<String> {
        let mut out = Vec::new();
        for p in &self.probes {
            let trimmed = p.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        if let Some(ref single) = self.probe {
            let trimmed = single.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    /// Returns all unique inline commands declared on this criterion (including
    /// any merged overlay commands).
    pub fn all_cmds(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        if let Some(ref c) = self.cmd {
            let trimmed = c.trim();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
        for extra in &self.extra_cmds {
            let trimmed = extra.trim();
            if !trimmed.is_empty() && !out.contains(&trimmed) {
                out.push(trimmed);
            }
        }
        out
    }
}

pub fn parse_contract(text: &str) -> Result<AcceptanceContract, String> {
    let contract: AcceptanceContract =
        toml::from_str(text).map_err(|e| format!("invalid `.riff/contract.toml`: {e}"))?;
    if contract.version != 1 {
        return Err(format!(
            "unsupported `.riff/contract.toml` version {} (expected 1)",
            contract.version
        ));
    }
    if contract.goal.trim().is_empty() {
        return Err("contract `goal` cannot be empty".into());
    }
    if let Some(ref base) = contract.base_ref {
        validate_git_ref(base)?;
    }
    for c in &contract.criteria {
        if c.id.trim().is_empty() {
            return Err("criterion `id` cannot be empty".into());
        }
        if let Some(ref p) = c.probe
            && p.trim().is_empty()
        {
            return Err(format!("criterion `{}` `probe` cannot be empty", c.id));
        }
        if let Some(ref cmd) = c.cmd
            && cmd.trim().is_empty()
        {
            return Err(format!("criterion `{}` `cmd` cannot be empty", c.id));
        }
        if matches!(c.timeout_secs, Some(0)) {
            return Err(format!("criterion `{}` `timeout_secs` must be >= 1", c.id));
        }
        if c.all_probes().is_empty() && c.cmd.is_none() {
            return Err(format!(
                "criterion `{}` must reference at least one probe id in `probes`/`probe` or declare an inline `cmd`",
                c.id
            ));
        }
    }
    Ok(contract)
}

/// Validates that every `probe` / `probes` ID referenced in `spec.criteria`
/// exists in `.riff/verify.toml`. Criteria that declare only inline `cmd`
/// require no `.riff/verify.toml`.
pub fn validate_contract_probe_refs(
    workspace_root: &Path,
    spec: &ContractSpec,
) -> Result<(), String> {
    let mut referenced: Vec<(&str, String)> = Vec::new();
    for c in &spec.criteria {
        for p in c.all_probes() {
            referenced.push((c.id.as_str(), p));
        }
    }
    if referenced.is_empty() {
        return Ok(());
    }

    ensure_no_symlink_components(workspace_root, Path::new(crate::harness::VERIFY_REL_PATH))?;
    let Some(resolved) = resolve_verify_toml(workspace_root) else {
        let (first_cid, first_probe) = &referenced[0];
        return Err(format!(
            "criterion `{first_cid}` references probe `{first_probe}`, but `.riff/verify.toml` does not exist; create `.riff/verify.toml` (`riff verify init`) or replace `probe`/`probes` with an inline `cmd = \"...\"` in `[[criteria]]`"
        ));
    };
    let bytes = read_resolved_file(workspace_root, crate::harness::VERIFY_REL_PATH, &resolved)
        .map_err(|e| {
            format!("cannot read `.riff/verify.toml` to validate criterion probes: {e}")
        })?;
    let raw = String::from_utf8(bytes)
        .map_err(|e| format!("`.riff/verify.toml` is not valid UTF-8: {e}"))?;
    let manifest = parse_manifest(&raw)?;
    let mut declared: BTreeSet<&str> = manifest.probes.iter().map(|p| p.id()).collect();
    if manifest.route_coverage.is_some() {
        declared.insert("route_coverage");
    }
    for (cid, probe_id) in referenced {
        if !declared.contains(probe_id.as_str()) {
            let available: Vec<&str> = declared.iter().copied().collect();
            return Err(format!(
                "criterion `{cid}` references unknown probe `{probe_id}` not declared in `.riff/verify.toml` (available probes: {})",
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            ));
        }
    }
    Ok(())
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractCheckReport {
    pub present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_source: Option<HarnessSource>,
    pub locked_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub task_overlay_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_locked_sha256: Option<String>,
    pub passed: bool,
    pub violations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_criteria: Vec<String>,
    pub weakening_findings: Vec<WeakeningFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hollow_test_findings: Vec<WeakeningFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn read_local_task_contract_optional(workspace_root: &Path) -> Result<Option<Vec<u8>>, String> {
    let path = ensure_no_symlink_components(workspace_root, Path::new(TASK_CONTRACT_REL_PATH))?;
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read `{TASK_CONTRACT_REL_PATH}`: {e}")),
    }
}

/// Loads, lock-verifies, parses, and monotonically merges the resolved baseline
/// `contract.toml` (Local > Vault > SiblingMain) with any local ephemeral
/// `.riff/task-contract.toml` overlay for `workspace_root`.
pub(crate) fn load_effective_contract_resolved(
    workspace_root: &Path,
) -> Result<(EffectiveContractState, Option<HarnessSource>), EffectiveContractError> {
    let mut violations = Vec::new();

    // 1. Baseline `contract.toml` (Local > Vault > SiblingMain)
    let mut baseline_present = false;
    let mut baseline_source: Option<HarnessSource> = None;
    let mut baseline_sha256: Option<String> = None;
    let mut baseline_human_locked = false;
    let mut baseline_retired_globs_approved = false;
    let mut baseline_spec: Option<ContractSpec> = None;

    let baseline_read: Result<Option<(Vec<u8>, HarnessSource)>, String> =
        match ensure_no_symlink_components(workspace_root, Path::new(CONTRACT_REL_PATH)) {
            Err(err) => Err(err),
            Ok(_) => match resolve_contract_toml(workspace_root) {
                None => Ok(None),
                Some(resolved) => read_resolved_file(workspace_root, CONTRACT_REL_PATH, &resolved)
                    .map(|bytes| Some((bytes, resolved.source))),
            },
        };

    match baseline_read {
        Err(err) => {
            baseline_present = true;
            violations.push(err);
        }
        Ok(resolved_pair) => {
            let (raw_bytes, src) = match resolved_pair {
                Some((bytes, src)) => (Some(bytes), Some(src)),
                None => (None, None),
            };
            baseline_source = src;
            match check_contract_lock(workspace_root, raw_bytes.as_deref()) {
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
                    } else if is_path_tracked_in_index_or_head(workspace_root, CONTRACT_REL_PATH)
                        && let Some(expected) = sibling_locked_contract_sha256(workspace_root)
                    {
                        baseline_present = true;
                        violations.push(
                            TrustError::TamperedContract {
                                locked: expected,
                                actual: "<deleted>".into(),
                            }
                            .to_string(),
                        );
                    }
                }
            }
        }
    }

    // 2. Ephemeral task overlay `.riff/task-contract.toml` (strictly local per-worktree)
    let mut task_overlay_present = false;
    let mut task_sha256: Option<String> = None;
    let mut task_locked = false;
    let mut task_spec: Option<ContractSpec> = None;

    match read_local_task_contract_optional(workspace_root) {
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

    Ok((
        EffectiveContractState {
            baseline_present,
            baseline_sha256,
            baseline_human_locked,
            baseline_retired_globs_approved,
            task_overlay_present,
            task_sha256,
            task_locked,
            effective,
        },
        baseline_source,
    ))
}

/// Default shared wall-clock budget for inline `[[criteria]].cmd` execution
/// inside bounded host hooks (`PreToolUse` 10s / `Stop` 15s / Pi 15s).
pub const HOOK_INLINE_CMD_BUDGET: Duration = Duration::from_millis(5_000);

/// Execution policy for inline `[[criteria]].cmd` checks during contract evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineCmdPolicy {
    /// Run every inline `cmd` up to its declared `timeout_secs` (default 60s,
    /// max 600s). Used by explicit `riff contract check` (CLI/MCP), `riff verify run`,
    /// and `GateStage::Ci`.
    Full,
    /// Enforce a shared wall-clock deadline across all inline `cmd` criteria.
    /// Any criterion that exceeds the remaining budget is reaped cleanly and
    /// recorded as unmet so delivery gates fail closed instead of timing out open.
    Budget(Duration),
    /// Do not execute shell commands (used by read-only `riff verify bundle`).
    /// Inline `cmd` criteria are recorded as unchecked/deferred.
    SkipReadOnly,
}

/// Evaluates `.riff/contract.toml` and any ephemeral `.riff/task-contract.toml`
/// overlay (when present or locked) against the workspace snapshot, unified
/// diff, and optional verification receipt.
///
/// Whenever `[[criteria]]` is non-empty, verified probe evidence is required
/// regardless of whether `.riff/verify.toml` currently exists on disk (preventing
/// deletion of `.riff/verify.toml` from bypassing locked acceptance criteria).
pub fn evaluate_contract(
    snapshot: &WorkspaceSnapshot,
    receipt: Option<&EvidenceReceipt>,
    require_probe_evidence: bool,
) -> ContractCheckReport {
    evaluate_contract_with_policy(
        snapshot,
        receipt,
        None,
        require_probe_evidence,
        InlineCmdPolicy::Full,
    )
}

pub fn evaluate_contract_with_receipt_error(
    snapshot: &WorkspaceSnapshot,
    receipt: Option<&EvidenceReceipt>,
    receipt_error: Option<&str>,
    require_probe_evidence: bool,
) -> ContractCheckReport {
    evaluate_contract_with_policy(
        snapshot,
        receipt,
        receipt_error,
        require_probe_evidence,
        InlineCmdPolicy::Full,
    )
}

pub fn evaluate_contract_with_policy(
    snapshot: &WorkspaceSnapshot,
    receipt: Option<&EvidenceReceipt>,
    receipt_error: Option<&str>,
    require_probe_evidence: bool,
    inline_cmd_policy: InlineCmdPolicy,
) -> ContractCheckReport {
    let (loaded, contract_source) = match load_effective_contract_resolved(&snapshot.root) {
        Ok(pair) => pair,
        Err(err) => {
            return ContractCheckReport {
                present: err.baseline_present || err.task_overlay_present,
                contract_source: resolve_contract_toml(&snapshot.root).map(|r| r.source),
                locked_sha256: err.baseline_sha256,
                task_overlay_present: err.task_overlay_present,
                task_locked_sha256: err.task_sha256,
                passed: false,
                violations: err.violations,
                unmet_criteria: Vec::new(),
                weakening_findings: Vec::new(),
                hollow_test_findings: Vec::new(),
                warnings: Vec::new(),
            };
        }
    };

    let Some(contract) = loaded.effective else {
        return ContractCheckReport {
            present: false,
            contract_source: None,
            locked_sha256: None,
            task_overlay_present: false,
            task_locked_sha256: None,
            passed: true,
            violations: Vec::new(),
            unmet_criteria: Vec::new(),
            weakening_findings: Vec::new(),
            hollow_test_findings: Vec::new(),
            warnings: Vec::new(),
        };
    };

    let contract_sha = loaded.baseline_sha256;
    let task_overlay_present = loaded.task_overlay_present;
    let task_locked_sha256 = loaded.task_sha256;
    let contract_label = if loaded.baseline_present {
        CONTRACT_REL_PATH
    } else {
        TASK_CONTRACT_REL_PATH
    };

    let base_ref = contract.base_ref.as_deref().unwrap_or("HEAD");
    let (changed_paths, diff_text) = match diff_against_base(&snapshot.root, base_ref) {
        Ok(pair) => pair,
        Err(e) => {
            return ContractCheckReport {
                present: true,
                contract_source,
                locked_sha256: contract_sha,
                task_overlay_present,
                task_locked_sha256,
                passed: false,
                violations: vec![format!("failed to compute diff against `{base_ref}`: {e}")],
                unmet_criteria: Vec::new(),
                weakening_findings: Vec::new(),
                hollow_test_findings: Vec::new(),
                warnings: Vec::new(),
            };
        }
    };

    let mut violations = Vec::new();
    let mut unmet_criteria = Vec::new();
    let mut warnings = Vec::new();

    // `retired_globs` MUST come from a human-locked baseline `.riff/contract.toml`
    // with explicit `--approve-retirement` authorization outside an agent session.
    // Never honor `retired_globs` from an unlocked or ordinarily-locked contract file.
    let authorized_retired_globs: &[String] = if !contract.boundaries.retired_globs.is_empty() {
        if loaded.baseline_human_locked && loaded.baseline_retired_globs_approved {
            contract.boundaries.retired_globs.as_slice()
        } else {
            violations.push(
                "`retired_globs` in `.riff/contract.toml` requires explicit human authorization via `riff contract lock --approve-retirement` outside an agent session"
                    .into(),
            );
            &[]
        }
    } else {
        &[]
    };

    for rel in &changed_paths {
        // `.riff/contract.toml` itself may reside in the working tree on initial creation;
        // lock integrity is enforced above. `.riff/task-contract.toml` is excluded from
        // workspace snapshots and skipped here defensively as well.
        if rel == CONTRACT_REL_PATH || rel == TASK_CONTRACT_REL_PATH {
            continue;
        }
        if contract
            .boundaries
            .forbidden_globs
            .iter()
            .any(|pat| glob_matches(pat, rel))
        {
            violations.push(format!(
                "changed path `{rel}` matches forbidden_globs in `{contract_label}`"
            ));
        }
        if let Some(failing_layer) = contract.boundaries.first_failing_allowed_layer(rel) {
            violations.push(format!(
                "changed path `{rel}` is outside allowed_globs {:?}",
                failing_layer
            ));
        }
        if !contract.boundaries.allow_test_modifications && is_test_path(rel) {
            violations.push(format!(
                "test file `{rel}` was modified, which is prohibited (`allow_test_modifications = false`)"
            ));
        }
    }

    let weakening = scan_diff_for_test_weakening_with_retired(&diff_text, authorized_retired_globs);
    for finding in &weakening {
        if finding.kind == "added_test_skip" && contract.boundaries.forbid_test_skips {
            violations.push(format!(
                "test weakening in `{}`: {}",
                finding.file, finding.detail
            ));
        }
        if finding.kind == "assertion_reduction" && contract.boundaries.forbid_assertion_reduction {
            violations.push(format!(
                "test assertion reduction in `{}`: {}",
                finding.file, finding.detail
            ));
        }
    }

    let mut hollow_diff = diff_text;
    append_untracked_test_diffs(&snapshot.root, &snapshot.untracked_paths, &mut hollow_diff);
    let hollow_tests = scan_diff_for_hollow_tests(&hollow_diff);
    for finding in &hollow_tests {
        let msg = format!("hollow test in `{}`: {}", finding.file, finding.detail);
        if contract.boundaries.forbid_hollow_tests {
            violations.push(msg);
        } else {
            warnings.push(format!("WARN: {msg}"));
        }
    }

    if require_probe_evidence && !contract.criteria.is_empty() {
        let has_probe_criteria = contract.criteria.iter().any(|c| !c.all_probes().is_empty());
        let has_cmd_criteria = contract.criteria.iter().any(|c| !c.all_cmds().is_empty());

        if has_probe_criteria {
            if let Some(err) = receipt_error {
                violations.push(err.to_string());
            } else {
                match receipt {
                    None => {
                        violations.push(
                            "no verified receipt `.riff/evidence/latest.json` found for contract criteria; run `riff verify`"
                                .into(),
                        );
                    }
                    Some(rec) => {
                        if rec.workspace_digest != snapshot.digest {
                            violations.push(format!(
                                "stale verification receipt: receipt digest `{}` != current workspace digest `{}`",
                                rec.workspace_digest, snapshot.digest
                            ));
                        }
                        for crit in &contract.criteria {
                            for probe_id in crit.all_probes() {
                                if !rec.probe_passed(&probe_id) {
                                    unmet_criteria.push(format!(
                                        "criterion `{}` ({}) requires passing probe `{probe_id}`",
                                        crit.id, crit.requirement
                                    ));
                                }
                            }
                        }
                        if rec.verdict != Verdict::Pass && unmet_criteria.is_empty() {
                            let has_probe_failure = rec.probes.is_empty()
                                || rec
                                    .probes
                                    .iter()
                                    .any(|p| !p.skipped && (!p.passed || p.blocked));
                            let msg = format!(
                                "latest verification verdict is `{}` (must be `PASS`)",
                                rec.verdict.as_str()
                            );
                            if has_probe_failure {
                                unmet_criteria.push(msg);
                            } else if violations.is_empty() {
                                violations.push(msg);
                            }
                        }
                    }
                }
            }
        }

        if has_cmd_criteria {
            match inline_cmd_policy {
                InlineCmdPolicy::SkipReadOnly => {
                    for crit in &contract.criteria {
                        if !crit.all_cmds().is_empty() {
                            unmet_criteria.push(format!(
                                "criterion `{}` ({}) inline cmd not executed in read-only bundle; run 'riff contract check'",
                                crit.id, crit.requirement
                            ));
                        }
                    }
                }
                InlineCmdPolicy::Full | InlineCmdPolicy::Budget(_) => {
                    let locked_for_exec = (!loaded.baseline_present
                        || loaded.baseline_human_locked)
                        && (!task_overlay_present || loaded.task_locked);
                    if !locked_for_exec {
                        violations.push(
                            "inline `cmd` criteria require locking the contract first (`riff contract task-lock` or `riff contract lock`)"
                                .into(),
                        );
                    } else {
                        let budget = match inline_cmd_policy {
                            InlineCmdPolicy::Full => None,
                            InlineCmdPolicy::Budget(limit) => Some(limit),
                            InlineCmdPolicy::SkipReadOnly => unreachable!(),
                        };
                        evaluate_inline_cmd_criteria(
                            &snapshot.root,
                            &contract.criteria,
                            budget,
                            &mut unmet_criteria,
                        );
                    }
                }
            }
        }
    }

    ContractCheckReport {
        present: true,
        contract_source,
        locked_sha256: contract_sha,
        task_overlay_present,
        task_locked_sha256,
        passed: violations.is_empty() && unmet_criteria.is_empty(),
        violations,
        unmet_criteria,
        weakening_findings: weakening,
        hollow_test_findings: hollow_tests,
        warnings,
    }
}

struct TempScratchGuard(PathBuf);

impl Drop for TempScratchGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn evaluate_inline_cmd_criteria(
    workspace_root: &Path,
    criteria: &[Criterion],
    budget: Option<Duration>,
    unmet_criteria: &mut Vec<String>,
) {
    let deadline = budget.map(|limit| Instant::now() + limit);
    let tmp_dir = std::env::temp_dir().join(format!(
        "riff-contract-cmd-{}",
        uuid::Uuid::new_v4().simple()
    ));
    if riff_core::home::ensure_private_dir(&tmp_dir).is_err() {
        unmet_criteria.push("failed to allocate temp scratch dir for inline criterion cmd".into());
        return;
    }
    let _guard = TempScratchGuard(tmp_dir.clone());
    let envs = BTreeMap::new();

    for crit in criteria {
        let cmds = crit.all_cmds();
        if cmds.is_empty() {
            continue;
        }
        let declared_timeout = Duration::from_secs(crit.timeout_secs.unwrap_or(60).clamp(1, 600));
        for (idx, cmd) in cmds.iter().enumerate() {
            let (effective_timeout, budget_constrained) = match deadline {
                Some(dl) => {
                    let remaining = dl.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        unmet_criteria.push(format!(
                            "criterion `{}` ({}) inline cmd `{cmd}` exceeded hook budget; run 'riff contract check'",
                            crit.id, crit.requirement
                        ));
                        continue;
                    }
                    if remaining <= declared_timeout {
                        (remaining, true)
                    } else {
                        (declared_timeout, false)
                    }
                }
                None => (declared_timeout, false),
            };
            let label = format!("crit-{}-{idx}", crit.id);
            match run_command_bounded(
                cmd,
                workspace_root,
                &envs,
                &tmp_dir,
                &label,
                effective_timeout,
            ) {
                Ok(out) if !out.timed_out && out.exit_code == Some(0) => {}
                Ok(out) if out.timed_out => {
                    if budget_constrained {
                        unmet_criteria.push(format!(
                            "criterion `{}` ({}) inline cmd `{cmd}` exceeded hook budget; run 'riff contract check'",
                            crit.id, crit.requirement
                        ));
                    } else {
                        unmet_criteria.push(format!(
                            "criterion `{}` ({}) inline cmd `{cmd}` timed out after {}s",
                            crit.id,
                            crit.requirement,
                            declared_timeout.as_secs()
                        ));
                    }
                }
                Ok(out) => {
                    let code = out.exit_code.unwrap_or(-1);
                    let raw = if !out.stderr.trim().is_empty() {
                        &out.stderr
                    } else {
                        &out.stdout
                    };
                    let snippet: String = strip_ansi(raw)
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("")
                        .trim()
                        .chars()
                        .take(140)
                        .collect();
                    let detail = if snippet.is_empty() {
                        format!("exit {code}")
                    } else {
                        format!("exit {code}: {snippet}")
                    };
                    unmet_criteria.push(format!(
                        "criterion `{}` ({}) inline cmd `{cmd}` failed ({detail})",
                        crit.id, crit.requirement
                    ));
                }
                Err(e) => {
                    unmet_criteria.push(format!(
                        "criterion `{}` ({}) inline cmd `{cmd}` could not run: {e}",
                        crit.id, crit.requirement
                    ));
                }
            }
        }
    }
}

fn append_untracked_test_diffs(root: &Path, untracked_paths: &[String], diff_text: &mut String) {
    const MAX_FILE_BYTES: u64 = 256 * 1024;
    let mut budget: usize = 512 * 1024;
    for rel in untracked_paths {
        if budget == 0 || !is_test_path(rel) {
            continue;
        }
        let Ok(full) = ensure_no_symlink_components(root, Path::new(rel)) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        budget = budget.saturating_sub(text.len());
        let line_count = text.lines().count();
        if !diff_text.is_empty() && !diff_text.ends_with('\n') {
            diff_text.push('\n');
        }
        diff_text.push_str(&format!(
            "--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_count} @@\n"
        ));
        for line in text.lines() {
            diff_text.push('+');
            diff_text.push_str(line);
            diff_text.push('\n');
        }
    }
}

/// Checks whether a present or locked `.riff/contract.toml` (and any
/// `.riff/task-contract.toml` overlay) permits the `trivial_docs` fast-path
/// for `snapshot`.
///
/// Requires lock integrity for both baseline and task contracts, valid syntax,
/// `docs_fast_path` enabled on the effective merged contract (default `true`),
/// every changed path against `base_ref` to be `RiskTier::TrivialDocs` (none
/// under `.riff/**`), and zero boundary rule violations (`forbidden_globs`,
/// `allowed_globs` + merged layers, `allow_test_modifications`).
pub fn contract_allows_trivial_docs_fast_path(snapshot: &WorkspaceSnapshot) -> bool {
    let Ok((loaded, _)) = load_effective_contract_resolved(&snapshot.root) else {
        return false;
    };
    let Some(contract) = loaded.effective else {
        return true;
    };
    if !contract.boundaries.docs_fast_path_enabled() {
        return false;
    }

    let base_ref = contract.base_ref.as_deref().unwrap_or("HEAD");
    let Ok((diff_paths, _)) = diff_against_base(&snapshot.root, base_ref) else {
        return false;
    };

    let mut combined: BTreeSet<String> = snapshot.changed_paths.iter().cloned().collect();
    combined.extend(diff_paths);
    if combined.is_empty() {
        return false;
    }

    let effective_paths: Vec<String> = combined.into_iter().collect();
    if effective_paths
        .iter()
        .any(|p| p == ".riff" || p.starts_with(".riff/"))
    {
        return false;
    }
    if classify_risk_tier_deterministic(&effective_paths) != RiskTier::TrivialDocs {
        return false;
    }

    for rel in &effective_paths {
        if contract
            .boundaries
            .forbidden_globs
            .iter()
            .any(|pat| glob_matches(pat, rel))
        {
            return false;
        }
        if !contract.boundaries.is_path_allowed(rel) {
            return false;
        }
        if !contract.boundaries.allow_test_modifications && is_test_path(rel) {
            return false;
        }
    }

    true
}

pub fn starter_contract(goal: &str) -> String {
    format!(
        r#"version = 1
goal = {goal:?}
base_ref = "HEAD"

[boundaries]
allowed_globs = []
forbidden_globs = [".github/**"]
allow_test_modifications = true
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "C1"
requirement = {goal:?}
probes = ["smoke"]
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::process::Command;

    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use riff_core::workspace::compute_digest;

    use crate::evidence::ProbeReceipt;
    use crate::overlay::task_contract_path;
    use crate::trust::{lock_contract_toml, lock_task_contract};

    fn init_git_repo(dir: &Path) {
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    fn git_commit_all(dir: &Path, msg: &str) {
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", msg])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    fn make_receipt(digest: &str, verdict: Verdict, probes: Vec<ProbeReceipt>) -> EvidenceReceipt {
        EvidenceReceipt {
            schema_version: 1,
            run_id: "run-1".into(),
            timestamp_utc: "2026-12-19T00:00:00Z".into(),
            timestamp_unix: 1,
            workspace_root: "/tmp/ws".into(),
            git_head: None,
            git_tree: None,
            workspace_digest: digest.into(),
            harness_sha256: "h1".into(),
            contract_sha256: None,
            risk_tier: RiskTier::StandardCode,
            verdict,
            incremental: true,
            tier: None,
            external_target: false,
            target_url_hint: None,
            skipped_services: Vec::new(),
            duration_ms: 10,
            probes,
            service_logs_tail: BTreeMap::new(),
            weakening_findings: Vec::new(),
            contract_violations: Vec::new(),
            unmet_criteria: Vec::new(),
        }
    }

    fn probe(id: &str, passed: bool, blocked: bool, skipped: bool) -> ProbeReceipt {
        ProbeReceipt {
            id: id.into(),
            kind: "command".into(),
            passed,
            blocked,
            skipped,
            skip_reason: skipped.then(|| "unaffected by changed paths".into()),
            duration_ms: 1,
            summary: "ok".into(),
            stderr_excerpt: None,
            artifacts: Vec::new(),
            remediation: None,
            max_duration_ms: None,
            latency_budget_exceeded: false,
        }
    }

    #[test]
    fn evaluate_contract_merges_task_overlay_monotonically_and_detects_lock_tamper() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-overlay-eval");
        let ws = scratch_dir("contract-overlay-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src/auth")).unwrap();
        std::fs::create_dir_all(ws.join("src/util")).unwrap();
        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/auth/mod.rs"), "pub fn login() {}\n").unwrap();
        std::fs::write(ws.join("src/util/mod.rs"), "pub fn helper() {}\n").unwrap();
        std::fs::write(ws.join("docs/guide.md"), "# Guide\n").unwrap();
        std::fs::write(
            contract_toml_path(&ws),
            r#"
version = 1
goal = "Baseline"

[boundaries]
allowed_globs = ["src/**", "docs/**"]
forbidden_globs = [".github/**"]
docs_fast_path = true

[[criteria]]
id = "C1"
requirement = "Core unit tests"
probes = ["unit"]
"#,
        )
        .unwrap();
        git_commit_all(&ws, "init");

        // Add ephemeral task contract tightening allowed_globs to `src/auth/**`,
        // disabling docs_fast_path, and extending C1 with `auth-e2e`.
        let task_toml = r#"
version = 1
goal = "Tighten to auth only"

[boundaries]
allowed_globs = ["src/auth/**"]
docs_fast_path = false

[[criteria]]
id = "C1"
requirement = "Auth e2e"
probes = ["auth-e2e"]
"#;
        std::fs::write(task_contract_path(&ws), task_toml).unwrap();
        lock_task_contract(&ws, task_toml.as_bytes()).unwrap();

        // Editing `src/util/mod.rs` matches baseline `src/**` but violates task `src/auth/**`!
        std::fs::write(
            ws.join("src/util/mod.rs"),
            "pub fn helper() { let _ = 1; }\n",
        )
        .unwrap();
        let snap_util = compute_digest(&ws).unwrap();
        let full_pass = make_receipt(
            &snap_util.digest,
            Verdict::Pass,
            vec![
                probe("unit", true, false, false),
                probe("auth-e2e", true, false, false),
            ],
        );
        let report_util = evaluate_contract(&snap_util, Some(&full_pass), true);
        assert!(!report_util.passed);
        assert!(report_util.task_overlay_present);
        assert!(
            report_util
                .violations
                .iter()
                .any(|v| v.contains("src/util/mod.rs") && v.contains("outside allowed_globs")),
            "{:?}",
            report_util.violations
        );

        // Revert util edit, edit `src/auth/mod.rs` instead.
        std::fs::write(ws.join("src/util/mod.rs"), "pub fn helper() {}\n").unwrap();
        std::fs::write(
            ws.join("src/auth/mod.rs"),
            "pub fn login() { let _ = 2; }\n",
        )
        .unwrap();
        let snap_auth = compute_digest(&ws).unwrap();

        // Missing merged task probe `auth-e2e` must fail even when baseline `unit` passed!
        let only_unit = make_receipt(
            &snap_auth.digest,
            Verdict::Pass,
            vec![probe("unit", true, false, false)],
        );
        let report_missing_probe = evaluate_contract(&snap_auth, Some(&only_unit), true);
        assert!(!report_missing_probe.passed);
        assert!(
            report_missing_probe.violations.is_empty(),
            "{:?}",
            report_missing_probe.violations
        );
        assert!(
            report_missing_probe
                .unmet_criteria
                .iter()
                .any(|v| v.contains("auth-e2e")),
            "{:?}",
            report_missing_probe.unmet_criteria
        );

        // Both probes passing satisfies merged C1!
        let both_ok = make_receipt(
            &snap_auth.digest,
            Verdict::Pass,
            vec![
                probe("unit", true, false, false),
                probe("auth-e2e", true, false, false),
            ],
        );
        let report_ok = evaluate_contract(&snap_auth, Some(&both_ok), true);
        assert!(report_ok.passed, "{:?}", report_ok.violations);

        // Tampering with locked `.riff/task-contract.toml` fails immediately!
        std::fs::write(
            task_contract_path(&ws),
            "version = 1\ngoal = \"weakened\"\n",
        )
        .unwrap();
        let report_tampered = evaluate_contract(&snap_auth, Some(&both_ok), true);
        assert!(!report_tampered.passed);
        assert!(
            report_tampered
                .violations
                .iter()
                .any(|v| v.contains("task-contract.toml") && v.contains("modified")),
            "{:?}",
            report_tampered.violations
        );

        // Clearing task contract safely removes file & unlocks ledger; baseline resumes cleanly.
        assert!(clear_task_contract(&ws).unwrap());
        let report_after_clear = evaluate_contract(&snap_auth, Some(&only_unit), true);
        assert!(
            report_after_clear.passed,
            "{:?}",
            report_after_clear.violations
        );
        assert!(!report_after_clear.task_overlay_present);
    }

    #[test]
    fn task_overlay_disabling_docs_fast_path_blocks_trivial_docs_bypass() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-overlay-docs");
        let ws = scratch_dir("contract-overlay-docs-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("docs/readme.md"), "v1\n").unwrap();
        std::fs::write(
            contract_toml_path(&ws),
            "version = 1\ngoal = \"base\"\n[boundaries]\ndocs_fast_path = true\n",
        )
        .unwrap();
        git_commit_all(&ws, "init");

        std::fs::write(ws.join("docs/readme.md"), "v2\n").unwrap();
        let snap = compute_digest(&ws).unwrap();
        assert!(contract_allows_trivial_docs_fast_path(&snap));

        std::fs::write(
            task_contract_path(&ws),
            "version = 1\ngoal = \"strict\"\n[boundaries]\ndocs_fast_path = false\n",
        )
        .unwrap();
        assert!(
            !contract_allows_trivial_docs_fast_path(&snap),
            "task contract with docs_fast_path = false must disable trivial_docs fast-path"
        );
    }

    #[test]
    fn evaluate_contract_respects_skipped_unaffected_while_failing_on_failed_or_blocked() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-skipped-probe");
        let ws = scratch_dir("contract-skipped-probe-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(
            contract_toml_path(&ws),
            r#"
version = 1
goal = "Verify incremental receipts"

[[criteria]]
id = "C1"
requirement = "All baseline checks"
probes = ["unit", "frontend-lint"]
"#,
        )
        .unwrap();
        git_commit_all(&ws, "init");

        std::fs::write(ws.join("src/a.rs"), "pub fn a() { let _ = 1; }\n").unwrap();
        let snap = compute_digest(&ws).unwrap();

        // 1. Legitimately skipped unaffected probe (`skipped=true, passed=true, blocked=false`) satisfies C1.
        let skipped_ok = make_receipt(
            &snap.digest,
            Verdict::Pass,
            vec![
                probe("unit", true, false, false),
                probe("frontend-lint", true, false, true),
            ],
        );
        let r_ok = evaluate_contract(&snap, Some(&skipped_ok), true);
        assert!(
            r_ok.passed,
            "violations={:?} unmet={:?}",
            r_ok.violations, r_ok.unmet_criteria
        );

        // 2. Failed probe MUST still fail contract evaluation via `unmet_criteria` (not `violations`).
        let failed_rec = make_receipt(
            &snap.digest,
            Verdict::Fail,
            vec![
                probe("unit", true, false, false),
                probe("frontend-lint", false, false, false),
            ],
        );
        let r_fail = evaluate_contract(&snap, Some(&failed_rec), true);
        assert!(!r_fail.passed);
        assert!(r_fail.violations.is_empty(), "{:?}", r_fail.violations);
        assert!(
            r_fail
                .unmet_criteria
                .iter()
                .any(|v| v.contains("frontend-lint")),
            "{:?}",
            r_fail.unmet_criteria
        );

        // 3. Blocked probe MUST fail contract evaluation via `unmet_criteria` even if `passed` were erroneously true.
        let blocked_rec = make_receipt(
            &snap.digest,
            Verdict::Pass,
            vec![
                probe("unit", true, false, false),
                probe("frontend-lint", true, true, false),
            ],
        );
        let r_blocked = evaluate_contract(&snap, Some(&blocked_rec), true);
        assert!(!r_blocked.passed);
        assert!(
            r_blocked.violations.is_empty(),
            "{:?}",
            r_blocked.violations
        );
        assert!(
            r_blocked
                .unmet_criteria
                .iter()
                .any(|v| v.contains("frontend-lint")),
            "{:?}",
            r_blocked.unmet_criteria
        );
    }

    #[test]
    fn task_only_contract_and_deleted_locked_task_contract_are_enforced() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-task-only");
        let ws = scratch_dir("contract-task-only-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(ws.join("docs/x.md"), "hi\n").unwrap();
        git_commit_all(&ws, "init");

        // No `.riff/contract.toml`, only `.riff/task-contract.toml` locked in ledger
        let task = r#"
version = 1
goal = "Task-only scope"

[boundaries]
allowed_globs = ["src/**"]
forbidden_globs = ["docs/**"]

[[criteria]]
id = "T1"
requirement = "Task probe passes"
probes = ["task-check"]
"#;
        std::fs::write(task_contract_path(&ws), task).unwrap();
        lock_task_contract(&ws, task.as_bytes()).unwrap();

        std::fs::write(ws.join("docs/x.md"), "edited\n").unwrap();
        let snap = compute_digest(&ws).unwrap();
        let rec = make_receipt(
            &snap.digest,
            Verdict::Pass,
            vec![probe("task-check", true, false, false)],
        );
        let report = evaluate_contract(&snap, Some(&rec), true);
        assert!(!report.passed);
        assert!(report.present);
        assert!(report.task_overlay_present);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("docs/x.md") && v.contains("forbidden_globs")),
            "{:?}",
            report.violations
        );

        // Manually deleting locked `.riff/task-contract.toml` without `clear_task_contract`
        // must fail contract evaluation and block trivial_docs fast-path!
        std::fs::remove_file(task_contract_path(&ws)).unwrap();
        let report_deleted = evaluate_contract(&snap, Some(&rec), true);
        assert!(!report_deleted.passed);
        assert!(
            report_deleted
                .violations
                .iter()
                .any(|v| v.contains("<deleted>")),
            "{:?}",
            report_deleted.violations
        );
        assert!(!contract_allows_trivial_docs_fast_path(&snap));

        // Clearing unlocks cleanly
        assert!(!clear_task_contract(&ws).unwrap());
        let report_clean = evaluate_contract(&snap, Some(&rec), true);
        assert!(report_clean.passed);
        assert!(!report_clean.present);
    }

    #[test]
    fn task_overlay_cannot_weaken_baseline_allowed_globs_or_test_protections() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-no-weaken");
        let ws = scratch_dir("contract-no-weaken-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(
            ws.join("tests/test_a.py"),
            "def test_ok():\n    assert 1 == 1\n",
        )
        .unwrap();
        std::fs::write(
            contract_toml_path(&ws),
            r#"
version = 1
goal = "Strict baseline"

[boundaries]
allowed_globs = ["src/**"]
allow_test_modifications = false
forbid_test_skips = true
"#,
        )
        .unwrap();
        git_commit_all(&ws, "init");

        // Task contract tries to loosen everything
        std::fs::write(
            task_contract_path(&ws),
            r#"
version = 1
goal = "Loosen attempt"

[boundaries]
allowed_globs = ["**"]
allow_test_modifications = true
forbid_test_skips = false
"#,
        )
        .unwrap();

        std::fs::write(
            ws.join("tests/test_a.py"),
            "@pytest.mark.skip(reason='bypass')\ndef test_ok():\n    assert 1 == 1\n",
        )
        .unwrap();
        let snap = compute_digest(&ws).unwrap();
        let report = evaluate_contract(&snap, None, false);
        assert!(!report.passed);
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("outside allowed_globs")),
            "{:?}",
            report.violations
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("allow_test_modifications = false")),
            "{:?}",
            report.violations
        );
        assert!(
            report
                .violations
                .iter()
                .any(|v| v.contains("test weakening")),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn evaluate_contract_separates_probe_unmet_criteria_from_integrity_violations() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-split-unmet");
        let ws = scratch_dir("contract-split-unmet-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() -> i32 { 1 }\n").unwrap();
        std::fs::write(
            ws.join("tests/test_lib.py"),
            "def test_ok():\n    assert 1 == 1\n",
        )
        .unwrap();

        let contract_toml = r#"
version = 1
goal = "Separate probe failures from integrity violations"

[boundaries]
allowed_globs = ["**"]
forbidden_globs = ["secrets/**"]
forbid_test_skips = true

[[criteria]]
id = "C1"
requirement = "Unit tests pass"
probes = ["unit-tests"]
"#;
        std::fs::write(contract_toml_path(&ws), contract_toml).unwrap();
        git_commit_all(&ws, "init");

        // (a) Failing probe with valid `allowed_globs = ["**"]` -> unmet_criteria only, violations empty, passed == false.
        std::fs::write(ws.join("src/lib.rs"), "pub fn f() -> i32 { 2 }\n").unwrap();
        let snap = compute_digest(&ws).unwrap();
        let failed_probe_rec = make_receipt(
            &snap.digest,
            Verdict::Fail,
            vec![probe("unit-tests", false, false, false)],
        );
        let r_probe_fail = evaluate_contract(&snap, Some(&failed_probe_rec), true);
        assert!(!r_probe_fail.passed);
        assert!(
            r_probe_fail.violations.is_empty(),
            "probe failure must not populate violations: {:?}",
            r_probe_fail.violations
        );
        assert_eq!(r_probe_fail.unmet_criteria.len(), 1);
        assert!(
            r_probe_fail.unmet_criteria[0].contains("criterion `C1`")
                && r_probe_fail.unmet_criteria[0].contains("requires passing probe `unit-tests`"),
            "{:?}",
            r_probe_fail.unmet_criteria
        );

        // Non-criterion probe failing (`lint` fails while `unit-tests` passes) -> still fails via unmet_criteria, not violations.
        let non_crit_fail = make_receipt(
            &snap.digest,
            Verdict::Fail,
            vec![
                probe("unit-tests", true, false, false),
                probe("lint", false, false, false),
            ],
        );
        let r_non_crit = evaluate_contract(&snap, Some(&non_crit_fail), true);
        assert!(!r_non_crit.passed);
        assert!(
            r_non_crit.violations.is_empty(),
            "{:?}",
            r_non_crit.violations
        );
        assert!(
            r_non_crit
                .unmet_criteria
                .iter()
                .any(|m| m.contains("latest verification verdict is `FAIL`")),
            "{:?}",
            r_non_crit.unmet_criteria
        );

        // (b) Missing receipt -> genuine violation in `violations`, `passed == false`.
        let r_missing = evaluate_contract(&snap, None, true);
        assert!(!r_missing.passed);
        assert!(r_missing.unmet_criteria.is_empty());
        assert!(
            r_missing
                .violations
                .iter()
                .any(|v| v.contains("no verified receipt")),
            "{:?}",
            r_missing.violations
        );

        // Stale receipt -> genuine violation in `violations`, `passed == false`.
        let stale_rec = make_receipt(
            "ws-sha256:stale",
            Verdict::Pass,
            vec![probe("unit-tests", true, false, false)],
        );
        let r_stale = evaluate_contract(&snap, Some(&stale_rec), true);
        assert!(!r_stale.passed);
        assert!(r_stale.unmet_criteria.is_empty());
        assert!(
            r_stale
                .violations
                .iter()
                .any(|v| v.contains("stale verification receipt")),
            "{:?}",
            r_stale.violations
        );

        // Out-of-scope edit (`forbidden_globs`) + test weakening -> `violations`, while failing probe goes to `unmet_criteria`.
        std::fs::create_dir_all(ws.join("secrets")).unwrap();
        std::fs::write(ws.join("secrets/prod.key"), "top-secret\n").unwrap();
        std::fs::write(
            ws.join("tests/test_lib.py"),
            "@pytest.mark.skip(reason='skip')\ndef test_ok():\n    assert 1 == 1\n",
        )
        .unwrap();
        let snap_breach = compute_digest(&ws).unwrap();
        let passing_rec = make_receipt(
            &snap_breach.digest,
            Verdict::Pass,
            vec![probe("unit-tests", true, false, false)],
        );
        let r_breach = evaluate_contract(&snap_breach, Some(&passing_rec), true);
        assert!(!r_breach.passed);
        assert!(r_breach.unmet_criteria.is_empty());
        assert!(
            r_breach
                .violations
                .iter()
                .any(|v| v.contains("secrets/prod.key") && v.contains("forbidden_globs")),
            "{:?}",
            r_breach.violations
        );
        assert!(
            r_breach
                .violations
                .iter()
                .any(|v| v.contains("test weakening")),
            "{:?}",
            r_breach.violations
        );

        // Combined breach + failing probe populates BOTH fields separately.
        let both_fail_rec = make_receipt(
            &snap_breach.digest,
            Verdict::Fail,
            vec![probe("unit-tests", false, false, false)],
        );
        let r_both = evaluate_contract(&snap_breach, Some(&both_fail_rec), true);
        assert!(!r_both.passed);
        assert!(!r_both.violations.is_empty());
        assert_eq!(r_both.unmet_criteria.len(), 1);

        // Bad TOML -> `violations`, `passed == false`.
        std::fs::write(contract_toml_path(&ws), "version = [bad toml").unwrap();
        let r_bad_toml = evaluate_contract(&snap_breach, Some(&passing_rec), true);
        assert!(!r_bad_toml.passed);
        assert!(r_bad_toml.unmet_criteria.is_empty());
        assert!(
            r_bad_toml
                .violations
                .iter()
                .any(|v| v.contains("invalid `.riff/contract.toml`")),
            "{:?}",
            r_bad_toml.violations
        );

        // Locked contract hash mismatch -> `violations`, `passed == false`.
        std::fs::write(contract_toml_path(&ws), contract_toml).unwrap();
        lock_contract_toml(&ws, contract_toml.as_bytes()).unwrap();
        std::fs::write(
            contract_toml_path(&ws),
            "version = 1\ngoal = \"tampered\"\n",
        )
        .unwrap();
        let r_tamper = evaluate_contract(&snap_breach, Some(&passing_rec), true);
        assert!(!r_tamper.passed);
        assert!(r_tamper.unmet_criteria.is_empty());
        assert!(
            r_tamper
                .violations
                .iter()
                .any(|v| v.contains("modified") || v.contains("tamper") || v.contains("locked")),
            "{:?}",
            r_tamper.violations
        );
    }

    #[test]
    fn retired_globs_waiver_requires_human_locked_baseline_and_hard_rejects_task_overlay() {
        use crate::trust::{AGENT_SESSION_ENV_VARS, lock_contract_toml_with_retirement_approval};
        use riff_core::test_env::EnvVarGuard;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-retired-globs");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|name| EnvVarGuard::unset(name))
            .collect();
        let ws = scratch_dir("contract-retired-globs-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("tests/legacy")).unwrap();
        std::fs::create_dir_all(ws.join("tests/core")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(
            ws.join("tests/legacy/test_old.py"),
            "def test_old():\n    assert 1 == 1\n    assert 2 == 2\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("tests/core/test_keep.py"),
            "def test_keep():\n    assert 10 == 10\n    assert 20 == 20\n",
        )
        .unwrap();
        let baseline_with_retired = r#"
version = 1
goal = "Retire legacy module"

[boundaries]
forbid_test_skips = true
forbid_assertion_reduction = true
retired_globs = ["tests/legacy/**"]
"#;
        std::fs::write(contract_toml_path(&ws), baseline_with_retired).unwrap();
        git_commit_all(&ws, "init");

        // Delete the retired legacy test file.
        std::fs::remove_file(ws.join("tests/legacy/test_old.py")).unwrap();
        let snap = compute_digest(&ws).unwrap();

        // 1. Unlocked baseline `.riff/contract.toml` with `retired_globs` MUST NOT waive!
        let r_unlocked = evaluate_contract(&snap, None, false);
        assert!(!r_unlocked.passed);
        assert!(
            r_unlocked
                .violations
                .iter()
                .any(|v| v.contains("--approve-retirement")),
            "{:?}",
            r_unlocked.violations
        );
        assert!(
            r_unlocked
                .violations
                .iter()
                .any(|v| v.contains("assertion reduction")),
            "{:?}",
            r_unlocked.violations
        );

        // 2. Ordinary `riff contract lock` (callable by agents) MUST NOT grant `retired_globs` waiver!
        lock_contract_toml(&ws, baseline_with_retired.as_bytes()).unwrap();
        let r_ordinary_lock = evaluate_contract(&snap, None, false);
        assert!(!r_ordinary_lock.passed);
        assert!(
            r_ordinary_lock
                .violations
                .iter()
                .any(|v| v.contains("--approve-retirement")),
            "{:?}",
            r_ordinary_lock.violations
        );
        assert!(
            r_ordinary_lock
                .violations
                .iter()
                .any(|v| v.contains("assertion reduction")),
            "{:?}",
            r_ordinary_lock.violations
        );

        // 2b. `--approve-retirement` fails closed inside an agent session.
        {
            let _agent = EnvVarGuard::set("CODEX_SESSION_ID", "sess-agent-1");
            assert!(
                lock_contract_toml_with_retirement_approval(&ws, baseline_with_retired.as_bytes())
                    .is_err()
            );
        }

        // 2c. Explicit human-only `--approve-retirement` outside any agent session DOES exempt deleted `tests/legacy/**`!
        lock_contract_toml_with_retirement_approval(&ws, baseline_with_retired.as_bytes()).unwrap();
        let r_locked = evaluate_contract(&snap, None, false);
        assert!(r_locked.passed, "{:?}", r_locked.violations);
        assert!(r_locked.weakening_findings.is_empty());

        // 2d. Editing a still-existing retired file to remove assertions (NOT deleting it) MUST remain flagged!
        std::fs::write(
            ws.join("tests/legacy/test_old.py"),
            "def test_old():\n    pass\n",
        )
        .unwrap();
        let snap_existing_retired = compute_digest(&ws).unwrap();
        let r_existing_retired = evaluate_contract(&snap_existing_retired, None, false);
        assert!(!r_existing_retired.passed);
        assert!(
            r_existing_retired.violations.iter().any(
                |v| v.contains("tests/legacy/test_old.py") && v.contains("assertion reduction")
            ),
            "{:?}",
            r_existing_retired.violations
        );
        std::fs::remove_file(ws.join("tests/legacy/test_old.py")).unwrap();

        // 3. Non-retired test file (`tests/core/test_keep.py`) STILL enforces `forbid_assertion_reduction`!
        std::fs::write(
            ws.join("tests/core/test_keep.py"),
            "def test_keep():\n    pass\n",
        )
        .unwrap();
        let snap_core_drop = compute_digest(&ws).unwrap();
        let r_core_drop = evaluate_contract(&snap_core_drop, None, false);
        assert!(!r_core_drop.passed);
        assert!(
            r_core_drop
                .violations
                .iter()
                .any(|v| v.contains("tests/core/test_keep.py") && v.contains("assertion reduction")),
            "{:?}",
            r_core_drop.violations
        );

        // Restore `tests/core/test_keep.py`.
        std::fs::write(
            ws.join("tests/core/test_keep.py"),
            "def test_keep():\n    assert 10 == 10\n    assert 20 == 20\n",
        )
        .unwrap();

        // 4. Agent attempting to self-waive via `.riff/task-contract.toml` is HARD-REJECTED!
        let bad_task = r#"
version = 1
goal = "Agent tries to self-waive tests"

[boundaries]
retired_globs = ["tests/core/**"]
"#;
        std::fs::write(task_contract_path(&ws), bad_task).unwrap();
        let snap_task = compute_digest(&ws).unwrap();
        let r_task = evaluate_contract(&snap_task, None, false);
        assert!(!r_task.passed);
        assert!(
            r_task
                .violations
                .iter()
                .any(|v| v.contains("retired_globs") && v.contains("task-contract.toml")),
            "{:?}",
            r_task.violations
        );
    }

    #[test]
    fn tier_fast_skipped_full_probe_never_satisfies_contract_criteria() {
        use crate::harness::ProbeTier;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-tier-fast-skip");
        let ws = scratch_dir("contract-tier-fast-skip-ws");
        init_git_repo(&ws);
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("app.txt"), "v1\n").unwrap();
        let contract = r#"
version = 1
goal = "Require full e2e and route coverage"

[[criteria]]
id = "C1"
requirement = "Full e2e and route coverage must pass"
probes = ["fast-unit", "full-e2e", "route_coverage"]
"#;
        std::fs::write(contract_toml_path(&ws), contract).unwrap();
        git_commit_all(&ws, "init");
        lock_contract_toml(&ws, contract.as_bytes()).unwrap();

        let snap = compute_digest(&ws).unwrap();
        let mut fast_rec = make_receipt(
            &snap.digest,
            Verdict::Pass,
            vec![
                probe("fast-unit", true, false, false),
                probe("full-e2e", false, false, true),
                probe("route_coverage", false, false, true),
            ],
        );
        fast_rec.tier = Some(ProbeTier::Fast);
        fast_rec.incremental = true;

        let report = evaluate_contract(&snap, Some(&fast_rec), true);
        assert!(!report.passed);
        assert!(
            report.unmet_criteria.iter().any(|m| m.contains("full-e2e")),
            "{:?}",
            report.unmet_criteria
        );
        assert!(
            report
                .unmet_criteria
                .iter()
                .any(|m| m.contains("route_coverage")),
            "{:?}",
            report.unmet_criteria
        );
    }

    #[test]
    fn hollow_tests_warn_by_default_and_block_when_forbid_hollow_tests_enabled_including_overlay() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-hollow-tests");
        let ws = scratch_dir("contract-hollow-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("tests")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(
            contract_toml_path(&ws),
            "version = 1\ngoal = \"Default warn on hollow tests\"\n",
        )
        .unwrap();
        git_commit_all(&ws, "init");

        // Add a brand-new untracked test file containing a tautology & presence-only test.
        std::fs::write(
            ws.join("tests/test_hollow.py"),
            "def test_taut():\n    assert True\n\ndef test_presence():\n    x = 1\n    assert x is not None\n",
        )
        .unwrap();
        let snap = compute_digest(&ws).unwrap();

        // 1. Default (`forbid_hollow_tests = false`): PASS with non-blocking warnings.
        let r_warn = evaluate_contract(&snap, None, false);
        assert!(r_warn.passed, "{:?}", r_warn.violations);
        assert_eq!(
            r_warn.hollow_test_findings.len(),
            2,
            "{:?}",
            r_warn.hollow_test_findings
        );
        assert_eq!(r_warn.warnings.len(), 2, "{:?}", r_warn.warnings);
        assert!(r_warn.warnings[0].starts_with("WARN: hollow test"));

        // 2. Monotonic tightening via `.riff/task-contract.toml` (`forbid_hollow_tests = true`): BLOCKS!
        let strict_task = r#"
version = 1
goal = "Block hollow tests for this task"
[boundaries]
forbid_hollow_tests = true
"#;
        std::fs::write(task_contract_path(&ws), strict_task).unwrap();
        lock_task_contract(&ws, strict_task.as_bytes()).unwrap();
        let r_block = evaluate_contract(&snap, None, false);
        assert!(!r_block.passed);
        assert!(r_block.warnings.is_empty());
        assert_eq!(r_block.violations.len(), 2, "{:?}", r_block.violations);
    }

    #[test]
    fn standalone_task_contract_inline_cmd_and_probe_ref_validation_work_without_verify_toml() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-inline-cmd");
        let ws = scratch_dir("contract-inline-cmd-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("ok.txt"), "hello\n").unwrap();
        git_commit_all(&ws, "init");

        // 1. Probe reference without `.riff/verify.toml` fails validation clearly.
        let probe_only = parse_contract(
            r#"
version = 1
goal = "Needs probe"
[[criteria]]
id = "T1"
requirement = "Unit probe"
probe = "unit"
"#,
        )
        .unwrap();
        let err = validate_contract_probe_refs(&ws, &probe_only).unwrap_err();
        assert!(
            err.contains(".riff/verify.toml") && err.contains("cmd"),
            "{err}"
        );

        // 2. Inline `cmd` criterion passes probe-ref validation without `.riff/verify.toml`!
        let inline_toml = r#"
version = 1
goal = "Verify standalone without verify.toml"
[[criteria]]
id = "T1"
requirement = "ok.txt exists"
cmd = "test -f ok.txt"
"#;
        let inline_spec = parse_contract(inline_toml).unwrap();
        assert!(validate_contract_probe_refs(&ws, &inline_spec).is_ok());

        std::fs::write(task_contract_path(&ws), inline_toml).unwrap();
        let snap = compute_digest(&ws).unwrap();

        // Unlocked inline `cmd` must not execute automatically.
        let r_unlocked = evaluate_contract(&snap, None, true);
        assert!(!r_unlocked.passed);
        assert!(
            r_unlocked
                .violations
                .iter()
                .any(|v| v.contains("task-lock") || v.contains("contract lock")),
            "{:?}",
            r_unlocked.violations
        );

        // Once locked, inline `cmd` executes and passes without any `.riff/verify.toml` receipt!
        lock_task_contract(&ws, inline_toml.as_bytes()).unwrap();
        let r_pass = evaluate_contract(&snap, None, true);
        assert!(
            r_pass.passed,
            "violations={:?} unmet={:?}",
            r_pass.violations, r_pass.unmet_criteria
        );

        // Failing inline `cmd` surfaces cleanly in `unmet_criteria`.
        let failing_toml = r#"
version = 1
goal = "Verify failing cmd"
[[criteria]]
id = "T1"
requirement = "missing file check"
cmd = "echo 'missing artifact' >&2; exit 1"
"#;
        std::fs::write(task_contract_path(&ws), failing_toml).unwrap();
        lock_task_contract(&ws, failing_toml.as_bytes()).unwrap();
        let r_fail = evaluate_contract(&snap, None, true);
        assert!(!r_fail.passed);
        assert!(r_fail.violations.is_empty(), "{:?}", r_fail.violations);
        assert!(
            r_fail
                .unmet_criteria
                .iter()
                .any(|m| m.contains("T1") && m.contains("missing artifact")),
            "{:?}",
            r_fail.unmet_criteria
        );
    }

    #[test]
    fn inline_cmd_budget_reaps_slow_commands_and_fails_closed_within_subsecond() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("contract-inline-budget");
        let ws = scratch_dir("contract-inline-budget-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("app.txt"), "hello\n").unwrap();
        git_commit_all(&ws, "init");

        let slow_toml = r#"
version = 1
goal = "Slow inline criteria must not time out hook open"
[[criteria]]
id = "T1"
requirement = "slow first command"
cmd = "sleep 5; false"
[[criteria]]
id = "T2"
requirement = "never spawned after shared budget expires"
cmd = "touch should-not-run.txt"
"#;
        std::fs::write(task_contract_path(&ws), slow_toml).unwrap();
        lock_task_contract(&ws, slow_toml.as_bytes()).unwrap();
        let snap = compute_digest(&ws).unwrap();

        let started = Instant::now();
        let report = evaluate_contract_with_policy(
            &snap,
            None,
            None,
            true,
            InlineCmdPolicy::Budget(Duration::from_millis(200)),
        );
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_secs(1),
            "bounded inline cmd took too long: {elapsed:?}"
        );
        assert!(!report.passed);
        assert!(
            !ws.join("should-not-run.txt").exists(),
            "second criterion must not execute after shared hook budget expires"
        );
        assert_eq!(
            report.unmet_criteria.len(),
            2,
            "{:?}",
            report.unmet_criteria
        );
        assert!(
            report
                .unmet_criteria
                .iter()
                .all(|m| m.contains("exceeded hook budget") && m.contains("riff contract check")),
            "{:?}",
            report.unmet_criteria
        );

        // SkipReadOnly never executes inline commands and records deferred status.
        let skipped =
            evaluate_contract_with_policy(&snap, None, None, true, InlineCmdPolicy::SkipReadOnly);
        assert!(!skipped.passed);
        assert!(!ws.join("should-not-run.txt").exists());
        assert_eq!(
            skipped.unmet_criteria.len(),
            2,
            "{:?}",
            skipped.unmet_criteria
        );
        assert!(
            skipped
                .unmet_criteria
                .iter()
                .all(|m| m.contains("inline cmd not executed in read-only bundle")),
            "{:?}",
            skipped.unmet_criteria
        );
    }
}
