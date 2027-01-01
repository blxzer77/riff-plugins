//! Cross-repo downstream consumer canary runner (`riff verify canary`).
//!
//! Runs configured `[[downstream_canaries]]` from `.riff/verify.toml` against
//! sibling/external consumer repositories BEFORE publishing shared libraries or
//! SDKs. Supports optional isolated `pack_cmd` staging (`RIFF_CANARY_PACKAGE_DIR`
//! and `RIFF_UPSTREAM_ROOT`), `when_changed` filtering, bounded timeouts, secret
//! redaction, and `0600` evidence persistence at `.riff/evidence/canary.json`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use riff_core::home::{ensure_private_dir, home_dir, riff_home};
use riff_core::workspace::{
    compute_digest, ensure_no_symlink_components, glob_matches, resolve_workspace_root,
};

use crate::browser::{scrub_text, write_private_file_atomic};
use crate::harness::{
    DownstreamCanarySpec, VERIFY_REL_PATH, interpolate_with_secrets, parse_manifest,
    read_resolved_file, resolve_harness_dir, resolve_verify_toml,
};
use crate::process::{resolve_env_map_with_secrets, run_command_bounded, sanitize_filename_token};
use crate::trust::check_verify_trust;

pub const CANARY_REPORT_REL: &str = ".riff/evidence/canary.json";
pub const DEFAULT_CANARY_TIMEOUT_MS: u64 = 180_000;

const OUTPUT_TAIL_MAX_BYTES: usize = 4_096;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanaryOptions {
    #[serde(default)]
    pub name_filter: Option<String>,
    #[serde(default)]
    pub force_all: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanaryResult {
    pub name: String,
    pub repo_dir: String,
    pub passed: bool,
    #[serde(default)]
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub timed_out: bool,
    pub duration_ms: u64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_tail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_tail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanaryReport {
    pub schema_version: u32,
    pub timestamp_utc: String,
    pub workspace_root: String,
    pub passed: bool,
    pub total: usize,
    pub failed: usize,
    #[serde(default)]
    pub skipped: usize,
    pub duration_ms: u64,
    pub results: Vec<CanaryResult>,
}

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Executes configured `[[downstream_canaries]]` from the trusted workspace
/// `verify.toml` (Local > Vault > SiblingMain) and persists a redacted `0600`
/// JSON report at `.riff/evidence/canary.json`.
pub fn run_downstream_canaries(
    workspace_root: &Path,
    opts: &CanaryOptions,
) -> Result<CanaryReport, String> {
    let total_start = Instant::now();
    let root = resolve_workspace_root(workspace_root);

    ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH))?;
    let resolved_verify = resolve_verify_toml(&root).ok_or_else(|| {
        format!(
            "missing `.riff/verify.toml` in {} (run `riff verify init` to create one)",
            root.display()
        )
    })?;
    let verify_bytes = read_resolved_file(&root, VERIFY_REL_PATH, &resolved_verify)?;
    check_verify_trust(&root, &verify_bytes).map_err(|e| e.to_string())?;
    let verify_text = String::from_utf8(verify_bytes)
        .map_err(|e| format!("invalid UTF-8 in `.riff/verify.toml`: {e}"))?;
    let manifest = parse_manifest(&verify_text)?;

    let name_filter = opts
        .name_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let selected_specs: Vec<&DownstreamCanarySpec> = if let Some(target_name) = name_filter {
        let found: Vec<_> = manifest
            .downstream_canaries
            .iter()
            .filter(|c| c.name == target_name)
            .collect();
        if found.is_empty() {
            return Err(format!(
                "unknown downstream canary `{target_name}` in `.riff/verify.toml`"
            ));
        }
        found
    } else {
        manifest.downstream_canaries.iter().collect()
    };

    let needs_changed_paths = !opts.force_all
        && name_filter.is_none()
        && selected_specs.iter().any(|c| !c.when_changed.is_empty());
    let changed_paths: Vec<String> = if needs_changed_paths {
        compute_digest(&root)?
            .changed_paths
            .into_iter()
            .map(|p| normalize_rel(&p))
            .collect()
    } else {
        Vec::new()
    };

    let mut base_vars = BTreeMap::new();
    base_vars.insert(
        "RIFF_WORKSPACE_ROOT".into(),
        root.to_string_lossy().into_owned(),
    );
    base_vars.insert(
        "RIFF_UPSTREAM_ROOT".into(),
        root.to_string_lossy().into_owned(),
    );
    if let Some(harness_dir) = resolve_harness_dir(&resolved_verify) {
        base_vars.insert(
            "RIFF_HARNESS_DIR".into(),
            harness_dir.to_string_lossy().into_owned(),
        );
    }

    let mut secrets: Vec<String> = Vec::new();
    let manifest_vars = resolve_env_map_with_secrets(&base_vars, &manifest.env, &mut secrets);

    let temp_root = riff_home()
        .join("tmp")
        .join(format!("canary-{}", uuid::Uuid::new_v4().simple()));
    ensure_private_dir(&temp_root).map_err(|e| {
        format!(
            "cannot create canary temp dir `{}`: {e}",
            temp_root.display()
        )
    })?;
    let _cleanup = TempDirCleanup(temp_root.clone());
    let log_dir = temp_root.join("logs");
    ensure_private_dir(&log_dir)
        .map_err(|e| format!("cannot create canary log dir `{}`: {e}", log_dir.display()))?;

    let mut results = Vec::with_capacity(selected_specs.len());
    for (idx, spec) in selected_specs.into_iter().enumerate() {
        let should_skip = !opts.force_all
            && name_filter.is_none()
            && !spec.when_changed.is_empty()
            && !changed_paths.is_empty()
            && !any_glob_matches(&spec.when_changed, &changed_paths);

        if should_skip {
            results.push(CanaryResult {
                name: spec.name.clone(),
                repo_dir: scrub_text(&spec.repo_dir, &secrets),
                passed: true,
                skipped: true,
                skip_reason: Some("unaffected by changed paths".into()),
                exit_code: None,
                timed_out: false,
                duration_ms: 0,
                summary: "skipped: unaffected by changed paths".into(),
                pack_duration_ms: None,
                stdout_tail: None,
                stderr_tail: None,
            });
            continue;
        }

        let res = execute_single_canary(
            &root,
            spec,
            idx,
            &manifest_vars,
            &temp_root,
            &log_dir,
            &mut secrets,
        );
        results.push(res);
    }

    let total = results.len();
    let failed = results.iter().filter(|r| !r.passed).count();
    let skipped = results.iter().filter(|r| r.skipped).count();
    let passed = failed == 0;
    let duration_ms = total_start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    let report = CanaryReport {
        schema_version: 1,
        timestamp_utc: Utc::now().to_rfc3339(),
        workspace_root: root.display().to_string(),
        passed,
        total,
        failed,
        skipped,
        duration_ms,
        results,
    }
    .redacted(&secrets);

    persist_canary_report(&root, &report)?;
    Ok(report)
}

