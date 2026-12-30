//! Verification Evidence Bundle persisted under `.riff/evidence/`.
//!
//! Each `riff verify` run writes an immutable receipt at
//! `.riff/evidence/runs/<run_id>/receipt.json` and atomically updates
//! `.riff/evidence/latest.json`. Every text excerpt passes through
//! [`riff_core::decision::egress::redact_text`] before reaching disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::state::set_private;
use riff_core::workspace::{RiskTier, WeakeningFinding, ensure_no_symlink_components};

use crate::harness::ProbeTier;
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
    /// incremental run.
    pub fn probe_passed(&self, probe_id: &str) -> bool {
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
    }
}
