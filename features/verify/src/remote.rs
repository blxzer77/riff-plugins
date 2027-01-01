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
    HarnessSource, ProbeTier, VERIFY_REL_PATH, read_resolved_file, resolve_verify_toml,
};
use crate::trust::{check_contract_lock, check_verify_trust, trust_ledger_path};

/// Paths excluded when syncing a local workspace to a remote verification host.
/// Mirrors `riff_core::workspace` digest exclusions so remote `target/`,
/// `node_modules/`, and `.venv/` caches survive incremental `rsync --delete`
/// runs while local `.git` metadata and `.riff/evidence/` never leak across.
pub const REMOTE_SYNC_EXCLUDES: &[&str] = &[
    ".git",
    ".riff/evidence",
    ".riff/tmp",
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
    "./.workspace",
    "./target",
    "./node_modules",
    "./.pytest_cache",
    "./.venv",
    "__pycache__",
];

const REMOTE_PRE_STATUS_REL: &str = ".riff/tmp/remote-pre-status.json";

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
        "set -e; {bin_init}; cd {quoted_dir}; \"$RIFF_BIN\" verify trust >/dev/null; \
         mkdir -p .riff/tmp; \
         \"$RIFF_BIN\" verify status --json > {pre_status} 2>/dev/null || true; \
         set +e; \"$RIFF_BIN\" {run_args}; rc=$?; exit \"$rc\"",
        pre_status = shell_quote(REMOTE_PRE_STATUS_REL),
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

    // Resolve optional `contract.toml` (Local > Vault > SiblingMain) and enforce
    // any local contract lock before syncing.
    ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH))?;
    let resolved_contract = resolve_contract_toml(&root);
    let contract_bytes = match &resolved_contract {
        Some(resolved) => Some(read_resolved_file(&root, CONTRACT_REL_PATH, resolved)?),
        None => None,
    };
    check_contract_lock(&root, contract_bytes.as_deref()).map_err(|e| e.to_string())?;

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
    //    both ends so build caches persist; falling back to `tar` stream).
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

    // 3. Stage the exact locally-verified `verify.toml` (and `contract.toml` if
    //    present; clear stale remote `contract.toml` otherwise) into remote `.riff/`.
    stage_remote_file(
        ssh_bin,
        target,
        &resolved_remote_dir,
        VERIFY_REL_PATH,
        &verify_bytes,
        remaining_timeout(overall_deadline, "remote stage verify.toml")?,
    )?;
    if let Some(ref cbytes) = contract_bytes {
        stage_remote_file(
            ssh_bin,
            target,
            &resolved_remote_dir,
            CONTRACT_REL_PATH,
            cbytes,
            remaining_timeout(overall_deadline, "remote stage contract.toml")?,
        )?;
    } else {
        let rm_cmd = format!(
            "rm -f {}/{}",
            quote_remote_path(&resolved_remote_dir),
            shell_quote(CONTRACT_REL_PATH)
        );
        let _ = run_ssh_command(
            ssh_bin,
            target,
            &rm_cmd,
            None,
            remaining_timeout(overall_deadline, "remote clean contract.toml")?,
        );
    }

    // 4. Execute remote `riff verify trust` + pre-status digest capture +
    //    `riff verify run ... --json`.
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

    // 5. Fetch remote pre-run digest (best-effort; falls back to strict local
    //    digest equality if absent) and remote receipt JSON.
    let expected_remote_digest = fetch_remote_pre_digest(
        ssh_bin,
        target,
        &resolved_remote_dir,
        remaining_timeout(overall_deadline, "remote pre-status fetch")?,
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

    // 6. Verify local stability, remote non-drift, and harness SHA-256 match,
    //    then stamp local workspace metadata onto the receipt.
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
    let extract_cmd = format!("set -e; mkdir -p {quoted_dir}; tar -xzf - -C {quoted_dir}");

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

fn stage_remote_file(
    ssh_bin: &str,
    target: &RemoteTarget,
    remote_dir: &str,
    rel_path: &str,
    bytes: &[u8],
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
    let cmd = format!("set -e; {mkdir_part}; cat > {quoted_dir}/{quoted_rel}");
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

fn fetch_remote_pre_digest(
    ssh_bin: &str,
    target: &RemoteTarget,
    remote_dir: &str,
    timeout: Duration,
) -> Option<String> {
    let cmd = format!(
        "cat {}/{}",
        quote_remote_path(remote_dir),
        shell_quote(REMOTE_PRE_STATUS_REL)
    );
    let out = run_ssh_command(ssh_bin, target, &cmd, None, timeout).ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    val.get("workspaceDigest")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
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
    fn remote_verify_excludes_linked_worktree_dot_git_file_stages_contract_and_handles_fail_verdict()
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
    [ -f .riff/verify.toml ] && [ -f .riff/contract.toml ] || exit 3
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
        assert!(remote_ws.join(".riff/contract.toml").is_file());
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
}