/// Renders a concise summary of a [`CanaryReport`] for CLI stdout and MCP output.
pub fn render_canary_report(report: &CanaryReport) -> String {
    let mut out = String::new();
    let verdict = if report.passed { "PASS" } else { "FAIL" };
    let _ = writeln!(
        out,
        "Downstream Canary Report: {verdict} (total: {}, failed: {}, skipped: {}, {}ms)",
        report.total, report.failed, report.skipped, report.duration_ms
    );

    if report.results.is_empty() {
        let _ = writeln!(out, "  (no downstream canaries configured)");
        return out;
    }

    for r in &report.results {
        let tag = if r.skipped {
            "SKIP"
        } else if r.passed {
            "PASS"
        } else {
            "FAIL"
        };
        let _ = writeln!(
            out,
            "- [{tag}] `{}` (`{}`, {}ms): {}",
            r.name, r.repo_dir, r.duration_ms, r.summary
        );
        if !r.passed {
            if let Some(ref err) = r.stderr_tail
                && !err.trim().is_empty()
            {
                let _ = writeln!(out, "  stderr tail:\n{}", indent_block(err, 4));
            } else if let Some(ref stdout) = r.stdout_tail
                && !stdout.trim().is_empty()
            {
                let _ = writeln!(out, "  stdout tail:\n{}", indent_block(stdout, 4));
            }
        }
    }

    out
}

