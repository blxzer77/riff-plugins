//! Agent-readable read-only runtime observability (`riff observe`).
//!
//! Queries a built-in `"browser_report"` source (reading `.riff/evidence/browser-report.json`
//! or the latest run's `browser-report.json`) plus optional configured `[[observability]]`
//! sources in `.riff/verify.toml` (`browser_report`, `log_file`, `command`, `http_json`).
//!
//! Security & context-budget guarantees:
//! - Strictly read-only on the workspace (temp command logs live under `$RIFF_HOME/tmp/`).
//! - Every output line, summary, and error passes through [`riff_core::redact::redact_text`]
//!   (and secret scrubbing for any runtime `auth_env` / `${env:...}` values) BEFORE query
//!   filtering and BEFORE returning.
//! - Output is capped to `max_lines` (default 80) and `max_bytes` (default 8,000) so agent
//!   context windows never blow up.
//! - `log_file` and `browser_report` enforce symlink-free confined paths and reject
//!   credential-bearing files.
//! - `command` and `http_json` require trusted `.riff/verify.toml` (`check_verify_trust`);
//!   `command` scrubs credential env vars from its child environment; `http_json` enforces
//!   loopback-or-`verify.browser.allowedHosts` allowlist on both initial URL and redirects.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use riff_core::home::{ensure_private_dir, riff_home};
use riff_core::redact::{is_credential_key, is_credential_path, redact_value};
use riff_core::settings::BrowserSettings;
use riff_core::workspace::{
    ensure_confined_path, ensure_no_symlink_components, resolve_workspace_root,
};

use crate::browser::{active_browser_settings, scrub_text};
use crate::evidence::{EVIDENCE_DIR_REL, LATEST_RECEIPT_REL};
use crate::harness::{
    ObservabilitySourceKind, ObservabilitySourceSpec, VERIFY_REL_PATH, interpolate_with_secrets,
    is_valid_http_header_name, parse_manifest, read_resolved_file, resolve_verify_toml,
    validate_observability_command, validate_observability_url,
};
use crate::process::{reap_process_group, resolve_env_map_with_secrets, sanitize_filename_token};
use crate::trust::check_verify_trust;

pub const DEFAULT_OBSERVE_MAX_LINES: usize = 80;
pub const DEFAULT_OBSERVE_MAX_BYTES: usize = 8_000;
pub const DEFAULT_OBSERVE_TIMEOUT_MS: u64 = 10_000;
pub const BUILTIN_BROWSER_REPORT_ID: &str = "browser_report";

const MAX_OBSERVE_BYTES_HARD_CAP: usize = 256 * 1024;
const MAX_OBSERVE_LINES_HARD_CAP: usize = 1_000;
const MAX_BROWSER_REPORT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LOG_TAIL_READ_BYTES: u64 = 1024 * 1024;
const MAX_HTTP_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_COMMAND_TIMEOUT_MS: u64 = 60_000;
const MAX_HTTP_TIMEOUT_MS: u64 = 30_000;

fn default_max_lines() -> usize {
    DEFAULT_OBSERVE_MAX_LINES
}

fn default_max_bytes() -> usize {
    DEFAULT_OBSERVE_MAX_BYTES
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserveOptions {
    #[serde(default)]
    pub source_filter: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default = "default_max_lines")]
    pub max_lines: usize,
    #[serde(default = "default_max_bytes")]
    pub max_bytes: usize,
}

