//! Verification Evidence Bundle persisted under `.riff/evidence/`.
//!
//! Each `riff verify` run writes an immutable receipt at
//! `.riff/evidence/runs/<run_id>/receipt.json` and atomically updates
//! `.riff/evidence/latest.json`. Every text excerpt passes through
//! [`riff_core::redact::redact_text`] before reaching disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::state::set_private;
use riff_core::workspace::{
    RiskTier, WeakeningFinding, classify_risk_tier_with_diff, compute_digest, diff_against_base,
    ensure_no_symlink_components, resolve_workspace_root,
};

use crate::contract::{InlineCmdPolicy, evaluate_contract_with_policy};
use crate::harness::ProbeTier;
use crate::review::{
    REVIEW_RECEIPT_REL, ReviewVerdict, VerifiedReviewReceipt, load_verified_review_receipt,
};
use crate::trust::{record_verified_receipt, verify_receipt_authenticity};

pub const EVIDENCE_DIR_REL: &str = ".riff/evidence";
pub const LATEST_RECEIPT_REL: &str = ".riff/evidence/latest.json";

pub fn latest_receipt_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(LATEST_RECEIPT_REL)
}

pub fn run_receipt_path(workspace_root: &Path, run_id: &str) -> PathBuf {
    workspace_root
        .join(EVIDENCE_DIR_REL)
        .join("runs")
        .join(run_id)
        .join("receipt.json")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Verdict {
    Pass,
    Fail,
    Blocked,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Pass => "PASS",
            Verdict::Fail => "FAIL",
            Verdict::Blocked => "BLOCKED",
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeReceipt {
    pub id: String,
    pub kind: String,
    pub passed: bool,
    #[serde(default)]
    pub blocked: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    pub duration_ms: u64,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub latency_budget_exceeded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceReceipt {
    pub schema_version: u32,
    pub run_id: String,
    pub timestamp_utc: String,
    pub timestamp_unix: u64,
    pub workspace_root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_tree: Option<String>,
    pub workspace_digest: String,
    pub harness_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_sha256: Option<String>,
    pub risk_tier: RiskTier,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "is_false")]
    pub incremental: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ProbeTier>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub external_target: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_url_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_services: Vec<String>,
    pub duration_ms: u64,
    pub probes: Vec<ProbeReceipt>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_logs_tail: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weakening_findings: Vec<WeakeningFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_violations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_criteria: Vec<String>,
}

impl EvidenceReceipt {
    pub fn redacted(self) -> Self {
        self.redacted_with_secrets(&[])
    }

    pub fn redacted_with_secrets(mut self, extra_secrets: &[String]) -> Self {
        let scrub = |s: &str| crate::browser::scrub_text(s, extra_secrets);
        self.target_url_hint = self.target_url_hint.as_deref().map(scrub);
        for p in &mut self.probes {
            p.summary = scrub(&p.summary);
            p.skip_reason = p.skip_reason.as_ref().map(|s| scrub(s));
            p.stderr_excerpt = p.stderr_excerpt.as_ref().map(|s| scrub(s));
            p.artifacts = p.artifacts.iter().map(|a| scrub(a)).collect();
            p.remediation = p.remediation.as_ref().map(|s| scrub(s));
        }
        self.service_logs_tail = self
            .service_logs_tail
            .into_iter()
            .map(|(k, v)| (k, scrub(&v)))
            .collect();
        self.contract_violations = self
            .contract_violations
            .into_iter()
            .map(|v| scrub(&v))
            .collect();
        self.unmet_criteria = self.unmet_criteria.into_iter().map(|c| scrub(&c)).collect();
        for finding in &mut self.weakening_findings {
            finding.detail = scrub(&finding.detail);
        }
        self
    }

    /// Returns `true` when the named probe succeeded (`passed && !blocked`),
    /// including legitimately skipped unaffected probes produced by a trusted
    /// incremental run. Probes skipped due to `--tier fast` NEVER satisfy
    /// required criteria.
    pub fn probe_passed(&self, probe_id: &str) -> bool {
        if self.tier == Some(ProbeTier::Fast) {
            return self
                .probes
                .iter()
                .any(|p| p.id == probe_id && p.passed && !p.blocked && !p.skipped);
        }
        self.probes
            .iter()
            .any(|p| p.id == probe_id && p.passed && !p.blocked)
    }

    pub fn skipped_count(&self) -> usize {
        self.probes.iter().filter(|p| p.skipped).count()
    }
}

pub fn write_receipt(workspace_root: &Path, receipt: &EvidenceReceipt) -> std::io::Result<PathBuf> {
    let clean = receipt.clone().redacted();
    let bytes = serde_json::to_vec_pretty(&clean).map_err(std::io::Error::other)?;

    let run_rel = Path::new(EVIDENCE_DIR_REL)
        .join("runs")
        .join(&clean.run_id)
        .join("receipt.json");
    let run_path = ensure_no_symlink_components(workspace_root, &run_rel)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
    if let Some(parent) = run_path.parent() {
        riff_core::home::ensure_private_dir(parent)?;
    }
    atomic_write(&run_path, &bytes)?;

    let latest = ensure_no_symlink_components(workspace_root, Path::new(LATEST_RECEIPT_REL))
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
    if let Some(parent) = latest.parent() {
        riff_core::home::ensure_private_dir(parent)?;
    }
    atomic_write(&latest, &bytes)?;
    record_verified_receipt(
        workspace_root,
        &bytes,
        &clean.workspace_digest,
        &clean.harness_sha256,
        clean.verdict.as_str(),
    )?;
    Ok(latest)
}

#[derive(Clone, Debug)]
pub enum VerifiedReceipt {
    Missing,
    Valid(Box<EvidenceReceipt>),
    Tampered(String),
}

pub fn load_verified_latest_receipt(workspace_root: &Path) -> VerifiedReceipt {
    let path = match ensure_no_symlink_components(workspace_root, Path::new(LATEST_RECEIPT_REL)) {
        Ok(p) => p,
        Err(e) => return VerifiedReceipt::Tampered(e),
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return VerifiedReceipt::Missing,
        Err(e) => return VerifiedReceipt::Tampered(format!("cannot read latest receipt: {e}")),
    };
    let receipt: EvidenceReceipt = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            return VerifiedReceipt::Tampered(format!(
                "`.riff/evidence/latest.json` is not valid JSON receipt: {e}"
            ));
        }
    };
    match verify_receipt_authenticity(
        workspace_root,
        &bytes,
        &receipt.workspace_digest,
        &receipt.harness_sha256,
        receipt.verdict.as_str(),
    ) {
        Ok(()) => VerifiedReceipt::Valid(Box::new(receipt)),
        Err(reason) => VerifiedReceipt::Tampered(reason),
    }
}

