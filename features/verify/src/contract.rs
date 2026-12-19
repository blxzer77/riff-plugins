//! Acceptance Contract (`.riff/contract.toml`): Spec-to-Proof boundary
//! convergence, file-scope enforcement, anti-test-weakening, and criteria
//! mapping to live probe receipts.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::workspace::{
    RiskTier, WeakeningFinding, WorkspaceSnapshot, classify_risk_tier_deterministic,
    diff_against_base, glob_matches, is_test_path, scan_diff_for_test_weakening, validate_git_ref,
};

use crate::evidence::{EvidenceReceipt, Verdict};
use crate::trust::check_contract_lock;

pub const CONTRACT_REL_PATH: &str = ".riff/contract.toml";

pub fn contract_toml_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(CONTRACT_REL_PATH)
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundaryRules {
    #[serde(default)]
    pub allowed_globs: Vec<String>,
    #[serde(default)]
    pub forbidden_globs: Vec<String>,
    #[serde(default = "default_true")]
    pub allow_test_modifications: bool,
    #[serde(default = "default_true")]
    pub forbid_test_skips: bool,
    #[serde(default = "default_true")]
    pub forbid_assertion_reduction: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_fast_path: Option<bool>,
}

impl BoundaryRules {
    pub fn docs_fast_path_enabled(&self) -> bool {
        self.docs_fast_path.unwrap_or(true)
    }
}