impl Default for ObserveOptions {
    fn default() -> Self {
        Self {
            source_filter: None,
            query: None,
            max_lines: DEFAULT_OBSERVE_MAX_LINES,
            max_bytes: DEFAULT_OBSERVE_MAX_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveSourceStatus {
    Ok,
    Empty,
    Missing,
    Error,
}

impl ObserveSourceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ObserveSourceStatus::Ok => "ok",
            ObserveSourceStatus::Empty => "empty",
            ObserveSourceStatus::Missing => "missing",
            ObserveSourceStatus::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserveSourceResult {
    pub id: String,
    pub kind: String,
    pub status: ObserveSourceStatus,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObserveReport {
    pub workspace_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub sources: Vec<ObserveSourceResult>,
    pub total_lines: usize,
    pub total_bytes: usize,
    pub truncated: bool,
}

/// Queries runtime observability sources (built-in `"browser_report"` plus any
/// `[[observability]]` entries configured in `.riff/verify.toml`) using active
/// host `verify.browser` allowlist settings.
pub fn query_observability(
    workspace_root: &Path,
    opts: &ObserveOptions,
) -> Result<ObserveReport, String> {
    let settings = active_browser_settings();
    query_observability_with_settings(workspace_root, opts, &settings)
}

/// Queries runtime observability sources using explicit `browser_settings` for
/// `http_json` host allowlist validation.
pub fn query_observability_with_settings(
    workspace_root: &Path,
    opts: &ObserveOptions,
    browser_settings: &BrowserSettings,
) -> Result<ObserveReport, String> {
    let root = resolve_workspace_root(workspace_root);
    let max_lines = if opts.max_lines == 0 {
        DEFAULT_OBSERVE_MAX_LINES
    } else {
        opts.max_lines.min(MAX_OBSERVE_LINES_HARD_CAP)
    };
    let max_bytes = if opts.max_bytes == 0 {
        DEFAULT_OBSERVE_MAX_BYTES
    } else {
        opts.max_bytes.min(MAX_OBSERVE_BYTES_HARD_CAP)
    };

    let query_trimmed = opts
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let matcher = query_trimmed.as_deref().map(QueryMatcher::compile);

    let source_filter = opts
        .source_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let loaded = load_optional_manifest(&root)?;
    let configured_sources: Vec<ObservabilitySourceSpec> = loaded
        .as_ref()
        .map(|m| m.sources.clone())
        .unwrap_or_default();
    let manifest_env: BTreeMap<String, String> =
        loaded.as_ref().map(|m| m.env.clone()).unwrap_or_default();
    let trust_error: Option<String> = loaded.as_ref().and_then(|m| m.trust_error.clone());

    let mut plan: Vec<ObservabilitySourceSpec> = Vec::new();
    let has_explicit_builtin = configured_sources
        .iter()
        .any(|s| s.id == BUILTIN_BROWSER_REPORT_ID);
    if !has_explicit_builtin {
        plan.push(ObservabilitySourceSpec {
            id: BUILTIN_BROWSER_REPORT_ID.to_string(),
            kind: ObservabilitySourceKind::BrowserReport,
            path: None,
            cmd: None,
            url: None,
            auth_header: None,
            auth_env: None,
            timeout_ms: None,
            max_bytes: None,
        });
    }
    plan.extend(configured_sources);

    let selected: Vec<ObservabilitySourceSpec> = if let Some(ref filter) = source_filter {
        let matched: Vec<_> = plan.into_iter().filter(|s| s.id == *filter).collect();
        if matched.is_empty() {
            let available: Vec<String> = loaded
                .as_ref()
                .map(|m| {
                    let mut ids: Vec<String> = m.sources.iter().map(|s| s.id.clone()).collect();
                    if !ids.iter().any(|id| id == BUILTIN_BROWSER_REPORT_ID) {
                        ids.insert(0, BUILTIN_BROWSER_REPORT_ID.to_string());
                    }
                    ids
                })
                .unwrap_or_else(|| vec![BUILTIN_BROWSER_REPORT_ID.to_string()]);
            return Err(format!(
                "unknown observability source `{filter}` (available: {})",
                available.join(", ")
            ));
        }
        matched
    } else {
        plan
    };

    let mut remaining_lines = max_lines;
    let mut remaining_bytes = max_bytes;
    let mut total_lines = 0usize;
    let mut total_bytes = 0usize;
    let mut any_truncated = false;
    let mut results = Vec::with_capacity(selected.len());

    for spec in selected {
        let effective_max_bytes = spec
            .max_bytes
            .unwrap_or(remaining_bytes)
            .min(remaining_bytes);
        let mut res = if remaining_lines == 0 || effective_max_bytes == 0 {
            any_truncated = true;
            ObserveSourceResult {
                id: spec.id.clone(),
                kind: spec.kind.as_str().to_string(),
                status: ObserveSourceStatus::Empty,
                summary: "skipped: global observability output budget exhausted".to_string(),
                lines: Vec::new(),
                truncated: true,
                error: None,
            }
        } else {
            run_single_source(
                &root,
                &spec,
                &manifest_env,
                trust_error.as_deref(),
                browser_settings,
                matcher.as_ref(),
                remaining_lines,
                effective_max_bytes,
            )
        };

        let used_lines = res.lines.len();
        let used_bytes = lines_byte_len(&res.lines);
        if used_lines > remaining_lines || used_bytes > remaining_bytes {
            let (capped, was_trunc) =
                cap_lines_and_bytes(res.lines, remaining_lines, remaining_bytes, false);
            res.lines = capped;
            if was_trunc {
                res.truncated = true;
            }
        }
        let final_lines = res.lines.len();
        let final_bytes = lines_byte_len(&res.lines);
        total_lines += final_lines;
        total_bytes += final_bytes;
        remaining_lines = remaining_lines.saturating_sub(final_lines);
        remaining_bytes = remaining_bytes.saturating_sub(final_bytes);
        if res.truncated {
            any_truncated = true;
        }
        results.push(res);
    }

    Ok(ObserveReport {
        workspace_root: root.display().to_string(),
        source_filter,
        query: query_trimmed,
        sources: results,
        total_lines,
        total_bytes,
        truncated: any_truncated,
    })
}

/// Renders a compact, agent-friendly textual summary of an [`ObserveReport`]
/// suitable for both CLI stdout and MCP responses.
pub fn render_observe_report(report: &ObserveReport) -> String {
    let mut out = String::new();
    let trunc_tag = if report.truncated { " [truncated]" } else { "" };
    let _ = writeln!(
        out,
        "Observability Report (sources: {}, lines: {}, bytes: {}){trunc_tag}",
        report.sources.len(),
        report.total_lines,
        report.total_bytes
    );
    if let Some(ref filter) = report.source_filter {
        let _ = writeln!(out, "source_filter: {filter}");
    }
    if let Some(ref query) = report.query {
        let _ = writeln!(out, "query: {query}");
    }

    for src in &report.sources {
        let _ = writeln!(
            out,
            "\n### {} ({}) [{}] — {}",
            src.id,
            src.kind,
            src.status.as_str().to_uppercase(),
            src.summary
        );
        if let Some(ref err) = src.error {
            let _ = writeln!(out, "  error: {err}");
        }
        for line in &src.lines {
            let _ = writeln!(out, "  {line}");
        }
        if src.truncated {
            let _ = writeln!(out, "  ... [truncated]");
        }
    }

    out
}

struct LoadedManifestObservability {
    sources: Vec<ObservabilitySourceSpec>,
    env: BTreeMap<String, String>,
    trust_error: Option<String>,
}

fn load_optional_manifest(root: &Path) -> Result<Option<LoadedManifestObservability>, String> {
    let Some(resolved) = resolve_verify_toml(root) else {
        return Ok(None);
    };
    let bytes = read_resolved_file(root, VERIFY_REL_PATH, &resolved)?;
    let trust_error = check_verify_trust(root, &bytes)
        .err()
        .map(|e| e.to_string());
    let text = String::from_utf8(bytes)
        .map_err(|e| format!("invalid UTF-8 in `.riff/verify.toml`: {e}"))?;
    let manifest = parse_manifest(&text)?;
    Ok(Some(LoadedManifestObservability {
        sources: manifest.observability,
        env: manifest.env,
        trust_error,
    }))
}

#[allow(clippy::too_many_arguments)]
fn run_single_source(
    root: &Path,
    spec: &ObservabilitySourceSpec,
    manifest_env: &BTreeMap<String, String>,
    trust_error: Option<&str>,
    browser_settings: &BrowserSettings,
    matcher: Option<&QueryMatcher>,
    max_lines: usize,
    max_bytes: usize,
) -> ObserveSourceResult {
    match spec.kind {
        ObservabilitySourceKind::BrowserReport => {
            query_browser_report_source(root, spec, matcher, max_lines, max_bytes)
        }
        ObservabilitySourceKind::LogFile => {
            query_log_file_source(root, spec, matcher, max_lines, max_bytes)
        }
        ObservabilitySourceKind::Command => {
            if let Some(err) = trust_error {
                return error_result(spec, err, &[]);
            }
            query_command_source(root, spec, matcher, max_lines, max_bytes)
        }
        ObservabilitySourceKind::HttpJson => {
            if let Some(err) = trust_error {
                return error_result(spec, err, &[]);
            }
            query_http_json_source(
                spec,
                manifest_env,
                browser_settings,
                matcher,
                max_lines,
                max_bytes,
            )
        }
    }
}

fn error_result(
    spec: &ObservabilitySourceSpec,
    err: &str,
    extra_secrets: &[String],
) -> ObserveSourceResult {
    let clean_err = scrub_text(err, extra_secrets);
    ObserveSourceResult {
        id: spec.id.clone(),
        kind: spec.kind.as_str().to_string(),
        status: ObserveSourceStatus::Error,
        summary: "source query failed".to_string(),
        lines: Vec::new(),
        truncated: false,
        error: Some(clean_err),
    }
}

// ════════════════════════════════════════════════════════════
// Query matcher (case-insensitive regex with literal fallback)
// ════════════════════════════════════════════════════════════

enum QueryMatcher {
    Regex(Regex),
    LiteralLower(String),
}

impl QueryMatcher {
    fn compile(pattern: &str) -> Self {
        match RegexBuilder::new(pattern)
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
        {
            Ok(re) => QueryMatcher::Regex(re),
            Err(_) => QueryMatcher::LiteralLower(pattern.to_ascii_lowercase()),
        }
    }

    fn is_match(&self, line: &str) -> bool {
        match self {
            QueryMatcher::Regex(re) => re.is_match(line),
            QueryMatcher::LiteralLower(needle) => line.to_ascii_lowercase().contains(needle),
        }
    }
}

// ════════════════════════════════════════════════════════════
// Built-in & configured `browser_report` source
// ════════════════════════════════════════════════════════════

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawSlowRequest {
    url: String,
    method: String,
    status: Option<u16>,
    #[serde(alias = "duration_ms")]
    duration_ms: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawHttpError {
    status: u16,
    method: String,
    url: String,
    #[serde(alias = "resource_type")]
    resource_type: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawFailedRequest {
    url: String,
    #[serde(alias = "resource_type")]
    resource_type: String,
    #[serde(alias = "error_text")]
    error_text: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawRouteEntry {
    route: String,
    url: String,
    passed: bool,
    #[serde(alias = "duration_ms")]
    duration_ms: u64,
    failures: Vec<String>,
    #[serde(alias = "console_errors")]
    console_errors: Vec<String>,
    #[serde(alias = "http_errors")]
    http_errors: Vec<RawHttpError>,
    #[serde(alias = "failed_requests")]
    failed_requests: Vec<RawFailedRequest>,
    #[serde(alias = "slow_requests")]
    slow_requests: Vec<RawSlowRequest>,
    #[serde(alias = "top_slow_requests")]
    top_slow_requests: Vec<RawSlowRequest>,
    #[serde(alias = "visual_findings")]
    visual_findings: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawBrowserProbe {
    #[serde(alias = "probe_id")]
    probe_id: String,
    kind: String,
    profile: String,
    passed: bool,
    #[serde(alias = "total_routes")]
    total_routes: usize,
    #[serde(alias = "passed_routes")]
    passed_routes: usize,
    #[serde(alias = "failed_routes")]
    failed_routes: usize,
    routes: Vec<RawRouteEntry>,
    #[serde(alias = "flow_error")]
    flow_error: Option<String>,
    #[serde(alias = "cleanup_error")]
    cleanup_error: Option<String>,
    #[serde(alias = "slow_requests")]
    slow_requests: Vec<RawSlowRequest>,
    #[serde(alias = "top_slow_requests")]
    top_slow_requests: Vec<RawSlowRequest>,
    #[serde(alias = "visual_findings")]
    visual_findings: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawRouteCoverage {
    #[serde(alias = "discovered_count")]
    discovered_count: usize,
    #[serde(alias = "covered_count")]
    covered_count: usize,
    #[serde(alias = "uncovered_routes")]
    uncovered_routes: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RawBrowserAuditReport {
    #[serde(alias = "run_id")]
    run_id: String,
    probes: Vec<RawBrowserProbe>,
    #[serde(alias = "slow_requests")]
    slow_requests: Vec<RawSlowRequest>,
    #[serde(alias = "top_slow_requests")]
    top_slow_requests: Vec<RawSlowRequest>,
    #[serde(alias = "visual_findings")]
    visual_findings: Vec<String>,
    #[serde(alias = "route_coverage")]
    route_coverage: Option<RawRouteCoverage>,
}

fn locate_browser_report_path(
    root: &Path,
    explicit_rel: Option<&str>,
) -> Result<Option<(PathBuf, String)>, String> {
    if let Some(rel) = explicit_rel {
        if is_credential_path(rel) {
            return Err(format!("refusing credential-bearing path `{rel}`"));
        }
        let safe = ensure_no_symlink_components(root, Path::new(rel))?;
        let confined = ensure_confined_path(root, Path::new(rel))?;
        if !safe.exists() {
            return Ok(None);
        }
        return Ok(Some((confined, rel.to_string())));
    }

    let mut candidates: Vec<(PathBuf, String, std::time::SystemTime, String, u8)> = Vec::new();

    // 1. Direct `.riff/evidence/browser-report.json` (must fail closed on symlink).
    let direct_rel = format!("{EVIDENCE_DIR_REL}/browser-report.json");
    let direct = ensure_no_symlink_components(root, Path::new(&direct_rel))?;
    if let Ok(meta) = std::fs::symlink_metadata(&direct) {
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        let run_id = read_regular_file_capped(&direct, 64 * 1024)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| {
                v.get("runId")
                    .or_else(|| v.get("run_id"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_default();
        candidates.push((direct, direct_rel, mtime, run_id, 2));
    }

    // 2. Latest receipt's run directory `.riff/evidence/runs/<runId>/browser-report.json`.
    let latest = ensure_no_symlink_components(root, Path::new(LATEST_RECEIPT_REL))?;
    if std::fs::symlink_metadata(&latest).is_ok_and(|m| m.file_type().is_file())
        && let Ok(bytes) = read_regular_file_capped(&latest, 512 * 1024)
        && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
        && let Some(run_id) = val.get("runId").and_then(Value::as_str)
        && is_safe_single_component(run_id)
    {
        let run_rel = format!("{EVIDENCE_DIR_REL}/runs/{run_id}/browser-report.json");
        let run_path = ensure_no_symlink_components(root, Path::new(&run_rel))?;
        if let Ok(meta) = std::fs::symlink_metadata(&run_path) {
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((run_path, run_rel, mtime, run_id.to_string(), 1));
        }
    }

    // 3. Most recent run under `.riff/evidence/runs/*/browser-report.json`
    //    (covers single-probe runs `--probe <id>` that do not overwrite `latest.json`).
    let runs_rel = format!("{EVIDENCE_DIR_REL}/runs");
    let runs_dir = ensure_no_symlink_components(root, Path::new(&runs_rel))?;
    if std::fs::symlink_metadata(&runs_dir).is_ok_and(|m| m.file_type().is_dir())
        && let Ok(entries) = std::fs::read_dir(&runs_dir)
    {
        let mut run_ids: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let meta = std::fs::symlink_metadata(e.path()).ok()?;
                if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
                    return None;
                }
                let name = e.file_name().to_str()?.to_string();
                is_safe_single_component(&name).then_some(name)
            })
            .collect();
        run_ids.sort();
        run_ids.reverse();
        for run_id in run_ids {
            let rel = format!("{EVIDENCE_DIR_REL}/runs/{run_id}/browser-report.json");
            let candidate = ensure_no_symlink_components(root, Path::new(&rel))?;
            if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
                let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                candidates.push((candidate, rel, mtime, run_id, 0));
                break;
            }
        }
    }

    // Pick the freshest report by `(run_id_timestamp_order, mtime, priority)` so a newer
    // `--probe <id>` run in `.riff/evidence/runs/<runId>/browser-report.json` is never
    // shadowed by an older top-level `.riff/evidence/browser-report.json`.
    let best = candidates.into_iter().max_by(|a, b| {
        let a_ts = is_timestamped_run_id(&a.3);
        let b_ts = is_timestamped_run_id(&b.3);
        if a_ts && b_ts && a.3 != b.3 {
            a.3.cmp(&b.3)
        } else {
            a.2.cmp(&b.2).then_with(|| a.4.cmp(&b.4))
        }
    });
    Ok(best.map(|(path, rel, _, _, _)| (path, rel)))
}

fn is_timestamped_run_id(id: &str) -> bool {
    id.len() >= 16
        && id.as_bytes()[8] == b'T'
        && id.as_bytes()[15] == b'Z'
        && id[..8].bytes().all(|b| b.is_ascii_digit())
        && id[9..15].bytes().all(|b| b.is_ascii_digit())
}

fn is_safe_single_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn query_browser_report_source(
    root: &Path,
    spec: &ObservabilitySourceSpec,
    matcher: Option<&QueryMatcher>,
    max_lines: usize,
    max_bytes: usize,
) -> ObserveSourceResult {
    let located = match locate_browser_report_path(root, spec.path.as_deref()) {
        Ok(Some(v)) => v,
        Ok(None) => {
            return ObserveSourceResult {
                id: spec.id.clone(),
                kind: spec.kind.as_str().to_string(),
                status: ObserveSourceStatus::Missing,
                summary: format!(
                    "no browser-report.json found under `{}`",
                    spec.path.as_deref().unwrap_or(EVIDENCE_DIR_REL)
                ),
                lines: Vec::new(),
                truncated: false,
                error: None,
            };
        }
        Err(err) => return error_result(spec, &err, &[]),
    };

    let (path, rel_display) = located;
    let bytes = match read_regular_file_capped(&path, MAX_BROWSER_REPORT_FILE_BYTES) {
        Ok(b) => b,
        Err(err) => return error_result(spec, &err, &[]),
    };
    let report: RawBrowserAuditReport = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(err) => {
            return error_result(
                spec,
                &format!("invalid browser report JSON in `{rel_display}`: {err}"),
                &[],
            );
        }
    };

    let mut raw_lines: Vec<String> = Vec::new();
    let mut console_count = 0usize;
    let mut http_err_count = 0usize;
    let mut failed_req_count = 0usize;
    let mut slow_req_count = 0usize;
    let mut visual_count = 0usize;
    let mut total_routes = 0usize;
    let mut failed_routes = 0usize;

    for probe in &report.probes {
        let probe_label = if probe.probe_id.is_empty() {
            "browser"
        } else {
            probe.probe_id.as_str()
        };
        total_routes += probe.total_routes.max(probe.routes.len());
        failed_routes += probe
            .failed_routes
            .max(probe.routes.iter().filter(|r| !r.passed).count());

        if let Some(ref err) = probe.flow_error
            && !err.trim().is_empty()
        {
            raw_lines.push(format!("[flow_error] probe={probe_label} {err}"));
        }
        if let Some(ref err) = probe.cleanup_error
            && !err.trim().is_empty()
        {
            raw_lines.push(format!("[cleanup_error] probe={probe_label} {err}"));
        }

        if probe.routes.is_empty() {
            for finding in &probe.visual_findings {
                visual_count += 1;
                raw_lines.push(format!("[visual_finding] probe={probe_label} {finding}"));
            }
            for slow in &probe.slow_requests {
                slow_req_count += 1;
                raw_lines.push(format_slow_line("slow_request", probe_label, None, slow));
            }
            if probe.slow_requests.is_empty() {
                for top in probe.top_slow_requests.iter().take(3) {
                    raw_lines.push(format_slow_line("top_slow_request", probe_label, None, top));
                }
            }
        } else {
            for route in &probe.routes {
                let route_label = if !route.route.is_empty() {
                    route.route.as_str()
                } else if !route.url.is_empty() {
                    route.url.as_str()
                } else {
                    "/"
                };
                for msg in &route.console_errors {
                    console_count += 1;
                    raw_lines.push(format!(
                        "[console_error] probe={probe_label} route={route_label} {msg}"
                    ));
                }
                for err in route.http_errors.iter().filter(|h| h.status >= 400) {
                    http_err_count += 1;
                    let method = if err.method.is_empty() {
                        "GET"
                    } else {
                        err.method.as_str()
                    };
                    raw_lines.push(format!(
                        "[http_error] probe={probe_label} route={route_label} {} {method} {}",
                        err.status, err.url
                    ));
                }
                for req in &route.failed_requests {
                    failed_req_count += 1;
                    raw_lines.push(format!(
                        "[failed_request] probe={probe_label} route={route_label} {} ({})",
                        req.url, req.error_text
                    ));
                }
                for slow in &route.slow_requests {
                    slow_req_count += 1;
                    raw_lines.push(format_slow_line(
                        "slow_request",
                        probe_label,
                        Some(route_label),
                        slow,
                    ));
                }
                for finding in &route.visual_findings {
                    visual_count += 1;
                    raw_lines.push(format!(
                        "[visual_finding] probe={probe_label} route={route_label} {finding}"
                    ));
                }
                if !route.passed {
                    for failure in &route.failures {
                        raw_lines.push(format!(
                            "[route_failure] probe={probe_label} route={route_label} {failure}"
                        ));
                    }
                }
                if route.slow_requests.is_empty() {
                    for top in route.top_slow_requests.iter().take(3) {
                        raw_lines.push(format_slow_line(
                            "top_slow_request",
                            probe_label,
                            Some(route_label),
                            top,
                        ));
                    }
                }
            }
        }
    }

    for finding in &report.visual_findings {
        visual_count += 1;
        raw_lines.push(format!("[visual_finding] {finding}"));
    }
    for slow in &report.slow_requests {
        slow_req_count += 1;
        raw_lines.push(format_slow_line("slow_request", "report", None, slow));
    }
    if slow_req_count == 0 {
        for top in report.top_slow_requests.iter().take(5) {
            raw_lines.push(format_slow_line("top_slow_request", "report", None, top));
        }
    }
    if let Some(ref cov) = report.route_coverage {
        for route in &cov.uncovered_routes {
            raw_lines.push(format!("[uncovered_route] {route}"));
        }
    }

    let (lines, truncated) =
        apply_filter_and_caps(raw_lines, &[], matcher, max_lines, max_bytes, false);

    let run_label = if report.run_id.is_empty() {
        rel_display.as_str()
    } else {
        report.run_id.as_str()
    };
    let summary = scrub_text(
        &format!(
            "run={run_label} probes={} routes={total_routes} (failed={failed_routes}) console_errors={console_count} http_errors={http_err_count} failed_requests={failed_req_count} slow_requests={slow_req_count} visual_findings={visual_count}",
            report.probes.len()
        ),
        &[],
    );

    let status = if matcher.is_some() && lines.is_empty() {
        ObserveSourceStatus::Empty
    } else {
        ObserveSourceStatus::Ok
    };

    ObserveSourceResult {
        id: spec.id.clone(),
        kind: spec.kind.as_str().to_string(),
        status,
        summary,
        lines,
        truncated,
        error: None,
    }
}

fn format_slow_line(tag: &str, probe: &str, route: Option<&str>, slow: &RawSlowRequest) -> String {
    let method = if slow.method.is_empty() {
        "GET"
    } else {
        slow.method.as_str()
    };
    let status_part = slow
        .status
        .map(|s| format!(" status={s}"))
        .unwrap_or_default();
    match route {
        Some(r) => format!(
            "[{tag}] probe={probe} route={r} {}ms {method} {}{status_part}",
            slow.duration_ms, slow.url
        ),
        None => format!(
            "[{tag}] probe={probe} {}ms {method} {}{status_part}",
            slow.duration_ms, slow.url
        ),
    }
}

// ════════════════════════════════════════════════════════════
// `log_file` source (symlink-safe tail read + redact + query)
// ════════════════════════════════════════════════════════════

fn query_log_file_source(
    root: &Path,
    spec: &ObservabilitySourceSpec,
    matcher: Option<&QueryMatcher>,
    max_lines: usize,
    max_bytes: usize,
) -> ObserveSourceResult {
    let Some(ref rel) = spec.path else {
        return error_result(spec, "log_file source missing `path`", &[]);
    };
    if is_credential_path(rel) {
        return error_result(
            spec,
            &format!("refusing credential-bearing log path `{rel}`"),
            &[],
        );
    }
    let safe_path = match ensure_no_symlink_components(root, Path::new(rel))
        .and_then(|_| ensure_confined_path(root, Path::new(rel)))
    {
        Ok(p) => p,
        Err(err) => return error_result(spec, &err, &[]),
    };
    if std::fs::symlink_metadata(&safe_path).is_err() {
        return ObserveSourceResult {
            id: spec.id.clone(),
            kind: spec.kind.as_str().to_string(),
            status: ObserveSourceStatus::Missing,
            summary: format!("log file `{rel}` does not exist"),
            lines: Vec::new(),
            truncated: false,
            error: None,
        };
    }

    let (tail_text, seek_truncated) = match read_log_tail(&safe_path, MAX_LOG_TAIL_READ_BYTES) {
        Ok(v) => v,
        Err(err) => return error_result(spec, &err, &[]),
    };
    let raw_lines: Vec<String> = tail_text.lines().map(str::to_string).collect();
    let (lines, mut truncated) =
        apply_filter_and_caps(raw_lines, &[], matcher, max_lines, max_bytes, true);
    if seek_truncated {
        truncated = true;
    }

    let status = if lines.is_empty() {
        ObserveSourceStatus::Empty
    } else {
        ObserveSourceStatus::Ok
    };
    let summary = scrub_text(&format!("path={rel} matched_lines={}", lines.len()), &[]);
    ObserveSourceResult {
        id: spec.id.clone(),
        kind: spec.kind.as_str().to_string(),
        status,
        summary,
        lines,
        truncated,
        error: None,
    }
}

fn open_regular_file_nofollow(path: &Path) -> Result<File, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("cannot inspect `{}`: {e}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("refusing symlink `{}`", path.display()));
    }
    if !meta.file_type().is_file() {
        return Err(format!("`{}` is not a regular file", path.display()));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
        .map_err(|e| format!("cannot open `{}`: {e}", path.display()))
}

fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    let file = open_regular_file_nofollow(path)?;
    let meta = file
        .metadata()
        .map_err(|e| format!("cannot stat `{}`: {e}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "`{}` exceeds max allowed size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "`{}` exceeded max allowed size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(buf)
}

fn read_log_tail(path: &Path, max_read_bytes: u64) -> Result<(String, bool), String> {
    let mut file = open_regular_file_nofollow(path)?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("cannot stat `{}`: {e}", path.display()))?
        .len();
    let seeked = file_len > max_read_bytes;
    if seeked {
        file.seek(SeekFrom::End(-(max_read_bytes as i64)))
            .map_err(|e| format!("cannot seek `{}`: {e}", path.display()))?;
    }
    let mut buf = Vec::new();
    file.take(max_read_bytes)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if seeked && let Some(idx) = text.find('\n') {
        text = text[idx + 1..].to_string();
    }
    Ok((text, seeked))
}

// ════════════════════════════════════════════════════════════
// `command` source (trusted, bounded, scrubbed child env)
// ════════════════════════════════════════════════════════════

struct TempDirCleanup(PathBuf);

impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn query_command_source(
    root: &Path,
    spec: &ObservabilitySourceSpec,
    matcher: Option<&QueryMatcher>,
    max_lines: usize,
    max_bytes: usize,
) -> ObserveSourceResult {
    let Some(ref cmd) = spec.cmd else {
        return error_result(spec, "command source missing `cmd`", &[]);
    };
    if let Err(err) = validate_observability_command(cmd, &format!("observability `{}`", spec.id)) {
        return error_result(spec, &err, &[]);
    }

    let timeout = Duration::from_millis(
        spec.timeout_ms
            .unwrap_or(DEFAULT_OBSERVE_TIMEOUT_MS)
            .min(MAX_COMMAND_TIMEOUT_MS),
    );
    let tmp_dir = riff_home()
        .join("tmp")
        .join(format!("observe-{}", uuid::Uuid::new_v4().simple()));
    if let Err(err) = ensure_private_dir(&tmp_dir) {
        return error_result(
            spec,
            &format!("cannot create private observe temp dir: {err}"),
            &[],
        );
    }
    let _cleanup = TempDirCleanup(tmp_dir.clone());

    let outcome = match run_sanitized_observe_command(cmd, root, &tmp_dir, &spec.id, timeout) {
        Ok(o) => o,
        Err(err) => return error_result(spec, &err, &[]),
    };

    let mut raw_lines: Vec<String> = Vec::new();
    for line in outcome.stdout.lines() {
        raw_lines.push(line.to_string());
    }
    for line in outcome.stderr.lines() {
        raw_lines.push(format!("[stderr] {line}"));
    }

    let (lines, truncated) =
        apply_filter_and_caps(raw_lines, &[], matcher, max_lines, max_bytes, true);

    if outcome.timed_out {
        return ObserveSourceResult {
            id: spec.id.clone(),
            kind: spec.kind.as_str().to_string(),
            status: ObserveSourceStatus::Error,
            summary: format!("command timed out after {}ms", timeout.as_millis()),
            lines,
            truncated,
            error: Some(format!(
                "observability command timed out after {}ms",
                timeout.as_millis()
            )),
        };
    }

    let exit_code = outcome.exit_code.unwrap_or(-1);
    if exit_code != 0 {
        return ObserveSourceResult {
            id: spec.id.clone(),
            kind: spec.kind.as_str().to_string(),
            status: ObserveSourceStatus::Error,
            summary: format!(
                "command exited with code {exit_code} ({}ms)",
                outcome.duration_ms
            ),
            lines,
            truncated,
            error: Some(format!("command exited with code {exit_code}")),
        };
    }

    let status = if lines.is_empty() {
        ObserveSourceStatus::Empty
    } else {
        ObserveSourceStatus::Ok
    };
    ObserveSourceResult {
        id: spec.id.clone(),
        kind: spec.kind.as_str().to_string(),
        status,
        summary: format!("exit=0 ({}ms, lines={})", outcome.duration_ms, lines.len()),
        lines,
        truncated,
        error: None,
    }
}

struct ObserveCommandOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    duration_ms: u64,
    stdout: String,
    stderr: String,
}

fn run_sanitized_observe_command(
    cmd: &str,
    cwd: &Path,
    log_dir: &Path,
    label: &str,
    timeout: Duration,
) -> Result<ObserveCommandOutcome, String> {
    let safe_label = sanitize_filename_token(label);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let out_path = log_dir.join(format!("{safe_label}-{nonce}.stdout.log"));
    let err_path = log_dir.join(format!("{safe_label}-{nonce}.stderr.log"));

    let out_file = File::create(&out_path)
        .map_err(|e| format!("cannot open stdout capture {}: {e}", out_path.display()))?;
    let err_file = File::create(&err_path)
        .map_err(|e| format!("cannot open stderr capture {}: {e}", err_path.display()))?;

    #[cfg(unix)]
    let mut command = {
        use std::os::unix::process::CommandExt;
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd).current_dir(cwd);
        c.process_group(0);
        c
    };
    #[cfg(not(unix))]
    let mut command = {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd).current_dir(cwd);
        c
    };

    // Strip every credential-named host environment variable before spawning so
    // read-only observability commands cannot leak host secrets even indirectly.
    command.env_clear();
    for (k, v) in std::env::vars() {
        if !is_credential_key(&k) {
            command.env(k, v);
        }
    }
    command.env("RIFF_OBSERVE_READONLY", "1");
    command.env("RIFF_WORKSPACE_ROOT", cwd.to_string_lossy().as_ref());
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));

    let start = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to spawn observability command: {e}"))?;

    #[cfg(unix)]
    let pgid = i32::try_from(child.id()).ok();
    #[cfg(not(unix))]
    let pgid = None;

    let mut exit_code = None;
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                reap_process_group(pgid, Some(child));
                return Err(format!("failed waiting on observability command: {e}"));
            }
        }
    }