impl CanaryReport {
    fn redacted(mut self, secrets: &[String]) -> Self {
        for r in &mut self.results {
            r.repo_dir = scrub_text(&r.repo_dir, secrets);
            r.summary = scrub_text(&r.summary, secrets);
            r.skip_reason = r.skip_reason.as_deref().map(|s| scrub_text(s, secrets));
            r.stdout_tail = r.stdout_tail.as_deref().map(|s| scrub_text(s, secrets));
            r.stderr_tail = r.stderr_tail.as_deref().map(|s| scrub_text(s, secrets));
        }
        self
    }
}

fn execute_single_canary(
    upstream_root: &Path,
    spec: &DownstreamCanarySpec,
    idx: usize,
    manifest_vars: &BTreeMap<String, String>,
    temp_root: &Path,
    log_dir: &Path,
    secrets: &mut Vec<String>,
) -> CanaryResult {
    let start = Instant::now();
    let mut canary_env = resolve_env_map_with_secrets(manifest_vars, &spec.env, secrets);
    canary_env.insert(
        "RIFF_UPSTREAM_ROOT".into(),
        upstream_root.to_string_lossy().into_owned(),
    );

    let raw_repo_dir = interpolate_with_secrets(&spec.repo_dir, &canary_env, secrets);
    let resolved_repo = match resolve_downstream_repo_dir(upstream_root, &raw_repo_dir) {
        Ok(p) => p,
        Err(err) => {
            return CanaryResult {
                name: spec.name.clone(),
                repo_dir: raw_repo_dir,
                passed: false,
                skipped: false,
                skip_reason: None,
                exit_code: None,
                timed_out: false,
                duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                summary: err,
                pack_duration_ms: None,
                stdout_tail: None,
                stderr_tail: None,
            };
        }
    };
    if !resolved_repo.is_dir() {
        return CanaryResult {
            name: spec.name.clone(),
            repo_dir: raw_repo_dir,
            passed: false,
            skipped: false,
            skip_reason: None,
            exit_code: None,
            timed_out: false,
            duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
            summary: format!(
                "downstream repo_dir `{}` does not exist or is not a directory",
                resolved_repo.display()
            ),
            pack_duration_ms: None,
            stdout_tail: None,
            stderr_tail: None,
        };
    }
    let repo_dir = std::fs::canonicalize(&resolved_repo).unwrap_or(resolved_repo);
    let timeout = Duration::from_millis(spec.timeout_ms.unwrap_or(DEFAULT_CANARY_TIMEOUT_MS));

    let mut pack_duration_ms = None;
    let mut remaining_timeout = timeout;

    if let Some(ref raw_pack_cmd) = spec.pack_cmd {
        let pkg_dir = temp_root.join(format!("pkg-{idx}-{}", sanitize_filename_token(&spec.name)));
        if let Err(err) = ensure_private_dir(&pkg_dir) {
            return CanaryResult {
                name: spec.name.clone(),
                repo_dir: repo_dir.display().to_string(),
                passed: false,
                skipped: false,
                skip_reason: None,
                exit_code: None,
                timed_out: false,
                duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                summary: format!("failed to create isolated package dir: {err}"),
                pack_duration_ms: None,
                stdout_tail: None,
                stderr_tail: None,
            };
        }
        canary_env.insert(
            "RIFF_CANARY_PACKAGE_DIR".into(),
            pkg_dir.to_string_lossy().into_owned(),
        );

        let pack_cmd = interpolate_with_secrets(raw_pack_cmd, &canary_env, secrets);
        let pack_outcome = match run_command_bounded(
            &pack_cmd,
            upstream_root,
            &canary_env,
            log_dir,
            &format!("canary-pack-{}", spec.name),
            remaining_timeout,
        ) {
            Ok(o) => o,
            Err(err) => {
                return CanaryResult {
                    name: spec.name.clone(),
                    repo_dir: repo_dir.display().to_string(),
                    passed: false,
                    skipped: false,
                    skip_reason: None,
                    exit_code: None,
                    timed_out: false,
                    duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                    summary: format!("failed to launch pack_cmd: {err}"),
                    pack_duration_ms: None,
                    stdout_tail: None,
                    stderr_tail: None,
                };
            }
        };

        pack_duration_ms = Some(pack_outcome.duration_ms);
        if pack_outcome.timed_out || pack_outcome.exit_code != Some(0) {
            let summary = if pack_outcome.timed_out {
                format!("pack_cmd timed out after {}ms", timeout.as_millis())
            } else {
                format!(
                    "pack_cmd failed (exit {}, {}ms)",
                    pack_outcome
                        .exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into()),
                    pack_outcome.duration_ms
                )
            };
            return CanaryResult {
                name: spec.name.clone(),
                repo_dir: repo_dir.display().to_string(),
                passed: false,
                skipped: false,
                skip_reason: None,
                exit_code: pack_outcome.exit_code,
                timed_out: pack_outcome.timed_out,
                duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                summary,
                pack_duration_ms,
                stdout_tail: non_empty_tail(&pack_outcome.stdout, OUTPUT_TAIL_MAX_BYTES, secrets),
                stderr_tail: non_empty_tail(&pack_outcome.stderr, OUTPUT_TAIL_MAX_BYTES, secrets),
            };
        }

        remaining_timeout = timeout.saturating_sub(Duration::from_millis(pack_outcome.duration_ms));
        if remaining_timeout.is_zero() {
            return CanaryResult {
                name: spec.name.clone(),
                repo_dir: repo_dir.display().to_string(),
                passed: false,
                skipped: false,
                skip_reason: None,
                exit_code: None,
                timed_out: true,
                duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                summary: format!(
                    "canary timeout budget ({}ms) exhausted during pack_cmd",
                    timeout.as_millis()
                ),
                pack_duration_ms,
                stdout_tail: None,
                stderr_tail: None,
            };
        }
    }

    let cmd = interpolate_with_secrets(&spec.cmd, &canary_env, secrets);
    let outcome = match run_command_bounded(
        &cmd,
        &repo_dir,
        &canary_env,
        log_dir,
        &format!("canary-run-{}", spec.name),
        remaining_timeout,
    ) {
        Ok(o) => o,
        Err(err) => {
            return CanaryResult {
                name: spec.name.clone(),
                repo_dir: repo_dir.display().to_string(),
                passed: false,
                skipped: false,
                skip_reason: None,
                exit_code: None,
                timed_out: false,
                duration_ms: start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                summary: format!("failed to launch canary cmd: {err}"),
                pack_duration_ms,
                stdout_tail: None,
                stderr_tail: None,
            };
        }
    };

    let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let passed = !outcome.timed_out && outcome.exit_code == Some(0);
    let summary = if outcome.timed_out {
        format!("timed out after {}ms", timeout.as_millis())
    } else if passed {
        format!("passed (exit 0, {duration_ms}ms)")
    } else {
        format!(
            "failed (exit {}, {duration_ms}ms)",
            outcome
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into())
        )
    };

    CanaryResult {
        name: spec.name.clone(),
        repo_dir: repo_dir.display().to_string(),
        passed,
        skipped: false,
        skip_reason: None,
        exit_code: outcome.exit_code,
        timed_out: outcome.timed_out,
        duration_ms,
        summary,
        pack_duration_ms,
        stdout_tail: non_empty_tail(&outcome.stdout, OUTPUT_TAIL_MAX_BYTES, secrets),
        stderr_tail: non_empty_tail(&outcome.stderr, OUTPUT_TAIL_MAX_BYTES, secrets),
    }
}

