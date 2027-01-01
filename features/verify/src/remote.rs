//! SSH remote verification offload runner (`riff verify run --remote`).
//!
//! Syncs the local workspace to a dedicated per-workspace staging directory on
//! an SSH target (preferring incremental `rsync -az --delete` with exclusions
//! to preserve remote build caches such as `target/` and `node_modules/`, and
//! falling back cleanly to a streaming `tar -czf - | ssh ... tar -xzf -` pipe
//! when `rsync` is unavailable), stages the locally-resolved & locally-trusted
//! `verify.toml` (and optional `contract.toml`), executes remote verification
//! with zero shell-injection risk, fetches back the receipt, verifies local and
//! remote digest integrity (failing closed on any drift or harness mismatch),
//! enforces local Git-aware contract/anti-weakening checks, and persists the
//! verified receipt locally via [`crate::evidence::write_receipt`].

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use riff_core::runtime::shell_quote;
pub use riff_core::settings::validate_ssh_host;
use riff_core::settings::{RemoteRunnerSettings, validate_remote_path_arg};
use riff_core::state::{Locked, SessionId, set_private, unix_now};
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event, workspace_id, workspace_name};
use riff_core::workspace::{
    WorkspaceSnapshot, compute_digest, diff_against_base, ensure_no_symlink_components,
    resolve_workspace_root, scan_diff_for_test_weakening, sha256_hex,
};

use crate::contract::{CONTRACT_REL_PATH, evaluate_contract, resolve_contract_toml};
use crate::evidence::{
    EVIDENCE_DIR_REL, EvidenceReceipt, LATEST_RECEIPT_REL, Verdict, write_receipt,
};
use crate::gate::clear_gate_blocks_on_pass;
use crate::harness::{
    HarnessSource, ProbeTier, ResolvedFile, VERIFY_REL_PATH, is_safe_vault_helper_filename,
    read_resolved_file, resolve_harness_dir, resolve_verify_toml, sibling_main_workspace_root,
};
use crate::overlay::TASK_CONTRACT_REL_PATH;
use crate::trust::{
    check_contract_lock, check_task_contract_lock, check_verify_trust, trust_ledger_path,
};

/// Paths excluded when syncing a local workspace to a remote verification host.
/// Mirrors `riff_core::workspace` digest exclusions so remote `target/`,
/// `node_modules/`, and `.venv/` caches survive incremental `rsync --delete`
/// runs while local `.git` metadata, `.riff/evidence/`, and contracts (which
/// are always evaluated locally with full Git and `$RIFF_HOME` lock context)
/// never leak across.
pub const REMOTE_SYNC_EXCLUDES: &[&str] = &[
    ".git",
    ".riff/evidence",
    ".riff/tmp",
    ".riff/contract.toml",
    ".riff/task-contract.toml",
    ".workspace",
    "target",
    "node_modules",
    ".pytest_cache",
    "__pycache__",
    ".venv",
];

const RSYNC_EXCLUDES: &[&str] = &[
    "/.git",
    "/.riff/evidence",
    "/.riff/tmp",
    "/.riff/contract.toml",
    "/.riff/task-contract.toml",
    "/.workspace",
    "/target",
    "/node_modules",
    "/.pytest_cache",
    "/.venv",
    "__pycache__",
];

const TAR_EXCLUDES: &[&str] = &[
    "./.git",
    "./.riff/evidence",
    "./.riff/tmp",
    "./.riff/contract.toml",
    "./.riff/task-contract.toml",
    "./.workspace",
    "./target",
    "./node_modules",
    "./.pytest_cache",
    "./.venv",
    "__pycache__",
];

const REMOTE_PRE_STATUS_REL: &str = ".riff/tmp/remote-pre-status.json";
const REMOTE_POST_STATUS_REL: &str = ".riff/tmp/remote-post-status.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteTarget {
    /// SSH host alias or `[user@]hostname` (validated via [`validate_ssh_host`]).
    pub host: String,
    /// Remote `riff` binary path or command name (default `"~/.local/bin/riff"`).
    pub remote_riff_bin: String,
    /// Base staging directory on the remote host (default `"/tmp/riff-remote-verify"`).
    pub remote_root_dir: String,
    /// Overall SSH verification timeout in seconds (clamped `30..=3600`, default `600`).
    pub timeout_secs: u64,
}

impl RemoteTarget {
    pub fn new(host: impl Into<String>) -> Result<Self, String> {
        let target = Self {
            host: host.into(),
            remote_riff_bin: RemoteRunnerSettings::DEFAULT_REMOTE_RIFF_BIN.into(),
            remote_root_dir: RemoteRunnerSettings::DEFAULT_REMOTE_ROOT_DIR.into(),
            timeout_secs: RemoteRunnerSettings::DEFAULT_TIMEOUT_SECS,
        };
        target.validate()?;
        Ok(target)
    }

    pub fn from_settings(settings: &RemoteRunnerSettings) -> Result<Self, String> {
        settings.validate()?;
        Ok(Self {
            host: settings.host().to_string(),
            remote_riff_bin: settings.remote_riff_bin().to_string(),
            remote_root_dir: settings.remote_root_dir().to_string(),
            timeout_secs: settings.timeout_secs(),
        })
    }

    /// Resolves a [`RemoteTarget`] from an optional CLI `--remote <host>`
    /// override and optional `$RIFF_HOME/config.json` `verify.remoteRunner`.
    pub fn from_host_and_settings(
        host_override: Option<&str>,
        settings: Option<&RemoteRunnerSettings>,
    ) -> Result<Self, String> {
        let host = host_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| settings.map(|s| s.host().to_string()))
            .ok_or_else(|| {
                "no remote SSH host configured: pass `--remote <host>` or set `verify.remoteRunner.host` in `$RIFF_HOME/config.json`"
                    .to_string()
            })?;
        let target = Self {
            host,
            remote_riff_bin: settings
                .map(|s| s.remote_riff_bin().to_string())
                .unwrap_or_else(|| RemoteRunnerSettings::DEFAULT_REMOTE_RIFF_BIN.into()),
            remote_root_dir: settings
                .map(|s| s.remote_root_dir().to_string())
                .unwrap_or_else(|| RemoteRunnerSettings::DEFAULT_REMOTE_ROOT_DIR.into()),
            timeout_secs: settings
                .map(RemoteRunnerSettings::timeout_secs)
                .unwrap_or(RemoteRunnerSettings::DEFAULT_TIMEOUT_SECS),
        };
        target.validate()?;
        Ok(target)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_ssh_host(&self.host)?;
        validate_remote_path_arg("remoteRiffBin", &self.remote_riff_bin, false)?;
        validate_remote_path_arg("remoteRootDir", &self.remote_root_dir, true)?;
        Ok(())
    }

    pub fn effective_timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs.clamp(30, 3_600))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteRunOptions {
    pub probe_filter: Option<String>,
    pub force_full: bool,
    pub tier: Option<ProbeTier>,
    pub no_cache: bool,
    pub session_override: Option<String>,
    pub host_override: Option<String>,
    pub model_override: Option<String>,
    /// Override the SSH executable (defaults to `"ssh"`; intended for tests).
    pub ssh_bin: Option<String>,
    /// Override the rsync executable (defaults to `"rsync"`; intended for tests).
    pub rsync_bin: Option<String>,
    /// Force the `tar` streaming fallback even when `rsync` is installed.
    pub force_tar_sync: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncMethod {
    Rsync,
    Tar,
}

impl SyncMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            SyncMethod::Rsync => "rsync",
            SyncMethod::Tar => "tar",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RemoteVerifyResult {
    pub receipt: EvidenceReceipt,
    pub remote_host: String,
    pub remote_workspace_dir: String,
    pub sync_method: SyncMethod,
    pub sync_duration_ms: u64,
    pub run_duration_ms: u64,
    pub persisted_latest: bool,
}

/// Computes a deterministic, shell-safe per-workspace directory slug
/// (`<sanitized-basename>-<sha256_16>`) derived from the canonical local
/// workspace path so repeated runs reuse remote build caches (`target/`,
/// `node_modules/`) while sibling worktrees never clobber each other.
pub fn remote_workspace_slug(workspace_root: &Path) -> String {
    let root = resolve_workspace_root(workspace_root);
    let canonical = std::fs::canonicalize(&root).unwrap_or(root);
    let raw_name = canonical
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut prefix = String::new();
    let mut prev_dash = false;
    for ch in raw_name.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '_' {
            prefix.push(c);
            prev_dash = false;
        } else if !prev_dash && !prefix.is_empty() {
            prefix.push('-');
            prev_dash = true;
        }
        if prefix.len() >= 32 {
            break;
        }
    }
    let prefix = prefix.trim_matches(|c| c == '-' || c == '_');
    let hash16 = &sha256_hex(canonical.to_string_lossy().as_bytes())[..16];
    if prefix.is_empty() {
        hash16.to_string()
    } else {
        format!("{prefix}-{hash16}")
    }
}

/// Returns `<remote_root_dir>/<remote_workspace_slug(workspace_root)>`.
pub fn remote_workspace_dir(remote_root_dir: &str, workspace_root: &Path) -> String {
    let base = remote_root_dir.trim().trim_end_matches('/');
    let slug = remote_workspace_slug(workspace_root);
    format!("{base}/{slug}")
}

/// Safely POSIX-quotes a remote path or binary while expanding a leading `~/`
/// to `"$HOME"/'...'` so home-relative paths work without exposing raw strings
/// to remote shell interpolation.
pub fn quote_remote_path(raw: &str) -> String {
    if raw == "~" {
        return "\"$HOME\"".into();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if rest.is_empty() {
            return "\"$HOME\"".into();
        }
        return format!("\"$HOME\"/{}", shell_quote(rest));
    }
    shell_quote(raw)
}

fn remote_riff_bin_init(remote_riff_bin: &str) -> String {
    if remote_riff_bin == RemoteRunnerSettings::DEFAULT_REMOTE_RIFF_BIN {
        // Default `~/.local/bin/riff` falls back cleanly to `riff` on `$PATH`
        // when the remote host installs `riff` globally.
        "RIFF_BIN=\"$HOME\"/.local/bin/riff; [ -x \"$RIFF_BIN\" ] || RIFF_BIN=riff".into()
    } else {
        format!("RIFF_BIN={}", quote_remote_path(remote_riff_bin))
    }
}

/// Builds the remote POSIX shell script executed over SSH to trust the staged
/// `.riff/verify.toml`, record the remote pre-run workspace digest, and execute
/// `riff verify run ... --json`. All dynamic values are strictly validated and
/// POSIX-quoted.
pub fn build_remote_verify_command(
    target: &RemoteTarget,
    remote_dir: &str,
    opts: &RemoteRunOptions,
) -> String {
    let bin_init = remote_riff_bin_init(&target.remote_riff_bin);
    let quoted_dir = quote_remote_path(remote_dir);

    let mut run_args: Vec<String> = vec!["verify".into(), "run".into()];
    if opts.force_full {
        run_args.push("--full".into());
    }
    if let Some(tier) = opts.tier {
        run_args.push("--tier".into());
        run_args.push(tier.as_str().into());
    }
    if let Some(ref probe_id) = opts.probe_filter {
        run_args.push("--probe".into());
        run_args.push(shell_quote(probe_id));
    }
    if opts.no_cache {
        run_args.push("--no-cache".into());
    }
    run_args.push("--json".into());

    format!(
        "set -e; {bin_init}; cd {quoted_dir}; \
         rm -f {latest_receipt} {contract} {task_contract} {pre_status} {post_status}; \
         \"$RIFF_BIN\" verify trust >/dev/null; \
         mkdir -p .riff/tmp; \
         \"$RIFF_BIN\" verify status --json --verbose > {pre_status} 2>/dev/null || true; \
         set +e; \"$RIFF_BIN\" {run_args}; rc=$?; \
         \"$RIFF_BIN\" verify status --json --verbose > {post_status} 2>/dev/null || true; \
         exit \"$rc\"",
        latest_receipt = shell_quote(LATEST_RECEIPT_REL),
        contract = shell_quote(CONTRACT_REL_PATH),
        task_contract = shell_quote(TASK_CONTRACT_REL_PATH),
        pre_status = shell_quote(REMOTE_PRE_STATUS_REL),
        post_status = shell_quote(REMOTE_POST_STATUS_REL),
        run_args = run_args.join(" "),
    )
}

