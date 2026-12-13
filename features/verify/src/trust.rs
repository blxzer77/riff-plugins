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
}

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
}
