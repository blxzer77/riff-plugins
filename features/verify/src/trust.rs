//! Content-hash trust ledger in `$RIFF_HOME/state/trusted_harnesses.json`.
//!
//! Workspace files are untrusted input: executing shell commands from
//! `.riff/verify.toml` requires an explicit content-hash entry in `$RIFF_HOME`.
//! Modifying a single byte of `.riff/verify.toml` invalidates trust until the
//! user runs `riff verify trust`. Locking `.riff/contract.toml` via
//! `riff contract lock` records an immutable contract hash that agents cannot
//! weaken via MCP or workspace edits.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use riff_core::state::{Locked, state_dir, unix_now};
use riff_core::workspace::{resolve_workspace_root, sha256_hex};

pub fn trust_ledger_path() -> PathBuf {
    state_dir().join("trusted_harnesses.json")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TrustLedger {
    pub workspaces: BTreeMap<String, WorkspaceTrust>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkspaceTrust {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_toml_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_trusted_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_toml_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_locked_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_receipt_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_receipt_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_receipt_harness_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_receipt_verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_contract_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_contract_locked_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_review_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_review_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_review_verdict: Option<String>,
}

pub type WorkspaceTrustEntry = WorkspaceTrust;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrustError {
    #[error(
        "harness `.riff/verify.toml` is not trusted yet (sha256={actual}); inspect it and run `riff verify trust`"
    )]
    UntrustedHarness { actual: String },
    #[error(
        "harness `.riff/verify.toml` changed since it was trusted (trusted={trusted}, actual={actual}); inspect the diff and run `riff verify trust`"
    )]
    ModifiedHarness { trusted: String, actual: String },
    #[error(
        "acceptance contract `.riff/contract.toml` was modified after `riff contract lock` (locked={locked}, actual={actual})"
    )]
    TamperedContract { locked: String, actual: String },
    #[error(
        "ephemeral task contract `.riff/task-contract.toml` was modified after `riff contract task-lock` (locked={locked}, actual={actual})"
    )]
    TamperedTaskContract { locked: String, actual: String },
}

fn canonical_key(workspace_root: &Path) -> String {
    resolve_workspace_root(workspace_root)
        .to_string_lossy()
        .into_owned()
}

pub fn trust_verify_toml(workspace_root: &Path, verify_bytes: &[u8]) -> std::io::Result<String> {
    let digest = sha256_hex(verify_bytes);
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.verify_toml_sha256 = Some(digest.clone());
    entry.verify_trusted_at = Some(unix_now());
    ledger.store()?;
    Ok(digest)
}

pub fn check_verify_trust(
    workspace_root: &Path,
    verify_bytes: &[u8],
) -> Result<String, TrustError> {
    let actual = sha256_hex(verify_bytes);
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    match ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.verify_toml_sha256.as_deref())
    {
        None => Err(TrustError::UntrustedHarness { actual }),
        Some(trusted) if trusted != actual => Err(TrustError::ModifiedHarness {
            trusted: trusted.to_string(),
            actual,
        }),
        Some(_) => Ok(actual),
    }
}

pub fn trusted_harness_sha256(workspace_root: &Path) -> Option<String> {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.verify_toml_sha256.clone())
}

pub fn record_verified_receipt(
    workspace_root: &Path,
    receipt_bytes: &[u8],
    workspace_digest: &str,
    harness_sha256: &str,
    verdict: &str,
) -> std::io::Result<String> {
    let receipt_sha = sha256_hex(receipt_bytes);
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.latest_receipt_sha256 = Some(receipt_sha.clone());
    entry.latest_receipt_digest = Some(workspace_digest.to_string());
    entry.latest_receipt_harness_sha256 = Some(harness_sha256.to_string());
    entry.latest_receipt_verdict = Some(verdict.to_string());
    ledger.store()?;
    Ok(receipt_sha)
}

pub fn verify_receipt_authenticity(
    workspace_root: &Path,
    receipt_bytes: &[u8],
    workspace_digest: &str,
    harness_sha256: &str,
    verdict: &str,
) -> Result<(), String> {
    let actual_sha = sha256_hex(receipt_bytes);
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    let Some(entry) = ledger.workspaces.get(&key) else {
        return Err(
            "`.riff/evidence/latest.json` is not recorded in $RIFF_HOME receipt ledger (re-run `riff verify`)"
                .into(),
        );
    };
    if entry.latest_receipt_sha256.as_deref() != Some(actual_sha.as_str())
        || entry.latest_receipt_digest.as_deref() != Some(workspace_digest)
        || entry.latest_receipt_harness_sha256.as_deref() != Some(harness_sha256)
        || entry.latest_receipt_verdict.as_deref() != Some(verdict)
    {
        return Err(
            "`.riff/evidence/latest.json` does not match the $RIFF_HOME verified receipt ledger (possible workspace tampering; re-run `riff verify`)"
                .into(),
        );
    }
    Ok(())
}