/// Verifies local and remote workspace/harness integrity on a fetched remote
/// [`EvidenceReceipt`] and stamps local workspace metadata (`workspace_root`,
/// `workspace_digest`, `git_head`, `git_tree`) so local gates and `riff verify
/// status` accept the verified receipt.
///
/// Fails closed if:
/// 1. The local workspace changed while remote verification was running
///    (`local_post_snap.digest != local_pre_snap.digest`).
/// 2. The remote host ran a different `.riff/verify.toml`
///    (`remote_receipt.harness_sha256 != expected_harness_sha256`).
/// 3. The remote workspace digest drifted (`expected_remote_digest` mismatch, or
///    when absent, `remote_receipt.workspace_digest != local_pre_snap.digest`).
pub fn verify_and_stamp_remote_receipt(
    mut remote_receipt: EvidenceReceipt,
    local_pre_snap: &WorkspaceSnapshot,
    local_post_snap: &WorkspaceSnapshot,
    expected_harness_sha256: &str,
    expected_remote_digest: Option<&str>,
) -> Result<EvidenceReceipt, String> {
    if local_post_snap.digest != local_pre_snap.digest {
        return Err(format!(
            "local workspace changed during remote verification (before={}, after={}); re-run verification on the updated workspace",
            local_pre_snap.digest, local_post_snap.digest
        ));
    }

    if remote_receipt.harness_sha256 != expected_harness_sha256 {
        return Err(format!(
            "remote verification executed a different harness (expected sha256={expected_harness_sha256}, remote={})",
            remote_receipt.harness_sha256
        ));
    }

    match expected_remote_digest {
        Some(expected_remote) => {
            if remote_receipt.workspace_digest != expected_remote
                && remote_receipt.workspace_digest != local_pre_snap.digest
            {
                return Err(format!(
                    "remote workspace digest drifted during verification (expected={expected_remote}, remote_receipt={})",
                    remote_receipt.workspace_digest
                ));
            }
        }
        None => {
            if remote_receipt.workspace_digest != local_pre_snap.digest {
                return Err(format!(
                    "remote receipt workspace_digest `{}` does not match local workspace digest `{}`",
                    remote_receipt.workspace_digest, local_pre_snap.digest
                ));
            }
        }
    }

    remote_receipt.workspace_root = local_pre_snap.root.display().to_string();
    remote_receipt.workspace_digest = local_pre_snap.digest.clone();
    remote_receipt.git_head = local_pre_snap.git_head.clone();
    remote_receipt.git_tree = local_pre_snap.git_tree.clone();
    Ok(remote_receipt)
}

/// Offloads verification for `workspace_root` to `target` over SSH.
pub fn run_remote_verification(
    workspace_root: &Path,
    target: &RemoteTarget,
    opts: &RemoteRunOptions,
) -> Result<RemoteVerifyResult, String> {
    target.validate()?;
    if let Some(ref probe_id) = opts.probe_filter
        && (probe_id.trim().is_empty()
            || probe_id
                .chars()
                .any(|c| c.is_control() || c == '\0' || c.is_whitespace()))
    {
        return Err(format!(
            "invalid `--probe` filter `{probe_id}` for remote verification"
        ));
    }

    let root = resolve_workspace_root(workspace_root);
    ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH))?;
    let resolved_verify = resolve_verify_toml(&root).ok_or_else(|| {
        format!(
            "missing `.riff/verify.toml` in {} (run `riff verify init` to create one)",
            root.display()
        )
    })?;
    let verify_bytes = read_resolved_file(&root, VERIFY_REL_PATH, &resolved_verify)?;
    // Fail closed locally before contacting any remote host: offloading must
    // never bypass local `$RIFF_HOME` harness trust.
    let expected_harness_sha256 =
        check_verify_trust(&root, &verify_bytes).map_err(|e| e.to_string())?;

    // Resolve optional `contract.toml` (Local > Vault > SiblingMain) and
    // ephemeral `task-contract.toml` locally, enforcing BOTH local contract
    // locks before contacting any remote host. Contracts are NEVER staged to
    // the non-git remote (they are evaluated locally in step 7 with full Git
    // diff & `$RIFF_HOME` lock context).
    ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH))?;
    let resolved_contract = resolve_contract_toml(&root);
    let contract_bytes = match &resolved_contract {
        Some(resolved) => Some(read_resolved_file(&root, CONTRACT_REL_PATH, resolved)?),
        None => None,
    };
    check_contract_lock(&root, contract_bytes.as_deref()).map_err(|e| e.to_string())?;

    let task_contract_path =
        ensure_no_symlink_components(&root, Path::new(TASK_CONTRACT_REL_PATH))?;
    let task_contract_bytes = match std::fs::read(&task_contract_path) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read `{TASK_CONTRACT_REL_PATH}`: {e}")),
    };
    check_task_contract_lock(&root, task_contract_bytes.as_deref()).map_err(|e| e.to_string())?;

    // Collect safe top-level helper scripts from Vault / SiblingMain harness
    // directories so `${RIFF_HARNESS_DIR}` probes work seamlessly on remote.
    let harness_helpers = collect_non_local_harness_helpers(&root, &resolved_verify)?;

    let pre_snap = compute_digest(&root)?;
    let ssh_bin = opts.ssh_bin.as_deref().unwrap_or("ssh");
    let rsync_bin = opts.rsync_bin.as_deref().unwrap_or("rsync");
    let overall_deadline = Instant::now() + target.effective_timeout();

    let requested_remote_dir = remote_workspace_dir(&target.remote_root_dir, &root);

    // 1. Prepare remote staging directory, resolve canonical remote path, and
    //    probe remote `rsync` availability in a single SSH round-trip.
    let (resolved_remote_dir, remote_has_rsync) = prepare_remote_workspace(
        ssh_bin,
        target,
        &requested_remote_dir,
        remaining_timeout(overall_deadline, "remote prep")?,
    )?;

    // 2. Sync workspace tree (preferring `rsync -az --delete` when available on
    //    both ends so build caches persist; falling back to `tar` stream with
    //    stale-file cleanup).
    let sync_start = Instant::now();
    let use_rsync =
        !opts.force_tar_sync && remote_has_rsync && local_tool_available(rsync_bin, "--version");
    let sync_method = if use_rsync {
        sync_via_rsync(
            rsync_bin,
            ssh_bin,
            target,
            &root,
            &resolved_remote_dir,
            remaining_timeout(overall_deadline, "remote rsync")?,
        )?;
        SyncMethod::Rsync
    } else {
        sync_via_tar(
            ssh_bin,
            target,
            &root,
            &resolved_remote_dir,
            remaining_timeout(overall_deadline, "remote tar sync")?,
        )?;
        SyncMethod::Tar
    };
    let sync_duration_ms = sync_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    // 3. Stage the exact locally-verified `verify.toml` (and any safe helper
    //    scripts resolved from Vault / SiblingMain) into remote `.riff/`.
    //    Contracts are intentionally excluded/removed on remote and evaluated
    //    strictly locally with Git diff and `$RIFF_HOME` lock enforcement.
    stage_remote_file_mode(
        ssh_bin,
        target,
        &resolved_remote_dir,
        VERIFY_REL_PATH,
        &verify_bytes,
        "600",
        remaining_timeout(overall_deadline, "remote stage verify.toml")?,
    )?;
    for (helper_name, helper_bytes, executable) in &harness_helpers {
        let rel = format!(".riff/{helper_name}");
        let mode = if *executable { "700" } else { "600" };
        stage_remote_file_mode(
            ssh_bin,
            target,
            &resolved_remote_dir,
            &rel,
            helper_bytes,
            mode,
            remaining_timeout(overall_deadline, "remote stage harness helper")?,
        )?;
    }

    // 4. Execute remote `riff verify trust` + pre-status digest capture +
    //    `riff verify run ... --json` + post-status digest capture.
    let run_start = Instant::now();
    let verify_cmd = build_remote_verify_command(target, &resolved_remote_dir, opts);
    let run_out = run_ssh_command(
        ssh_bin,
        target,
        &verify_cmd,
        None,
        remaining_timeout(overall_deadline, "remote verify run")?,
    )?;
    let run_duration_ms = run_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    let exit_code = run_out.status.code().unwrap_or(1);
    // `riff verify run` exits 0 (PASS), 1 (FAIL or IO error), or 5 (BLOCKED).
    // Any other non-zero exit code (2=invalid manifest, 3=missing harness,
    // 4=trust error, 127=riff missing, 255=SSH error) is a hard failure.
    if !matches!(exit_code, 0 | 1 | 5) {
        let stderr = String::from_utf8_lossy(&run_out.stderr);
        let stdout = String::from_utf8_lossy(&run_out.stdout);
        return Err(format!(
            "remote verification on `{}` failed with exit code {exit_code}: {}{}",
            target.host,
            stderr.trim(),
            if stderr.trim().is_empty() {
                stdout.trim()
            } else {
                ""
            }
        ));
    }
    // Fail closed if remote `riff verify run --json` emitted an `{"error":...}`
    // payload (e.g., `VerifyRunError::Io` exiting 1 before writing a receipt).
    if let Ok(val) = serde_json::from_slice::<Value>(&run_out.stdout)
        && let Some(err) = val.get("error").and_then(Value::as_str)
    {
        return Err(format!(
            "remote verification on `{}` failed (exit={exit_code}): {err}",
            target.host
        ));
    }

    // 5. Fetch remote pre/post status snapshots and remote receipt JSON.
    let pre_status = fetch_remote_status(
        ssh_bin,
        target,
        &resolved_remote_dir,
        REMOTE_PRE_STATUS_REL,
        remaining_timeout(overall_deadline, "remote pre-status fetch")?,
    );
    let post_status = fetch_remote_status(
        ssh_bin,
        target,
        &resolved_remote_dir,
        REMOTE_POST_STATUS_REL,
        remaining_timeout(overall_deadline, "remote post-status fetch")?,
    );

    let is_full_suite = opts.probe_filter.is_none();
    let is_tier_fast = opts.tier == Some(ProbeTier::Fast);
    let remote_receipt: EvidenceReceipt = if is_full_suite && !is_tier_fast {
        let fetch_cmd = format!(
            "cat {}/{}",
            quote_remote_path(&resolved_remote_dir),
            shell_quote(LATEST_RECEIPT_REL)
        );
        let fetched = run_ssh_command(
            ssh_bin,
            target,
            &fetch_cmd,
            None,
            remaining_timeout(overall_deadline, "remote receipt fetch")?,
        )?;
        if !fetched.status.success() {
            let err_stdout = String::from_utf8_lossy(&run_out.stdout);
            let err_stderr = String::from_utf8_lossy(&run_out.stderr);
            let fetch_stderr = String::from_utf8_lossy(&fetched.stderr);
            return Err(format!(
                "remote host `{}` did not produce `{LATEST_RECEIPT_REL}` (run exit={exit_code}): {} {} {}",
                target.host,
                fetch_stderr.trim(),
                err_stderr.trim(),
                err_stdout.trim()
            ));
        }
        serde_json::from_slice(&fetched.stdout).map_err(|e| {
            format!(
                "invalid remote `{LATEST_RECEIPT_REL}` JSON from `{}`: {e}",
                target.host
            )
        })?
    } else {
        // Partial `--probe` / `--tier fast` runs do not write `latest.json` on
        // the remote host; parse the receipt emitted by `verify run --json`.
        parse_receipt_from_stdout(&run_out.stdout, &target.host, exit_code)?
    };

    // Fail closed if the remote process exit code disagrees with the fetched
    // receipt's verdict (guards against stale or mismatched receipts).
    let expected_verdict = match exit_code {
        0 => Verdict::Pass,
        1 => Verdict::Fail,
        5 => Verdict::Blocked,
        _ => unreachable!(),
    };
    if remote_receipt.verdict != expected_verdict {
        return Err(format!(
            "remote verification on `{}` exited with code {exit_code} (expected verdict `{}`), but fetched receipt reported `{}`",
            target.host,
            expected_verdict.as_str(),
            remote_receipt.verdict.as_str()
        ));
    }

    // 6. Verify remote non-drift (tolerating ONLY newly-created `.gitignore`d /
    //    known tool-cache outputs while proving every synced file remained
    //    bit-for-bit unchanged), local stability, and harness SHA-256 match,
    //    then stamp local workspace metadata onto the receipt.
    let expected_remote_digest = reconcile_remote_digest(
        &root,
        pre_snap.is_git,
        ssh_bin,
        target,
        &resolved_remote_dir,
        &remote_receipt.workspace_digest,
        pre_status.as_ref(),
        post_status.as_ref(),
        overall_deadline,
    )?;

    let post_snap = compute_digest(&root)?;
    let mut receipt = verify_and_stamp_remote_receipt(
        remote_receipt,
        &pre_snap,
        &post_snap,
        &expected_harness_sha256,
        expected_remote_digest.as_deref(),
    )?;

    // 7. Enforce local Git-aware contract boundaries & anti-test-weakening
    //    (because `.git/` is excluded from remote sync).
    let require_criteria = is_full_suite && receipt.verdict != Verdict::Blocked;
    let contract_report = evaluate_contract(&post_snap, Some(&receipt), require_criteria);
    if contract_report.present {
        receipt.contract_sha256 = contract_report.locked_sha256;
        receipt.weakening_findings = contract_report.weakening_findings;
        if !contract_report.passed {
            receipt.contract_violations = contract_report.violations;
            receipt.unmet_criteria = contract_report.unmet_criteria;
            receipt.verdict = Verdict::Fail;
        }
    } else if post_snap.is_git
        && let Ok((_, diff_text)) = diff_against_base(&root, "HEAD")
    {
        let weakening = scan_diff_for_test_weakening(&diff_text);
        if !weakening.is_empty() {
            let mut has_blocking_skip = false;
            for w in &weakening {
                if w.kind != "assertion_reduction" {
                    has_blocking_skip = true;
                    receipt.contract_violations.push(format!(
                        "anti-weakening violation in `{}`: {}",
                        w.file, w.detail
                    ));
                }
            }
            receipt.weakening_findings = weakening;
            if has_blocking_skip {
                receipt.verdict = Verdict::Fail;
            }
        }
    }

    let receipt = receipt.redacted();

    // 8. Persist receipt locally & record trust ledger + remote_host metadata.
    let is_delivery_run = is_full_suite && !is_tier_fast && !receipt.external_target;
    if is_delivery_run {
        write_receipt(&root, &receipt)
            .map_err(|e| format!("cannot persist remote verification receipt locally: {e}"))?;
        tag_remote_host_in_trust_ledger(&root, &target.host)?;
        if receipt.verdict == Verdict::Pass {
            let sid = SessionId::resolve(
                opts.session_override.as_deref(),
                &root,
                std::time::SystemTime::now(),
            );
            clear_gate_blocks_on_pass(&sid, &root);
        }
    } else {
        persist_run_only_receipt(&root, &receipt)?;
    }

    // 9. Emit privacy-safe telemetry tagged with `remote_host`.
    let mut tags = vec![
        format!("remote_host:{}", target.host),
        format!("remote_sync:{}", sync_method.as_str()),
        format!("risk:{}", receipt.risk_tier.as_str()),
    ];
    if resolved_verify.source != HarnessSource::Local {
        tags.push(format!(
            "harness_source:{}",
            resolved_verify.source.as_str()
        ));
    }
    if let Some(ref rc) = resolved_contract
        && rc.source != HarnessSource::Local
    {
        tags.push(format!("contract_source:{}", rc.source.as_str()));
    }
    if !is_full_suite {
        tags.push("partial_probe_run".into());
    }
    if let Some(tier) = receipt.tier {
        tags.push(format!("tier:{}", tier.as_str()));
    }
    let failed_items: Vec<String> = receipt
        .probes
        .iter()
        .filter(|p| !p.skipped && !p.passed)
        .map(|p| p.id.clone())
        .collect();

    record_event(TelemetryEvent {
        timestamp_unix: receipt.timestamp_unix,
        kind: EventKind::VerifyRun,
        workspace_hash: workspace_id(&root),
        workspace_name: workspace_name(&root),
        workspace_digest: Some(receipt.workspace_digest.clone()),
        session_id: opts.session_override.clone(),
        host: opts.host_override.clone(),
        model: opts.model_override.clone(),
        verdict: receipt.verdict.as_str().to_string(),
        failed_items,
        tags,
        duration_ms: Some(receipt.duration_ms),
        note: Some(format!("remote:{}", target.host)),
        ..Default::default()
    });

    Ok(RemoteVerifyResult {
        receipt,
        remote_host: target.host.clone(),
        remote_workspace_dir: resolved_remote_dir,
        sync_method,
        sync_duration_ms,
        run_duration_ms,
        persisted_latest: is_delivery_run,
    })
}