fn resolve_downstream_repo_dir(upstream_root: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("downstream `repo_dir` cannot contain NUL bytes after interpolation".into());
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "downstream `repo_dir` expanded to empty string after interpolation (check env fallback)"
                .into(),
        );
    }
    if trimmed.contains("${") {
        return Err(format!(
            "downstream `repo_dir` `{trimmed}` contains unresolved `${{...}}` placeholder"
        ));
    }
    if trimmed == "~" || trimmed.starts_with("~/") {
        let Some(home) = home_dir() else {
            return Err(format!(
                "cannot expand `~` in downstream `repo_dir` `{trimmed}`: HOME/USERPROFILE is unset"
            ));
        };
        return Ok(if trimmed == "~" {
            home
        } else {
            home.join(&trimmed[2..])
        });
    }
    if let Some(rest) = trimmed.strip_prefix("$RIFF_HOME/") {
        return Ok(riff_home().join(rest));
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(upstream_root.join(path))
    }
}

fn persist_canary_report(workspace_root: &Path, report: &CanaryReport) -> Result<PathBuf, String> {
    let dest = ensure_no_symlink_components(workspace_root, Path::new(CANARY_REPORT_REL))?;
    if let Some(parent) = dest.parent() {
        ensure_private_dir(parent)
            .map_err(|e| format!("cannot create evidence dir `{}`: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|e| format!("cannot serialize canary report: {e}"))?;
    write_private_file_atomic(&dest, &bytes)?;
    Ok(dest)
}

fn non_empty_tail(raw: &str, max_bytes: usize, secrets: &[String]) -> Option<String> {
    let clean = scrub_text(raw, secrets);
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_string());
    }
    let mut start = trimmed.len() - max_bytes;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    Some(format!("...[truncated]\n{}", &trimmed[start..]))
}

fn indent_block(text: &str, spaces: usize) -> String {
    let pad = " ".repeat(spaces);
    text.lines()
        .map(|l| format!("{pad}{l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn normalize_rel(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    replaced.trim_start_matches("./").to_string()
}

fn any_glob_matches(globs: &[String], paths: &[String]) -> bool {
    globs
        .iter()
        .any(|g| paths.iter().any(|p| glob_matches(g, p)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap()
                .success(),
            "git {args:?} failed"
        );
    }

    fn init_git_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "t@example.com"]);
        git(dir, &["config", "user.name", "T"]);
    }

    #[test]
    fn canary_pack_and_run_exports_env_redacts_secrets_and_persists_0600_report() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("canary-pack-run");

        let base = scratch_dir("canary-pack-run-repos");
        let upstream = base.join("sdk");
        let consumer = base.join("consumer-app");
        std::fs::create_dir_all(upstream.join(".riff")).unwrap();
        std::fs::create_dir_all(&consumer).unwrap();
        std::fs::write(upstream.join("package.json"), r#"{"name":"my-sdk"}"#).unwrap();

        let secret = "sk-proj-canarysecretvalue0123456789abc";
        let manifest = format!(
            r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[downstream_canaries]]
name = "consumer-smoke"
repo_dir = "../consumer-app"
pack_cmd = "printf 'sdk-tarball-ok' > \"$RIFF_CANARY_PACKAGE_DIR/my-sdk-1.0.0.tgz\""
cmd = "test -f \"$RIFF_CANARY_PACKAGE_DIR/my-sdk-1.0.0.tgz\" && test -f \"$RIFF_UPSTREAM_ROOT/package.json\" && echo 'consumer ok token={secret}'"
timeout_ms = 30000
"#
        );
        std::fs::write(upstream.join(".riff/verify.toml"), &manifest).unwrap();

        // Untrusted manifest must fail closed.
        let untrusted_err =
            run_downstream_canaries(&upstream, &CanaryOptions::default()).unwrap_err();
        assert!(untrusted_err.contains("not trusted"), "{untrusted_err}");

        // Trust and run.
        crate::trust::trust_verify_toml(&upstream, manifest.as_bytes()).unwrap();
        let report = run_downstream_canaries(&upstream, &CanaryOptions::default()).unwrap();
        assert!(report.passed, "{report:?}");
        assert_eq!(report.total, 1);
        assert_eq!(report.failed, 0);
        assert_eq!(report.skipped, 0);
        assert_eq!(report.results.len(), 1);
        assert!(report.results[0].pack_duration_ms.is_some());
        let stdout_tail = report.results[0].stdout_tail.as_deref().unwrap_or("");
        assert!(stdout_tail.contains("consumer ok"), "{stdout_tail}");
        assert!(
            !stdout_tail.contains(secret),
            "secret leaked: {stdout_tail}"
        );
        assert!(stdout_tail.contains("<redacted>"), "{stdout_tail}");

        // Report persisted at `.riff/evidence/canary.json` with mode 0600 and redacted.
        let persisted_path = upstream.join(CANARY_REPORT_REL);
        assert!(persisted_path.is_file());
        let persisted_text = std::fs::read_to_string(&persisted_path).unwrap();
        assert!(!persisted_text.contains(secret));
        let parsed: CanaryReport = serde_json::from_str(&persisted_text).unwrap();
        assert_eq!(parsed, report);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&persisted_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "canary.json must be 0600, got {mode:o}");
        }

        let rendered = render_canary_report(&report);
        assert!(rendered.contains("PASS"), "{rendered}");
        assert!(rendered.contains("consumer-smoke"), "{rendered}");
        assert!(!rendered.contains(secret), "{rendered}");
    }

    #[test]
    fn canary_filters_by_when_changed_force_all_and_name_filter() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("canary-filters");

        let base = scratch_dir("canary-filters-repos");
        let upstream = base.join("sdk");
        let consumer_a = base.join("consumer-a");
        let consumer_b = base.join("consumer-b");
        init_git_repo(&upstream);
        std::fs::create_dir_all(upstream.join("packages/core")).unwrap();
        std::fs::create_dir_all(upstream.join("packages/cli")).unwrap();
        std::fs::create_dir_all(upstream.join(".riff")).unwrap();
        std::fs::create_dir_all(&consumer_a).unwrap();
        std::fs::create_dir_all(&consumer_b).unwrap();

        std::fs::write(
            upstream.join("packages/core/index.ts"),
            "export const x = 1;\n",
        )
        .unwrap();
        std::fs::write(
            upstream.join("packages/cli/index.ts"),
            "export const y = 1;\n",
        )
        .unwrap();
        let manifest = r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[downstream_canaries]]
