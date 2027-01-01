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
use riff_core::workspace::{
    resolve_git_common_dir, resolve_git_worktree_rel_path, resolve_workspace_root, sha256_hex,
};

pub use riff_core::policy::{AGENT_SESSION_ENV_VARS, active_agent_session_env};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_common_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired_globs_approved_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_receipt_remote_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_receipt_remote_synced_at: Option<u64>,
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

fn canonical_git_common_dir(workspace_root: &Path) -> Option<String> {
    resolve_git_common_dir(workspace_root).map(|p| p.to_string_lossy().into_owned())
}

/// Removes stale workspace entries whose directory no longer exists on disk,
/// always preserving `keep_key`.
fn prune_stale_entries(ledger: &mut TrustLedger, keep_key: &str) {
    ledger
        .workspaces
        .retain(|path, _| path == keep_key || Path::new(path).exists());
}

fn entry_matches_sibling_worktree(
    path_key: &str,
    entry: &WorkspaceTrust,
    common_dir: &str,
    rel_path: &str,
) -> bool {
    let common_ok = if let Some(ref recorded) = entry.git_common_dir {
        recorded == common_dir
    } else {
        // Backwards compatibility for entries trusted before `gitCommonDir` was recorded.
        let path = Path::new(path_key);
        path.exists() && canonical_git_common_dir(path).as_deref() == Some(common_dir)
    };
    if !common_ok {
        return false;
    }

    if let Some(ref recorded_rel) = entry.workspace_rel_path {
        return recorded_rel == rel_path;
    }
    // Backwards compatibility for entries trusted before `workspaceRelPath` was recorded:
    // require the directory to still exist on disk and match the same worktree-relative path.
    let path = Path::new(path_key);
    path.exists() && resolve_git_worktree_rel_path(path).as_deref() == Some(rel_path)
}

pub fn trust_verify_toml(workspace_root: &Path, verify_bytes: &[u8]) -> std::io::Result<String> {
    let digest = sha256_hex(verify_bytes);
    let key = canonical_key(workspace_root);
    let common_dir = canonical_git_common_dir(workspace_root);
    let rel_path = resolve_git_worktree_rel_path(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    prune_stale_entries(&mut ledger.value, &key);
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.verify_toml_sha256 = Some(digest.clone());
    entry.verify_trusted_at = Some(unix_now());
    entry.git_common_dir = common_dir;
    entry.workspace_rel_path = rel_path;
    ledger.store()?;
    Ok(digest)
}

fn sibling_trusted_hashes<'a>(
    ledger: &'a TrustLedger,
    workspace_root: &Path,
    self_key: &'a str,
) -> impl Iterator<Item = &'a str> {
    let common_dir = canonical_git_common_dir(workspace_root);
    let rel_path = resolve_git_worktree_rel_path(workspace_root);
    ledger
        .workspaces
        .iter()
        .filter_map(move |(other_key, other_entry)| {
            let common_dir = common_dir.as_deref()?;
            let rel_path = rel_path.as_deref()?;
            if other_key == self_key {
                return None;
            }
            let other_sha = other_entry.verify_toml_sha256.as_deref()?;
            entry_matches_sibling_worktree(other_key, other_entry, common_dir, rel_path)
                .then_some(other_sha)
        })
}

pub fn check_verify_trust(
    workspace_root: &Path,
    verify_bytes: &[u8],
) -> Result<String, TrustError> {
    let actual = sha256_hex(verify_bytes);
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    if let Some(trusted) = ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.verify_toml_sha256.as_deref())
    {
        return if trusted == actual {
            Ok(actual)
        } else {
            Err(TrustError::ModifiedHarness {
                trusted: trusted.to_string(),
                actual,
            })
        };
    }

    // Automatic worktree trust inheritance: if another trusted worktree shares
    // the exact same `git_common_dir`, `workspace_rel_path`, AND byte-identical
    // `.riff/verify.toml` SHA-256, inherit trust automatically. If a sibling at
    // the same worktree-relative path trusted a different hash, reject with
    // `ModifiedHarness`.
    let mut sibling_trusted: Option<&str> = None;
    for other_sha in sibling_trusted_hashes(&ledger, workspace_root, &key) {
        if other_sha == actual {
            return Ok(actual);
        }
        if sibling_trusted.is_none() {
            sibling_trusted = Some(other_sha);
        }
    }
    if let Some(trusted) = sibling_trusted {
        return Err(TrustError::ModifiedHarness {
            trusted: trusted.to_string(),
            actual,
        });
    }

    // If this worktree previously verified an inherited harness (recorded via
    // `latest_receipt_harness_sha256`) and the original sibling worktree was
    // later removed/pruned, a modified `.riff/verify.toml` must still be
    // flagged as `ModifiedHarness` rather than falling back to `UntrustedHarness`.
    if let Some(prior_receipt_sha) = ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.latest_receipt_harness_sha256.as_deref())
        && prior_receipt_sha != actual
    {
        return Err(TrustError::ModifiedHarness {
            trusted: prior_receipt_sha.to_string(),
            actual,
        });
    }

    Err(TrustError::UntrustedHarness { actual })
}