fn remaining_timeout(deadline: Instant, stage: &str) -> Result<Duration, String> {
    let now = Instant::now();
    if now >= deadline {
        return Err(format!("remote verification timed out before {stage}"));
    }
    Ok(deadline.saturating_duration_since(now))
}

fn ssh_base_args(target: &RemoteTarget) -> Vec<String> {
    vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "--".into(),
        target.host.clone(),
    ]
}

fn local_tool_available(bin: &str, flag: &str) -> bool {
    Command::new(bin)
        .arg(flag)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn prepare_remote_workspace(
    ssh_bin: &str,
    target: &RemoteTarget,
    requested_dir: &str,
    timeout: Duration,
) -> Result<(String, bool), String> {
    let quoted_dir = quote_remote_path(requested_dir);
    let cmd = format!(
        "set -e; mkdir -p {quoted_dir}/.riff; cd {quoted_dir}; pwd; \
         if command -v rsync >/dev/null 2>&1; then echo RIFF_REMOTE_RSYNC=1; else echo RIFF_REMOTE_RSYNC=0; fi"
    );
    let out = run_ssh_command(ssh_bin, target, &cmd, None, timeout)?;
    if !out.status.success() {
        return Err(format!(
            "failed to prepare remote workspace on `{}`: {}",
            target.host,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut resolved_dir: Option<String> = None;
    let mut has_rsync = false;
    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(val) = line.strip_prefix("RIFF_REMOTE_RSYNC=") {
            has_rsync = val == "1";
        } else if resolved_dir.is_none() {
            resolved_dir = Some(line.to_string());
        }
    }
    let remote_dir = resolved_dir.ok_or_else(|| {
        format!(
            "remote workspace prep on `{}` returned no directory path",
            target.host
        )
    })?;
    validate_remote_path_arg("resolvedRemoteDir", &remote_dir, true)?;
    Ok((remote_dir, has_rsync))
}

fn format_rsync_dest(host: &str, remote_dir: &str) -> String {
    let remote_path = if remote_dir.ends_with('/') {
        remote_dir.to_string()
    } else {
        format!("{remote_dir}/")
    };
    if let Some((user, host_part)) = host.split_once('@') {
        if host_part.contains(':') {
            format!("{user}@[{host_part}]:{remote_path}")
        } else {
            format!("{host}:{remote_path}")
        }
    } else if host.contains(':') {
        format!("[{host}]:{remote_path}")
    } else {
        format!("{host}:{remote_path}")
    }
}

fn sync_via_rsync(
    rsync_bin: &str,
    ssh_bin: &str,
    target: &RemoteTarget,
    local_root: &Path,
    remote_dir: &str,
    timeout: Duration,
) -> Result<(), String> {
    let rsh = format!(
        "{} -o BatchMode=yes -o ConnectTimeout=10",
        shell_quote(ssh_bin)
    );
    let mut src = local_root.as_os_str().to_os_string();
    if !local_root.to_string_lossy().ends_with('/') {
        src.push("/");
    }
    let dest = format_rsync_dest(&target.host, remote_dir);

    let mut cmd = Command::new(rsync_bin);
    cmd.args(["-az", "--delete", "-e", &rsh]);
    for pattern in RSYNC_EXCLUDES {
        cmd.arg(format!("--exclude={pattern}"));
    }
    cmd.arg("--").arg(&src).arg(&dest);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{rsync_bin}`: {e}"))?;
    let out = wait_child_with_timeout(child, None, timeout, "rsync sync")?;
    if !out.status.success() {
        return Err(format!(
            "rsync to `{}` failed (exit={:?}): {}",
            target.host,
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

fn sync_via_tar(
    ssh_bin: &str,
    target: &RemoteTarget,
    local_root: &Path,
    remote_dir: &str,
    timeout: Duration,
) -> Result<(), String> {
    let mut tar_cmd = Command::new("tar");
    tar_cmd.args(["-czf", "-"]);
    for pattern in TAR_EXCLUDES {
        tar_cmd.arg(format!("--exclude={pattern}"));
    }
    tar_cmd.arg("-C").arg(local_root).arg(".");
    tar_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut tar_child = tar_cmd
        .spawn()
        .map_err(|e| format!("failed to spawn local `tar`: {e}"))?;
    let tar_stdout = tar_child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture local `tar` stdout".to_string())?;

    let quoted_dir = quote_remote_path(remote_dir);
    // Clean non-excluded entries before extracting so files deleted locally do
    // not linger as phantom files on the remote host, while preserving remote
    // build caches (`target`, `node_modules`, `.venv`, `.pytest_cache`) and
    // `.riff/evidence` / `.riff/tmp`.
    let extract_cmd = format!(
        "set -e; mkdir -p {quoted_dir}; cd {quoted_dir}; \
         for entry in * .[!.]* ..?*; do \
           [ -e \"$entry\" ] || [ -L \"$entry\" ] || continue; \
           case \"$entry\" in \
             .git|.workspace|target|node_modules|.pytest_cache|.venv|__pycache__) continue ;; \
             .riff) \
               if [ -d .riff ] && [ ! -L .riff ]; then \
                 for r in .riff/* .riff/.[!.]* .riff/..?*; do \
                   [ -e \"$r\" ] || [ -L \"$r\" ] || continue; \
                   case \"$r\" in \
                     .riff/evidence|.riff/tmp) continue ;; \
                     *) rm -rf -- \"$r\" ;; \
                   esac; \
                 done; \
               else \
                 rm -rf -- \"$entry\"; \
               fi ;; \
             *) rm -rf -- \"$entry\" ;; \
           esac; \
         done; \
         tar -xzf - -C {quoted_dir}"
    );

    let mut ssh_cmd = Command::new(ssh_bin);
    ssh_cmd.args(ssh_base_args(target)).arg(&extract_cmd);
    ssh_cmd
        .stdin(Stdio::from(tar_stdout))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let ssh_child = ssh_cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{ssh_bin}` for tar sync: {e}"))?;

    let deadline = Instant::now() + timeout;
    let ssh_out = wait_child_with_timeout(ssh_child, None, timeout, "remote tar extract")?;
    let tar_rem = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_secs(2));
    let tar_out = wait_child_with_timeout(tar_child, None, tar_rem, "local tar archive")?;

    if !tar_out.status.success() {
        return Err(format!(
            "local tar snapshot failed: {}",
            String::from_utf8_lossy(&tar_out.stderr).trim()
        ));
    }
    if !ssh_out.status.success() {
        return Err(format!(
            "remote tar extract on `{}` failed: {}",
            target.host,
            String::from_utf8_lossy(&ssh_out.stderr).trim()
        ));
    }
    Ok(())
}

fn collect_non_local_harness_helpers(
    workspace_root: &Path,
    resolved_verify: &ResolvedFile,
) -> Result<Vec<(String, Vec<u8>, bool)>, String> {
    if resolved_verify.source == HarnessSource::Local {
        return Ok(Vec::new());
    }
    let Some(harness_dir) = resolve_harness_dir(resolved_verify) else {
        return Ok(Vec::new());
    };
    if resolved_verify.source == HarnessSource::SiblingMain {
        let (_, _, main_ws) = sibling_main_workspace_root(workspace_root).ok_or_else(|| {
            format!(
                "cannot resolve sibling main workspace for `{}`",
                resolved_verify.path.display()
            )
        })?;
        ensure_no_symlink_components(&main_ws, Path::new(".riff"))?;
    }
    let dir_meta = match std::fs::symlink_metadata(&harness_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(format!(
                "cannot inspect harness directory `{}`: {e}",
                harness_dir.display()
            ));
        }
    };
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(format!(
            "refusing non-directory or symlink harness directory `{}`",
            harness_dir.display()
        ));
    }

    let entries = std::fs::read_dir(&harness_dir).map_err(|e| {
        format!(
            "cannot read harness directory `{}`: {e}",
            harness_dir.display()
        )
    })?;
    let mut helpers = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_safe_vault_helper_filename(name) {
            continue;
        }
        let mut open_opts = std::fs::OpenOptions::new();
        open_opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open_opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = match open_opts.open(&path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let fd_meta = file
            .metadata()
            .map_err(|e| format!("cannot stat helper `{}`: {e}", path.display()))?;
        if !fd_meta.is_file() {
            continue;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|e| format!("cannot read helper `{}`: {e}", path.display()))?;
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt;
            fd_meta.permissions().mode() & 0o111 != 0
        };
        #[cfg(not(unix))]
        let executable = false;
        helpers.push((name.to_string(), bytes, executable));
    }
    helpers.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(helpers)
}

