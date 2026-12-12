//! Verification Evidence Bundle persisted under `.riff/evidence/`.
//!
//! Each `riff verify` run writes an immutable receipt at
//! `.riff/evidence/runs/<run_id>/receipt.json` and atomically updates
//! `.riff/evidence/latest.json`. Every text excerpt passes through
//! [`riff_core::decision::egress::redact_text`] before reaching disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::decision::egress::redact_text;
use riff_core::state::set_private;
use riff_core::workspace::{RiskTier, WeakeningFinding};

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeReceipt {
    pub id: String,
    pub kind: String,
    pub passed: bool,
    #[serde(default)]
    pub blocked: bool,
    pub duration_ms: u64,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stderr_excerpt: Option<String>,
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
    pub duration_ms: u64,
    pub probes: Vec<ProbeReceipt>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub service_logs_tail: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weakening_findings: Vec<WeakeningFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_violations: Vec<String>,
}

impl EvidenceReceipt {
    pub fn redacted(mut self) -> Self {
        for p in &mut self.probes {
            p.summary = redact_text(&p.summary);
            p.stderr_excerpt = p.stderr_excerpt.as_ref().map(|s| redact_text(s));
        }
        self.service_logs_tail = self
            .service_logs_tail
            .into_iter()
            .map(|(k, v)| (k, redact_text(&v)))
            .collect();
        self.contract_violations = self
            .contract_violations
            .into_iter()
            .map(|v| redact_text(&v))
            .collect();
        self
    }

    pub fn probe_passed(&self, probe_id: &str) -> bool {
        self.probes
            .iter()
            .any(|p| p.id == probe_id && p.passed && !p.blocked)
    }
}

pub fn write_receipt(workspace_root: &Path, receipt: &EvidenceReceipt) -> std::io::Result<PathBuf> {
    let clean = receipt.clone().redacted();
    let bytes = serde_json::to_vec_pretty(&clean).map_err(std::io::Error::other)?;

    let run_path = run_receipt_path(workspace_root, &clean.run_id);
    if let Some(parent) = run_path.parent() {
        riff_core::home::ensure_private_dir(parent)?;
    }
    atomic_write(&run_path, &bytes)?;

    let latest = latest_receipt_path(workspace_root);
    if let Some(parent) = latest.parent() {
        riff_core::home::ensure_private_dir(parent)?;
    }
    atomic_write(&latest, &bytes)?;
    Ok(latest)
}

pub fn read_latest_receipt(workspace_root: &Path) -> Option<EvidenceReceipt> {
    let bytes = std::fs::read(latest_receipt_path(workspace_root)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temp, bytes)?;
    set_private(&temp);
    std::fs::rename(&temp, path)
}