pub fn read_latest_receipt(workspace_root: &Path) -> Option<EvidenceReceipt> {
    match load_verified_latest_receipt(workspace_root) {
        VerifiedReceipt::Valid(r) => Some(*r),
        VerifiedReceipt::Missing | VerifiedReceipt::Tampered(_) => None,
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temp, bytes)?;
    set_private(&temp);
    std::fs::rename(&temp, path)
}

// ════════════════════════════════════════════════════════════
// PR Proof-of-Work Verification Bundle (`riff verify bundle`)
// ════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleProbeSummary {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub duration_ms: u64,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleReceiptSummary {
    pub run_id: String,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ProbeTier>,
    pub incremental: bool,
    pub risk_tier: RiskTier,
    pub duration_ms: u64,
    pub passed_probes: usize,
    pub failed_probes: usize,
    pub blocked_probes: usize,
    pub skipped_probes: usize,
    pub probes: Vec<BundleProbeSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleContractSummary {
    pub present: bool,
    pub passed: bool,
    pub locked: bool,
    pub task_overlay_present: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub violations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmet_criteria: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleReviewSummary {
    pub present: bool,
    pub fresh: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ReviewVerdict>,
    pub risk_tier: RiskTier,
    pub deterministic_findings: usize,
    pub external_findings: usize,
    pub ledger_open: usize,
    pub ledger_resolved: usize,
    pub ledger_dismissed: usize,
    pub ledger_wontfix: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerificationBundle {
    pub project: String,
    pub workspace_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_head: Option<String>,
    pub changed_paths_count: usize,
    pub receipt_fresh: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<BundleReceiptSummary>,
    pub contract: BundleContractSummary,
    pub review: BundleReviewSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
}

/// Builds a compact, read-only proof-of-work summary aggregating latest
/// verification receipt, contract check status, review verdict/risk tier,
/// and screenshot/report artifact paths for PR descriptions (`riff verify bundle`).
pub fn build_verification_bundle(cwd: &Path) -> Result<VerificationBundle, String> {
    let root = resolve_workspace_root(cwd);
    let snap = compute_digest(&root)?;
    let project = root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "workspace".into());

    let verified = load_verified_latest_receipt(&root);
    let (latest_opt, receipt_error) = match &verified {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(err) => (None, Some(err.clone())),
    };

    let receipt_fresh = latest_opt.is_some_and(|r| {
        r.workspace_digest == snap.digest
            && r.verdict == Verdict::Pass
            && r.tier != Some(ProbeTier::Fast)
    });

    let mut artifacts: Vec<String> = Vec::new();
    let mut push_artifact = |rel: String| {
        if !rel.trim().is_empty() && !artifacts.contains(&rel) {
            artifacts.push(rel);
        }
    };

    let receipt_summary = latest_opt.map(|rec| {
        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut blocked = 0usize;
        let mut skipped = 0usize;
        let mut probes = Vec::with_capacity(rec.probes.len());
        for p in &rec.probes {
            let status = if p.skipped {
                skipped += 1;
                "SKIP"
            } else if p.blocked {
                blocked += 1;
                "BLOCKED"
            } else if p.passed {
                passed += 1;
                "PASS"
            } else {
                failed += 1;
                "FAIL"
            };
            for art in &p.artifacts {
                push_artifact(art.clone());
            }
            probes.push(BundleProbeSummary {
                id: p.id.clone(),
                kind: p.kind.clone(),
                status: status.into(),
                duration_ms: p.duration_ms,
                summary: p.summary.clone(),
            });
        }
        let run_receipt_rel = format!("{EVIDENCE_DIR_REL}/runs/{}/receipt.json", rec.run_id);
        if root.join(&run_receipt_rel).is_file() {
            push_artifact(run_receipt_rel);
        } else if root.join(LATEST_RECEIPT_REL).is_file() {
            push_artifact(LATEST_RECEIPT_REL.into());
        }
        let browser_report_rel =
            format!("{EVIDENCE_DIR_REL}/runs/{}/browser-report.md", rec.run_id);
        if root.join(&browser_report_rel).is_file() {
            push_artifact(browser_report_rel);
        }
        BundleReceiptSummary {
            run_id: rec.run_id.clone(),
            verdict: rec.verdict,
            tier: rec.tier,
            incremental: rec.incremental,
            risk_tier: rec.risk_tier,
            duration_ms: rec.duration_ms,
            passed_probes: passed,
            failed_probes: failed,
            blocked_probes: blocked,
            skipped_probes: skipped,
            probes,
        }
    });

    let contract_report = evaluate_contract_with_policy(
        &snap,
        latest_opt,
        receipt_error.as_deref(),
        true,
        InlineCmdPolicy::SkipReadOnly,
    );
    let actually_locked = crate::contract::load_effective_contract_resolved(&root)
        .map(|(s, _)| s.baseline_human_locked || s.task_locked)
        .unwrap_or(false);
    let contract = BundleContractSummary {
        present: contract_report.present,
        passed: contract_report.passed,
        locked: actually_locked,
        task_overlay_present: contract_report.task_overlay_present,
        violations: contract_report.violations,
        unmet_criteria: contract_report.unmet_criteria,
        warnings: contract_report.warnings,
    };

    let fallback_risk = || -> RiskTier {
        if let Some(rec) = latest_opt.filter(|r| r.workspace_digest == snap.digest) {
            return rec.risk_tier;
        }
        let baseline = classify_risk_tier_with_diff(&snap.changed_paths, "");
        if snap.changed_paths.is_empty()
            || matches!(
                baseline,
                RiskTier::TrivialDocs | RiskTier::SecurityOrConcurrency
            )
        {
            return baseline;
        }
        let mut risk_diff = if snap.is_git {
            diff_against_base(&root, "HEAD")
                .ok()
                .map(|(_, d)| d)
                .unwrap_or_default()
        } else {
            String::new()
        };
        if !snap.untracked_paths.is_empty() {
            crate::review::append_untracked_synthetic_diffs(
                &root,
                &snap.untracked_paths,
                &mut risk_diff,
            );
        }
        if risk_diff.is_empty() {
            baseline
        } else {
            classify_risk_tier_with_diff(&snap.changed_paths, &risk_diff)
        }
    };
    let review = match load_verified_review_receipt(&root) {
        VerifiedReviewReceipt::Valid(rev) => {
            if root.join(REVIEW_RECEIPT_REL).is_file() {
                push_artifact(REVIEW_RECEIPT_REL.into());
            }
            let (open, resolved, dismissed, wontfix) = rev.ledger_status_counts();
            BundleReviewSummary {
                present: true,
                fresh: rev.workspace_digest == snap.digest,
                verdict: Some(rev.verdict),
                risk_tier: rev.risk_tier,
                deterministic_findings: rev.deterministic_findings.len(),
                external_findings: rev.external_findings.len(),
                ledger_open: open,
                ledger_resolved: resolved,
                ledger_dismissed: dismissed,
                ledger_wontfix: wontfix,
                error: None,
            }
        }
        VerifiedReviewReceipt::Missing => BundleReviewSummary {
            present: false,
            fresh: false,
            verdict: None,
            risk_tier: fallback_risk(),
            deterministic_findings: 0,
            external_findings: 0,
            ledger_open: 0,
            ledger_resolved: 0,
            ledger_dismissed: 0,
            ledger_wontfix: 0,
            error: None,
        },
        VerifiedReviewReceipt::Tampered(err) => BundleReviewSummary {
            present: true,
            fresh: false,
            verdict: None,
            risk_tier: fallback_risk(),
            deterministic_findings: 0,
            external_findings: 0,
            ledger_open: 0,
            ledger_resolved: 0,
            ledger_dismissed: 0,
            ledger_wontfix: 0,
            error: Some(err),
        },
    };

    Ok(VerificationBundle {
        project,
        workspace_digest: snap.digest,
        git_head: snap.git_head,
        changed_paths_count: snap.changed_paths.len(),
        receipt_fresh,
        receipt_error,
        receipt: receipt_summary,
        contract,
        review,
        artifacts,
    })
}

fn short_bundle_digest(raw: &str) -> &str {
    let hex = raw
        .strip_prefix("ws-sha256:")
        .or_else(|| raw.strip_prefix("sha256:"))
        .unwrap_or(raw);
    let end = hex
        .char_indices()
        .nth(12)
        .map(|(i, _)| i)
        .unwrap_or(hex.len());
    &hex[..end]
}

/// Renders a compact, PR-ready Markdown proof-of-work summary from a
/// [`VerificationBundle`].
pub fn render_bundle_markdown(bundle: &VerificationBundle) -> String {
    let mut out = String::from("## Verification Proof-of-Work\n\n");
    let short_dig = short_bundle_digest(&bundle.workspace_digest);

    match &bundle.receipt {
        Some(rec) => {
            let freshness = if bundle.receipt_fresh {
                "fresh"
            } else {
                "stale"
            };
            let tier = rec.tier.map(|t| t.as_str()).unwrap_or(if rec.incremental {
                "incremental"
            } else {
                "full"
            });
            out.push_str(&format!(
                "- **Verification:** `{}` ({freshness}, tier: `{tier}`, risk: `{}`, {} ms, digest `{short_dig}`)\n",
                rec.verdict.as_str(),
                rec.risk_tier.as_str(),
                rec.duration_ms
            ));
            out.push_str(&format!(
                "- **Probes:** {} passed, {} failed, {} blocked, {} skipped\n",
                rec.passed_probes, rec.failed_probes, rec.blocked_probes, rec.skipped_probes
            ));
            for p in &rec.probes {
                out.push_str(&format!(
                    "  - `[{}]` `{}` (`{}`, {} ms)\n",
                    p.status, p.id, p.kind, p.duration_ms
                ));
            }
        }
        None => {
            if let Some(ref err) = bundle.receipt_error {
                out.push_str(&format!(
                    "- **Verification:** `ERROR` ({err}, digest `{short_dig}`)\n"
                ));
            } else {
                out.push_str(&format!(
                    "- **Verification:** none (digest `{short_dig}`, {} changed path(s))\n",
                    bundle.changed_paths_count
                ));
            }
        }
    }

    if bundle.contract.present {
        let status = if bundle.contract.passed {
            "PASS"
        } else {
            "FAIL"
        };
        let lock_note = if bundle.contract.locked {
            "locked"
        } else {
            "unlocked"
        };
        let task_note = if bundle.contract.task_overlay_present {
            ", task-overlay"
        } else {
            ""
        };
        out.push_str(&format!(
            "- **Contract:** `{status}` ({lock_note}{task_note})\n"
        ));
        for v in bundle.contract.violations.iter().take(5) {
            out.push_str(&format!("  - violation: {v}\n"));
        }
        for c in bundle.contract.unmet_criteria.iter().take(5) {
            out.push_str(&format!("  - unmet: {c}\n"));
        }
        for w in bundle.contract.warnings.iter().take(5) {
            out.push_str(&format!("  - {w}\n"));
        }
    } else {
        out.push_str("- **Contract:** none\n");
    }

    if bundle.review.present {
        let verdict = bundle
            .review
            .verdict
            .map(|v| v.as_str())
            .unwrap_or("INVALID");
        let fresh = if bundle.review.fresh {
            "fresh"
        } else {
            "stale"
        };
        let total_ledger = bundle.review.ledger_open
            + bundle.review.ledger_resolved
            + bundle.review.ledger_dismissed
            + bundle.review.ledger_wontfix;
        let ledger_note = if total_ledger > 0 {
            format!(
                ", ledger: {} resolved/{} open/{} dismissed/{} wontfix",
                bundle.review.ledger_resolved,
                bundle.review.ledger_open,
                bundle.review.ledger_dismissed,
                bundle.review.ledger_wontfix
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "- **Review:** `{verdict}` ({fresh}, risk: `{}`, {} det / {} ext findings{ledger_note})\n",
            bundle.review.risk_tier.as_str(),
            bundle.review.deterministic_findings,
            bundle.review.external_findings
        ));
        if let Some(ref err) = bundle.review.error {
            out.push_str(&format!("  - review error: {err}\n"));
        }
    } else {
        out.push_str(&format!(
            "- **Review:** not run (risk: `{}`)\n",
            bundle.review.risk_tier.as_str()
        ));
    }

    if !bundle.artifacts.is_empty() {
        out.push_str("- **Artifacts:**\n");
        for art in &bundle.artifacts {
            out.push_str(&format!("  - `{art}`\n"));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_receipt() -> EvidenceReceipt {
        EvidenceReceipt {
            schema_version: 1,
            run_id: "r1".into(),
            timestamp_utc: "2026-12-19T00:00:00Z".into(),
            timestamp_unix: 1,
            workspace_root: "/tmp/ws".into(),
            git_head: None,
            git_tree: None,
            workspace_digest: "ws-sha256:abc".into(),
            harness_sha256: "h123".into(),
            contract_sha256: None,
            risk_tier: RiskTier::StandardCode,
            verdict: Verdict::Pass,
            incremental: false,
            tier: None,
            external_target: false,
            target_url_hint: None,
            skipped_services: Vec::new(),
            duration_ms: 42,
            probes: vec![
                ProbeReceipt {
                    id: "ran".into(),
                    kind: "command".into(),
                    passed: true,
                    blocked: false,
                    skipped: false,
                    skip_reason: None,
                    duration_ms: 40,
                    summary: "ok".into(),
                    stderr_excerpt: None,
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                },
                ProbeReceipt {
                    id: "unaffected".into(),
                    kind: "http".into(),
                    passed: true,
                    blocked: false,
                    skipped: true,
                    skip_reason: Some("unaffected by changed paths".into()),
                    duration_ms: 0,
                    summary: "skipped: unaffected by changed paths".into(),
                    stderr_excerpt: None,
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                },
                ProbeReceipt {
                    id: "failed".into(),
                    kind: "command".into(),
                    passed: false,
                    blocked: false,
                    skipped: false,
                    skip_reason: None,
                    duration_ms: 2,
                    summary: "boom".into(),
                    stderr_excerpt: None,
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                },
                ProbeReceipt {
                    id: "blocked".into(),
                    kind: "tla".into(),
                    passed: false,
                    blocked: true,
                    skipped: false,
                    skip_reason: None,
                    duration_ms: 0,
                    summary: "no tlc".into(),
                    stderr_excerpt: None,
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                },
            ],
            service_logs_tail: BTreeMap::new(),
            weakening_findings: Vec::new(),
            contract_violations: Vec::new(),
            unmet_criteria: Vec::new(),
        }
    }

    #[test]
    fn receipt_helpers_and_serde_backward_compatibility() {
        let mut rec = sample_receipt();
        assert!(rec.probe_passed("ran"));
        assert!(rec.probe_passed("unaffected"));
        assert!(!rec.probe_passed("failed"));
        assert!(!rec.probe_passed("blocked"));
        assert!(!rec.probe_passed("missing"));
        assert_eq!(rec.skipped_count(), 1);

        // Non-incremental receipt omits `incremental` and empty `unmetCriteria`;
        // non-skipped probe omits `skipped`/`skipReason`.
        let json_val = serde_json::to_value(&rec).unwrap();
        assert!(json_val.get("incremental").is_none());
        assert!(json_val.get("unmetCriteria").is_none());
        assert!(json_val["probes"][0].get("skipped").is_none());
        assert!(json_val["probes"][0].get("skipReason").is_none());
        assert_eq!(json_val["probes"][1]["skipped"], true);
        assert_eq!(
            json_val["probes"][1]["skipReason"],
            "unaffected by changed paths"
        );

        // Incremental receipt serializes `incremental: true`, and non-empty `unmetCriteria`
        // round-trips and redacts credentials.
        rec.incremental = true;
        rec.unmet_criteria.push(
            "criterion `C1` (token sk-proj-abcdefghijklmnopqrstuvwxyz012345) requires passing probe `failed`"
                .into(),
        );
        let redacted = rec.clone().redacted();
        assert!(
            !redacted.unmet_criteria[0].contains("sk-proj-abcdefghijklmnopqrstuvwxyz012345"),
            "unmet_criteria must be redacted: {:?}",
            redacted.unmet_criteria
        );
        assert!(redacted.unmet_criteria[0].contains("<redacted>"));

        let inc_json = serde_json::to_string(&redacted).unwrap();
        let inc_val: serde_json::Value = serde_json::from_str(&inc_json).unwrap();
        assert_eq!(
            inc_val["unmetCriteria"].as_array().map(Vec::len),
            Some(1),
            "{inc_val}"
        );
        let roundtrip: EvidenceReceipt = serde_json::from_str(&inc_json).unwrap();
        assert!(roundtrip.incremental);
        assert_eq!(roundtrip.skipped_count(), 1);
        assert_eq!(roundtrip.unmet_criteria, redacted.unmet_criteria);

        // Legacy receipt JSON without `incremental`/`skipped`/`skipReason`/`unmetCriteria`
        // deserializes cleanly.
        let legacy = r#"{
            "schemaVersion": 1,
            "runId": "old",
            "timestampUtc": "2026-12-01T00:00:00Z",
            "timestampUnix": 1,
            "workspaceRoot": "/tmp/ws",
            "workspaceDigest": "ws-sha256:000",
            "harnessSha256": "abc",
            "riskTier": "standard_code",
            "verdict": "PASS",
            "durationMs": 10,
            "probes": [{
                "id": "p1",
                "kind": "command",
                "passed": true,
                "durationMs": 10,
                "summary": "ok"
            }]
        }"#;
        let parsed: EvidenceReceipt = serde_json::from_str(legacy).unwrap();
        assert!(!parsed.incremental);
        assert_eq!(parsed.tier, None);
        assert!(!parsed.probes[0].skipped);
        assert_eq!(parsed.probes[0].skip_reason, None);
        assert_eq!(parsed.skipped_count(), 0);
        assert!(parsed.contract_violations.is_empty());
        assert!(parsed.unmet_criteria.is_empty());

        // Fast-tier receipts NEVER treat skipped probes as passed even if `passed == true`.
        let mut fast_rec = sample_receipt();
        fast_rec.tier = Some(ProbeTier::Fast);
        assert!(fast_rec.probe_passed("ran"));
        assert!(
            !fast_rec.probe_passed("unaffected"),
            "skipped probe in a --tier fast receipt must never satisfy probe_passed()"
        );
    }

    #[test]
    fn build_verification_bundle_is_read_only_and_never_executes_inline_cmd() {
        use std::process::Command;

        use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("bundle-readonly-cmd");
        let ws = scratch_dir("bundle-readonly-cmd-ws");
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
        std::fs::write(ws.join("app.txt"), "hello\n").unwrap();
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
goal = "Read-only bundle must never execute inline cmd"
[[criteria]]
id = "T1"
requirement = "must not run during bundle"
cmd = "touch side-effect.txt && sleep 5"
"#;
        std::fs::write(ws.join(".riff/task-contract.toml"), task_toml).unwrap();
        crate::trust::lock_task_contract(&ws, task_toml.as_bytes()).unwrap();

        let started = std::time::Instant::now();
        let bundle = build_verification_bundle(&ws).unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "read-only bundle took too long: {elapsed:?}"
        );
        assert!(
            !ws.join("side-effect.txt").exists(),
            "build_verification_bundle must never execute inline `cmd`"
        );
        assert!(bundle.contract.present);
        assert!(!bundle.contract.passed);
        assert!(
            bundle.contract.unmet_criteria.iter().any(|m| m.contains(
                "inline cmd not executed in read-only bundle; run 'riff contract check'"
            )),
            "{:?}",
            bundle.contract.unmet_criteria
        );
    }

    #[test]
    fn build_verification_bundle_reports_locked_for_vault_and_sibling_main_contracts() {
        use std::process::Command;

        use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("bundle-vault-sibling-lock");
        let base = scratch_dir("bundle-vault-sibling-lock-repo");
        let main_wt = base.join("main");
        let wt1 = base.join("wt1");
        std::fs::create_dir_all(&main_wt).unwrap();

        let git = |dir: &Path, args: &[&str]| {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };

        git(&main_wt, &["init", "-q"]);
        git(&main_wt, &["config", "user.email", "t@example.com"]);
        git(&main_wt, &["config", "user.name", "T"]);
        std::fs::write(main_wt.join("README.md"), "hi\n").unwrap();
        git(&main_wt, &["add", "."]);
        git(&main_wt, &["commit", "-q", "-m", "init"]);
        git(
            &main_wt,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/bundle-lock",
                &wt1.to_string_lossy(),
            ],
        );

        // 1. Untracked local contract in main_wt, human-locked -> linked worktree `wt1`
        //    resolves via SiblingMain and `build_verification_bundle` reports locked=true.
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        let contract_toml = "version = 1\ngoal = \"vault and sibling lock check\"\n";
        std::fs::write(main_wt.join(".riff/contract.toml"), contract_toml).unwrap();
        crate::trust::lock_contract_toml(&main_wt, contract_toml.as_bytes()).unwrap();

        let wt_sibling_bundle = build_verification_bundle(&wt1).unwrap();
        assert!(wt_sibling_bundle.contract.present);
        assert!(
            wt_sibling_bundle.contract.locked,
            "SiblingMain-inherited locked contract must report contract.locked == true"
        );

        // 2. Host-side Vault copy with NO local `.riff/contract.toml` anywhere ->
        //    both main_wt and wt1 resolve via Vault and report contract.locked == true.
        let vault_dir = crate::harness::repo_vault_dir(&main_wt).expect("vault dir");
        riff_core::home::ensure_private_dir(&vault_dir).unwrap();
        std::fs::write(
            vault_dir.join(crate::contract::VAULT_CONTRACT_FILENAME),
            contract_toml,
        )
        .unwrap();
        std::fs::remove_file(main_wt.join(".riff/contract.toml")).unwrap();

        let main_vault_bundle = build_verification_bundle(&main_wt).unwrap();
        assert!(main_vault_bundle.contract.present);
        assert!(
            main_vault_bundle.contract.locked,
            "Vault-hosted locked contract must report contract.locked == true in main checkout"
        );

        let wt_vault_bundle = build_verification_bundle(&wt1).unwrap();
        assert!(wt_vault_bundle.contract.present);
        assert!(
            wt_vault_bundle.contract.locked,
            "Vault-hosted locked contract must report contract.locked == true in linked worktree"
        );
    }
}