fn stage_remote_file_mode(
    ssh_bin: &str,
    target: &RemoteTarget,
    remote_dir: &str,
    rel_path: &str,
    bytes: &[u8],
    mode: &str,
    timeout: Duration,
) -> Result<(), String> {
    let quoted_dir = quote_remote_path(remote_dir);
    let quoted_rel = shell_quote(rel_path);
    let parent_rel = Path::new(rel_path)
        .parent()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let mkdir_part = if parent_rel.is_empty() {
        format!("mkdir -p {quoted_dir}")
    } else {
        format!("mkdir -p {quoted_dir}/{}", shell_quote(&parent_rel))
    };
    let cmd = format!(
        "set -e; {mkdir_part}; cat > {quoted_dir}/{quoted_rel}; chmod {mode} {quoted_dir}/{quoted_rel}"
    );
    let out = run_ssh_command(ssh_bin, target, &cmd, Some(bytes), timeout)?;
    if !out.status.success() {
        return Err(format!(
            "failed to stage `{rel_path}` on `{}`: {}",
            target.host,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct RemoteStatusSnapshot {
    workspace_digest: String,
    changed_paths: Option<Vec<String>>,
}

fn fetch_remote_status(
    ssh_bin: &str,
    target: &RemoteTarget,
    remote_dir: &str,
    rel_path: &str,
    timeout: Duration,
) -> Option<RemoteStatusSnapshot> {
    let cmd = format!(
        "cat {}/{}",
        quote_remote_path(remote_dir),
        shell_quote(rel_path)
    );
    let out = run_ssh_command(ssh_bin, target, &cmd, None, timeout).ok()?;
    if !out.status.success() {
        return None;
    }
    parse_remote_status_json(&out.stdout)
}

fn parse_remote_status_json(bytes: &[u8]) -> Option<RemoteStatusSnapshot> {
    let val: Value = serde_json::from_slice(bytes).ok()?;
    let workspace_digest = val
        .get("workspaceDigest")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)?;
    let changed_paths = val
        .get("changedPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        });
    Some(RemoteStatusSnapshot {
        workspace_digest,
        changed_paths,
    })
}

fn is_safe_remote_cleanup_rel_path(rel: &str) -> bool {
    if rel.is_empty()
        || rel == "."
        || rel == VERIFY_REL_PATH
        || rel.starts_with('/')
        || rel.contains('\0')
        || rel.contains('\n')
        || rel.contains('\r')
    {
        return false;
    }
    !rel.split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
}

/// Returns `true` for standard ephemeral tool cache / build output paths that
/// probes commonly materialize on non-git remote hosts even when absent from
/// `riff_core::workspace::EXCLUDED_PREFIXES`.
fn is_ephemeral_remote_output(rel: &str) -> bool {
    let normalized = rel.trim_start_matches("./").replace('\\', "/");
    const EPHEMERAL_PREFIXES: &[&str] = &[
        ".mypy_cache/",
        ".ruff_cache/",
        ".tox/",
        ".nox/",
        ".next/",
        ".nuxt/",
        ".svelte-kit/",
        ".turbo/",
        ".parcel-cache/",
        ".cache/",
        "htmlcov/",
        "coverage/",
        "dist/",
        "build/",
    ];
    if normalized == ".coverage"
        || normalized.starts_with(".coverage.")
        || EPHEMERAL_PREFIXES.iter().any(|p| normalized.starts_with(p))
    {
        return true;
    }
    normalized
        .split('/')
        .any(|seg| seg.ends_with(".egg-info") || seg == ".mypy_cache" || seg == ".ruff_cache")
}

fn git_ignored_paths(
    local_root: &Path,
    rel_paths: &[String],
    timeout: Duration,
) -> BTreeSet<String> {
    if rel_paths.is_empty() {
        return BTreeSet::new();
    }
    let mut stdin_bytes = Vec::new();
    for p in rel_paths {
        stdin_bytes.extend_from_slice(p.as_bytes());
        stdin_bytes.push(0);
    }
    let Ok(child) = Command::new("git")
        .args(["check-ignore", "--stdin", "-z"])
        .current_dir(local_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return BTreeSet::new();
    };
    let Ok(out) = wait_child_with_timeout(child, Some(&stdin_bytes), timeout, "git check-ignore")
    else {
        return BTreeSet::new();
    };
    // `git check-ignore` exits 0 when >=1 path is ignored, 1 when none are ignored.
    if !matches!(out.status.code(), Some(0) | Some(1)) {
        return BTreeSet::new();
    }
    out.stdout
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .filter_map(|slice| std::str::from_utf8(slice).ok())
        .map(str::to_string)
        .collect()
}

/// Verifies remote workspace digest stability between pre-run and post-run.
///
/// - Fast path: `remote_receipt_digest == pre_status.workspace_digest` returns
///   immediately with zero extra SSH round-trips.
/// - Fallback path (when probes materialized `.gitignore`d / tool-cache outputs
///   on the non-git remote): requires `remote_receipt_digest == post_status.workspace_digest`,
///   confirms zero synced files were deleted and every added path is either
///   locally gitignored or a known ephemeral tool cache, removes only those
///   newly-added files on remote, and re-verifies `riff verify status --json`
///   matches `pre_status.workspace_digest` bit-for-bit (proving zero synced
///   source/test files were modified).
#[allow(clippy::too_many_arguments)]
fn reconcile_remote_digest(
    local_root: &Path,
    local_is_git: bool,
    ssh_bin: &str,
    target: &RemoteTarget,
    remote_dir: &str,
    remote_receipt_digest: &str,
    pre_status: Option<&RemoteStatusSnapshot>,
    post_status: Option<&RemoteStatusSnapshot>,
    overall_deadline: Instant,
) -> Result<Option<String>, String> {
    let Some(pre) = pre_status else {
        return Ok(None);
    };
    if remote_receipt_digest == pre.workspace_digest {
        return Ok(Some(pre.workspace_digest.clone()));
    }

    let Some(post) = post_status else {
        return Ok(Some(pre.workspace_digest.clone()));
    };
    if remote_receipt_digest != post.workspace_digest {
        return Err(format!(
            "remote workspace digest drifted during verification (expected={}, post_status={}, remote_receipt={remote_receipt_digest})",
            pre.workspace_digest, post.workspace_digest
        ));
    }

    let (Some(pre_paths), Some(post_paths)) =
        (pre.changed_paths.as_ref(), post.changed_paths.as_ref())
    else {
        return Ok(Some(pre.workspace_digest.clone()));
    };

    let pre_set: BTreeSet<&str> = pre_paths.iter().map(String::as_str).collect();
    let post_set: BTreeSet<&str> = post_paths.iter().map(String::as_str).collect();

    let deleted: Vec<&str> = pre_set.difference(&post_set).copied().collect();
    if !deleted.is_empty() {
        return Err(format!(
            "remote workspace digest drifted during verification: synced file(s) deleted on remote ({})",
            deleted.join(", ")
        ));
    }

    let added: Vec<String> = post_set
        .difference(&pre_set)
        .map(|s| (*s).to_string())
        .collect();
    if added.is_empty() {
        return Err(format!(
            "remote workspace digest drifted during verification: synced files were modified (pre={}, post={remote_receipt_digest})",
            pre.workspace_digest
        ));
    }

    let needs_git_check: Vec<String> = added
        .iter()
        .filter(|p| is_safe_remote_cleanup_rel_path(p) && !is_ephemeral_remote_output(p))
        .cloned()
        .collect();
    let ignored = if local_is_git && !needs_git_check.is_empty() {
        git_ignored_paths(
            local_root,
            &needs_git_check,
            remaining_timeout(overall_deadline, "git check-ignore")?,
        )
    } else {
        BTreeSet::new()
    };
    let unexpected: Vec<&str> = added
        .iter()
        .filter(|p| {
            !is_safe_remote_cleanup_rel_path(p)
                || (!ignored.contains(p.as_str()) && !is_ephemeral_remote_output(p))
        })
        .map(String::as_str)
        .collect();
    if !unexpected.is_empty() {
        return Err(format!(
            "remote workspace digest drifted during verification: unexpected non-ignored file(s) created on remote ({})",
            unexpected.join(", ")
        ));
    }

    // Remove only the newly-added ignored/ephemeral output files and confirm
    // the remote tree's digest returns bit-for-bit to `pre.workspace_digest`.
    let stdin_list = format!("{}\n", added.join("\n"));
    let bin_init = remote_riff_bin_init(&target.remote_riff_bin);
    let quoted_dir = quote_remote_path(remote_dir);
    let cleanup_cmd = format!(
        "set -e; {bin_init}; cd {quoted_dir}; \
         while IFS= read -r p; do [ -n \"$p\" ] && rm -f -- \"$p\"; done; \
         \"$RIFF_BIN\" verify status --json 2>/dev/null || true"
    );
    let verify_out = run_ssh_command(
        ssh_bin,
        target,
        &cleanup_cmd,
        Some(stdin_list.as_bytes()),
        remaining_timeout(overall_deadline, "remote ephemeral output verification")?,
    )?;
    let cleaned_status = parse_remote_status_json(&verify_out.stdout).ok_or_else(|| {
        format!(
            "remote workspace digest drifted during verification and post-cleanup status check failed on `{}`",
            target.host
        )
    })?;
    if cleaned_status.workspace_digest != pre.workspace_digest {
        return Err(format!(
            "remote workspace digest drifted during verification: synced files were modified alongside ephemeral outputs (expected={}, after_cleanup={})",
            pre.workspace_digest, cleaned_status.workspace_digest
        ));
    }

    Ok(Some(remote_receipt_digest.to_string()))
}

fn parse_receipt_from_stdout(
    stdout: &[u8],
    host: &str,
    exit_code: i32,
) -> Result<EvidenceReceipt, String> {
    if let Ok(receipt) = serde_json::from_slice::<EvidenceReceipt>(stdout) {
        return Ok(receipt);
    }
    if let Ok(val) = serde_json::from_slice::<Value>(stdout)
        && let Some(err) = val.get("error").and_then(Value::as_str)
    {
        return Err(format!(
            "remote verification on `{host}` failed (exit={exit_code}): {err}"
        ));
    }
    let preview = String::from_utf8_lossy(stdout);
    Err(format!(
        "remote host `{host}` did not emit a valid JSON receipt (exit={exit_code}): {}",
        preview.trim()
    ))
}

fn run_ssh_command(
    ssh_bin: &str,
    target: &RemoteTarget,
    remote_cmd: &str,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> Result<Output, String> {
    let mut cmd = Command::new(ssh_bin);
    cmd.args(ssh_base_args(target)).arg(remote_cmd);
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{ssh_bin}`: {e}"))?;
    wait_child_with_timeout(child, stdin_bytes, timeout, "ssh command")
}

fn wait_child_with_timeout(
    mut child: Child,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
    label: &str,
) -> Result<Output, String> {
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let mut stdin_pipe = child.stdin.take();

    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stdin_handle = stdin_bytes.map(|bytes| {
        let owned = bytes.to_vec();
        std::thread::spawn(move || {
            if let Some(ref mut pipe) = stdin_pipe {
                let _ = pipe.write_all(&owned);
            }
            drop(stdin_pipe);
        })
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    if let Some(h) = stdin_handle {
                        let _ = h.join();
                    }
                    return Err(format!("{label} timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting for {label}: {e}"));
            }
        }
    };

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn tag_remote_host_in_trust_ledger(workspace_root: &Path, remote_host: &str) -> Result<(), String> {
    let key = resolve_workspace_root(workspace_root)
        .to_string_lossy()
        .into_owned();
    let mut ledger = Locked::<Value>::open(trust_ledger_path())
        .map_err(|e| format!("cannot open trust ledger to record remote_host tag: {e}"))?;
    if !ledger.value.is_object() {
        ledger.value = json!({});
    }
    let workspaces = ledger
        .value
        .as_object_mut()
        .and_then(|root_obj| {
            let entry = root_obj.entry("workspaces").or_insert_with(|| json!({}));
            entry.as_object_mut()
        })
        .ok_or_else(|| "trust ledger `workspaces` entry is not a JSON object".to_string())?;
    let ws_entry = workspaces.entry(key).or_insert_with(|| json!({}));
    if let Some(obj) = ws_entry.as_object_mut() {
        obj.insert("latestReceiptRemoteHost".into(), json!(remote_host));
        obj.insert("latestReceiptRemoteSyncedAt".into(), json!(unix_now()));
    }
    ledger
        .store()
        .map_err(|e| format!("cannot persist remote_host tag in trust ledger: {e}"))?;
    Ok(())
}

fn persist_run_only_receipt(
    workspace_root: &Path,
    receipt: &EvidenceReceipt,
) -> Result<PathBuf, String> {
    let bytes = serde_json::to_vec_pretty(receipt).map_err(|e| e.to_string())?;
    let run_rel = Path::new(EVIDENCE_DIR_REL)
        .join("runs")
        .join(&receipt.run_id)
        .join("receipt.json");
    let run_path = ensure_no_symlink_components(workspace_root, &run_rel)?;
    if let Some(parent) = run_path.parent() {
        riff_core::home::ensure_private_dir(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let temp = run_path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temp, bytes).map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
    set_private(&temp);
    std::fs::rename(&temp, &run_path)
        .map_err(|e| format!("cannot persist {}: {e}", run_path.display()))?;
    Ok(run_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use riff_core::workspace::RiskTier;

    use crate::evidence::{ProbeReceipt, VerifiedReceipt, load_verified_latest_receipt};
    use crate::harness::{VAULT_VERIFY_FILENAME, repo_vault_dir};
    use crate::trust::trust_verify_toml;

    fn sample_remote_receipt(workspace_digest: &str, harness_sha256: &str) -> EvidenceReceipt {
        EvidenceReceipt {
            schema_version: 1,
            run_id: "20270101T120000Z-abcdef12".into(),
            timestamp_utc: "2027-01-01T12:00:00Z".into(),
            timestamp_unix: 1_800_000_000,
            workspace_root: "/tmp/riff-remote-verify/ws-0123456789abcdef".into(),
            git_head: None,
            git_tree: None,
            workspace_digest: workspace_digest.into(),
            harness_sha256: harness_sha256.into(),
            contract_sha256: None,
            risk_tier: RiskTier::StandardCode,
            verdict: Verdict::Pass,
            incremental: false,
            tier: None,
            external_target: false,
            target_url_hint: None,
            skipped_services: Vec::new(),
            duration_ms: 150,
            probes: vec![ProbeReceipt {
                id: "unit".into(),
                kind: "command".into(),
                passed: true,
                blocked: false,
                skipped: false,
                skip_reason: None,
                duration_ms: 120,
                summary: "passed on remote".into(),
                stderr_excerpt: None,
                artifacts: Vec::new(),
                remediation: None,
                max_duration_ms: None,
                latency_budget_exceeded: false,
            }],
            service_logs_tail: Default::default(),
            weakening_findings: Vec::new(),
            contract_violations: Vec::new(),
            unmet_criteria: Vec::new(),
        }
    }

    #[test]
    fn ssh_host_validation_and_remote_command_quoting_prevent_injection() {
        assert!(validate_ssh_host("corp-pc").is_ok());
        assert!(validate_ssh_host("alice@10.144.0.9").is_ok());
        for bad in [
            "",
            "-oProxyCommand=id",
            "host name",
            "host;id",
            "host|cat",
            "host&id",
            "host$(id)",
            "host`id`",
            "host'x",
            "host\"x",
            "host<x",
            "host>x",
            "host\\x",
        ] {
            assert!(validate_ssh_host(bad).is_err(), "must reject {bad:?}");
            assert!(RemoteTarget::new(bad).is_err());
        }

        assert_eq!(quote_remote_path("~/bin/riff"), "\"$HOME\"/bin/riff");
        assert_eq!(
            quote_remote_path("~/my dir/riff's"),
            "\"$HOME\"/'my dir/riff'\\''s'"
        );
        assert_eq!(quote_remote_path("/tmp/dir"), "/tmp/dir");

        let target = RemoteTarget::new("corp-pc").unwrap();
        let opts = RemoteRunOptions {
            probe_filter: Some("unit'test".into()),
            force_full: true,
            tier: Some(ProbeTier::Full),
            no_cache: true,
            ..Default::default()
        };
        let cmd = build_remote_verify_command(&target, "/tmp/riff-remote-verify/repo-abc", &opts);
        assert!(cmd.contains("RIFF_BIN=\"$HOME\"/.local/bin/riff"));
        assert!(cmd.contains(
            "rm -f .riff/evidence/latest.json .riff/contract.toml .riff/task-contract.toml"
        ));
        assert!(cmd.contains("\"$RIFF_BIN\" verify trust"));
        assert!(cmd.contains("--full"));
        assert!(cmd.contains("--tier full"));
        assert!(cmd.contains("--probe 'unit'\\''test'"));
        assert!(cmd.contains("--no-cache"));
        assert!(cmd.contains("--json"));
    }

    #[test]
    fn verify_and_stamp_remote_receipt_fails_closed_on_any_drift_or_harness_mismatch() {
        let local_snap = WorkspaceSnapshot {
            root: PathBuf::from("/local/ws"),
            is_git: true,
            git_head: Some("deadbeef".into()),
            git_tree: Some("cafebabe".into()),
            digest: "ws-sha256:local111".into(),
            changed_paths: Vec::new(),
            untracked_paths: Vec::new(),
            unstaged_tracked_paths: Vec::new(),
            partially_staged_paths: Vec::new(),
        };

        // Matching remote pre-digest -> stamps local workspace metadata.
        let ok = verify_and_stamp_remote_receipt(
            sample_remote_receipt("ws-sha256:remote222", "h-sha"),
            &local_snap,
            &local_snap,
            "h-sha",
            Some("ws-sha256:remote222"),
        )
        .unwrap();
        assert_eq!(ok.workspace_digest, "ws-sha256:local111");
        assert_eq!(ok.workspace_root, "/local/ws");
        assert_eq!(ok.git_head.as_deref(), Some("deadbeef"));
        assert_eq!(ok.git_tree.as_deref(), Some("cafebabe"));

        // Remote digest drifted -> fails closed!
        let drifted_remote = verify_and_stamp_remote_receipt(
            sample_remote_receipt("ws-sha256:drifted999", "h-sha"),
            &local_snap,
            &local_snap,
            "h-sha",
            Some("ws-sha256:remote222"),
        );
        assert!(drifted_remote.is_err());

        // Without expected_remote_digest, receipt must match local digest directly.
        let drifted_no_pre = verify_and_stamp_remote_receipt(
            sample_remote_receipt("ws-sha256:other", "h-sha"),
            &local_snap,
            &local_snap,
            "h-sha",
            None,
        );
        assert!(drifted_no_pre.is_err());

        // Local workspace changed during remote run -> fails closed!
        let mut local_post_drifted = local_snap.clone();
        local_post_drifted.digest = "ws-sha256:local_edited".into();
        let local_drift = verify_and_stamp_remote_receipt(
            sample_remote_receipt("ws-sha256:remote222", "h-sha"),
            &local_snap,
            &local_post_drifted,
            "h-sha",
            Some("ws-sha256:remote222"),
        );
        assert!(local_drift.is_err());

        // Harness SHA mismatch -> fails closed!
        let bad_harness = verify_and_stamp_remote_receipt(
            sample_remote_receipt("ws-sha256:remote222", "h-tampered"),
            &local_snap,
            &local_snap,
            "h-sha",
            Some("ws-sha256:remote222"),
        );
        assert!(bad_harness.is_err());
    }

    #[cfg(unix)]
    fn write_executable_script(path: &Path, contents: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, contents).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn create_fake_ssh_script(dir: &Path) -> PathBuf {
        let script = dir.join("fake-ssh.sh");
        write_executable_script(
            &script,
            r#"#!/bin/sh
set -e
while [ "$#" -gt 0 ]; do
    case "$1" in
        -o) shift 2 ;;
        --) shift; break ;;
        -*) shift ;;
        *) break ;;
    esac
done
# Strip host argument
shift
if [ "$#" -eq 1 ]; then
    exec sh -c "$1"
else
    exec "$@"
fi
"#,
        );
        script
    }

    #[cfg(unix)]
    fn create_fake_remote_riff_script(dir: &Path, digest_override: Option<&str>) -> PathBuf {
        let script = dir.join("fake-remote-riff.sh");
        let override_line = match digest_override {
            Some(d) => format!("RECEIPT_DIGEST='{d}'"),
            None => "RECEIPT_DIGEST=\"$PRE_DIGEST\"".into(),
        };
        let body = format!(
            r#"#!/bin/sh
set -e
sub1="$1"
sub2="$2"
if [ "$sub1" = "verify" ] && [ "$sub2" = "trust" ]; then
    [ -f .riff/verify.toml ] || exit 3
    exit 0
fi
if [ "$sub1" = "verify" ] && [ "$sub2" = "status" ]; then
    echo '{{"workspaceDigest":"ws-sha256:remote_synced_ok"}}'
    exit 0
fi
if [ "$sub1" = "verify" ] && [ "$sub2" = "run" ]; then
    HARNESS_SHA=$(sha256sum .riff/verify.toml | awk '{{print $1}}')
    PRE_DIGEST="ws-sha256:remote_synced_ok"
    {override_line}
    mkdir -p .riff/evidence/runs/remote-run-1
    cat > .riff/evidence/latest.json <<EOF
{{
  "schemaVersion": 1,
  "runId": "remote-run-1",
  "timestampUtc": "2027-01-01T12:00:00Z",
  "timestampUnix": 1800000000,
  "workspaceRoot": "$PWD",
  "workspaceDigest": "$RECEIPT_DIGEST",
  "harnessSha256": "$HARNESS_SHA",
  "riskTier": "standard_code",
  "verdict": "PASS",
  "durationMs": 42,
  "probes": [
    {{
      "id": "unit",
      "kind": "command",
      "passed": true,
      "blocked": false,
      "durationMs": 40,
      "summary": "ok"
    }}
  ]
}}
EOF
    cat .riff/evidence/latest.json
    exit 0
fi
exit 2
"#
        );
        write_executable_script(&script, &body);
        script
    }

    #[cfg(unix)]
    #[test]
    fn end_to_end_remote_verify_rsync_and_tar_preserve_caches_stage_vault_and_record_trust() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("remote-verify-e2e");

        let ws = scratch_dir("remote-ws-local");
        let tools_dir = scratch_dir("remote-tools");
        let remote_root = scratch_dir("remote-staging-root");

        // Create workspace files + excluded dirs + nested `src/target/keep.rs`
        std::fs::create_dir_all(ws.join("src/target")).unwrap();
        std::fs::create_dir_all(ws.join("target/debug")).unwrap();
        std::fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(ws.join(".venv/bin")).unwrap();
        std::fs::create_dir_all(ws.join(".riff/evidence")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        std::fs::write(ws.join("src/target/keep.rs"), "// must be synced\n").unwrap();
        std::fs::write(ws.join("target/debug/local-artifact"), "skip me").unwrap();
        std::fs::write(ws.join("node_modules/pkg/index.js"), "skip me").unwrap();
        std::fs::write(ws.join(".venv/bin/python"), "skip me").unwrap();
        std::fs::write(ws.join(".riff/evidence/old.json"), "skip me").unwrap();

        // Store verify.toml ONLY in host Vault (not in local `.riff/`) to prove
        // Vault-resolved harnesses are staged onto the remote host!
        let verify_toml =
            b"version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"true\"\n";
        let vault_dir = repo_vault_dir(&ws).unwrap();
        std::fs::create_dir_all(&vault_dir).unwrap();
        std::fs::write(vault_dir.join(VAULT_VERIFY_FILENAME), verify_toml).unwrap();

        let fake_ssh = std::fs::canonicalize(create_fake_ssh_script(&tools_dir)).unwrap();
        let fake_riff =
            std::fs::canonicalize(create_fake_remote_riff_script(&tools_dir, None)).unwrap();
        let remote_root = std::fs::canonicalize(&remote_root).unwrap();

        let target = RemoteTarget {
            host: "corp-pc".into(),
            remote_riff_bin: fake_riff.to_string_lossy().into_owned(),
            remote_root_dir: remote_root.to_string_lossy().into_owned(),
            timeout_secs: 60,
        };

        // Untrusted local harness must fail closed BEFORE SSH runs!
        let untrusted_opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let untrusted_err = run_remote_verification(&ws, &target, &untrusted_opts).unwrap_err();
        assert!(
            untrusted_err.contains("not trusted"),
            "unexpected error: {untrusted_err}"
        );

        // Trust locally -> pre-seed a remote `target/` cache file to verify
        // `rsync --delete` preserves remote build caches across runs!
        trust_verify_toml(&ws, verify_toml).unwrap();
        let expected_remote_ws = PathBuf::from(remote_workspace_dir(&target.remote_root_dir, &ws));
        std::fs::create_dir_all(expected_remote_ws.join("target/release")).unwrap();
        std::fs::write(
            expected_remote_ws.join("target/release/cached.o"),
            "remote-cache",
        )
        .unwrap();

        let local_snap = compute_digest(&ws).unwrap();

        // 1. Run with rsync (when installed locally)
        let res = run_remote_verification(&ws, &target, &untrusted_opts).unwrap();
        assert_eq!(res.remote_host, "corp-pc");
        assert_eq!(res.receipt.verdict, Verdict::Pass);
        assert_eq!(res.receipt.workspace_digest, local_snap.digest);
        assert!(res.persisted_latest);

        // Verify Vault `verify.toml` was staged onto remote, `src/target/keep.rs`
        // synced, excluded dirs NOT copied, and remote `target/` cache preserved!
        assert!(expected_remote_ws.join(".riff/verify.toml").is_file());
        assert!(expected_remote_ws.join("src/target/keep.rs").is_file());
        assert!(
            !expected_remote_ws
                .join("target/debug/local-artifact")
                .exists()
        );
        assert!(
            !expected_remote_ws
                .join("node_modules/pkg/index.js")
                .exists()
        );
        assert!(!expected_remote_ws.join(".venv/bin/python").exists());
        assert!(
            expected_remote_ws.join("target/release/cached.o").is_file(),
            "remote build cache under target/ must be preserved across rsync --delete"
        );

        // Verify local receipt passes authenticity verification & trust ledger carries remote_host tag!
        match load_verified_latest_receipt(&ws) {
            VerifiedReceipt::Valid(rec) => {
                assert_eq!(rec.workspace_digest, local_snap.digest);
                assert_eq!(rec.verdict, Verdict::Pass);
            }
            other => panic!("expected valid verified receipt, got {other:?}"),
        }
        let ledger_json: Value =
            serde_json::from_slice(&std::fs::read(trust_ledger_path()).unwrap()).unwrap();
        let ws_key = resolve_workspace_root(&ws).to_string_lossy().into_owned();
        assert_eq!(
            ledger_json["workspaces"][&ws_key]["latestReceiptRemoteHost"].as_str(),
            Some("corp-pc")
        );

        // 2. Run with forced tar stream fallback -> also succeeds!
        let tar_opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            force_tar_sync: true,
            ..Default::default()
        };
        let tar_res = run_remote_verification(&ws, &target, &tar_opts).unwrap();
        assert_eq!(tar_res.sync_method, SyncMethod::Tar);
        assert_eq!(tar_res.receipt.verdict, Verdict::Pass);
        assert_eq!(tar_res.receipt.workspace_digest, local_snap.digest);

        // 3. Drifted remote receipt fails closed!
        let drifted_riff = std::fs::canonicalize(create_fake_remote_riff_script(
            &tools_dir,
            Some("ws-sha256:drifted_bad"),
        ))
        .unwrap();
        let drifted_target = RemoteTarget {
            remote_riff_bin: drifted_riff.to_string_lossy().into_owned(),
            ..target
        };
        let drift_err = run_remote_verification(&ws, &drifted_target, &tar_opts).unwrap_err();
        assert!(
            drift_err.contains("drifted"),
            "expected remote drift error, got: {drift_err}"
        );
    }

    #[test]
    fn remote_target_resolution_from_cli_override_and_settings() {
        let cfg = RemoteRunnerSettings {
            host: "corp-pc".into(),
            remote_riff_bin: Some("/opt/bin/riff".into()),
            remote_root_dir: Some("~/riff-remote".into()),
            timeout_secs: Some(900),
        };

        // Uses settings host when CLI override is omitted
        let from_cfg = RemoteTarget::from_host_and_settings(None, Some(&cfg)).unwrap();
        assert_eq!(from_cfg.host, "corp-pc");
        assert_eq!(from_cfg.remote_riff_bin, "/opt/bin/riff");
        assert_eq!(from_cfg.remote_root_dir, "~/riff-remote");
        assert_eq!(from_cfg.timeout_secs, 900);

        // CLI host overrides settings host while inheriting bin/dir/timeout
        let overridden =
            RemoteTarget::from_host_and_settings(Some("dev@10.144.0.7"), Some(&cfg)).unwrap();
        assert_eq!(overridden.host, "dev@10.144.0.7");
        assert_eq!(overridden.remote_riff_bin, "/opt/bin/riff");
        assert_eq!(overridden.remote_root_dir, "~/riff-remote");
        assert_eq!(overridden.timeout_secs, 900);

        // Fails cleanly when neither CLI host nor config host is provided
        assert!(RemoteTarget::from_host_and_settings(None, None).is_err());
        // Rejects unsafe CLI host even when settings are valid
        assert!(
            RemoteTarget::from_host_and_settings(Some("-oProxyCommand=sh"), Some(&cfg)).is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_verify_excludes_linked_worktree_dot_git_file_and_contracts_and_handles_fail_verdict()
    {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("remote-verify-contract-fail");

        let ws = scratch_dir("remote-ws-wt");
        let tools_dir = scratch_dir("remote-tools-wt");
        let remote_root = scratch_dir("remote-root-wt");

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        // Simulate a linked Git worktree `.git` regular file (must NOT leak to remote!)
        std::fs::write(ws.join(".git"), "gitdir: /nonexistent/worktrees/foo\n").unwrap();
        let verify_toml =
            b"version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"false\"\n";
        let contract_toml =
            b"version = 1\ngoal = \"verify remote fail\"\n[[criteria]]\nid = \"c1\"\nrequirement = \"unit passes\"\nprobe = \"unit\"\n";
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        std::fs::write(ws.join(".riff/contract.toml"), contract_toml).unwrap();
        trust_verify_toml(&ws, verify_toml).unwrap();

        let fake_ssh = std::fs::canonicalize(create_fake_ssh_script(&tools_dir)).unwrap();
        let fake_fail_riff = tools_dir.join("fake-fail-riff.sh");
        let remote_root = std::fs::canonicalize(&remote_root).unwrap();
        write_executable_script(
            &fake_fail_riff,
            r#"#!/bin/sh
set -e
if [ "$1" = "verify" ] && [ "$2" = "trust" ]; then
    [ -f .riff/verify.toml ] || exit 3
    [ ! -e .riff/contract.toml ] && [ ! -e .riff/task-contract.toml ] || exit 9
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "status" ]; then
    echo '{"workspaceDigest":"ws-sha256:remote_fail_ok"}'
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "run" ]; then
    HARNESS_SHA=$(sha256sum .riff/verify.toml | awk '{print $1}')
    mkdir -p .riff/evidence/runs/remote-fail-1
    cat > .riff/evidence/latest.json <<EOF
{
  "schemaVersion": 1,
  "runId": "remote-fail-1",
  "timestampUtc": "2027-01-01T12:00:00Z",
  "timestampUnix": 1800000000,
  "workspaceRoot": "$PWD",
  "workspaceDigest": "ws-sha256:remote_fail_ok",
  "harnessSha256": "$HARNESS_SHA",
  "riskTier": "standard_code",
  "verdict": "FAIL",
  "durationMs": 18,
  "probes": [
    {
      "id": "unit",
      "kind": "command",
      "passed": false,
      "blocked": false,
      "durationMs": 15,
      "summary": "exit 1"
    }
  ]
}
EOF
    cat .riff/evidence/latest.json
    exit 1
fi
exit 2
"#,
        );

        let fake_fail_riff = std::fs::canonicalize(&fake_fail_riff).unwrap();
        let target = RemoteTarget {
            host: "corp-pc".into(),
            remote_riff_bin: fake_fail_riff.to_string_lossy().into_owned(),
            remote_root_dir: remote_root.to_string_lossy().into_owned(),
            timeout_secs: 60,
        };
        let opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            ..Default::default()
        };

        let res = run_remote_verification(&ws, &target, &opts).unwrap();
        assert_eq!(res.receipt.verdict, Verdict::Fail);
        let remote_ws = PathBuf::from(&res.remote_workspace_dir);
        assert!(
            !remote_ws.join(".git").exists(),
            "linked worktree `.git` file must never be copied to remote staging dir"
        );
        assert!(
            !remote_ws.join(".riff/contract.toml").exists(),
            "contract.toml must NOT be staged onto non-git remote"
        );
        assert!(
            !remote_ws.join(".riff/task-contract.toml").exists(),
            "task-contract.toml must NOT be synced onto non-git remote"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_verify_rejects_stale_latest_json_error_payload_and_verdict_mismatch() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("remote-verify-stale-latest");

        let ws = scratch_dir("remote-ws-stale");
        let tools_dir = scratch_dir("remote-tools-stale");
        let remote_root = scratch_dir("remote-root-stale");

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let verify_toml =
            b"version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"true\"\n";
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        trust_verify_toml(&ws, verify_toml).unwrap();

        let fake_ssh = std::fs::canonicalize(create_fake_ssh_script(&tools_dir)).unwrap();
        let remote_root = std::fs::canonicalize(&remote_root).unwrap();
        let remote_ws = PathBuf::from(remote_workspace_dir(&remote_root.to_string_lossy(), &ws));
        std::fs::create_dir_all(remote_ws.join(".riff/evidence")).unwrap();

        // Pre-seed a stale PASS receipt on remote (simulating Run 1 passing).
        let harness_sha = sha256_hex(verify_toml);
        let stale_pass = sample_remote_receipt("ws-sha256:remote_synced_ok", &harness_sha);
        std::fs::write(
            remote_ws.join(".riff/evidence/latest.json"),
            serde_json::to_vec(&stale_pass).unwrap(),
        )
        .unwrap();

        // Case 1: Run 2 exits 1 with `{"error":...}` JSON (e.g. VerifyRunError::Io)
        // without creating a new latest.json. Must FAIL CLOSED and never accept stale PASS!
        let fake_io_err_riff = tools_dir.join("fake-io-err-riff.sh");
        write_executable_script(
            &fake_io_err_riff,
            r#"#!/bin/sh
set -e
if [ "$1" = "verify" ] && [ "$2" = "trust" ]; then
    [ ! -e .riff/evidence/latest.json ] || exit 9
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "status" ]; then
    echo '{"workspaceDigest":"ws-sha256:remote_synced_ok"}'
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "run" ]; then
    echo '{"error":"simulated remote IO failure","exitCode":1}'
    exit 1
fi
exit 2
"#,
        );
        let fake_io_err_riff = std::fs::canonicalize(&fake_io_err_riff).unwrap();
        let target_io = RemoteTarget {
            host: "corp-pc".into(),
            remote_riff_bin: fake_io_err_riff.to_string_lossy().into_owned(),
            remote_root_dir: remote_root.to_string_lossy().into_owned(),
            timeout_secs: 60,
        };
        let opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let io_err = run_remote_verification(&ws, &target_io, &opts).unwrap_err();
        assert!(
            io_err.contains("simulated remote IO failure"),
            "expected remote JSON error failure, got: {io_err}"
        );
        assert!(
            matches!(load_verified_latest_receipt(&ws), VerifiedReceipt::Missing),
            "must never persist local latest.json on remote IO failure"
        );

        // Case 2: Remote exits 1 yet writes a PASS latest.json (exit code / verdict mismatch).
        let fake_mismatch_riff = tools_dir.join("fake-mismatch-riff.sh");
        write_executable_script(
            &fake_mismatch_riff,
            r#"#!/bin/sh
set -e
if [ "$1" = "verify" ] && [ "$2" = "trust" ]; then exit 0; fi
if [ "$1" = "verify" ] && [ "$2" = "status" ]; then
    echo '{"workspaceDigest":"ws-sha256:remote_synced_ok"}'
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "run" ]; then
    HARNESS_SHA=$(sha256sum .riff/verify.toml | awk '{print $1}')
    mkdir -p .riff/evidence
    cat > .riff/evidence/latest.json <<EOF
{
  "schemaVersion": 1,
  "runId": "mismatch-1",
  "timestampUtc": "2027-01-01T12:00:00Z",
  "timestampUnix": 1800000000,
  "workspaceRoot": "$PWD",
  "workspaceDigest": "ws-sha256:remote_synced_ok",
  "harnessSha256": "$HARNESS_SHA",
  "riskTier": "standard_code",
  "verdict": "PASS",
  "durationMs": 10,
  "probes": [{"id":"unit","kind":"command","passed":true,"blocked":false,"durationMs":8,"summary":"ok"}]
}
EOF
    exit 1
fi
exit 2
"#,
        );
        let fake_mismatch_riff = std::fs::canonicalize(&fake_mismatch_riff).unwrap();
        let target_mismatch = RemoteTarget {
            remote_riff_bin: fake_mismatch_riff.to_string_lossy().into_owned(),
            ..target_io
        };
        let mismatch_err = run_remote_verification(&ws, &target_mismatch, &opts).unwrap_err();
        assert!(
            mismatch_err.contains("exited with code 1") && mismatch_err.contains("PASS"),
            "expected exit-code vs verdict mismatch error, got: {mismatch_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_verify_never_stages_contracts_enforces_local_task_lock_and_evaluates_locally() {
        use crate::trust::{lock_contract_toml, lock_task_contract};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("remote-verify-local-contracts");

        let ws = scratch_dir("remote-ws-contracts");
        let tools_dir = scratch_dir("remote-tools-contracts");
        let remote_root = scratch_dir("remote-root-contracts");

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join("docs")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        std::fs::write(ws.join("docs/guide.md"), "# guide\n").unwrap();

        let verify_toml =
            b"version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"true\"\n";
        let contract_toml = br#"version = 1
goal = "Only edit src/** and never modify tests"

[boundaries]
allowed_globs = ["src/**"]
allow_test_modifications = false

[[criteria]]
id = "C1"
requirement = "unit passes"
probes = ["unit"]
"#;
        let task_contract_toml = br#"version = 1
goal = "Task overlay"

[boundaries]
forbidden_globs = ["docs/**"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();
        std::fs::write(ws.join(".riff/contract.toml"), contract_toml).unwrap();
        std::fs::write(ws.join(".riff/task-contract.toml"), task_contract_toml).unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "Test"],
            vec![
                "add",
                "src/lib.rs",
                "docs/guide.md",
                ".riff/verify.toml",
                ".riff/contract.toml",
            ],
            vec!["commit", "-q", "-m", "init"],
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

        trust_verify_toml(&ws, verify_toml).unwrap();
        lock_contract_toml(&ws, contract_toml).unwrap();
        lock_task_contract(&ws, task_contract_toml).unwrap();

        let fake_ssh = std::fs::canonicalize(create_fake_ssh_script(&tools_dir)).unwrap();
        let fake_riff = tools_dir.join("fake-no-contract-riff.sh");
        let remote_root = std::fs::canonicalize(&remote_root).unwrap();
        write_executable_script(
            &fake_riff,
            r#"#!/bin/sh
set -e
if [ "$1" = "verify" ] && [ "$2" = "trust" ]; then
    [ -f .riff/verify.toml ] || exit 3
    [ ! -e .riff/contract.toml ] && [ ! -e .riff/task-contract.toml ] || exit 9
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "status" ]; then
    echo '{"workspaceDigest":"ws-sha256:remote_clean_ok"}'
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "run" ]; then
    [ ! -e .riff/contract.toml ] && [ ! -e .riff/task-contract.toml ] || exit 9
    HARNESS_SHA=$(sha256sum .riff/verify.toml | awk '{print $1}')
    mkdir -p .riff/evidence
    cat > .riff/evidence/latest.json <<EOF
{
  "schemaVersion": 1,
  "runId": "remote-contract-ok",
  "timestampUtc": "2027-01-01T12:00:00Z",
  "timestampUnix": 1800000000,
  "workspaceRoot": "$PWD",
  "workspaceDigest": "ws-sha256:remote_clean_ok",
  "harnessSha256": "$HARNESS_SHA",
  "riskTier": "standard_code",
  "verdict": "PASS",
  "durationMs": 20,
  "probes": [{"id":"unit","kind":"command","passed":true,"blocked":false,"durationMs":18,"summary":"ok"}]
}
EOF
    cat .riff/evidence/latest.json
    exit 0
fi
exit 2
"#,
        );
        let fake_riff = std::fs::canonicalize(&fake_riff).unwrap();
        let target = RemoteTarget {
            host: "corp-pc".into(),
            remote_riff_bin: fake_riff.to_string_lossy().into_owned(),
            remote_root_dir: remote_root.to_string_lossy().into_owned(),
            timeout_secs: 60,
        };
        let opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            ..Default::default()
        };

        // 1. Pre-seed stale contract files on remote; allowed edit to `src/lib.rs` must PASS
        //    and remove stale remote contract files before `verify run`.
        let remote_ws = PathBuf::from(remote_workspace_dir(&remote_root.to_string_lossy(), &ws));
        std::fs::create_dir_all(remote_ws.join(".riff")).unwrap();
        std::fs::write(remote_ws.join(".riff/contract.toml"), "stale").unwrap();
        std::fs::write(remote_ws.join(".riff/task-contract.toml"), "stale").unwrap();

        std::fs::write(ws.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        let ok = run_remote_verification(&ws, &target, &opts).unwrap();
        assert_eq!(ok.receipt.verdict, Verdict::Pass, "{:#?}", ok.receipt);
        assert!(ok.receipt.contract_violations.is_empty());
        assert!(!remote_ws.join(".riff/contract.toml").exists());
        assert!(!remote_ws.join(".riff/task-contract.toml").exists());

        // 2. Tampering locked local `task-contract.toml` fails closed BEFORE SSH!
        std::fs::write(
            ws.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"weakened\"\n",
        )
        .unwrap();
        let tamper_err = run_remote_verification(&ws, &target, &opts).unwrap_err();
        assert!(
            tamper_err.contains("task-contract.toml"),
            "expected task-contract tamper error, got: {tamper_err}"
        );
        // Restore locked task-contract.toml.
        std::fs::write(ws.join(".riff/task-contract.toml"), task_contract_toml).unwrap();

        // 3. Editing forbidden `docs/guide.md` is caught locally in step 7 even when remote passed!
        std::fs::write(ws.join("docs/guide.md"), "# forbidden edit\n").unwrap();
        let violated = run_remote_verification(&ws, &target, &opts).unwrap();
        assert_eq!(violated.receipt.verdict, Verdict::Fail);
        assert!(
            !violated.receipt.contract_violations.is_empty(),
            "expected local contract violation for docs/guide.md"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_verify_stages_vault_helpers_preserving_exec_bit_and_skipping_symlinks_and_secrets() {
        use crate::harness::VAULT_HELPERS_DIRNAME;
        use std::os::unix::fs::{PermissionsExt, symlink};

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("remote-verify-vault-helpers");

        let ws = scratch_dir("remote-ws-vault-helpers");
        let tools_dir = scratch_dir("remote-tools-vault-helpers");
        let remote_root = scratch_dir("remote-root-vault-helpers");

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/app.txt"), "hello\n").unwrap();

        let verify_toml =
            b"version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"sh \\\"${RIFF_HARNESS_DIR}/check.sh\\\"\"\n";
        let vault_dir = repo_vault_dir(&ws).unwrap();
        let helpers_dir = vault_dir.join(VAULT_HELPERS_DIRNAME);
        std::fs::create_dir_all(&helpers_dir).unwrap();
        std::fs::write(vault_dir.join(VAULT_VERIFY_FILENAME), verify_toml).unwrap();

        let check_sh = helpers_dir.join("check.sh");
        let smoke_mjs = helpers_dir.join("smoke.mjs");
        std::fs::write(&check_sh, "#!/bin/sh\necho HELPER_OK\n").unwrap();
        std::fs::set_permissions(&check_sh, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&smoke_mjs, "export const OK = true;\n").unwrap();
        std::fs::set_permissions(&smoke_mjs, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(helpers_dir.join(".env"), "SECRET=bad\n").unwrap();
        symlink("/etc/hosts", helpers_dir.join("escape.mjs")).unwrap();

        trust_verify_toml(&ws, verify_toml).unwrap();

        let fake_ssh = std::fs::canonicalize(create_fake_ssh_script(&tools_dir)).unwrap();
        let fake_riff = tools_dir.join("fake-helper-riff.sh");
        let remote_root = std::fs::canonicalize(&remote_root).unwrap();
        write_executable_script(
            &fake_riff,
            r#"#!/bin/sh
set -e
if [ "$1" = "verify" ] && [ "$2" = "trust" ]; then exit 0; fi
if [ "$1" = "verify" ] && [ "$2" = "status" ]; then
    echo '{"workspaceDigest":"ws-sha256:remote_helper_ok"}'
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "run" ]; then
    [ -x .riff/check.sh ] || exit 11
    [ -f .riff/smoke.mjs ] && [ ! -x .riff/smoke.mjs ] || exit 12
    [ ! -e .riff/.env ] && [ ! -e .riff/escape.mjs ] || exit 13
    HARNESS_SHA=$(sha256sum .riff/verify.toml | awk '{print $1}')
    mkdir -p .riff/evidence
    cat > .riff/evidence/latest.json <<EOF
{
  "schemaVersion": 1,
  "runId": "remote-helper-1",
  "timestampUtc": "2027-01-01T12:00:00Z",
  "timestampUnix": 1800000000,
  "workspaceRoot": "$PWD",
  "workspaceDigest": "ws-sha256:remote_helper_ok",
  "harnessSha256": "$HARNESS_SHA",
  "riskTier": "standard_code",
  "verdict": "PASS",
  "durationMs": 15,
  "probes": [{"id":"unit","kind":"command","passed":true,"blocked":false,"durationMs":12,"summary":"HELPER_OK"}]
}
EOF
    cat .riff/evidence/latest.json
    exit 0
fi
exit 2
"#,
        );
        let fake_riff = std::fs::canonicalize(&fake_riff).unwrap();
        let target = RemoteTarget {
            host: "corp-pc".into(),
            remote_riff_bin: fake_riff.to_string_lossy().into_owned(),
            remote_root_dir: remote_root.to_string_lossy().into_owned(),
            timeout_secs: 60,
        };
        let opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            ..Default::default()
        };

        let res = run_remote_verification(&ws, &target, &opts).unwrap();
        assert_eq!(res.receipt.verdict, Verdict::Pass);

        let remote_ws = PathBuf::from(&res.remote_workspace_dir);
        let sh_mode = std::fs::metadata(remote_ws.join(".riff/check.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let mjs_mode = std::fs::metadata(remote_ws.join(".riff/smoke.mjs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(sh_mode, 0o700, "executable helper must be staged 0700");
        assert_eq!(mjs_mode, 0o600, "non-executable helper must be staged 0600");
        assert!(!remote_ws.join(".riff/.env").exists());
        assert!(!remote_ws.join(".riff/escape.mjs").exists());
    }

    #[cfg(unix)]
    #[test]
    fn remote_verify_tolerates_gitignored_or_cache_outputs_catches_mutation_and_cleans_tar_deletions()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("remote-verify-digest-tar");

        let ws = scratch_dir("remote-ws-digest-tar");
        let tools_dir = scratch_dir("remote-tools-digest-tar");
        let remote_root = scratch_dir("remote-root-digest-tar");

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join(".gitignore"), "custom_ignored/\n.coverage\n").unwrap();
        std::fs::write(ws.join("src/lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();
        std::fs::write(ws.join("src/obsolete.rs"), "// delete me later\n").unwrap();
        let verify_toml =
            b"version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"true\"\n";
        std::fs::write(ws.join(".riff/verify.toml"), verify_toml).unwrap();

        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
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
        trust_verify_toml(&ws, verify_toml).unwrap();

        let fake_ssh = std::fs::canonicalize(create_fake_ssh_script(&tools_dir)).unwrap();
        let remote_root = std::fs::canonicalize(&remote_root).unwrap();

        // A fake remote `riff` whose `verify status` computes a real content-walk
        // digest and `changedPaths` (matching real `compute_non_git_digest` semantics),
        // while `verify run` executes `PROBE_ACTION` on `$PWD` before writing `latest.json`.
        let make_real_walk_riff = |name: &str, probe_action: &str| -> PathBuf {
            let script = tools_dir.join(name);
            let body = format!(
                r#"#!/bin/sh
set -e
compute_status() {{
    python3 - <<'PY'
import hashlib, json, os
root = os.getcwd()
excluded = {{".git", ".riff/evidence", ".riff/tmp", ".workspace", "target", "node_modules", ".pytest_cache", "__pycache__", ".venv"}}
paths = []
for dp, dns, fns in os.walk(root):
    rel_dir = os.path.relpath(dp, root).replace("\\", "/")
    if rel_dir == ".":
        rel_dir = ""
    kept_dns = []
    for d in sorted(dns):
        r = f"{{rel_dir}}/{{d}}" if rel_dir else d
        if r in excluded or d == "__pycache__":
            continue
        kept_dns.append(d)
    dns[:] = kept_dns
    for f in sorted(fns):
        r = f"{{rel_dir}}/{{f}}" if rel_dir else f
        if r in excluded:
            continue
        paths.append(r)
paths.sort()
h = hashlib.sha256(b"fake-walk\0")
for p in paths:
    h.update(p.encode() + b"\0" + open(p, "rb").read() + b"\0")
print(json.dumps({{"workspaceDigest": "ws-sha256:" + h.hexdigest(), "changedPaths": paths}}))
PY
}}
if [ "$1" = "verify" ] && [ "$2" = "trust" ]; then exit 0; fi
if [ "$1" = "verify" ] && [ "$2" = "status" ]; then
    compute_status
    exit 0
fi
if [ "$1" = "verify" ] && [ "$2" = "run" ]; then
    {probe_action}
    STATUS_JSON=$(compute_status)
    POST_DIGEST=$(printf '%s' "$STATUS_JSON" | python3 -c "import json,sys; print(json.load(sys.stdin)['workspaceDigest'])")
    HARNESS_SHA=$(sha256sum .riff/verify.toml | awk '{{print $1}}')
    mkdir -p .riff/evidence
    cat > .riff/evidence/latest.json <<EOF
{{
  "schemaVersion": 1,
  "runId": "walk-run-1",
  "timestampUtc": "2027-01-01T12:00:00Z",
  "timestampUnix": 1800000000,
  "workspaceRoot": "$PWD",
  "workspaceDigest": "$POST_DIGEST",
  "harnessSha256": "$HARNESS_SHA",
  "riskTier": "standard_code",
  "verdict": "PASS",
  "durationMs": 25,
  "probes": [{{"id":"unit","kind":"command","passed":true,"blocked":false,"durationMs":20,"summary":"ok"}}]
}}
EOF
    cat .riff/evidence/latest.json
    exit 0
fi
exit 2
"#
            );
            write_executable_script(&script, &body);
            std::fs::canonicalize(&script).unwrap()
        };

        // Pre-seed a remote `target/` cache to confirm tar cleanup preserves it.
        let remote_ws = PathBuf::from(remote_workspace_dir(&remote_root.to_string_lossy(), &ws));
        std::fs::create_dir_all(remote_ws.join("target/release")).unwrap();
        std::fs::write(remote_ws.join("target/release/cached.o"), "keep-me").unwrap();

        let tar_opts = RemoteRunOptions {
            ssh_bin: Some(fake_ssh.to_string_lossy().into_owned()),
            force_tar_sync: true,
            ..Default::default()
        };

        // 1. Probe generates `.mypy_cache/`, `.coverage`, and `.gitignore`d `custom_ignored/out.txt`
        //    without mutating synced files -> MUST PASS (and clean ephemeral files cleanly)!
        let cache_riff = make_real_walk_riff(
            "riff-cache-outputs.sh",
            "mkdir -p .mypy_cache/3.12 custom_ignored; echo x > .mypy_cache/3.12/meta.json; echo c > .coverage; echo r > custom_ignored/out.txt",
        );
        let target_cache = RemoteTarget {
            host: "corp-pc".into(),
            remote_riff_bin: cache_riff.to_string_lossy().into_owned(),
            remote_root_dir: remote_root.to_string_lossy().into_owned(),
            timeout_secs: 60,
        };
        let res1 = run_remote_verification(&ws, &target_cache, &tar_opts).unwrap();
        assert_eq!(res1.receipt.verdict, Verdict::Pass);
        assert!(remote_ws.join("src/obsolete.rs").is_file());
        assert!(remote_ws.join("target/release/cached.o").is_file());

        // 2. Delete `src/obsolete.rs` locally and re-run via `tar` sync:
        //    `src/obsolete.rs` MUST be deleted on remote while `target/` cache survives!
        std::fs::remove_file(ws.join("src/obsolete.rs")).unwrap();
        let res2 = run_remote_verification(&ws, &target_cache, &tar_opts).unwrap();
        assert_eq!(res2.receipt.verdict, Verdict::Pass);
        assert!(
            !remote_ws.join("src/obsolete.rs").exists(),
            "tar sync must remove files deleted locally instead of leaving phantoms"
        );
        assert!(
            remote_ws.join("target/release/cached.o").is_file(),
            "tar sync cleanup must preserve remote target/ build cache"
        );

        // 3. Probe creates `.mypy_cache/` AND simultaneously mutates `src/lib.rs` -> MUST FAIL CLOSED!
        let mutate_riff = make_real_walk_riff(
            "riff-mutate-source.sh",
            "mkdir -p .mypy_cache; echo x > .mypy_cache/meta.json; echo '// tampered' >> src/lib.rs",
        );
        let target_mutate = RemoteTarget {
            remote_riff_bin: mutate_riff.to_string_lossy().into_owned(),
            ..target_cache.clone()
        };
        let mut_err = run_remote_verification(&ws, &target_mutate, &tar_opts).unwrap_err();
        assert!(
            mut_err.contains("drifted") && mut_err.contains("modified"),
            "expected drift error when synced source file is mutated alongside cache creation, got: {mut_err}"
        );

        // 4. Probe creates an unexpected NON-ignored file `src/rogue.rs` -> MUST FAIL CLOSED!
        let rogue_riff =
            make_real_walk_riff("riff-rogue-file.sh", "echo '// rogue' > src/rogue.rs");
        let target_rogue = RemoteTarget {
            remote_riff_bin: rogue_riff.to_string_lossy().into_owned(),
            ..target_cache
        };
        let rogue_err = run_remote_verification(&ws, &target_rogue, &tar_opts).unwrap_err();
        assert!(
            rogue_err.contains("unexpected non-ignored") && rogue_err.contains("src/rogue.rs"),
            "expected unexpected non-ignored file error, got: {rogue_err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_child_with_timeout_kills_hung_subprocess() {
        let child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let err = wait_child_with_timeout(child, None, Duration::from_millis(120), "hung ssh")
            .unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
    }

    #[test]
    fn git_ignored_paths_handles_large_payload_over_128kib_without_pipe_deadlock() {
        let ws = scratch_dir("remote-git-check-ignore-large");
        std::fs::write(ws.join(".gitignore"), "custom_gen/\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "Test"],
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

        // >200 KiB of NUL-delimited ignored paths (well above the 64 KiB pipe buffer).
        let mut paths: Vec<String> = (0..3_500)
            .map(|i| {
                format!(
                    "custom_gen/bucket_{:04}/generated_build_artifact_chunk_{:04}.js",
                    i / 100,
                    i
                )
            })
            .collect();
        let total_bytes: usize = paths.iter().map(|p| p.len() + 1).sum();
        assert!(
            total_bytes > 128 * 1024,
            "test payload must exceed 128 KiB, got {total_bytes}"
        );
        for i in 0..5 {
            paths.push(format!("src/tracked_candidate_{i}.rs"));
        }

        let ignored = git_ignored_paths(&ws, &paths, Duration::from_secs(15));
        assert_eq!(ignored.len(), 3_500);
        for i in 0..5 {
            assert!(!ignored.contains(&format!("src/tracked_candidate_{i}.rs")));
        }
    }
}