impl Default for BoundaryRules {
    fn default() -> Self {
        Self {
            allowed_globs: Vec::new(),
            forbidden_globs: Vec::new(),
            allow_test_modifications: true,
            forbid_test_skips: true,
            forbid_assertion_reduction: true,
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
    #[serde(alias = "verified_by")]
    pub probes: Vec<String>,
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
        if c.probes.is_empty() {
            return Err(format!(
                "criterion `{}` must reference at least one probe id in `probes`",
                c.id
            ));
        }
    }
    Ok(contract)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractCheckReport {
    pub present: bool,
    pub locked_sha256: Option<String>,
    pub passed: bool,
    pub violations: Vec<String>,
    pub weakening_findings: Vec<WeakeningFinding>,
}

/// Evaluates `.riff/contract.toml` (if present or previously locked) against
/// the workspace snapshot, unified diff, and optional verification receipt.
///
/// Whenever `[[criteria]]` is non-empty, verified probe evidence is required
/// regardless of whether `.riff/verify.toml` currently exists on disk (preventing
/// deletion of `.riff/verify.toml` from bypassing locked acceptance criteria).
pub fn evaluate_contract(
    snapshot: &WorkspaceSnapshot,
    receipt: Option<&EvidenceReceipt>,
    require_probe_evidence: bool,
) -> ContractCheckReport {
    evaluate_contract_with_receipt_error(snapshot, receipt, None, require_probe_evidence)
}

pub fn evaluate_contract_with_receipt_error(
    snapshot: &WorkspaceSnapshot,
    receipt: Option<&EvidenceReceipt>,
    receipt_error: Option<&str>,
    require_probe_evidence: bool,
) -> ContractCheckReport {
    let path = contract_toml_path(&snapshot.root);
    let raw_bytes = std::fs::read(&path).ok();

    let contract_sha = match check_contract_lock(&snapshot.root, raw_bytes.as_deref()) {
        Ok(sha) => sha,
        Err(err) => {
            return ContractCheckReport {
                present: true,
                locked_sha256: None,
                passed: false,
                violations: vec![err.to_string()],
                weakening_findings: Vec::new(),
            };
        }
    };

    let Some(bytes) = raw_bytes else {
        return ContractCheckReport {
            present: false,
            locked_sha256: None,
            passed: true,
            violations: Vec::new(),
            weakening_findings: Vec::new(),
        };
    };

    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(e) => {
            return ContractCheckReport {
                present: true,
                locked_sha256: contract_sha,
                passed: false,
                violations: vec![format!("`.riff/contract.toml` is not valid UTF-8: {e}")],
                weakening_findings: Vec::new(),
            };
        }
    };

    let contract = match parse_contract(&text) {
        Ok(c) => c,
        Err(e) => {
            return ContractCheckReport {
                present: true,
                locked_sha256: contract_sha,
                passed: false,
                violations: vec![e],
                weakening_findings: Vec::new(),
            };
        }
    };

    let base_ref = contract.base_ref.as_deref().unwrap_or("HEAD");
    let (changed_paths, diff_text) = match diff_against_base(&snapshot.root, base_ref) {
        Ok(pair) => pair,
        Err(e) => {
            return ContractCheckReport {
                present: true,
                locked_sha256: contract_sha,
                passed: false,
                violations: vec![format!("failed to compute diff against `{base_ref}`: {e}")],
                weakening_findings: Vec::new(),
            };
        }
    };

    let mut violations = Vec::new();

    for rel in &changed_paths {
        // `.riff/contract.toml` itself may reside in the working tree on initial creation;
        // lock integrity is enforced by `check_contract_lock` above.
        if rel == CONTRACT_REL_PATH {
            continue;
        }
        if contract
            .boundaries
            .forbidden_globs
            .iter()
            .any(|pat| glob_matches(pat, rel))
        {
            violations.push(format!(
                "changed path `{rel}` matches forbidden_globs in `.riff/contract.toml`"
            ));
        }
        if !contract.boundaries.allowed_globs.is_empty()
            && !contract
                .boundaries
                .allowed_globs
                .iter()
                .any(|pat| glob_matches(pat, rel))
        {
            violations.push(format!(
                "changed path `{rel}` is outside allowed_globs {:?}",
                contract.boundaries.allowed_globs
            ));
        }
        if !contract.boundaries.allow_test_modifications && is_test_path(rel) {
            violations.push(format!(
                "test file `{rel}` was modified, which is prohibited (`allow_test_modifications = false`)"
            ));
        }
    }

    let weakening = scan_diff_for_test_weakening(&diff_text);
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

    if require_probe_evidence && !contract.criteria.is_empty() {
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
                    if rec.verdict != Verdict::Pass {
                        violations.push(format!(
                            "latest verification verdict is `{}` (must be `PASS`)",
                            rec.verdict.as_str()
                        ));
                    }
                    for crit in &contract.criteria {
                        for probe_id in &crit.probes {
                            if !rec.probe_passed(probe_id) {
                                violations.push(format!(
                                    "criterion `{}` ({}) requires passing probe `{probe_id}`",
                                    crit.id, crit.requirement
                                ));
                            }
                        }
                    }
                }
            }
        }
    }

    ContractCheckReport {
        present: true,
        locked_sha256: contract_sha,
        passed: violations.is_empty(),
        violations,
        weakening_findings: weakening,
    }
}

/// Checks whether a present or locked `.riff/contract.toml` permits the
/// `trivial_docs` fast-path for `snapshot`.
///
/// Requires contract lock integrity, valid contract syntax, `docs_fast_path`
/// enabled (default `true`), every changed path against `base_ref` to be
/// `RiskTier::TrivialDocs` (none under `.riff/**`), and zero boundary rule
/// violations (`forbidden_globs`, `allowed_globs`, `allow_test_modifications`).
pub fn contract_allows_trivial_docs_fast_path(snapshot: &WorkspaceSnapshot) -> bool {
    let path = contract_toml_path(&snapshot.root);
    let raw_bytes = std::fs::read(&path).ok();

    if check_contract_lock(&snapshot.root, raw_bytes.as_deref()).is_err() {
        return false;
    }

    let Some(bytes) = raw_bytes else {
        return true;
    };

    let Ok(text) = String::from_utf8(bytes) else {
        return false;
    };
    let Ok(contract) = parse_contract(&text) else {
        return false;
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
        if !contract.boundaries.allowed_globs.is_empty()
            && !contract
                .boundaries
                .allowed_globs
                .iter()
                .any(|pat| glob_matches(pat, rel))
        {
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