    reap_process_group(pgid, if timed_out { Some(child) } else { None });
    let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

    let stdout = read_tail_capped(&out_path, 128 * 1024);
    let stderr = read_tail_capped(&err_path, 32 * 1024);
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);

    Ok(ObserveCommandOutcome {
        exit_code,
        timed_out,
        duration_ms,
        stdout,
        stderr,
    })
}

fn read_tail_capped(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let seeked = len > max_bytes as u64;
    if seeked {
        let _ = file.seek(SeekFrom::End(-(max_bytes as i64)));
    }
    let mut buf = Vec::new();
    let _ = file.take(max_bytes as u64).read_to_end(&mut buf);
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if seeked && let Some(idx) = text.find('\n') {
        text = text[idx + 1..].to_string();
    }
    text
}

// ════════════════════════════════════════════════════════════
// `http_json` source (read-only GET, loopback-or-allowlist)
// ════════════════════════════════════════════════════════════

fn query_http_json_source(
    spec: &ObservabilitySourceSpec,
    manifest_env: &BTreeMap<String, String>,
    browser_settings: &BrowserSettings,
    matcher: Option<&QueryMatcher>,
    max_lines: usize,
    max_bytes: usize,
) -> ObserveSourceResult {
    let Some(ref raw_url) = spec.url else {
        return error_result(spec, "http_json source missing `url`", &[]);
    };

    let mut extra_secrets: Vec<String> = Vec::new();
    let env_vars = resolve_env_map_with_secrets(&BTreeMap::new(), manifest_env, &mut extra_secrets);
    let expanded_url = interpolate_with_secrets(raw_url, &env_vars, &mut extra_secrets);

    let parsed_url = match validate_observability_url(&expanded_url, browser_settings) {
        Ok(u) => u,
        Err(err) => return error_result(spec, &err, &extra_secrets),
    };

    let auth_pair: Option<(String, String)> = if let Some(ref env_name) = spec.auth_env {
        let header_name = spec.auth_header.as_deref().unwrap_or("Authorization");
        if !is_valid_http_header_name(header_name) {
            return error_result(
                spec,
                &format!("invalid `auth_header` `{header_name}`"),
                &extra_secrets,
            );
        }
        let val = match std::env::var(env_name) {
            Ok(v) if !v.trim().is_empty() => v,
            _ => {
                return error_result(
                    spec,
                    &format!(
                        "observability source `{}` requires host env var `{env_name}` (not set or empty)",
                        spec.id
                    ),
                    &extra_secrets,
                );
            }
        };
        if !extra_secrets.contains(&val) {
            extra_secrets.push(val.clone());
        }
        Some((header_name.to_string(), val))
    } else {
        None
    };

    let timeout = Duration::from_millis(
        spec.timeout_ms
            .unwrap_or(DEFAULT_OBSERVE_TIMEOUT_MS)
            .min(MAX_HTTP_TIMEOUT_MS),
    );
    let initial_origin = parsed_url.origin();
    let has_auth = auth_pair.is_some();
    let redirect_settings = browser_settings.clone();

    riff_core::net::install_crypto_provider();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many redirects");
        }
        if let Err(err) = validate_observability_url(attempt.url().as_str(), &redirect_settings) {
            return attempt.error(err);
        }
        if has_auth && attempt.url().origin() != initial_origin {
            return attempt
                .error("cross-origin redirect blocked while auth_env header is attached");
        }
        attempt.follow()
    });

    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(policy)
        .timeout(timeout)
        .user_agent(riff_core::net::user_agent())
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            return error_result(
                spec,
                &format!("failed to build HTTP client: {err}"),
                &extra_secrets,
            );
        }
    };

    let target_str = parsed_url.to_string();
    let auth_for_req = auth_pair.clone();
    let fetch_result = riff_core::runtime::block_on(async move {
        let mut req = client.get(&target_str).header("Accept", "application/json");
        if let Some((h_name, h_val)) = auth_for_req {
            req = req.header(h_name, h_val);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| format!("HTTP GET failed: {e}"))?;
        let status = resp.status().as_u16();
        let mut body = Vec::new();
        let mut body_truncated = false;
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("failed reading HTTP body: {e}"))?
        {
            let remaining = MAX_HTTP_RESPONSE_BYTES.saturating_sub(body.len());
            if remaining == 0 {
                body_truncated = true;
                break;
            }
            if chunk.len() > remaining {
                body.extend_from_slice(&chunk[..remaining]);
                body_truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        Ok::<(u16, Vec<u8>, bool), String>((status, body, body_truncated))
    });

    let (status_code, body_bytes, body_truncated) = match fetch_result {
        Ok(v) => v,
        Err(err) => return error_result(spec, &err, &extra_secrets),
    };

    let body_text = String::from_utf8_lossy(&body_bytes).into_owned();
    if !(200..300).contains(&status_code) {
        let snippet = truncate_utf8(&scrub_text(body_text.trim(), &extra_secrets), 240);
        return ObserveSourceResult {
            id: spec.id.clone(),
            kind: spec.kind.as_str().to_string(),
            status: ObserveSourceStatus::Error,
            summary: format!(
                "HTTP {status_code} from {}",
                sanitize_url_display(&parsed_url)
            ),
            lines: Vec::new(),
            truncated: false,
            error: Some(if snippet.is_empty() {
                format!("HTTP {status_code}")
            } else {
                format!("HTTP {status_code}: {snippet}")
            }),
        };
    }

    let raw_lines = match serde_json::from_str::<Value>(&body_text) {
        Ok(mut val) => {
            redact_value(&mut val);
            extract_json_observability_lines(&val)
        }
        Err(_) => body_text.lines().map(str::to_string).collect(),
    };

    let (lines, mut truncated) = apply_filter_and_caps(
        raw_lines,
        &extra_secrets,
        matcher,
        max_lines,
        max_bytes,
        false,
    );
    if body_truncated {
        truncated = true;
    }

    let status = if lines.is_empty() {
        ObserveSourceStatus::Empty
    } else {
        ObserveSourceStatus::Ok
    };
    let summary = scrub_text(
        &format!(
            "HTTP {status_code} {} (lines={})",
            sanitize_url_display(&parsed_url),
            lines.len()
        ),
        &extra_secrets,
    );

    ObserveSourceResult {
        id: spec.id.clone(),
        kind: spec.kind.as_str().to_string(),
        status,
        summary,
        lines,
        truncated,
        error: None,
    }
}