pub fn trusted_harness_sha256(workspace_root: &Path) -> Option<String> {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    ledger.workspaces.get(&key).and_then(|w| {
        w.verify_toml_sha256
            .clone()
            .or_else(|| w.latest_receipt_harness_sha256.clone())
    })
}

/// Returns a trusted `.riff/verify.toml` SHA-256 recorded for a sibling Git
/// worktree sharing the same `git_common_dir` as `workspace_root`.
pub fn sibling_trusted_harness_sha256(workspace_root: &Path) -> Option<String> {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    sibling_trusted_hashes(&ledger, workspace_root, &key)
        .next()
        .map(str::to_string)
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
    prune_stale_entries(&mut ledger.value, &key);
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.latest_receipt_sha256 = Some(receipt_sha.clone());
    entry.latest_receipt_digest = Some(workspace_digest.to_string());
    entry.latest_receipt_harness_sha256 = Some(harness_sha256.to_string());
    entry.latest_receipt_verdict = Some(verdict.to_string());
    entry.latest_receipt_remote_host = None;
    entry.latest_receipt_remote_synced_at = None;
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
    let common_dir = canonical_git_common_dir(workspace_root);
    let rel_path = resolve_git_worktree_rel_path(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    prune_stale_entries(&mut ledger.value, &key);
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.contract_toml_sha256 = Some(digest.clone());
    entry.contract_locked_at = Some(unix_now());
    entry.git_common_dir = common_dir;
    entry.workspace_rel_path = rel_path;
    // Ordinary `riff contract lock` never grants or widens `retired_globs` approval;
    // preserve an existing approval ONLY if the locked contract content is unchanged.
    if entry.retired_globs_approved_sha256.as_deref() != Some(digest.as_str()) {
        entry.retired_globs_approved_sha256 = None;
    }
    ledger.store()?;
    Ok(digest)
}

/// Locks `.riff/contract.toml` AND records explicit human-only approval for its
/// `retired_globs` test-retirement waiver.
///
/// Fails closed whenever running inside an active agent session (any variable
/// in [`AGENT_SESSION_ENV_VARS`] is set and non-empty).
pub fn lock_contract_toml_with_retirement_approval(
    workspace_root: &Path,
    contract_bytes: &[u8],
) -> Result<String, String> {
    if let Some(env_var) = active_agent_session_env() {
        return Err(format!(
            "refusing `--approve-retirement` inside active agent session (`{env_var}` is set); test retirement waivers (`retired_globs`) require direct human approval outside any agent session"
        ));
    }
    let digest = sha256_hex(contract_bytes);
    let key = canonical_key(workspace_root);
    let common_dir = canonical_git_common_dir(workspace_root);
    let rel_path = resolve_git_worktree_rel_path(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path()).map_err(|e| e.to_string())?;
    prune_stale_entries(&mut ledger.value, &key);
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.contract_toml_sha256 = Some(digest.clone());
    entry.contract_locked_at = Some(unix_now());
    entry.git_common_dir = common_dir;
    entry.workspace_rel_path = rel_path;
    entry.retired_globs_approved_sha256 = Some(digest.clone());
    ledger.store().map_err(|e| e.to_string())?;
    Ok(digest)
}

fn sibling_locked_contract_hashes<'a>(
    ledger: &'a TrustLedger,
    workspace_root: &Path,
    self_key: &'a str,
) -> impl Iterator<Item = &'a str> {
    let common_dir = canonical_git_common_dir(workspace_root);
    let rel_path = resolve_git_worktree_rel_path(workspace_root);
    ledger
        .workspaces
        .iter()
        .filter_map(move |(other_key, other_entry)| {
            let common_dir = common_dir.as_deref()?;
            let rel_path = rel_path.as_deref()?;
            if other_key == self_key {
                return None;
            }
            let other_sha = other_entry.contract_toml_sha256.as_deref()?;
            entry_matches_sibling_worktree(other_key, other_entry, common_dir, rel_path)
                .then_some(other_sha)
        })
}