name = "core-consumer"
repo_dir = "../consumer-a"
cmd = "echo core-ran"
when_changed = ["packages/core/**"]

[[downstream_canaries]]
name = "cli-consumer"
repo_dir = "../consumer-b"
cmd = "echo cli-ran"
when_changed = ["packages/cli/**"]
"#;
        std::fs::write(upstream.join(".riff/verify.toml"), manifest).unwrap();
        git(&upstream, &["add", "."]);
        git(&upstream, &["commit", "-q", "-m", "init"]);
        crate::trust::trust_verify_toml(&upstream, manifest.as_bytes()).unwrap();

        // Modify only `packages/core/index.ts` -> `core-consumer` runs, `cli-consumer` skips!
        std::fs::write(
            upstream.join("packages/core/index.ts"),
            "export const x = 2;\n",
        )
        .unwrap();
        let selective = run_downstream_canaries(&upstream, &CanaryOptions::default()).unwrap();
        assert!(selective.passed);
        assert_eq!(selective.total, 2);
        assert_eq!(selective.skipped, 1);
        assert!(!selective.results[0].skipped);
        assert_eq!(selective.results[0].name, "core-consumer");
        assert!(selective.results[1].skipped);
        assert_eq!(selective.results[1].name, "cli-consumer");

        // `force_all = true` runs BOTH canaries regardless of `when_changed`.
        let forced = run_downstream_canaries(
            &upstream,
            &CanaryOptions {
                name_filter: None,
                force_all: true,
            },
        )
        .unwrap();
        assert!(forced.passed);
        assert_eq!(forced.total, 2);
        assert_eq!(forced.skipped, 0);

        // `name_filter` runs only the named canary even when unaffected by `when_changed`.
        let named = run_downstream_canaries(
            &upstream,
            &CanaryOptions {
                name_filter: Some("cli-consumer".into()),
                force_all: false,
            },
        )
        .unwrap();
        assert!(named.passed);
        assert_eq!(named.total, 1);
        assert_eq!(named.skipped, 0);
        assert_eq!(named.results[0].name, "cli-consumer");

        // Unknown `name_filter` errors cleanly.
        assert!(
            run_downstream_canaries(
                &upstream,
                &CanaryOptions {
                    name_filter: Some("missing".into()),
                    force_all: false,
                },
            )
            .unwrap_err()
            .contains("unknown downstream canary")
        );
    }

    #[test]
    fn canary_handles_missing_repo_dir_failing_cmd_and_timeout_and_vault_manifest() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("canary-failures");

        let base = scratch_dir("canary-failures-repos");
        let upstream = base.join("sdk");
        let consumer = base.join("consumer");
        init_git_repo(&upstream);
        std::fs::create_dir_all(&consumer).unwrap();
        std::fs::write(upstream.join("README.md"), "# sdk\n").unwrap();
        git(&upstream, &["add", "README.md"]);
        git(&upstream, &["commit", "-q", "-m", "init"]);

        let manifest = r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[downstream_canaries]]