pub fn lock_contract_toml(workspace_root: &Path, contract_bytes: &[u8]) -> std::io::Result<String> {
    let digest = sha256_hex(contract_bytes);
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.contract_toml_sha256 = Some(digest.clone());
    entry.contract_locked_at = Some(unix_now());
    ledger.store()?;
    Ok(digest)
}

pub fn unlock_contract_toml(workspace_root: &Path) -> std::io::Result<()> {
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    if let Some(entry) = ledger.value.workspaces.get_mut(&key) {
        entry.contract_toml_sha256 = None;
        entry.contract_locked_at = None;
    }
    ledger.store()
}

pub fn check_contract_lock(
    workspace_root: &Path,
    contract_bytes: Option<&[u8]>,
) -> Result<Option<String>, TrustError> {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    let locked = ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.contract_toml_sha256.clone());

    match (locked, contract_bytes) {
        (Some(expected), Some(bytes)) => {
            let actual = sha256_hex(bytes);
            if actual != expected {
                return Err(TrustError::TamperedContract {
                    locked: expected,
                    actual,
                });
            }
            Ok(Some(actual))
        }
        (Some(expected), None) => Err(TrustError::TamperedContract {
            locked: expected,
            actual: "<deleted>".into(),
        }),
        (None, Some(bytes)) => Ok(Some(sha256_hex(bytes))),
        (None, None) => Ok(None),
    }
}

pub fn lock_task_contract(
    workspace_root: &Path,
    task_contract_bytes: &[u8],
) -> std::io::Result<String> {
    let digest = sha256_hex(task_contract_bytes);
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.task_contract_sha256 = Some(digest.clone());
    entry.task_contract_locked_at = Some(unix_now());
    ledger.store()?;
    Ok(digest)
}

pub fn unlock_task_contract(workspace_root: &Path) -> std::io::Result<()> {
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    if let Some(entry) = ledger.value.workspaces.get_mut(&key) {
        entry.task_contract_sha256 = None;
        entry.task_contract_locked_at = None;
    }
    ledger.store()
}

pub fn check_task_contract_lock(
    workspace_root: &Path,
    task_contract_bytes: Option<&[u8]>,
) -> Result<Option<String>, TrustError> {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    let locked = ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.task_contract_sha256.clone());

    match (locked, task_contract_bytes) {
        (Some(expected), Some(bytes)) => {
            let actual = sha256_hex(bytes);
            if actual != expected {
                return Err(TrustError::TamperedTaskContract {
                    locked: expected,
                    actual,
                });
            }
            Ok(Some(actual))
        }
        (Some(expected), None) => Err(TrustError::TamperedTaskContract {
            locked: expected,
            actual: "<deleted>".into(),
        }),
        (None, Some(bytes)) => Ok(Some(sha256_hex(bytes))),
        (None, None) => Ok(None),
    }
}

pub fn record_review_receipt(
    workspace_root: &Path,
    receipt_bytes: &[u8],
    workspace_digest: &str,
    verdict: &str,
) -> std::io::Result<String> {
    let receipt_sha = sha256_hex(receipt_bytes);
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.latest_review_sha256 = Some(receipt_sha.clone());
    entry.latest_review_digest = Some(workspace_digest.to_string());
    entry.latest_review_verdict = Some(verdict.to_string());
    ledger.store()?;
    Ok(receipt_sha)
}