fn sibling_retired_approved_hashes<'a>(
    ledger: &'a TrustLedger,
    workspace_root: &Path,
    self_key: &'a str,
) -> impl Iterator<Item = &'a str> {
    let common_dir = canonical_git_common_dir(workspace_root);
    let rel_path = resolve_git_worktree_rel_path(workspace_root);
    ledger
        .workspaces
        .iter()
        .filter_map(move |(other_key, other_entry)| {
            let common_dir = common_dir.as_deref()?;
            let rel_path = rel_path.as_deref()?;
            if other_key == self_key {
                return None;
            }
            let other_sha = other_entry.retired_globs_approved_sha256.as_deref()?;
            entry_matches_sibling_worktree(other_key, other_entry, common_dir, rel_path)
                .then_some(other_sha)
        })
}

/// Returns a locked `contract.toml` SHA-256 recorded for a sibling Git worktree
/// sharing the same `git_common_dir` and `workspace_rel_path` as `workspace_root`.
pub fn sibling_locked_contract_sha256(workspace_root: &Path) -> Option<String> {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    sibling_locked_contract_hashes(&ledger, workspace_root, &key)
        .next()
        .map(str::to_string)
}

pub fn unlock_contract_toml(workspace_root: &Path) -> std::io::Result<()> {
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    prune_stale_entries(&mut ledger.value, &key);
    if let Some(entry) = ledger.value.workspaces.get_mut(&key) {
        entry.contract_toml_sha256 = None;
        entry.contract_locked_at = None;
        entry.retired_globs_approved_sha256 = None;
    }
    ledger.store()
}

/// Returns `true` iff `.riff/contract.toml` (or an inherited Vault / SiblingMain
/// contract for the same Git repository) has an active human lock in
/// `$RIFF_HOME/state/trusted_harnesses.json` AND `contract_bytes` matches the
/// locked SHA-256 hash.
pub fn is_contract_human_locked(workspace_root: &Path, contract_bytes: &[u8]) -> bool {
    let actual = sha256_hex(contract_bytes);
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    if let Some(expected) = ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.contract_toml_sha256.as_deref())
    {
        return actual == expected;
    }
    sibling_locked_contract_hashes(&ledger, workspace_root, &key).any(|sha| sha == actual)
}

/// Returns `true` iff `.riff/contract.toml` (or an inherited Vault / SiblingMain
/// contract for the same Git repository) has explicit human-only
/// `--approve-retirement` authorization recorded in `$RIFF_HOME` matching
/// `contract_bytes`'s SHA-256 hash.
pub fn is_retired_globs_human_approved(workspace_root: &Path, contract_bytes: &[u8]) -> bool {
    let actual = sha256_hex(contract_bytes);
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    if let Some(own) = ledger.workspaces.get(&key)
        && own.contract_toml_sha256.is_some()
    {
        return own.retired_globs_approved_sha256.as_deref() == Some(actual.as_str());
    }
    sibling_retired_approved_hashes(&ledger, workspace_root, &key).any(|sha| sha == actual)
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
        (None, Some(bytes)) => {
            let actual = sha256_hex(bytes);
            let mut sibling_locked: Option<&str> = None;
            for other_sha in sibling_locked_contract_hashes(&ledger, workspace_root, &key) {
                if other_sha == actual {
                    return Ok(Some(actual));
                }
                if sibling_locked.is_none() {
                    sibling_locked = Some(other_sha);
                }
            }
            if let Some(expected) = sibling_locked {
                return Err(TrustError::TamperedContract {
                    locked: expected.to_string(),
                    actual,
                });
            }
            Ok(Some(actual))
        }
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
    prune_stale_entries(&mut ledger.value, &key);
    let entry = ledger.value.workspaces.entry(key).or_default();
    entry.task_contract_sha256 = Some(digest.clone());
    entry.task_contract_locked_at = Some(unix_now());
    ledger.store()?;
    Ok(digest)
}