name = "missing-dir"
repo_dir = "../does-not-exist"
cmd = "true"

[[downstream_canaries]]
name = "failing-pack"
repo_dir = "../consumer"
pack_cmd = "echo 'pack failed' >&2 && exit 3"
cmd = "echo 'should not run'"

[[downstream_canaries]]
name = "failing-cmd"
repo_dir = "../consumer"
cmd = "echo 'breaking default error' >&2 && exit 2"

[[downstream_canaries]]
name = "timeout-cmd"
repo_dir = "../consumer"
cmd = "sleep 5"
timeout_ms = 150
"#;
        // Host manifest in Vault (not Local) to verify Local/Vault/SiblingMain resolution!
        let vault_dir = crate::harness::repo_vault_dir(&upstream).unwrap();
        ensure_private_dir(&vault_dir).unwrap();
        std::fs::write(
            vault_dir.join(crate::harness::VAULT_VERIFY_FILENAME),
            manifest,
        )
        .unwrap();
        crate::trust::trust_verify_toml(&upstream, manifest.as_bytes()).unwrap();

        let report = run_downstream_canaries(&upstream, &CanaryOptions::default()).unwrap();
        assert!(!report.passed);
        assert_eq!(report.total, 4);
        assert_eq!(report.failed, 4);

        assert!(
            report.results[0]
                .summary
                .contains("does not exist or is not a directory"),
            "{:?}",
            report.results[0]
        );
        assert_eq!(report.results[1].exit_code, Some(3));
        assert!(
            report.results[1].summary.contains("pack_cmd failed"),
            "{:?}",
            report.results[1]
        );
        assert_eq!(report.results[2].exit_code, Some(2));
        assert!(
            report.results[2]
                .stderr_tail
                .as_deref()
                .unwrap_or("")
                .contains("breaking default error"),
            "{:?}",
            report.results[2]
        );
        assert!(report.results[3].timed_out);

        let rendered = render_canary_report(&report);
        assert!(rendered.contains("FAIL"), "{rendered}");
        assert!(rendered.contains("breaking default error"), "{rendered}");
    }

    #[test]
    fn canary_rejects_empty_unresolved_or_unexpandable_home_repo_dir_without_running_in_upstream() {
        use riff_core::test_env::EnvVarGuard;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("canary-bad-repo-dir");
        let _unset_consumer = EnvVarGuard::unset("RIFF_TEST_UNSET_CONSUMER_DIR");

        let upstream = scratch_dir("canary-bad-repo-dir-upstream");
        std::fs::create_dir_all(upstream.join(".riff")).unwrap();
        let sentinel = upstream.join("SHOULD_NOT_BE_CREATED");

        let manifest = r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[downstream_canaries]]