pub fn verify_review_receipt(
    workspace_root: &Path,
    receipt_bytes: &[u8],
    workspace_digest: &str,
    verdict: &str,
) -> Result<(), String> {
    let actual_sha = sha256_hex(receipt_bytes);
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    let Some(entry) = ledger.workspaces.get(&key) else {
        return Err(
            "`.riff/evidence/review.json` is not recorded in $RIFF_HOME review ledger (re-run `riff verify review`)"
                .into(),
        );
    };
    if entry.latest_review_sha256.as_deref() != Some(actual_sha.as_str())
        || entry.latest_review_digest.as_deref() != Some(workspace_digest)
        || entry.latest_review_verdict.as_deref() != Some(verdict)
    {
        return Err(
            "`.riff/evidence/review.json` does not match the $RIFF_HOME review ledger (possible workspace tampering; re-run `riff verify review`)"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    #[test]
    fn modifying_verify_or_locked_contract_invalidates_hash_immediately() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-ledger");
        let ws = scratch_dir("trust-ws");

        assert!(matches!(
            check_verify_trust(&ws, b"version = 1\n"),
            Err(TrustError::UntrustedHarness { .. })
        ));

        trust_verify_toml(&ws, b"version = 1\n").unwrap();
        assert!(check_verify_trust(&ws, b"version = 1\n").is_ok());
        assert!(matches!(
            check_verify_trust(&ws, b"version = 1\n# injected\n"),
            Err(TrustError::ModifiedHarness { .. })
        ));

        lock_contract_toml(&ws, b"goal = 'ship'\n").unwrap();
        assert!(check_contract_lock(&ws, Some(b"goal = 'ship'\n")).is_ok());
        assert!(matches!(
            check_contract_lock(&ws, Some(b"goal = 'weakened'\n")),
            Err(TrustError::TamperedContract { .. })
        ));
        assert!(matches!(
            check_contract_lock(&ws, None),
            Err(TrustError::TamperedContract { .. })
        ));
    }

    #[test]
    fn task_contract_lock_and_review_receipt_ledger_detect_tampering() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-task-review");
        let ws = scratch_dir("trust-task-review-ws");

        // Unlocked task contract returns None when missing, Some(sha) when present.
        assert_eq!(check_task_contract_lock(&ws, None).unwrap(), None);
        let raw = b"version = 1\ngoal = \"task\"\n";
        let unlocked_sha = check_task_contract_lock(&ws, Some(raw)).unwrap().unwrap();
        assert_eq!(unlocked_sha, sha256_hex(raw));

        // Locking detects edits and deletion immediately.
        let locked_sha = lock_task_contract(&ws, raw).unwrap();
        assert_eq!(locked_sha, unlocked_sha);
        assert_eq!(
            check_task_contract_lock(&ws, Some(raw)).unwrap().as_deref(),
            Some(locked_sha.as_str())
        );
        assert!(matches!(
            check_task_contract_lock(&ws, Some(b"version = 1\ngoal = \"weakened\"\n")),
            Err(TrustError::TamperedTaskContract { .. })
        ));
        assert!(matches!(
            check_task_contract_lock(&ws, None),
            Err(TrustError::TamperedTaskContract { .. })
        ));

        // Unlocking clears the task lock without touching baseline contract lock.
        lock_contract_toml(&ws, b"version = 1\ngoal = \"base\"\n").unwrap();
        unlock_task_contract(&ws).unwrap();
        assert_eq!(check_task_contract_lock(&ws, None).unwrap(), None);
        assert!(
            check_contract_lock(&ws, Some(b"version = 1\ngoal = \"base\"\n")).is_ok(),
            "unlocking task contract must not affect baseline contract lock"
        );

        // Review receipt authenticity checks content hash, digest, and verdict.
        let review_bytes = br#"{"verdict":"PASS","workspaceDigest":"ws-sha256:abc"}"#;
        assert!(verify_review_receipt(&ws, review_bytes, "ws-sha256:abc", "PASS").is_err());
        let sha = record_review_receipt(&ws, review_bytes, "ws-sha256:abc", "PASS").unwrap();
        assert_eq!(sha, sha256_hex(review_bytes));
        assert!(verify_review_receipt(&ws, review_bytes, "ws-sha256:abc", "PASS").is_ok());
        assert!(
            verify_review_receipt(&ws, br#"{"tampered":true}"#, "ws-sha256:abc", "PASS").is_err()
        );
        assert!(verify_review_receipt(&ws, review_bytes, "ws-sha256:other", "PASS").is_err());
        assert!(verify_review_receipt(&ws, review_bytes, "ws-sha256:abc", "FAIL").is_err());
    }

    #[test]
    fn trust_ledger_stays_backward_compatible_with_legacy_json() {
        let legacy = r#"{
            "workspaces": {
                "/tmp/legacy-repo": {
                    "verifyTomlSha256": "aaa",
                    "verifyTrustedAt": 1700000000,
                    "contractTomlSha256": "bbb",
                    "contractLockedAt": 1700000001,
                    "latestReceiptSha256": "ccc",
                    "latestReceiptDigest": "ws-sha256:111",
                    "latestReceiptHarnessSha256": "aaa",
                    "latestReceiptVerdict": "PASS"
                }
            }
        }"#;
        let ledger: TrustLedger = serde_json::from_str(legacy).unwrap();
        let entry: &WorkspaceTrustEntry = ledger.workspaces.get("/tmp/legacy-repo").unwrap();
        assert_eq!(entry.verify_toml_sha256.as_deref(), Some("aaa"));
        assert_eq!(entry.contract_toml_sha256.as_deref(), Some("bbb"));
        assert_eq!(entry.task_contract_sha256, None);
        assert_eq!(entry.task_contract_locked_at, None);
        assert_eq!(entry.latest_review_sha256, None);
        assert_eq!(entry.latest_review_digest, None);
        assert_eq!(entry.latest_review_verdict, None);

        // Re-serializing omits unset optional fields cleanly.
        let val = serde_json::to_value(entry).unwrap();
        assert!(val.get("taskContractSha256").is_none());
        assert!(val.get("taskContractLockedAt").is_none());
        assert!(val.get("latestReviewSha256").is_none());
        assert!(val.get("latestReviewDigest").is_none());
        assert!(val.get("latestReviewVerdict").is_none());
    }
}