pub fn unlock_task_contract(workspace_root: &Path) -> std::io::Result<()> {
    let key = canonical_key(workspace_root);
    let mut ledger = Locked::<TrustLedger>::open(trust_ledger_path())?;
    prune_stale_entries(&mut ledger.value, &key);
    if let Some(entry) = ledger.value.workspaces.get_mut(&key) {
        entry.task_contract_sha256 = None;
        entry.task_contract_locked_at = None;
    }
    ledger.store()
}

/// Returns `true` iff `.riff/task-contract.toml` has an active lock entry in
/// `$RIFF_HOME/state/trusted_harnesses.json` AND `task_contract_bytes` matches
/// the locked SHA-256 hash.
pub fn is_task_contract_locked(workspace_root: &Path, task_contract_bytes: &[u8]) -> bool {
    let key = canonical_key(workspace_root);
    let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
    let Some(expected) = ledger
        .workspaces
        .get(&key)
        .and_then(|w| w.task_contract_sha256.as_deref())
    else {
        return false;
    };
    sha256_hex(task_contract_bytes) == expected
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
    prune_stale_entries(&mut ledger.value, &key);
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
        assert!(val.get("gitCommonDir").is_none());
        assert!(val.get("workspaceRelPath").is_none());
        assert!(val.get("retiredGlobsApprovedSha256").is_none());
        assert!(val.get("latestReceiptRemoteHost").is_none());
        assert!(val.get("latestReceiptRemoteSyncedAt").is_none());
    }

    #[test]
    fn secondary_worktree_inherits_trust_for_identical_hash_and_rejects_mismatch_or_other_repo() {
        use std::process::Command;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-worktree-inherit");
        let main_wt = scratch_dir("trust-wt-main");
        let wt_parent = scratch_dir("trust-wt-parent");
        let secondary_wt = wt_parent.join("feat-branch");
        let unrelated_repo = scratch_dir("trust-wt-unrelated");

        let manifest = b"version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n";
        let modified =
            b"version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"echo evil\"\n";

        for repo in [&main_wt, &unrelated_repo] {
            std::fs::create_dir_all(repo.join(".riff")).unwrap();
            std::fs::write(repo.join(".riff/verify.toml"), manifest).unwrap();
            for args in [
                vec!["init", "-q"],
                vec!["config", "user.email", "t@example.com"],
                vec!["config", "user.name", "T"],
                vec!["add", "."],
                vec!["commit", "-q", "-m", "init"],
            ] {
                assert!(
                    Command::new("git")
                        .args(&args)
                        .current_dir(repo)
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/wt-trust",
                    &secondary_wt.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        // Trust only the primary worktree.
        let sha = trust_verify_toml(&main_wt, manifest).unwrap();
        let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
        let main_entry = ledger
            .workspaces
            .get(&canonical_key(&main_wt))
            .expect("main entry");
        assert!(main_entry.git_common_dir.is_some());

        // 1. Secondary worktree with byte-identical verify.toml inherits trust automatically!
        assert_eq!(check_verify_trust(&secondary_wt, manifest).unwrap(), sha);

        // 2. Secondary worktree with a modified verify.toml is rejected (hash mismatch)!
        assert!(matches!(
            check_verify_trust(&secondary_wt, modified),
            Err(TrustError::ModifiedHarness { .. })
        ));

        // 3. Unrelated repository with byte-identical verify.toml does NOT inherit trust!
        assert!(matches!(
            check_verify_trust(&unrelated_repo, manifest),
            Err(TrustError::UntrustedHarness { .. })
        ));

        // 4. Receipts and task contracts stay strictly per-worktree (never shared!).
        let receipt_bytes = br#"{"verdict":"PASS","workspaceDigest":"ws-sha256:aaa"}"#;
        record_verified_receipt(&main_wt, receipt_bytes, "ws-sha256:aaa", &sha, "PASS").unwrap();
        assert!(
            verify_receipt_authenticity(&main_wt, receipt_bytes, "ws-sha256:aaa", &sha, "PASS")
                .is_ok()
        );
        assert!(
            verify_receipt_authenticity(
                &secondary_wt,
                receipt_bytes,
                "ws-sha256:aaa",
                &sha,
                "PASS"
            )
            .is_err(),
            "receipts must remain strictly per-worktree"
        );

        let task_bytes = b"version = 1\ngoal = \"wt1 task\"\n";
        lock_task_contract(&main_wt, task_bytes).unwrap();
        assert!(check_task_contract_lock(&main_wt, None).is_err());
        assert_eq!(
            check_task_contract_lock(&secondary_wt, None).unwrap(),
            None,
            "task contract locks must remain strictly per-worktree"
        );

        // 5. Removing a worktree prunes its stale entry on the next ledger write.
        trust_verify_toml(&secondary_wt, manifest).unwrap();
        let sec_key = canonical_key(&secondary_wt);
        let before_prune: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
        assert!(before_prune.workspaces.contains_key(&sec_key));

        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "remove",
                    "--force",
                    &secondary_wt.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );
        assert!(!secondary_wt.exists());
        trust_verify_toml(&main_wt, manifest).unwrap();
        let after_prune: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
        assert!(
            !after_prune.workspaces.contains_key(&sec_key),
            "deleted worktree path should be pruned on ledger write"
        );
        assert!(
            after_prune
                .workspaces
                .contains_key(&canonical_key(&main_wt))
        );
    }

    #[test]
    fn trusted_harness_sha256_falls_back_to_receipt_and_sibling_lookup_matches_common_dir() {
        use std::process::Command;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-sibling-lookup");
        let main_wt = scratch_dir("trust-sib-main");
        let wt_parent = scratch_dir("trust-sib-parent");
        let secondary_wt = wt_parent.join("feat-sib");
        let unrelated_repo = scratch_dir("trust-sib-unrelated");
        let non_git = scratch_dir("trust-sib-nongit");

        let manifest = b"version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n";

        for repo in [&main_wt, &unrelated_repo] {
            std::fs::create_dir_all(repo.join(".riff")).unwrap();
            std::fs::write(repo.join(".riff/verify.toml"), manifest).unwrap();
            for args in [
                vec!["init", "-q"],
                vec!["config", "user.email", "t@example.com"],
                vec!["config", "user.name", "T"],
                vec!["add", "."],
                vec!["commit", "-q", "-m", "init"],
            ] {
                assert!(
                    Command::new("git")
                        .args(&args)
                        .current_dir(repo)
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/sib",
                    &secondary_wt.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        assert_eq!(trusted_harness_sha256(&main_wt), None);
        assert_eq!(sibling_trusted_harness_sha256(&secondary_wt), None);

        let sha = trust_verify_toml(&main_wt, manifest).unwrap();

        // Main worktree finds its own trusted hash, not itself as a sibling.
        assert_eq!(
            trusted_harness_sha256(&main_wt).as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(sibling_trusted_harness_sha256(&main_wt), None);

        // Secondary linked worktree has no own entry yet, but sibling lookup resolves main's hash.
        assert_eq!(trusted_harness_sha256(&secondary_wt), None);
        assert_eq!(
            sibling_trusted_harness_sha256(&secondary_wt).as_deref(),
            Some(sha.as_str())
        );

        // Unrelated repo and non-git directories never inherit a sibling hash.
        assert_eq!(sibling_trusted_harness_sha256(&unrelated_repo), None);
        assert_eq!(sibling_trusted_harness_sha256(&non_git), None);

        // Once the secondary worktree records a verified receipt (without its own `verify_toml_sha256`),
        // `trusted_harness_sha256` falls back to `latest_receipt_harness_sha256`.
        let receipt_bytes = br#"{"verdict":"PASS","workspaceDigest":"ws-sha256:bbb"}"#;
        record_verified_receipt(&secondary_wt, receipt_bytes, "ws-sha256:bbb", &sha, "PASS")
            .unwrap();
        let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
        let sec_entry = ledger
            .workspaces
            .get(&canonical_key(&secondary_wt))
            .expect("secondary entry");
        assert_eq!(sec_entry.verify_toml_sha256, None);
        assert_eq!(
            trusted_harness_sha256(&secondary_wt).as_deref(),
            Some(sha.as_str())
        );
    }

    #[test]
    fn nested_subproject_never_inherits_parent_repo_trust_while_matching_worktree_subproject_does()
    {
        use std::process::Command;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-subproject-isolation");
        let repo = scratch_dir("trust-subproj-repo");
        let sub_a = repo.join("packages/app-a");
        let sub_b = repo.join("packages/app-b");
        let wt_parent = scratch_dir("trust-subproj-wt-parent");
        let wt2 = wt_parent.join("wt2");

        let manifest = b"version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n";
        let sub_manifest =
            b"version = 1\n[[probes]]\nid = \"sub\"\nkind = \"command\"\ncmd = \"true\"\n";

        std::fs::create_dir_all(repo.join(".riff")).unwrap();
        std::fs::create_dir_all(sub_a.join(".riff")).unwrap();
        std::fs::create_dir_all(sub_b.join(".riff")).unwrap();
        std::fs::write(repo.join(".riff/verify.toml"), manifest).unwrap();
        std::fs::write(sub_a.join(".riff/verify.toml"), manifest).unwrap();
        std::fs::write(sub_b.join(".riff/verify.toml"), sub_manifest).unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/subproj-wt",
                    &wt2.to_string_lossy(),
                ])
                .current_dir(&repo)
                .status()
                .unwrap()
                .success()
        );

        // Trust ONLY the parent repo root.
        let root_sha = trust_verify_toml(&repo, manifest).unwrap();

        // Sibling worktree root shares `git_common_dir` AND `workspace_rel_path == ""` -> inherits!
        assert_eq!(check_verify_trust(&wt2, manifest).unwrap(), root_sha);

        // Nested subproject with BYTE-IDENTICAL `.riff/verify.toml` MUST NOT inherit parent trust!
        assert!(matches!(
            check_verify_trust(&sub_a, manifest),
            Err(TrustError::UntrustedHarness { .. })
        ));
        assert_eq!(sibling_trusted_harness_sha256(&sub_a), None);

        // Nested subproject with DIFFERENT `.riff/verify.toml` is Untrusted (NOT ModifiedHarness against parent).
        assert!(matches!(
            check_verify_trust(&sub_b, sub_manifest),
            Err(TrustError::UntrustedHarness { .. })
        ));

        // Once `packages/app-a` is explicitly trusted, its corresponding path in `wt2` inherits,
        // while `packages/app-b` in `wt2` STILL does not!
        let sub_a_sha = trust_verify_toml(&sub_a, manifest).unwrap();
        assert_eq!(
            check_verify_trust(&wt2.join("packages/app-a"), manifest).unwrap(),
            sub_a_sha
        );
        assert!(matches!(
            check_verify_trust(&wt2.join("packages/app-b"), manifest),
            Err(TrustError::UntrustedHarness { .. })
        ));
    }

    #[test]
    fn retired_globs_approval_requires_explicit_non_agent_approval_and_clears_on_contract_change() {
        use riff_core::test_env::EnvVarGuard;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-retired-approval");
        let ws = scratch_dir("trust-retired-ws");

        let _guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|name| EnvVarGuard::unset(name))
            .collect();

        let c1 =
            b"version = 1\ngoal = \"v1\"\n[boundaries]\nretired_globs = [\"tests/legacy/**\"]\n";
        let c2 = b"version = 1\ngoal = \"v1\"\n[boundaries]\nretired_globs = [\"tests/**\"]\n";

        // 1. Ordinary `lock_contract_toml` locks contract but NEVER approves `retired_globs`.
        lock_contract_toml(&ws, c1).unwrap();
        assert!(is_contract_human_locked(&ws, c1));
        assert!(!is_retired_globs_human_approved(&ws, c1));

        // 2. Inside any agent session env var, `--approve-retirement` MUST fail closed!
        for env_var in AGENT_SESSION_ENV_VARS {
            let _agent = EnvVarGuard::set(env_var, "active-session");
            let err = lock_contract_toml_with_retirement_approval(&ws, c1).unwrap_err();
            assert!(err.contains(env_var), "{err}");
            assert!(!is_retired_globs_human_approved(&ws, c1));
        }

        // 3. Outside any agent session, explicit human approval succeeds.
        let sha1 = lock_contract_toml_with_retirement_approval(&ws, c1).unwrap();
        assert!(is_contract_human_locked(&ws, c1));
        assert!(is_retired_globs_human_approved(&ws, c1));
        assert!(!is_retired_globs_human_approved(&ws, c2));

        // 4. Re-running ordinary `lock_contract_toml` on identical content preserves approval.
        assert_eq!(lock_contract_toml(&ws, c1).unwrap(), sha1);
        assert!(is_retired_globs_human_approved(&ws, c1));

        // 5. Expanding `retired_globs` and running ordinary `lock_contract_toml` clears approval!
        lock_contract_toml(&ws, c2).unwrap();
        assert!(is_contract_human_locked(&ws, c2));
        assert!(!is_retired_globs_human_approved(&ws, c2));
        assert!(!is_retired_globs_human_approved(&ws, c1));

        // 6. Unlocking clears both lock and retirement approval.
        lock_contract_toml_with_retirement_approval(&ws, c2).unwrap();
        assert!(is_retired_globs_human_approved(&ws, c2));
        unlock_contract_toml(&ws).unwrap();
        assert!(!is_contract_human_locked(&ws, c2));
        assert!(!is_retired_globs_human_approved(&ws, c2));
    }

    #[test]
    fn contract_lock_and_retirement_approval_inherit_across_linked_worktrees_and_detect_tampering()
    {
        use riff_core::test_env::EnvVarGuard;
        use std::process::Command;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("trust-contract-wt-inherit");
        let _guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|name| EnvVarGuard::unset(name))
            .collect();

        let main_wt = scratch_dir("trust-cwt-main");
        let wt_parent = scratch_dir("trust-cwt-parent");
        let secondary_wt = wt_parent.join("feat-cwt");
        let unrelated_repo = scratch_dir("trust-cwt-unrelated");

        for repo in [&main_wt, &unrelated_repo] {
            std::fs::write(repo.join("app.rs"), "pub fn ok() {}\n").unwrap();
            for args in [
                vec!["init", "-q"],
                vec!["config", "user.email", "t@example.com"],
                vec!["config", "user.name", "T"],
                vec!["add", "."],
                vec!["commit", "-q", "-m", "init"],
            ] {
                assert!(
                    Command::new("git")
                        .args(&args)
                        .current_dir(repo)
                        .status()
                        .unwrap()
                        .success()
                );
            }
        }
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/cwt",
                    &secondary_wt.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        let contract =
            b"version = 1\ngoal = \"Ship\"\n[boundaries]\nretired_globs = [\"tests/old/**\"]\n";
        let tampered = b"version = 1\ngoal = \"Weakened\"\n";

        let sha = lock_contract_toml_with_retirement_approval(&main_wt, contract).unwrap();
        let ledger: TrustLedger = riff_core::state::peek_json(&trust_ledger_path());
        let main_entry = ledger
            .workspaces
            .get(&canonical_key(&main_wt))
            .expect("main entry");
        assert!(main_entry.git_common_dir.is_some());
        assert_eq!(main_entry.workspace_rel_path.as_deref(), Some(""));

        // Linked worktree inherits lock and retirement approval for identical contract bytes.
        assert_eq!(
            check_contract_lock(&secondary_wt, Some(contract))
                .unwrap()
                .as_deref(),
            Some(sha.as_str())
        );
        assert!(is_contract_human_locked(&secondary_wt, contract));
        assert!(is_retired_globs_human_approved(&secondary_wt, contract));
        assert_eq!(
            sibling_locked_contract_sha256(&secondary_wt).as_deref(),
            Some(sha.as_str())
        );

        // Tampered contract in linked worktree fails closed with TamperedContract!
        assert!(matches!(
            check_contract_lock(&secondary_wt, Some(tampered)),
            Err(TrustError::TamperedContract { .. })
        ));
        assert!(!is_contract_human_locked(&secondary_wt, tampered));
        assert!(!is_retired_globs_human_approved(&secondary_wt, tampered));

        // Unrelated repo does NOT inherit lock or retirement approval.
        assert!(!is_contract_human_locked(&unrelated_repo, contract));
        assert!(!is_retired_globs_human_approved(&unrelated_repo, contract));
        assert_eq!(sibling_locked_contract_sha256(&unrelated_repo), None);
    }
}