name = "empty-env-fallback"
repo_dir = "${env:RIFF_TEST_UNSET_CONSUMER_DIR:-}"
cmd = "touch SHOULD_NOT_BE_CREATED"

[[downstream_canaries]]
name = "unresolved-placeholder"
repo_dir = "${env:RIFF_TEST_UNSET_CONSUMER_DIR}/app"
cmd = "touch SHOULD_NOT_BE_CREATED"

[[downstream_canaries]]
name = "tilde-without-home"
repo_dir = "~/missing-consumer"
cmd = "touch SHOULD_NOT_BE_CREATED"
"#;
        std::fs::write(upstream.join(".riff/verify.toml"), manifest).unwrap();
        crate::trust::trust_verify_toml(&upstream, manifest.as_bytes()).unwrap();

        let _unset_home = EnvVarGuard::unset("HOME");
        let _unset_userprofile = EnvVarGuard::unset("USERPROFILE");

        let report = run_downstream_canaries(&upstream, &CanaryOptions::default()).unwrap();
        assert!(!report.passed);
        assert_eq!(report.total, 3);
        assert_eq!(report.failed, 3);
        assert!(
            !sentinel.exists(),
            "canary must NEVER execute inside upstream_root when repo_dir expands to empty/unresolved"
        );
        assert!(
            report.results[0].summary.contains("empty string"),
            "{:?}",
            report.results[0]
        );
        assert!(
            report.results[1].summary.contains("unresolved"),
            "{:?}",
            report.results[1]
        );
        assert!(
            report.results[2].summary.contains("HOME/USERPROFILE"),
            "{:?}",
            report.results[2]
        );
    }
}