fn sanitize_url_display(url: &url::Url) -> String {
    let mut clean = url.clone();
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.set_query(None);
    clean.set_fragment(None);
    clean.to_string()
}

fn extract_json_observability_lines(val: &Value) -> Vec<String> {
    match val {
        Value::Object(map) => {
            for key in ["data", "observations", "items", "events", "logs", "errors"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    return arr.iter().map(format_json_record).collect();
                }
            }
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let formatted = match v {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                out.push(format!("{k}: {formatted}"));
            }
            out
        }
        Value::Array(arr) => arr.iter().map(format_json_record).collect(),
        Value::String(s) => s.lines().map(str::to_string).collect(),
        other => vec![serde_json::to_string(other).unwrap_or_default()],
    }
}

fn format_json_record(item: &Value) -> String {
    let Some(obj) = item.as_object() else {
        return match item {
            Value::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
    };

    let mut parts: Vec<String> = Vec::new();
    for (label, keys) in [
        ("ts", &["timestamp", "startTime", "createdAt", "time"][..]),
        ("level", &["level", "severity", "status"][..]),
        ("type", &["type", "kind"][..]),
        ("name", &["name", "id", "route", "path"][..]),
        (
            "msg",
            &["statusMessage", "error", "message", "summary", "detail"][..],
        ),
        ("latency", &["latency", "durationMs", "duration_ms"][..]),
    ] {
        for &k in keys {
            if let Some(v) = obj.get(k)
                && !v.is_null()
            {
                let s = match v {
                    Value::String(s) => s.trim().to_string(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                if !s.is_empty() {
                    parts.push(format!("{label}={s}"));
                    break;
                }
            }
        }
    }

    if parts.is_empty() {
        serde_json::to_string(item).unwrap_or_default()
    } else {
        parts.join(" ")
    }
}

// ════════════════════════════════════════════════════════════
// Redaction, filtering, and line/byte capping helpers
// ════════════════════════════════════════════════════════════

fn apply_filter_and_caps(
    raw_lines: Vec<String>,
    extra_secrets: &[String],
    matcher: Option<&QueryMatcher>,
    max_lines: usize,
    max_bytes: usize,
    take_tail: bool,
) -> (Vec<String>, bool) {
    // Redact EVERY line BEFORE applying `query` so query patterns can never act
    // as an oracle over secret bytes.
    let mut scrubbed: Vec<String> = Vec::with_capacity(raw_lines.len());
    for line in raw_lines {
        let clean = scrub_text(&line, extra_secrets);
        if matcher.is_none_or(|m| m.is_match(&clean)) {
            scrubbed.push(clean);
        }
    }
    cap_lines_and_bytes(scrubbed, max_lines, max_bytes, take_tail)
}

fn cap_lines_and_bytes(
    mut lines: Vec<String>,
    max_lines: usize,
    max_bytes: usize,
    take_tail: bool,
) -> (Vec<String>, bool) {
    let mut truncated = false;
    if lines.len() > max_lines {
        truncated = true;
        if take_tail {
            let start = lines.len() - max_lines;
            lines = lines.split_off(start);
        } else {
            lines.truncate(max_lines);
        }
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut used = 0usize;

    if take_tail {
        // Keep the newest lines that fit inside `max_bytes`.
        let mut rev_out: Vec<String> = Vec::new();
        for line in lines.into_iter().rev() {
            let sep = usize::from(!rev_out.is_empty());
            let needed = sep + line.len();
            if used + needed <= max_bytes {
                used += needed;
                rev_out.push(line);
            } else {
                truncated = true;
                if rev_out.is_empty() && max_bytes > 0 {
                    rev_out.push(truncate_utf8_with_ellipsis(&line, max_bytes));
                }
                break;
            }
        }
        rev_out.reverse();
        out = rev_out;
    } else {
        for line in lines {
            let sep = usize::from(!out.is_empty());
            let needed = sep + line.len();
            if used + needed <= max_bytes {
                used += needed;
                out.push(line);
            } else {
                truncated = true;
                let avail = max_bytes.saturating_sub(used + sep);
                if avail > 0 {
                    let piece = truncate_utf8_with_ellipsis(&line, avail);
                    if !piece.is_empty() {
                        out.push(piece);
                    }
                }
                break;
            }
        }
    }

    (out, truncated)
}

fn lines_byte_len(lines: &[String]) -> usize {
    if lines.is_empty() {
        return 0;
    }
    let content: usize = lines.iter().map(String::len).sum();
    content + (lines.len() - 1)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn truncate_utf8_with_ellipsis(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    const SUFFIX: &str = "...";
    if max_bytes <= SUFFIX.len() {
        return truncate_utf8(s, max_bytes);
    }
    let mut prefix = truncate_utf8(s, max_bytes - SUFFIX.len());
    prefix.push_str(SUFFIX);
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{EnvVarGuard, TEST_ENV_LOCK, TempHome, scratch_dir};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn write_and_trust_manifest(ws: &Path, content: &str) {
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join(".riff/verify.toml"), content).unwrap();
        crate::trust::trust_verify_toml(ws, content.as_bytes()).unwrap();
    }

    #[test]
    fn builtin_browser_report_works_without_verify_toml_and_extracts_all_categories() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-builtin-browser");
        let ws = scratch_dir("observe-builtin-browser-ws");
        std::fs::create_dir_all(ws.join(".riff/evidence")).unwrap();

        let secret = "sk-proj-abcdefghijklmnopqrstuvwxyz012345";
        let report_json = serde_json::json!({
            "runId": "20270101T120000Z-deadbeef",
            "probes": [{
                "probeId": "sweep-ui",
                "kind": "browser_sweep",
                "profile": "default",
                "passed": false,
                "totalRoutes": 2,
                "passedRoutes": 1,
                "failedRoutes": 1,
                "routes": [{
                    "route": "/workbench",
                    "url": "http://127.0.0.1:3000/workbench",
                    "passed": false,
                    "durationMs": 1420,
                    "consoleErrors": [format!("TypeError: bad key {secret}")],
                    "httpErrors": [{"status": 500, "method": "POST", "url": "http://127.0.0.1:3000/api/render", "resourceType": "Fetch"}],
                    "failedRequests": [{"url": "http://127.0.0.1:3000/assets/mesh.glb", "resourceType": "Fetch", "errorText": "net::ERR_TIMED_OUT"}],
                    "slowRequests": [{"url": "http://127.0.0.1:3000/assets/hdri.hdr", "method": "GET", "status": 200, "durationMs": 1850}],
                    "visualFindings": ["overlap: button#save overlaps button#export", "stuck_text: Loading 3D model..."],
                    "failures": ["visual audit failed"]
                }]
            }]
        });
        std::fs::write(
            ws.join(".riff/evidence/browser-report.json"),
            serde_json::to_vec_pretty(&report_json).unwrap(),
        )
        .unwrap();

        let report = query_observability(&ws, &ObserveOptions::default()).unwrap();
        assert_eq!(report.sources.len(), 1);
        let src = &report.sources[0];
        assert_eq!(src.id, BUILTIN_BROWSER_REPORT_ID);
        assert_eq!(src.status, ObserveSourceStatus::Ok);
        let joined = src.lines.join("\n");
        assert!(joined.contains("[console_error]"), "{joined}");
        assert!(joined.contains("[http_error]"), "{joined}");
        assert!(joined.contains("500 POST"), "{joined}");
        assert!(joined.contains("[failed_request]"), "{joined}");
        assert!(joined.contains("[slow_request]"), "{joined}");
        assert!(joined.contains("1850ms"), "{joined}");
        assert!(joined.contains("[visual_finding]"), "{joined}");
        assert!(joined.contains("overlap: button#save"), "{joined}");
        // Secret MUST be redacted!
        assert!(!joined.contains(secret), "secret leaked: {joined}");
        assert!(joined.contains("<redacted>"), "{joined}");

        let rendered = render_observe_report(&report);
        assert!(rendered.contains("Observability Report"), "{rendered}");
        assert!(rendered.contains("browser_report"), "{rendered}");
        assert!(!rendered.contains(secret), "{rendered}");
    }

    #[test]
    fn browser_report_deduplicates_sweep_aggregated_fields_while_preserving_flow_fields() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-sweep-dedup");
        let ws = scratch_dir("observe-sweep-dedup-ws");
        std::fs::create_dir_all(ws.join(".riff/evidence")).unwrap();

        let report_json = serde_json::json!({
            "runId": "dedup-run-1",
            "probes": [
                {
                    "probeId": "sweep-ui",
                    "kind": "browser_sweep",
                    "profile": "default",
                    "passed": false,
                    "totalRoutes": 1,
                    "passedRoutes": 0,
                    "failedRoutes": 1,
                    "slowRequests": [
                        {"url": "http://127.0.0.1:3000/slow.glb", "method": "GET", "status": 200, "durationMs": 600}
                    ],
                    "topSlowRequests": [
                        {"url": "http://127.0.0.1:3000/slow.glb", "method": "GET", "status": 200, "durationMs": 600}
                    ],
                    "visualFindings": [
                        "[/studio] ui_overlap: button#a overlaps button#b"
                    ],
                    "routes": [{
                        "route": "/studio",
                        "url": "http://127.0.0.1:3000/studio",
                        "passed": false,
                        "durationMs": 700,
                        "slowRequests": [
                            {"url": "http://127.0.0.1:3000/slow.glb", "method": "GET", "status": 200, "durationMs": 600}
                        ],
                        "topSlowRequests": [
                            {"url": "http://127.0.0.1:3000/slow.glb", "method": "GET", "status": 200, "durationMs": 600}
                        ],
                        "visualFindings": [
                            "ui_overlap: button#a overlaps button#b"
                        ]
                    }]
                },
                {
                    "probeId": "flow-ui",
                    "kind": "browser_flow",
                    "profile": "default",
                    "passed": false,
                    "routes": [],
                    "slowRequests": [
                        {"url": "http://127.0.0.1:3000/api/save", "method": "POST", "status": 200, "durationMs": 800}
                    ],
                    "visualFindings": [
                        "stuck_text: Saving..."
                    ]
                }
            ]
        });
        std::fs::write(
            ws.join(".riff/evidence/browser-report.json"),
            serde_json::to_vec_pretty(&report_json).unwrap(),
        )
        .unwrap();

        let report = query_observability(&ws, &ObserveOptions::default()).unwrap();
        let src = &report.sources[0];
        assert_eq!(src.status, ObserveSourceStatus::Ok);
        // Exactly 2 slow_requests (1 from sweep route + 1 from flow) and 2 visual_findings (1 + 1), NOT 3!
        assert!(
            src.summary.contains("slow_requests=2 visual_findings=2"),
            "unexpected summary counts: {}",
            src.summary
        );
        let slow_lines: Vec<_> = src
            .lines
            .iter()
            .filter(|l| l.starts_with("[slow_request]"))
            .collect();
        let vis_lines: Vec<_> = src
            .lines
            .iter()
            .filter(|l| l.starts_with("[visual_finding]"))
            .collect();
        assert_eq!(
            slow_lines.len(),
            2,
            "duplicate slow_request lines: {slow_lines:?}"
        );
        assert_eq!(
            vis_lines.len(),
            2,
            "duplicate visual_finding lines: {vis_lines:?}"
        );
        assert!(
            slow_lines[0].contains("route=/studio") && slow_lines[0].contains("/slow.glb"),
            "{slow_lines:?}"
        );
        assert!(
            slow_lines[1].contains("probe=flow-ui") && slow_lines[1].contains("/api/save"),
            "{slow_lines:?}"
        );
        assert!(
            vis_lines[0].contains("route=/studio") && vis_lines[0].contains("ui_overlap"),
            "{vis_lines:?}"
        );
        assert!(
            vis_lines[1].contains("probe=flow-ui")
                && vis_lines[1].contains("stuck_text: Saving..."),
            "{vis_lines:?}"
        );
    }

    #[test]
    fn builtin_browser_report_discovers_latest_run_report_and_rejects_symlinks() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-runs-fallback");
        let ws = scratch_dir("observe-runs-fallback-ws");
        let run_dir = ws.join(".riff/evidence/runs/20270101T120000Z-aaaa1111");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::write(
            ws.join(".riff/evidence/latest.json"),
            r#"{"runId":"20270101T120000Z-aaaa1111"}"#,
        )
        .unwrap();
        std::fs::write(
            run_dir.join("browser-report.json"),
            r#"{"runId":"20270101T120000Z-aaaa1111","probes":[{"probeId":"p","kind":"browser_sweep","profile":"default","passed":true,"totalRoutes":1,"passedRoutes":1,"failedRoutes":0,"routes":[{"route":"/","url":"http://127.0.0.1:3000/","passed":true,"durationMs":50,"visualFindings":["empty_card: #preview"]}]}]}"#,
        )
        .unwrap();

        let report = query_observability(&ws, &ObserveOptions::default()).unwrap();
        assert_eq!(report.sources[0].status, ObserveSourceStatus::Ok);
        assert!(
            report.sources[0]
                .lines
                .iter()
                .any(|l| l.contains("empty_card: #preview"))
        );

        // Newer single-probe run under `.riff/evidence/runs/<newer>/browser-report.json`
        // must take precedence over an older top-level `.riff/evidence/browser-report.json`.
        std::fs::write(
            ws.join(".riff/evidence/browser-report.json"),
            r#"{"runId":"20261231T072320Z-old00001","probes":[{"probeId":"old","kind":"browser_sweep","profile":"default","passed":true,"totalRoutes":1,"passedRoutes":1,"failedRoutes":0,"routes":[{"route":"/","url":"http://127.0.0.1:3000/","passed":true,"durationMs":10}]}]}"#,
        )
        .unwrap();
        let newer_run_dir = ws.join(".riff/evidence/runs/20270102T072155Z-new00002");
        std::fs::create_dir_all(&newer_run_dir).unwrap();
        std::fs::write(
            newer_run_dir.join("browser-report.json"),
            r#"{"runId":"20270102T072155Z-new00002","probes":[{"probeId":"p-new","kind":"browser_sweep","profile":"default","passed":false,"totalRoutes":1,"passedRoutes":0,"failedRoutes":1,"routes":[{"route":"/login","url":"http://127.0.0.1:3000/login","passed":false,"durationMs":40,"visualFindings":["ui_overlap: fresh finding"]}]}]}"#,
        )
        .unwrap();
        let fresh_report = query_observability(&ws, &ObserveOptions::default()).unwrap();
        assert_eq!(fresh_report.sources[0].status, ObserveSourceStatus::Ok);
        assert!(
            fresh_report.sources[0]
                .summary
                .contains("run=20270102T072155Z-new00002"),
            "{}",
            fresh_report.sources[0].summary
        );
        assert!(
            fresh_report.sources[0]
                .lines
                .iter()
                .any(|l| l.contains("ui_overlap: fresh finding")),
            "{:?}",
            fresh_report.sources[0].lines
        );
        std::fs::remove_file(ws.join(".riff/evidence/browser-report.json")).unwrap();

        // Symlinked `.riff/evidence/browser-report.json` must fail closed!
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("/etc/hosts", ws.join(".riff/evidence/browser-report.json")).unwrap();
            let sym_report = query_observability(&ws, &ObserveOptions::default()).unwrap();
            assert_eq!(sym_report.sources[0].status, ObserveSourceStatus::Error);
            assert!(
                sym_report.sources[0]
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("symlink"),
                "{:?}",
                sym_report.sources[0]
            );
        }
    }

    #[test]
    fn log_file_tails_redacts_before_query_filters_and_caps_bytes() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-log-file");
        let ws = scratch_dir("observe-log-file-ws");
        std::fs::create_dir_all(ws.join("logs")).unwrap();

        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let mut lines = Vec::new();
        for i in 1..=30 {
            lines.push(format!("INFO line {i} ok"));
        }
        lines.push(format!("ERROR auth failed with token {secret}"));
        lines.push("ERROR database timeout on /api/orders".to_string());
        lines.push("WARN cache miss".to_string());
        std::fs::write(ws.join("logs/app.log"), lines.join("\n")).unwrap();

        let manifest = r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "true"

[[observability]]
id = "app-log"
kind = "log_file"
path = "logs/app.log"
"#;
        write_and_trust_manifest(&ws, manifest);

        // Query for ERROR matches both error lines, with secret redacted.
        let report = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("app-log".into()),
                query: Some("error".into()),
                max_lines: 10,
                max_bytes: 8_000,
            },
        )
        .unwrap();
        assert_eq!(report.sources.len(), 1);
        let src = &report.sources[0];
        assert_eq!(src.status, ObserveSourceStatus::Ok);
        assert_eq!(src.lines.len(), 2);
        assert!(src.lines[0].contains("<redacted>"));
        assert!(!src.lines[0].contains(secret));
        assert!(src.lines[1].contains("database timeout"));

        // Querying for substring of the secret itself must NOT match because
        // redaction runs BEFORE query matching!
        let oracle_probe = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("app-log".into()),
                query: Some("ghp_abcdef".into()),
                max_lines: 10,
                max_bytes: 8_000,
            },
        )
        .unwrap();
        assert_eq!(oracle_probe.sources[0].status, ObserveSourceStatus::Empty);
        assert!(oracle_probe.sources[0].lines.is_empty());

        // Byte cap strictly bounds output bytes!
        let capped = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("app-log".into()),
                query: None,
                max_lines: 50,
                max_bytes: 60,
            },
        )
        .unwrap();
        assert!(capped.total_bytes <= 60, "bytes={}", capped.total_bytes);
        assert!(capped.truncated);

        // Tail semantics: max_lines = 2 returns the LAST 2 lines, not the first 2!
        let tailed = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("app-log".into()),
                query: None,
                max_lines: 2,
                max_bytes: 8_000,
            },
        )
        .unwrap();
        assert_eq!(tailed.sources[0].lines.len(), 2);
        assert!(tailed.sources[0].lines[0].contains("database timeout"));
        assert!(tailed.sources[0].lines[1].contains("WARN cache miss"));
        assert!(tailed.truncated);

        // Malformed regex in `query` falls back cleanly to case-insensitive literal match.
        std::fs::write(ws.join("logs/app.log"), "ok\n[ERR(1)] boom\n").unwrap();
        let literal_q = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("app-log".into()),
                query: Some("[err(1".into()),
                max_lines: 10,
                max_bytes: 8_000,
            },
        )
        .unwrap();
        assert_eq!(literal_q.sources[0].lines, vec!["[ERR(1)] boom"]);

        // Symlinked log_file is rejected!
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            std::fs::remove_file(ws.join("logs/app.log")).unwrap();
            symlink("/etc/hosts", ws.join("logs/app.log")).unwrap();
            let sym_log = query_observability(
                &ws,
                &ObserveOptions {
                    source_filter: Some("app-log".into()),
                    ..ObserveOptions::default()
                },
            )
            .unwrap();
            assert_eq!(sym_log.sources[0].status, ObserveSourceStatus::Error);
            assert!(
                sym_log.sources[0]
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("symlink")
            );
        }
    }

    #[test]
    fn command_source_requires_trust_strips_secret_env_vars_and_bounds_timeout() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-cmd");
        let _secret_env = EnvVarGuard::set("OPENAI_API_KEY", "sk-proj-supersecretvalue1234567890");
        let ws = scratch_dir("observe-cmd-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        let manifest = r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "true"

[[observability]]
id = "runtime-check"
kind = "command"
cmd = "printf 'status=ok\\nkey=%s\\n' \"$OPENAI_API_KEY\""
timeout_ms = 5000

[[observability]]
id = "slow-cmd"
kind = "command"
cmd = "sleep 5"
timeout_ms = 150
"#;
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();

        // Untrusted manifest must refuse to execute `command` source.
        let untrusted = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("runtime-check".into()),
                ..ObserveOptions::default()
            },
        )
        .unwrap();
        assert_eq!(untrusted.sources[0].status, ObserveSourceStatus::Error);
        assert!(
            untrusted.sources[0]
                .error
                .as_deref()
                .unwrap_or("")
                .contains("not trusted"),
            "{:?}",
            untrusted.sources[0]
        );

        // Once trusted, command runs with OPENAI_API_KEY stripped from child env.
        crate::trust::trust_verify_toml(&ws, manifest.as_bytes()).unwrap();
        let trusted = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("runtime-check".into()),
                ..ObserveOptions::default()
            },
        )
        .unwrap();
        assert_eq!(trusted.sources[0].status, ObserveSourceStatus::Ok);
        assert_eq!(trusted.sources[0].lines, vec!["status=ok", "key="]);

        // Timed-out command is bounded and reaped cleanly.
        let timed_out = query_observability(
            &ws,
            &ObserveOptions {
                source_filter: Some("slow-cmd".into()),
                ..ObserveOptions::default()
            },
        )
        .unwrap();
        assert_eq!(timed_out.sources[0].status, ObserveSourceStatus::Error);
        assert!(
            timed_out.sources[0]
                .error
                .as_deref()
                .unwrap_or("")
                .contains("timed out")
        );
    }

    #[test]
    fn http_json_source_supports_loopback_auth_env_redacts_secrets_and_enforces_allowlist() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-http");
        let auth_secret = "Bearer super-secret-langfuse-token-99999";
        let _auth_guard = EnvVarGuard::set("RIFF_TEST_OBS_AUTH", auth_secret);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let authed = req_str
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case(&format!("x-obs-auth: {auth_secret}")));
                let body = serde_json::json!({
                    "data": [
                        {
                            "timestamp": "2027-01-01T12:00:00Z",
                            "level": "ERROR",
                            "name": "llm-call",
                            "statusMessage": format!("upstream failed auth={auth_secret} authed={authed}"),
                            "api_key": "shortkey",
                            "latency": 1234
                        }
                    ]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let ws = scratch_dir("observe-http-ws");
        let manifest = format!(
            r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "true"

[[observability]]
id = "langfuse"
kind = "http_json"
url = "http://127.0.0.1:{port}/api/public/v2/observations"
auth_header = "X-Obs-Auth"
auth_env = "RIFF_TEST_OBS_AUTH"
timeout_ms = 5000

[[observability]]
id = "blocked-external"
kind = "http_json"
url = "https://unlisted.example.com/api/health"
"#
        );
        write_and_trust_manifest(&ws, &manifest);

        let report = query_observability_with_settings(
            &ws,
            &ObserveOptions {
                source_filter: Some("langfuse".into()),
                ..ObserveOptions::default()
            },
            &BrowserSettings::default(),
        )
        .unwrap();
        let _ = server.join();
        assert_eq!(report.sources.len(), 1);
        let src = &report.sources[0];
        assert_eq!(src.status, ObserveSourceStatus::Ok, "{src:?}");
        assert_eq!(src.lines.len(), 1);
        assert!(src.lines[0].contains("authed=true"), "{}", src.lines[0]);
        assert!(src.lines[0].contains("name=llm-call"), "{}", src.lines[0]);
        // Secret echoed by server MUST be completely redacted!
        assert!(
            !src.lines[0].contains("super-secret-langfuse-token-99999"),
            "auth secret leaked: {}",
            src.lines[0]
        );

        // Non-loopback host not in `allowed_hosts` MUST be rejected!
        let blocked = query_observability_with_settings(
            &ws,
            &ObserveOptions {
                source_filter: Some("blocked-external".into()),
                ..ObserveOptions::default()
            },
            &BrowserSettings::default(),
        )
        .unwrap();
        assert_eq!(blocked.sources[0].status, ObserveSourceStatus::Error);
        assert!(
            blocked.sources[0]
                .error
                .as_deref()
                .unwrap_or("")
                .contains("allowedHosts"),
            "{:?}",
            blocked.sources[0]
        );
    }

    #[test]
    fn http_json_blocks_ssrf_redirects_to_non_allowlisted_hosts() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("observe-http-redir");

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let resp = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let ws = scratch_dir("observe-http-redir-ws");
        let manifest = format!(
            r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "true"

[[observability]]
id = "redir"
kind = "http_json"
url = "http://127.0.0.1:{port}/redirect"
timeout_ms = 5000
"#
        );
        write_and_trust_manifest(&ws, &manifest);

        let report = query_observability_with_settings(
            &ws,
            &ObserveOptions {
                source_filter: Some("redir".into()),
                ..ObserveOptions::default()
            },
            &BrowserSettings::default(),
        )
        .unwrap();
        let _ = server.join();
        assert_eq!(report.sources[0].status, ObserveSourceStatus::Error);
        assert!(
            report.sources[0]
                .error
                .as_deref()
                .unwrap_or("")
                .contains("allowedHosts")
                || report.sources[0]
                    .error
                    .as_deref()
                    .unwrap_or("")
                    .contains("HTTP GET failed"),
            "{:?}",
            report.sources[0]
        );
    }
}
