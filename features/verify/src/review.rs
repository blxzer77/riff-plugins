//! Vendor-neutral, risk-gated independent verification (`riff verify review`).
//!
//! Combines:
//! 1. A zero-token deterministic high-risk diff checklist (`scan_high_risk_diff`)
//!    detecting high-signal security, concurrency, and data-loss hazards on added
//!    production lines as well as hunk-paired removed auth, tenant-isolation,
//!    security, and timeout/error guards without false positives on normal code,
//!    refactors, docs, or test fixtures.
//! 2. An optional fresh-process external verifier command configured via
//!    `$RIFF_HOME/config.json` (`verify.review.command`), receiving a redacted,
//!    byte-capped JSON payload on stdin and returning a structured `PASS`/`WARN`/`FAIL`
//!    verdict.
//! 3. Digest-bound receipt persistence at `.riff/evidence/review.json` (`0600`,
//!    symlink-safe) authenticated against `$RIFF_HOME/state/trusted_harnesses.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};

use riff_core::home::ensure_private_dir;
use riff_core::redact::redact_text;
use riff_core::settings::{ReviewMode, ReviewSettings};
use riff_core::state::{set_private, unix_now};
use riff_core::telemetry::{
    EventKind, ReviewMetrics, TelemetryEvent, record_event, workspace_id, workspace_name,
};
use riff_core::workspace::{
    RiskTier, classify_risk_tier_with_diff, compute_digest, diff_against_base,
    ensure_no_symlink_components, is_test_path, resolve_workspace_root,
};

use crate::process::run_command_bounded;
use crate::trust::{record_review_receipt, verify_review_receipt};

pub const REVIEW_RECEIPT_REL: &str = ".riff/evidence/review.json";
pub const MAX_FINDING_MESSAGE_CHARS: usize = 160;
pub const MAX_DIFF_PAYLOAD_BYTES: usize = 16 * 1024;
pub const MAX_REVIEW_SUMMARY_BYTES: usize = 1_200;
pub const MAX_RECOMMENDED_REVIEW_ROUNDS: u32 = 2;
const MAX_UNTRACKED_FILE_BYTES: u64 = 256 * 1024;
const MAX_UNTRACKED_TOTAL_BYTES: usize = 512 * 1024;

pub fn review_receipt_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(REVIEW_RECEIPT_REL)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ReviewVerdict {
    Pass,
    Warn,
    Fail,
}

impl ReviewVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewVerdict::Pass => "PASS",
            ReviewVerdict::Warn => "WARN",
            ReviewVerdict::Fail => "FAIL",
        }
    }

    fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "PASS" => Some(ReviewVerdict::Pass),
            "WARN" | "WARNING" => Some(ReviewVerdict::Warn),
            "FAIL" | "BLOCK" => Some(ReviewVerdict::Fail),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingSeverity {
    High,
    Medium,
    Low,
}

impl FindingSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingSeverity::High => "high",
            FindingSeverity::Medium => "medium",
            FindingSeverity::Low => "low",
        }
    }

    fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" | "critical" | "error" => Some(FindingSeverity::High),
            "medium" | "warn" | "warning" => Some(FindingSeverity::Medium),
            "low" | "info" => Some(FindingSeverity::Low),
            _ => None,
        }
    }
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingStatus {
    #[default]
    Open,
    Resolved,
    Dismissed,
    Wontfix,
}

impl FindingStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            FindingStatus::Open => "open",
            FindingStatus::Resolved => "resolved",
            FindingStatus::Dismissed => "dismissed",
            FindingStatus::Wontfix => "wontfix",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "open" => Some(FindingStatus::Open),
            "resolved" | "fixed" | "closed" => Some(FindingStatus::Resolved),
            "dismissed" | "false_positive" | "fp" => Some(FindingStatus::Dismissed),
            "wontfix" | "wont_fix" | "won't fix" => Some(FindingStatus::Wontfix),
            _ => None,
        }
    }
}

fn default_medium_severity() -> FindingSeverity {
    FindingSeverity::Medium
}

/// Multi-round review ledger entry persisted in `.riff/evidence/review.json`
/// (`findings`) so iterative code reviews track finding closure cleanly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewLedgerFinding {
    pub id: String,
    #[serde(default = "default_medium_severity")]
    pub severity: FindingSeverity,
    #[serde(alias = "file")]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(alias = "message")]
    pub summary: String,
    #[serde(default)]
    pub status: FindingStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reproducer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewFinding {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub category: String,
    pub severity: FindingSeverity,
    pub source: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub in_test: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewReceipt {
    pub schema_version: u32,
    pub timestamp_utc: String,
    pub timestamp_unix: u64,
    pub workspace_root: String,
    pub workspace_digest: String,
    pub risk_tier: RiskTier,
    pub mode: ReviewMode,
    pub verdict: ReviewVerdict,
    pub changed_paths: Vec<String>,
    pub deterministic_findings: Vec<ReviewFinding>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external_findings: Vec<ReviewFinding>,
    /// Multi-round review findings ledger (`open` / `resolved` / `dismissed` / `wontfix`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewLedgerFinding>,
    /// True when the review ledger exceeded [`MAX_RECOMMENDED_REVIEW_ROUNDS`]
    /// while unresolved findings still remain.
    #[serde(default, skip_serializing_if = "is_false")]
    pub round_cap_exceeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_summary: Option<String>,
    pub duration_ms: u64,
}

pub type ReviewRecord = ReviewReceipt;

impl ReviewReceipt {
    pub fn redacted(mut self) -> Self {
        for f in &mut self.deterministic_findings {
            f.message = truncate_chars_ellipsis(
                &normalize_single_line(&redact_text(&f.message)),
                MAX_FINDING_MESSAGE_CHARS,
            );
        }
        for f in &mut self.external_findings {
            f.message = truncate_chars_ellipsis(
                &normalize_single_line(&redact_text(&f.message)),
                MAX_FINDING_MESSAGE_CHARS,
            );
        }
        for f in &mut self.findings {
            f.summary = truncate_chars_ellipsis(
                &normalize_single_line(&redact_text(&f.summary)),
                MAX_FINDING_MESSAGE_CHARS,
            );
            f.reproducer = f
                .reproducer
                .as_deref()
                .map(|r| truncate_chars_ellipsis(&normalize_single_line(&redact_text(r)), 240))
                .filter(|s| !s.is_empty());
        }
        self.external_command = self
            .external_command
            .as_deref()
            .map(|cmd| truncate_chars_ellipsis(&normalize_single_line(&redact_text(cmd)), 200));
        self.external_summary = self
            .external_summary
            .as_deref()
            .map(|sum| truncate_chars_ellipsis(&normalize_single_line(&redact_text(sum)), 240));
        self
    }

    pub fn total_findings(&self) -> usize {
        self.deterministic_findings.len() + self.external_findings.len()
    }

    pub fn max_ledger_round(&self) -> u32 {
        self.findings
            .iter()
            .filter_map(|f| f.round)
            .max()
            .unwrap_or(0)
    }

    pub fn ledger_status_counts(&self) -> (usize, usize, usize, usize) {
        let mut open = 0usize;
        let mut resolved = 0usize;
        let mut dismissed = 0usize;
        let mut wontfix = 0usize;
        for f in &self.findings {
            match f.status {
                FindingStatus::Open => open += 1,
                FindingStatus::Resolved => resolved += 1,
                FindingStatus::Dismissed => dismissed += 1,
                FindingStatus::Wontfix => wontfix += 1,
            }
        }
        (open, resolved, dismissed, wontfix)
    }
}

#[derive(Clone, Debug)]
pub enum VerifiedReviewReceipt {
    Missing,
    Valid(Box<ReviewReceipt>),
    Tampered(String),
}

/// Loads `.riff/evidence/review.json` (symlink-safe) and verifies its content
/// hash, `workspace_digest`, and `verdict` against the `$RIFF_HOME` ledger.
pub fn load_verified_review_receipt(workspace_root: &Path) -> VerifiedReviewReceipt {
    let path = match ensure_no_symlink_components(workspace_root, Path::new(REVIEW_RECEIPT_REL)) {
        Ok(p) => p,
        Err(e) => return VerifiedReviewReceipt::Tampered(e),
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return VerifiedReviewReceipt::Missing;
        }
        Err(e) => {
            return VerifiedReviewReceipt::Tampered(format!("cannot read review receipt: {e}"));
        }
    };
    let receipt: ReviewReceipt = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            return VerifiedReviewReceipt::Tampered(format!(
                "`{REVIEW_RECEIPT_REL}` is not valid JSON review receipt: {e}"
            ));
        }
    };
    match verify_review_receipt(
        workspace_root,
        &bytes,
        &receipt.workspace_digest,
        receipt.verdict.as_str(),
    ) {
        Ok(()) => VerifiedReviewReceipt::Valid(Box::new(receipt)),
        Err(reason) => VerifiedReviewReceipt::Tampered(reason),
    }
}

// ════════════════════════════════════════════════════════════
// Zero-token deterministic high-risk diff checklist
// ════════════════════════════════════════════════════════════

struct AddedHunkLine<'a> {
    line_no: Option<u32>,
    text: &'a str,
}

struct RemovedHunkLine<'a> {
    line_no: Option<u32>,
    text: &'a str,
}

/// Scans added (`+`) and hunk-paired removed (`-`) lines of a unified diff for
/// high-signal security, concurrency, data-loss, and removed-guard hazards.
///
/// Documentation files (`.md`, `.txt`, `.rst`, `docs/**`), test files
/// ([`is_test_path`]), test fixture directories (`fixtures/`, `testdata/`,
/// `__fixtures__/`, `evals/`, `mocks/`), and comment-only lines are excluded
/// to keep false positives at zero on normal codebases.
///
/// Removed guards are paired against added lines in the same contiguous diff
/// change block so renames and refactors that preserve the guard category emit
/// zero findings.
///
/// Every returned [`ReviewFinding::message`] is redacted, single-line, and
/// strictly bounded to `<= 160` characters.
pub fn scan_high_risk_diff(diff_text: &str) -> Vec<ReviewFinding> {
    let mut findings = Vec::new();
    let mut old_file: Option<String> = None;
    let mut current_file: Option<String> = None;
    let mut current_old_line: Option<u32> = None;
    let mut current_new_line: Option<u32> = None;
    let mut hunk_added: Vec<AddedHunkLine<'_>> = Vec::new();
    let mut hunk_removed: Vec<RemovedHunkLine<'_>> = Vec::new();

    for line in diff_text.lines() {
        if line.starts_with("diff --git ") {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            old_file = None;
            current_file = None;
            current_old_line = None;
            current_new_line = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("--- a/") {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            old_file = Some(parse_diff_header_path(rest));
            current_file = None;
            current_old_line = None;
            current_new_line = None;
            continue;
        }
        if line
            .strip_prefix("--- ")
            .is_some_and(|r| parse_diff_header_path(r) == "/dev/null")
            || (line.starts_with("--- ")
                && current_old_line.is_none()
                && current_new_line.is_none())
        {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            old_file = None;
            current_file = None;
            current_old_line = None;
            current_new_line = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ b/") {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            old_file = None;
            current_file = Some(parse_diff_header_path(rest));
            current_old_line = None;
            current_new_line = None;
            continue;
        }
        if line
            .strip_prefix("+++ ")
            .is_some_and(|r| parse_diff_header_path(r) == "/dev/null")
        {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            // Whole-file deletion: retain the original path from `--- a/<path>` so
            // deleted production guard files are scanned while deleted test/doc/fixture
            // files are filtered out by `is_excluded_scan_path`.
            current_file = old_file.take();
            current_old_line = None;
            current_new_line = None;
            continue;
        }
        if line.starts_with("+++ ") && current_old_line.is_none() && current_new_line.is_none() {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            old_file = None;
            current_file = None;
            current_old_line = None;
            current_new_line = None;
            continue;
        }
        if line.starts_with("@@ ") {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            let (old_start, new_start) = parse_hunk_starts(line);
            current_old_line = old_start;
            current_new_line = new_start;
            continue;
        }
        if let Some(added) = line.strip_prefix('+') {
            hunk_added.push(AddedHunkLine {
                line_no: current_new_line,
                text: added,
            });
            if let Some(n) = current_new_line {
                current_new_line = Some(n.saturating_add(1));
            }
        } else if let Some(removed) = line.strip_prefix('-') {
            hunk_removed.push(RemovedHunkLine {
                line_no: current_old_line,
                text: removed,
            });
            if let Some(n) = current_old_line {
                current_old_line = Some(n.saturating_add(1));
            }
        } else if line.starts_with(' ') {
            flush_hunk_block(
                current_file.as_deref(),
                &hunk_removed,
                &hunk_added,
                &mut findings,
            );
            hunk_added.clear();
            hunk_removed.clear();
            if let Some(n) = current_old_line {
                current_old_line = Some(n.saturating_add(1));
            }
            if let Some(n) = current_new_line {
                current_new_line = Some(n.saturating_add(1));
            }
        }
        // `\ No newline at end of file` and diff metadata lines are ignored without flushing.
    }

    flush_hunk_block(
        current_file.as_deref(),
        &hunk_removed,
        &hunk_added,
        &mut findings,
    );
    findings
}

fn parse_diff_header_path(raw: &str) -> String {
    raw.split('\t').next().unwrap_or(raw).trim().to_string()
}

fn parse_hunk_starts(header: &str) -> (Option<u32>, Option<u32>) {
    static HUNK_RE: OnceLock<Regex> = OnceLock::new();
    let re = HUNK_RE.get_or_init(|| {
        Regex::new(r"^@@\s+-(\d+)(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@").expect("hunk regex")
    });
    let Some(caps) = re.captures(header) else {
        return (None, None);
    };
    let old_start = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
    let new_start = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
    (old_start, new_start)
}

fn is_excluded_scan_path(path: &str) -> bool {
    let lower = path
        .trim_start_matches("./")
        .replace('\\', "/")
        .to_ascii_lowercase();
    if is_test_path(&lower) {
        return true;
    }
    if lower.ends_with(".md")
        || lower.ends_with(".txt")
        || lower.ends_with(".rst")
        || lower.starts_with("docs/")
        || lower.contains("/docs/")
    {
        return true;
    }
    for seg in [
        "fixtures/",
        "/fixtures/",
        "testdata/",
        "/testdata/",
        "__fixtures__/",
        "/__fixtures__/",
        "evals/",
        "/evals/",
        "mocks/",
        "/mocks/",
    ] {
        if lower.starts_with(seg) || lower.contains(seg) {
            return true;
        }
    }
    false
}

fn file_extension_lower(file: &str) -> String {
    Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

fn is_slash_only_ext(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "go"
            | "js"
            | "jsx"
            | "ts"
            | "tsx"
            | "mjs"
            | "cjs"
            | "java"
            | "kt"
            | "swift"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "cs"
    )
}

fn is_hash_only_ext(ext: &str) -> bool {
    matches!(
        ext,
        "py" | "pyi"
            | "sh"
            | "bash"
            | "zsh"
            | "rb"
            | "pl"
            | "yml"
            | "yaml"
            | "toml"
            | "ini"
            | "cfg"
    )
}

fn is_comment_only_line_for_file(trimmed: &str, file: &str) -> bool {
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("* ")
        || trimmed == "*"
        || trimmed.starts_with("*/")
        || trimmed.starts_with("--")
    {
        return true;
    }
    if trimmed.starts_with('#') {
        let ext = file_extension_lower(file);
        if is_slash_only_ext(&ext) {
            return false;
        }
        if is_hash_only_ext(&ext) {
            return true;
        }
        return !trimmed.starts_with("#[") && !trimmed.starts_with("#![");
    }
    false
}

/// Removes double-quoted string literal contents and trailing `//` comments
/// outside quotes so code-syntax checks (like Rust `unsafe {`) never fire on
/// log messages or inline comments.
fn strip_strings_and_slash_comments(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    let mut in_double_quote = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_double_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_double_quote = false;
                out.push(' ');
            }
            continue;
        }
        if c == '"' {
            in_double_quote = true;
            out.push(' ');
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            break;
        }
        out.push(c);
    }
    out
}

/// Strips trailing unquoted inline `#` / `//` comments while preserving string
/// literal contents (needed for JSON/regex checks like `"verify_signature"` and
/// URLs like `"https://example.com#frag"`), Rust lifetimes (`'a`), and Rust/C
/// preprocessor or attribute syntax (`#[cfg(...)]`, `#include`).
fn strip_unquoted_inline_comments<'a>(line: &'a str, file: &str) -> &'a str {
    let ext = file_extension_lower(file);
    let ext_str = ext.as_str();
    let is_rust = ext_str == "rs";
    let is_sql = ext_str == "sql";
    let is_slash_only = is_slash_only_ext(ext_str);
    let is_hash_only = is_hash_only_ext(ext_str);
    let strip_hash = !is_slash_only;
    let strip_slash = !is_hash_only;

    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' && (q != b'`' || ext_str != "go") {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        match b {
            b'"' => {
                quote = Some(b'"');
                i += 1;
            }
            b'`' if is_slash_only => {
                quote = Some(b'`');
                i += 1;
            }
            b'\'' => {
                if is_rust {
                    // Skip Rust char literals (`'x'`, `'中'`, `'\n'`) without letting
                    // lifetimes (`'a`, `'static`) open an unclosed quote.
                    let rest = &line[i + 1..];
                    let mut chars = rest.char_indices();
                    let char_lit_end = match chars.next() {
                        Some((_, '\\')) => chars
                            .next()
                            .and_then(|_| chars.next())
                            .and_then(|(end_off, ch)| (ch == '\'').then_some(i + 1 + end_off + 1)),
                        Some((_, _)) => chars
                            .next()
                            .and_then(|(end_off, ch)| (ch == '\'').then_some(i + 1 + end_off + 1)),
                        None => None,
                    };
                    if let Some(next_i) = char_lit_end {
                        i = next_i;
                    } else {
                        i += 1;
                    }
                } else if bytes[i + 1..].contains(&b'\'') {
                    quote = Some(b'\'');
                    i += 1;
                } else {
                    i += 1;
                }
            }
            b'#' if strip_hash => return &line[..i],
            b'/' if strip_slash && i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                return &line[..i];
            }
            b'-' if is_sql && i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                return &line[..i];
            }
            _ => i += 1,
        }
    }

    line
}

/// Computes net parenthesis depth (`(` minus `)`) outside quoted strings.
fn net_paren_depth(s: &str) -> isize {
    let bytes = s.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut depth: isize = 0;

    for &b in bytes {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
    }
    depth
}

/// Returns `true` when `verify=False` appears inside a function/method call
/// (single-line or multi-line), excluding Python `def`/`async def`/`class`/`lambda`
/// signatures and bare non-call boolean assignments (`verify = False`, `self.verify = False`).
fn is_verify_false_call_hazard(
    code_line: &str,
    prev_added: &[AddedHunkLine<'_>],
    file: &str,
    verify_false_re: &Regex,
) -> bool {
    static DEF_OR_CLASS_RE: OnceLock<Regex> = OnceLock::new();
    let def_or_class_re = DEF_OR_CLASS_RE
        .get_or_init(|| Regex::new(r"^\s*(?:(?:async\s+)?def|class)\b").expect("def/class regex"));
    static LAMBDA_VERIFY_RE: OnceLock<Regex> = OnceLock::new();
    let lambda_verify_re = LAMBDA_VERIFY_RE.get_or_init(|| {
        Regex::new(r"\blambda\b[^:]*\bverify\s*=\s*False\b").expect("lambda regex")
    });

    let Some(m) = verify_false_re.find(code_line) else {
        return false;
    };
    if def_or_class_re.is_match(code_line) || lambda_verify_re.is_match(code_line) {
        return false;
    }

    // Single-line call: unclosed `(` appears before `verify=False` on this line.
    let before = &code_line[..m.start()];
    let mut balance = net_paren_depth(before);
    if balance > 0 {
        return true;
    }

    // Multi-line call: walk backward through preceding added lines in the hunk
    // to locate an enclosing unclosed `(`, excluding multi-line `def`/`class` headers.
    for prev in prev_added.iter().rev().take(6) {
        let prev_trim = prev.text.trim();
        if is_comment_only_line_for_file(prev_trim, file) {
            continue;
        }
        let prev_code = strip_unquoted_inline_comments(prev_trim, file).trim_end();
        balance += net_paren_depth(prev_code);
        if balance > 0 {
            return !def_or_class_re.is_match(prev_code);
        }
    }

    false
}

fn flush_hunk_block(
    file: Option<&str>,
    removed_lines: &[RemovedHunkLine<'_>],
    added_lines: &[AddedHunkLine<'_>],
    out: &mut Vec<ReviewFinding>,
) {
    let Some(file) = file else {
        return;
    };
    if (added_lines.is_empty() && removed_lines.is_empty()) || is_excluded_scan_path(file) {
        return;
    }
    if !added_lines.is_empty() {
        flush_hunk_added(file, added_lines, out);
    }
    if !removed_lines.is_empty() {
        flush_hunk_removed(file, removed_lines, added_lines, out);
    }
}

fn flush_hunk_added(file: &str, added_lines: &[AddedHunkLine<'_>], out: &mut Vec<ReviewFinding>) {
    if added_lines.is_empty() {
        return;
    }

    let is_rust_or_cs = {
        let lower = file.to_ascii_lowercase();
        lower.ends_with(".rs") || lower.ends_with(".cs")
    };

    static UNSAFE_RE: OnceLock<Regex> = OnceLock::new();
    let unsafe_re = UNSAFE_RE.get_or_init(|| {
        Regex::new(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b|extern\b)").expect("unsafe regex")
    });

    static DANGER_CERT_RE: OnceLock<Regex> = OnceLock::new();
    let danger_cert_re = DANGER_CERT_RE.get_or_init(|| {
        Regex::new(r"\bdanger_accept_invalid_(?:certs|hostnames)\s*\(\s*([^)\s]*)")
            .expect("danger cert regex")
    });

    static TLS_OTHER_RE: OnceLock<Regex> = OnceLock::new();
    let tls_other_re = TLS_OTHER_RE.get_or_init(|| {
        Regex::new(
            r#"(?x)
            \bInsecureSkipVerify\s*:\s*true\b |
            \brejectUnauthorized\s*:\s*false\b |
            \bNODE_TLS_REJECT_UNAUTHORIZED\s*=\s*["']?0["']? |
            \bssl\._create_unverified_context\b |
            \bCERT_NONE\b
            "#,
        )
        .expect("tls other regex")
    });

    static VERIFY_FALSE_RE: OnceLock<Regex> = OnceLock::new();
    let verify_false_re = VERIFY_FALSE_RE
        .get_or_init(|| Regex::new(r"\bverify\s*=\s*False\b").expect("verify=False"));

    static AUTH_BYPASS_RE: OnceLock<Regex> = OnceLock::new();
    let auth_bypass_re = AUTH_BYPASS_RE.get_or_init(|| {
        Regex::new(
            r#"(?x)
            ["']verify_signature["']\s*:\s*(?:False|false)\b |
            \b(?:verify|validate)_?sig(?:nature)?\s*[:=]\s*(?:False|false)\b |
            \bverifySignature\s*[:=]\s*false\b |
            \b(?:insecure|dangerously)_disable_signature_validation\s*\( |
            \b(?:skip|disable)_?(?:auth|jwt|signature|sig)_?(?:verify|verification|check|validation)\s*[:=]\s*(?:true|True)\b |
            \balgorithms?\s*[:=]\s*\[\s*["']none["']\s*\]
            "#,
        )
        .expect("auth bypass regex")
    });

    static JWT_LINE_RE: OnceLock<Regex> = OnceLock::new();
    let jwt_line_re = JWT_LINE_RE.get_or_init(|| Regex::new(r"(?i)\bjwt\b").expect("jwt regex"));

    static DROP_OR_TRUNCATE_RE: OnceLock<Regex> = OnceLock::new();
    let drop_or_truncate_re = DROP_OR_TRUNCATE_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(DROP\s+(?:TABLE|DATABASE|SCHEMA)|TRUNCATE\s+TABLE)\b")
            .expect("drop/truncate regex")
    });

    static DELETE_FROM_RE: OnceLock<Regex> = OnceLock::new();
    let delete_from_re = DELETE_FROM_RE.get_or_init(|| {
        Regex::new(r#"(?i)\bDELETE\s+FROM\s+[A-Za-z_"`\[\.]"#).expect("delete from regex")
    });

    static WHERE_RE: OnceLock<Regex> = OnceLock::new();
    let where_re = WHERE_RE.get_or_init(|| Regex::new(r"(?i)\bWHERE\b").expect("where regex"));

    static NEW_SQL_VERB_RE: OnceLock<Regex> = OnceLock::new();
    let new_sql_verb_re = NEW_SQL_VERB_RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:SELECT|INSERT|UPDATE|CREATE|DROP|ALTER|TRUNCATE)\b")
            .expect("sql verb regex")
    });

    static CHMOD_WORLD_RE: OnceLock<Regex> = OnceLock::new();
    let chmod_world_re = CHMOD_WORLD_RE.get_or_init(|| {
        Regex::new(
            r"(?x)
            \bchmod\s+(?:-[A-Za-z]+\s+)*(?:0?777|a\+rwx|a\+w|o\+w)\b |
            \b0o777\b |
            \b(?:chmod|Chmod|from_mode|set_permissions|OpenFile|MkdirAll?)\s*\([^)]*\b0?777\b
            ",
        )
        .expect("chmod world regex")
    });

    static DANGEROUS_ALLOW_ALL_RE: OnceLock<Regex> = OnceLock::new();
    let dangerous_allow_all_re = DANGEROUS_ALLOW_ALL_RE
        .get_or_init(|| Regex::new(r"\bdangerouslyAllowAll\b").expect("dangerouslyAllowAll regex"));

    static DANGEROUS_ALLOW_ALL_FALSE_RE: OnceLock<Regex> = OnceLock::new();
    let dangerous_allow_all_false_re = DANGEROUS_ALLOW_ALL_FALSE_RE.get_or_init(|| {
        Regex::new(r"\bdangerouslyAllowAll\s*[:=]\s*(?:false|False)\b")
            .expect("dangerouslyAllowAll false regex")
    });

    static CORS_WILDCARD_RE: OnceLock<Regex> = OnceLock::new();
    let cors_wildcard_re = CORS_WILDCARD_RE.get_or_init(|| {
        Regex::new(
            r#"(?x)
            \ballow_(?:all|any)_origins?\b |
            \ballow_origins\s*[:=]\s*\[\s*["']\*["']\s*\] |
            Access-Control-Allow-Origin["']?\s*[:,=]\s*["']\*["'] |
            \borigin\s*:\s*(?:true|["']\*["'])
            "#,
        )
        .expect("cors wildcard regex")
    });

    static CORS_CREDENTIALS_RE: OnceLock<Regex> = OnceLock::new();
    let cors_credentials_re = CORS_CREDENTIALS_RE.get_or_init(|| {
        Regex::new(
            r#"(?x)
            \b(?:allow_credentials|supports_credentials)\s*[:=]\s*(?:true|True)\b |
            \bcredentials\s*:\s*true\b |
            Access-Control-Allow-Credentials["']?\s*[:,=]\s*["']?true["']?
            "#,
        )
        .expect("cors credentials regex")
    });

    static UNSAFE_DESER_RE: OnceLock<Regex> = OnceLock::new();
    let unsafe_deser_re = UNSAFE_DESER_RE
        .get_or_init(|| Regex::new(r"\byaml\.unsafe_load\s*\(").expect("yaml unsafe_load regex"));

    for (idx, item) in added_lines.iter().enumerate() {
        let trimmed = item.text.trim();
        if is_comment_only_line_for_file(trimmed, file) {
            continue;
        }

        // 1. Rust/C# `unsafe` blocks/functions/impls (ignoring strings & inline comments)
        if is_rust_or_cs {
            let code_only = strip_strings_and_slash_comments(trimmed);
            if let Some(m) = unsafe_re.find(&code_only) {
                let token = normalize_single_line(m.as_str());
                push_deterministic_finding(
                    out,
                    file,
                    item.line_no,
                    "unsafe_rust",
                    FindingSeverity::High,
                    format!(
                        "new `{token}` introduced — audit memory safety and concurrency invariants"
                    ),
                );
            }
        }

        // Strip unquoted trailing `#`/`//` comments before auth/TLS matching
        // while keeping string literals intact (e.g. `"verify_signature"`, URLs).
        let code_line = strip_unquoted_inline_comments(trimmed, file).trim_end();
        let verify_false_call =
            is_verify_false_call_hazard(code_line, &added_lines[..idx], file, verify_false_re);

        // 2. Auth / JWT signature bypass
        let mut matched_jwt_verify_false = false;
        if let Some(m) = auth_bypass_re.find(code_line) {
            let token = normalize_single_line(m.as_str());
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "auth_signature_bypass",
                FindingSeverity::High,
                format!("auth/JWT signature check bypassed (`{token}`)"),
            );
        } else if verify_false_call && jwt_line_re.is_match(code_line) {
            matched_jwt_verify_false = true;
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "auth_signature_bypass",
                FindingSeverity::High,
                "JWT verification disabled (`verify=False`)".into(),
            );
        }

        // 3. TLS certificate / hostname verification disable
        let mut tls_hit: Option<String> = None;
        if let Some(caps) = danger_cert_re.captures(code_line) {
            let arg = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let is_explicit_false = if !arg.is_empty() {
                arg.trim_end_matches([',', ')'])
                    .eq_ignore_ascii_case("false")
            } else {
                // Multi-line call: peek next non-comment added line for `false`
                added_lines
                    .iter()
                    .skip(idx + 1)
                    .map(|next| next.text.trim())
                    .find(|t| !is_comment_only_line_for_file(t, file))
                    .is_some_and(|t| {
                        strip_unquoted_inline_comments(t, file)
                            .trim()
                            .trim_end_matches([',', ')', ';'])
                            .eq_ignore_ascii_case("false")
                    })
            };
            if !is_explicit_false {
                tls_hit = Some(normalize_single_line(
                    caps.get(0).map(|m| m.as_str()).unwrap_or(""),
                ));
            }
        }
        if tls_hit.is_none()
            && let Some(m) = tls_other_re.find(code_line)
        {
            tls_hit = Some(normalize_single_line(m.as_str()));
        }
        if tls_hit.is_none() && !matched_jwt_verify_false && verify_false_call {
            tls_hit = Some("verify=False".into());
        }
        if let Some(token) = tls_hit {
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "tls_verification_disabled",
                FindingSeverity::High,
                format!("TLS certificate verification disabled (`{token}`)"),
            );
        }

        // 4. Destructive SQL (`DROP TABLE`, `TRUNCATE TABLE`, `DELETE FROM` without `WHERE`)
        if let Some(m) = drop_or_truncate_re.find(trimmed) {
            let verb = normalize_single_line(m.as_str()).to_ascii_uppercase();
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "destructive_sql",
                FindingSeverity::High,
                format!("destructive SQL statement (`{verb}`) — confirm data-loss guardrails"),
            );
        } else if let Some(m) = delete_from_re.find(trimmed) {
            let after_delete = &trimmed[m.start()..];
            // Strip trailing line comments (`--` or `//`) before inspecting the SQL clause.
            let code_clause = after_delete
                .split("--")
                .next()
                .unwrap_or(after_delete)
                .split("//")
                .next()
                .unwrap_or(after_delete);
            let statement_closed_same_line = code_clause.contains(';');
            let before_semicolon = code_clause.split(';').next().unwrap_or(code_clause);
            let mut has_where = where_re.is_match(before_semicolon);

            if !has_where && !statement_closed_same_line {
                // Peek up to 3 contiguous added lines in the same hunk for a multi-line `WHERE`.
                for next in added_lines.iter().skip(idx + 1).take(3) {
                    let next_trim = next.text.trim();
                    if is_comment_only_line_for_file(next_trim, file) {
                        continue;
                    }
                    let next_code = next_trim
                        .split("--")
                        .next()
                        .unwrap_or(next_trim)
                        .split("//")
                        .next()
                        .unwrap_or(next_trim);
                    let next_before_semi = next_code.split(';').next().unwrap_or(next_code);
                    if where_re.is_match(next_before_semi) {
                        has_where = true;
                        break;
                    }
                    if next_code.contains(';') || new_sql_verb_re.is_match(next_before_semi) {
                        break;
                    }
                }
            }

            if !has_where {
                push_deterministic_finding(
                    out,
                    file,
                    item.line_no,
                    "destructive_sql",
                    FindingSeverity::High,
                    "unscoped `DELETE FROM` without `WHERE` clause — risk of full-table wipe"
                        .into(),
                );
            }
        }

        // 5. Insecure world-writable permissions (`chmod 777`, `0o777`, etc.)
        if let Some(m) = chmod_world_re.find(code_line) {
            let token = normalize_single_line(m.as_str());
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "insecure_permissions",
                FindingSeverity::High,
                format!("world-writable permission mode introduced (`{token}`)"),
            );
        }

        // 6. Sharp-edge / insecure-default flags (`dangerouslyAllowAll`)
        if dangerous_allow_all_re.is_match(code_line)
            && !dangerous_allow_all_false_re.is_match(code_line)
        {
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "insecure_default",
                FindingSeverity::High,
                "insecure default `dangerouslyAllowAll` enabled — restrict access policy explicitly"
                    .into(),
            );
        }

        // 7. Wildcard CORS (`allow_all_origins` / `allow_origins=["*"]` / `origin: "*"`)
        //    paired with credentials within the same added hunk window.
        if let Some(m) = cors_wildcard_re.find(code_line) {
            let win_start = idx.saturating_sub(6);
            let win_end = (idx + 7).min(added_lines.len());
            let paired_with_creds = added_lines[win_start..win_end].iter().any(|cand| {
                let ct = cand.text.trim();
                !is_comment_only_line_for_file(ct, file)
                    && cors_credentials_re
                        .is_match(strip_unquoted_inline_comments(ct, file).trim_end())
            });
            if paired_with_creds {
                let token = normalize_single_line(m.as_str());
                push_deterministic_finding(
                    out,
                    file,
                    item.line_no,
                    "insecure_cors_credentials",
                    FindingSeverity::High,
                    format!(
                        "wildcard CORS (`{token}`) paired with credentials allows cross-origin credential theft"
                    ),
                );
            }
        }

        // 8. Unsafe YAML deserialization (`yaml.unsafe_load(`)
        if unsafe_deser_re.is_match(code_line) {
            push_deterministic_finding(
                out,
                file,
                item.line_no,
                "insecure_deserialization",
                FindingSeverity::High,
                "unsafe YAML deserialization (`yaml.unsafe_load`) — use `yaml.safe_load` instead"
                    .into(),
            );
        }
    }
}

/// Strips quoted string literals (`"..."`, `'...'` in non-Rust files, `` `...` ``
/// in slash-comment languages, and Rust char literals `'a'`/`'\n'` without breaking
/// Rust lifetimes `'a`/`'static`) after inline comments have already been removed.
fn strip_quoted_strings(line: &str, file: &str) -> String {
    let ext = file_extension_lower(file);
    let ext_str = ext.as_str();
    let is_rust = ext_str == "rs";
    let is_slash_only = is_slash_only_ext(ext_str);

    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if b == b'\\' && (q != b'`' || ext_str != "go") {
                escaped = true;
            } else if b == q {
                quote = None;
                out.push(' ');
            }
            i += 1;
            continue;
        }

        match b {
            b'"' => {
                quote = Some(b'"');
                out.push(' ');
                i += 1;
            }
            b'`' if is_slash_only => {
                quote = Some(b'`');
                out.push(' ');
                i += 1;
            }
            b'\'' => {
                if is_rust {
                    let rest = &line[i + 1..];
                    let mut chars = rest.char_indices();
                    let char_lit_end = match chars.next() {
                        Some((_, '\\')) => chars
                            .next()
                            .and_then(|_| chars.next())
                            .and_then(|(end_off, ch)| (ch == '\'').then_some(i + 1 + end_off + 1)),
                        Some((_, _)) => chars
                            .next()
                            .and_then(|(end_off, ch)| (ch == '\'').then_some(i + 1 + end_off + 1)),
                        None => None,
                    };
                    if let Some(next_i) = char_lit_end {
                        out.push(' ');
                        i = next_i;
                    } else {
                        out.push('\'');
                        i += 1;
                    }
                } else if bytes[i + 1..].contains(&b'\'') {
                    quote = Some(b'\'');
                    out.push(' ');
                    i += 1;
                } else {
                    out.push('\'');
                    i += 1;
                }
            }
            _ => {
                let ch = line[i..].chars().next().expect("valid utf8 boundary");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }

    out
}

fn is_import_only_line(code_line: &str) -> bool {
    static IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    let re = IMPORT_RE.get_or_init(|| {
        Regex::new(
            r"^(?:pub(?:\s*\([^)]*\))?\s+)?use\s+|^import\s+|^from\s+\S+\s+import\s+|^#include\b|^(?:const|let|var)\s+\{[^}]*\}\s*=\s*require\s*\(",
        )
        .expect("import regex")
    });
    re.is_match(code_line)
}

fn is_disabled_guard_rhs(after_match: &str) -> bool {
    static DISABLED_RHS_RE: OnceLock<Regex> = OnceLock::new();
    let trimmed = after_match.trim_start();
    if trimmed.starts_with("==") {
        return false;
    }
    let re = DISABLED_RHS_RE.get_or_init(|| {
        Regex::new(r"^(?::|=)\s*(?:false|False|0|None|null|nil)\b").expect("disabled rhs regex")
    });
    re.is_match(trimmed)
}

fn is_bool_type_annotation_rhs(after_match: &str) -> bool {
    static BOOL_TYPE_RE: OnceLock<Regex> = OnceLock::new();
    let trimmed = after_match.trim_start();
    let re = BOOL_TYPE_RE.get_or_init(|| {
        Regex::new(r"^:\s*(?:bool|boolean|Option\s*<\s*bool\s*>)\b").expect("bool type regex")
    });
    re.is_match(trimmed)
}

struct CleanedHunkLine<'a> {
    line_no: Option<u32>,
    code_line: &'a str,
    code_no_strings: String,
    is_import: bool,
}

fn clean_hunk_lines<'a, I>(lines: I, file: &str) -> Vec<CleanedHunkLine<'a>>
where
    I: IntoIterator<Item = (Option<u32>, &'a str)>,
{
    lines
        .into_iter()
        .filter_map(|(line_no, raw)| {
            let trimmed = raw.trim();
            if is_comment_only_line_for_file(trimmed, file) {
                return None;
            }
            let code_line = strip_unquoted_inline_comments(trimmed, file).trim();
            if code_line.is_empty() {
                return None;
            }
            let is_import = is_import_only_line(code_line);
            let code_no_strings = strip_quoted_strings(code_line, file);
            Some(CleanedHunkLine {
                line_no,
                code_line,
                code_no_strings,
                is_import,
            })
        })
        .collect()
}

fn find_active_auth_guard(code_no_strings: &str) -> Option<String> {
    static AUTH_GUARD_RE: OnceLock<Regex> = OnceLock::new();
    let re = AUTH_GUARD_RE.get_or_init(|| {
        Regex::new(
            r"(?x)
            \b(?i:
                requires?_?(?:auth|admin|roles?|permissions?|scopes?|session|login|token|jwt|user_?auth) |
                ensure_?(?:auth|authenticated|authorized|admin|roles?|permissions?|scopes?|session) |
                check_?(?:auth|authenticated|authorized|admin|roles?|permissions?|rbac|access|session|token|jwt) |
                assert_?(?:auth|authenticated|authorized|admin|permissions?|roles?) |
                enforce_?(?:auth|rbac|permissions?|policy|roles?|access) |
                verify_?(?:auth|token|jwt|session|bearer|api_?key|credentials|signature) |
                validate_?(?:auth|token|jwt|session|bearer|api_?key|credentials|permissions?) |
                is_?(?:authenticated|authorized|admin) |
                has_?(?:permissions?|roles?|scopes?) |
                can_?access |
                login_?required |
                permission_?required |
                auth_?(?:middleware|guard|required) |
                rbac_?(?:guard|middleware|check) |
                session_?guard |
                active_agent_session_env |
                pre_?authorize |
                roles_?allowed
            )(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\b |
            \b(?i:authorize|authenticate)(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\s*\( |
            @(?i:authorize|authenticate|pre_?authorize|roles_?allowed|secured)\b
            ",
        )
        .expect("auth guard regex")
    });

    for m in re.find_iter(code_no_strings) {
        let after = &code_no_strings[m.end()..];
        if is_disabled_guard_rhs(after) || is_bool_type_annotation_rhs(after) {
            continue;
        }
        let token = m.as_str().trim_end_matches('(').trim();
        return Some(normalize_single_line(token));
    }
    None
}

fn canonical_isolation_id(raw: &str) -> Option<&'static str> {
    let compact: String = raw
        .chars()
        .filter(|c| *c != '_')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match compact.as_str() {
        "tenantid" => Some("tenant_id"),
        "orgid" => Some("org_id"),
        "organizationid" => Some("organization_id"),
        "workspaceid" => Some("workspace_id"),
        "ownerid" => Some("owner_id"),
        _ => None,
    }
}

fn isolation_id_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:tenant_?id|org_?id|organization_?id|workspace_?id|owner_?id)\b")
            .expect("isolation id regex")
    })
}

fn extract_removed_isolation_predicates(
    code_line: &str,
    code_no_strings: &str,
) -> Vec<(&'static str, String)> {
    static SQL_KEYWORD_RE: OnceLock<Regex> = OnceLock::new();
    let sql_keyword_re =
        SQL_KEYWORD_RE.get_or_init(|| Regex::new(r"(?i)\b(?:WHERE|AND)\b").expect("sql kw regex"));

    static SQL_PREDICATE_RE: OnceLock<Regex> = OnceLock::new();
    let sql_predicate_re = SQL_PREDICATE_RE.get_or_init(|| {
        Regex::new(
            r#"(?ix)
            \b(?:tenant_?id|org_?id|organization_?id|workspace_?id|owner_?id)\b["`\]]?\s*(?:=|!=|<>|\bIN\s*\(|\bIS\b) |
            (?:=|!=|<>)\s*["`\[]?(?:[A-Za-z_]\w*\.)?(?:tenant_?id|org_?id|organization_?id|workspace_?id|owner_?id)\b
            "#,
        )
        .expect("sql predicate regex")
    });

    static SQL_PLACEHOLDER_RE: OnceLock<Regex> = OnceLock::new();
    let sql_placeholder_re = SQL_PLACEHOLDER_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)\b(?:tenant_?id|org_?id|organization_?id|workspace_?id|owner_?id)\b["`\]]?\s*(?:=|!=|<>)\s*(?:\$\d+|\?|:[A-Za-z_]\w*|@[A-Za-z_]\w*)"#,
        )
        .expect("sql placeholder regex")
    });

    static ORM_FILTER_RE: OnceLock<Regex> = OnceLock::new();
    let orm_filter_re = ORM_FILTER_RE.get_or_init(|| {
        Regex::new(r"\.(?:eq|ne|filter|filter_by|where|where_eq|and_where)\s*\(")
            .expect("orm filter regex")
    });

    static CODE_CMP_RE: OnceLock<Regex> = OnceLock::new();
    let code_cmp_re = CODE_CMP_RE.get_or_init(|| Regex::new(r"===|!==|==|!=").expect("cmp regex"));

    let id_re = isolation_id_regex();
    let sql_or_orm_hit = (sql_keyword_re.is_match(code_line)
        && sql_predicate_re.is_match(code_line))
        || sql_placeholder_re.is_match(code_line)
        || (orm_filter_re.is_match(code_line) && id_re.is_match(code_line));
    let code_cmp_hit = code_cmp_re.is_match(code_no_strings) && id_re.is_match(code_no_strings);

    if !sql_or_orm_hit && !code_cmp_hit {
        return Vec::new();
    }

    let source = if sql_or_orm_hit {
        code_line
    } else {
        code_no_strings
    };
    let mut seen = BTreeSet::new();
    let mut hits = Vec::new();
    for m in id_re.find_iter(source) {
        if let Some(canon) = canonical_isolation_id(m.as_str())
            && seen.insert(canon)
        {
            hits.push((canon, m.as_str().to_string()));
        }
    }
    hits
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SecurityGuardKind {
    RateLimit,
    CsrfOrOrigin,
    SsrfOrHost,
    BodySizeCap,
    PathOrSymlink,
    StrictSchema,
    AntiWeakening,
}

impl SecurityGuardKind {
    const ALL: [Self; 7] = [
        Self::RateLimit,
        Self::CsrfOrOrigin,
        Self::SsrfOrHost,
        Self::BodySizeCap,
        Self::PathOrSymlink,
        Self::StrictSchema,
        Self::AntiWeakening,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::RateLimit => "rate-limit",
            Self::CsrfOrOrigin => "CSRF/origin",
            Self::SsrfOrHost => "SSRF/host",
            Self::BodySizeCap => "body-size cap",
            Self::PathOrSymlink => "path/symlink",
            Self::StrictSchema => "strict-schema",
            Self::AntiWeakening => "anti-weakening",
        }
    }
}

fn find_active_regex_guard(re: &Regex, text: &str) -> Option<String> {
    for m in re.find_iter(text) {
        let after = &text[m.end()..];
        if is_disabled_guard_rhs(after) || is_bool_type_annotation_rhs(after) {
            continue;
        }
        return Some(normalize_single_line(m.as_str()));
    }
    None
}

fn match_security_guard(
    kind: SecurityGuardKind,
    code_line: &str,
    code_no_strings: &str,
) -> Option<String> {
    match kind {
        SecurityGuardKind::RateLimit => {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(
                    r"\b(?i:(?:(?:check|enforce|apply|require)_?)?rate_?limit(?:er|ing|s)?|governor_?layer|tower_governor)(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\b",
                )
                .expect("rate limit regex")
            });
            find_active_regex_guard(re, code_no_strings)
        }
        SecurityGuardKind::CsrfOrOrigin => {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(
                    r"\b(?i:(?:check|verify|validate|require|enforce)_?csrf|csrf_?(?:protect|guard|middleware|validator|check|token)|(?:check|verify|validate|enforce)_?(?:cors_?)?origin|is_?allowed_?origin|allowed_?origins|cors_?allowlist|origin_?allowlist)(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\b",
                )
                .expect("csrf/origin regex")
            });
            find_active_regex_guard(re, code_no_strings)
        }
        SecurityGuardKind::SsrfOrHost => {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(
                    r"\b(?i:validate_?browser_?url|is_?loopback_?host|(?:check|validate|verify|enforce|guard)_?ssrf|ssrf_?(?:guard|check|filter|protection)|(?:validate|check|verify)_?(?:target|redirect|callback|webhook|outbound|fetch)_?url|is_?safe_?url|is_?private_?ip|is_?internal_?ip|(?:reject|block)_?private_?ip|(?:check|require|allow)_?loopback)(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\b",
                )
                .expect("ssrf/host regex")
            });
            find_active_regex_guard(re, code_no_strings)
        }
        SecurityGuardKind::BodySizeCap => {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(
                    r"\b(?i:max_?(?:body|payload|request|upload|content)_?(?:size|bytes|len|length)|(?:default_?|request_?)?(?:body|payload|content_?length)_?limit|max_?bytes_?reader|limit_?body_?size)(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\b",
                )
                .expect("body size cap regex")
            });
            find_active_regex_guard(re, code_no_strings)
        }
        SecurityGuardKind::PathOrSymlink => {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(
                    r"\b(?i:ensure_?no_?symlink_?components|(?:reject|forbid|deny|block|check|no)_?symlinks?|(?:check|prevent|guard|reject)_?path_?traversal|safe_?join|canonicalize_?within|ensure_?within_?root|is_?within_?root|validate_?safe_?path|sanitize_?path)(?-i:(?:_[A-Za-z0-9_]+|[A-Z0-9][A-Za-z0-9_]*)?)\b",
                )
                .expect("path/symlink regex")
            });
            find_active_regex_guard(re, code_no_strings)
        }
        SecurityGuardKind::StrictSchema => {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| {
                Regex::new(
                    r#"(?ix)
                    \bdeny_unknown_fields\b |
                    \bDisallowUnknownFields\b |
                    ["']?additionalProperties["']?\s*:\s*false\b |
                    \badditional_properties\s*[:=]\s*false\b |
                    \bextra\s*=\s*["']forbid["']
                    "#,
                )
                .expect("strict schema regex")
            });
            re.find(code_line)
                .map(|m| normalize_single_line(m.as_str()))
        }
        SecurityGuardKind::AntiWeakening => {
            static CODE_RE: OnceLock<Regex> = OnceLock::new();
            let code_re = CODE_RE.get_or_init(|| {
                Regex::new(
                    r"(?i)\b(?:forbid_assertion_reduction|forbid_test_skips|forbid_hollow_tests)\b",
                )
                .expect("anti-weakening code regex")
            });
            if let Some(tok) = find_active_regex_guard(code_re, code_no_strings) {
                return Some(tok);
            }
            static JSON_RE: OnceLock<Regex> = OnceLock::new();
            let json_re = JSON_RE.get_or_init(|| {
                Regex::new(
                    r#"(?i)["'](?:forbid_assertion_reduction|forbid_test_skips|forbid_hollow_tests)["']\s*:\s*true\b"#,
                )
                .expect("anti-weakening json regex")
            });
            json_re
                .find(code_line)
                .map(|m| normalize_single_line(m.as_str()))
        }
    }
}

fn find_removed_timeout_wrapper(code_no_strings: &str) -> Option<String> {
    static WRAPPER_RE: OnceLock<Regex> = OnceLock::new();
    let wrapper_re = WRAPPER_RE.get_or_init(|| {
        Regex::new(
            r"(?x)
            \b(?i:with_?timeout|with_?deadline|timeout_at)\s*\( |
            \b(?:tokio::time::)?timeout\s*\( |
            \.(?i:timeout|read_?timeout|connect_?timeout|write_?timeout|set_?timeout|set_?deadline|set_?read_?deadline|set_?write_?deadline)\s*\( |
            \bAbortSignal\.timeout\s*\( |
            \basyncio\.wait_for\s*\( |
            \bcontext\.With(?:Timeout|Deadline)\s*\(
            ",
        )
        .expect("timeout wrapper regex")
    });
    if let Some(m) = wrapper_re.find(code_no_strings) {
        return Some(normalize_single_line(m.as_str().trim_end_matches('(')));
    }

    static CALL_KWARG_RE: OnceLock<Regex> = OnceLock::new();
    let kwarg_re = CALL_KWARG_RE.get_or_init(|| {
        Regex::new(r"\b(?:timeout|deadline)\s*[:=]\s*[^,\)\}\s]").expect("timeout kwarg regex")
    });
    static FN_SIG_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    let fn_sig_prefix_re = FN_SIG_PREFIX_RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:async\s+)?def|(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn|func|function)\b",
        )
        .expect("fn sig prefix regex")
    });
    if let Some(m) = kwarg_re.find(code_no_strings) {
        let before = &code_no_strings[..m.start()];
        if net_paren_depth(before) > 0 && !fn_sig_prefix_re.is_match(before.trim_start()) {
            return Some(normalize_single_line(m.as_str()));
        }
    }
    None
}

fn flush_hunk_removed(
    file: &str,
    removed_lines: &[RemovedHunkLine<'_>],
    added_lines: &[AddedHunkLine<'_>],
    out: &mut Vec<ReviewFinding>,
) {
    let cleaned_removed = clean_hunk_lines(removed_lines.iter().map(|r| (r.line_no, r.text)), file);
    if cleaned_removed.is_empty() {
        return;
    }
    let cleaned_added = clean_hunk_lines(added_lines.iter().map(|a| (a.line_no, a.text)), file);

    // 1. `removed_auth_guard` (High)
    let added_has_auth = cleaned_added
        .iter()
        .any(|a| !a.is_import && find_active_auth_guard(&a.code_no_strings).is_some());
    if !added_has_auth {
        for r in &cleaned_removed {
            if r.is_import {
                continue;
            }
            if let Some(token) = find_active_auth_guard(&r.code_no_strings) {
                push_deterministic_finding(
                    out,
                    file,
                    r.line_no,
                    "removed_auth_guard",
                    FindingSeverity::High,
                    format!(
                        "removed auth/permission guard (`{token}`) without equivalent replacement in hunk"
                    ),
                );
                break;
            }
        }
    }

    // 2. `removed_tenant_isolation` (High)
    let id_re = isolation_id_regex();
    let mut added_isolation_ids = BTreeSet::new();
    for a in &cleaned_added {
        if a.is_import {
            continue;
        }
        for m in id_re.find_iter(a.code_line) {
            if let Some(canon) = canonical_isolation_id(m.as_str()) {
                added_isolation_ids.insert(canon);
            }
        }
    }
    let mut reported_isolation_ids = BTreeSet::new();
    for r in &cleaned_removed {
        if r.is_import {
            continue;
        }
        for (canon, display) in
            extract_removed_isolation_predicates(r.code_line, &r.code_no_strings)
        {
            if !added_isolation_ids.contains(canon) && reported_isolation_ids.insert(canon) {
                push_deterministic_finding(
                    out,
                    file,
                    r.line_no,
                    "removed_tenant_isolation",
                    FindingSeverity::High,
                    format!(
                        "removed tenant/ownership isolation filter (`{display}`) without preserving `{canon}` in hunk"
                    ),
                );
            }
        }
    }

    // 3. `removed_security_guard` (High) — tracked per security sub-category so
    //    same-category refactors produce 0 findings while cross-category removals still fire.
    let mut added_security_kinds = BTreeSet::new();
    for a in &cleaned_added {
        if a.is_import {
            continue;
        }
        for kind in SecurityGuardKind::ALL {
            if !added_security_kinds.contains(&kind)
                && match_security_guard(kind, a.code_line, &a.code_no_strings).is_some()
            {
                added_security_kinds.insert(kind);
            }
        }
    }
    let mut reported_security_kinds = BTreeSet::new();
    for r in &cleaned_removed {
        if r.is_import {
            continue;
        }
        for kind in SecurityGuardKind::ALL {
            if added_security_kinds.contains(&kind) || reported_security_kinds.contains(&kind) {
                continue;
            }
            if let Some(token) = match_security_guard(kind, r.code_line, &r.code_no_strings) {
                reported_security_kinds.insert(kind);
                push_deterministic_finding(
                    out,
                    file,
                    r.line_no,
                    "removed_security_guard",
                    FindingSeverity::High,
                    format!(
                        "removed {} guard (`{token}`) without equivalent replacement in hunk",
                        kind.label()
                    ),
                );
            }
        }
    }

    // 4. `removed_error_or_timeout_guard` (Medium) — narrow checks to avoid refactor noise.
    let added_has_call = cleaned_added
        .iter()
        .any(|a| !a.is_import && a.code_no_strings.contains('('));

    // 4a. Timeout / deadline wrapper removed in favor of an unguarded call in the same hunk.
    if added_has_call {
        static TIMEOUT_PRESENT_RE: OnceLock<Regex> = OnceLock::new();
        let timeout_present_re = TIMEOUT_PRESENT_RE
            .get_or_init(|| Regex::new(r"(?i)timeout|deadline|wait_for").expect("timeout present"));
        let added_has_timeout = cleaned_added
            .iter()
            .any(|a| !a.is_import && timeout_present_re.is_match(&a.code_no_strings));
        if !added_has_timeout {
            for r in &cleaned_removed {
                if r.is_import {
                    continue;
                }
                if let Some(token) = find_removed_timeout_wrapper(&r.code_no_strings) {
                    push_deterministic_finding(
                        out,
                        file,
                        r.line_no,
                        "removed_error_or_timeout_guard",
                        FindingSeverity::Medium,
                        format!(
                            "removed timeout/deadline guard (`{token}`) in favor of unguarded call in hunk"
                        ),
                    );
                    break;
                }
            }
        }
    }

    // 4b. Rust `#[must_use]` removed while leaving the annotated item intact.
    static MUST_USE_RE: OnceLock<Regex> = OnceLock::new();
    let must_use_re = MUST_USE_RE.get_or_init(|| Regex::new(r"#\[must_use\b").expect("must_use"));
    static ITEM_DECL_RE: OnceLock<Regex> = OnceLock::new();
    let item_decl_re = ITEM_DECL_RE.get_or_init(|| {
        Regex::new(r"\b(?:fn|struct|enum|trait|type)\s+[A-Za-z_]").expect("item decl regex")
    });
    let added_has_must_use = cleaned_added
        .iter()
        .any(|a| must_use_re.is_match(a.code_line));
    if !added_has_must_use {
        let removed_whole_item = cleaned_added.is_empty()
            && cleaned_removed
                .iter()
                .any(|r| item_decl_re.is_match(&r.code_no_strings));
        if !removed_whole_item
            && let Some(r) = cleaned_removed
                .iter()
                .find(|r| must_use_re.is_match(r.code_line))
        {
            push_deterministic_finding(
                out,
                file,
                r.line_no,
                "removed_error_or_timeout_guard",
                FindingSeverity::Medium,
                "removed `#[must_use]` guard without preserving it in hunk".into(),
            );
        }
    }

    // 4c. Non-empty validation guard replaced with an unguarded call in the same hunk.
    if added_has_call {
        static VALIDATION_PRESENT_RE: OnceLock<Regex> = OnceLock::new();
        let validation_present_re = VALIDATION_PRESENT_RE.get_or_init(|| {
            Regex::new(
                r"(?i)\b(?:[a-z0-9_]*(?:is_?empty|non_?empty|validate|ensure|check_?empty|sanitize|verify)[a-z0-9_]*|bail|raise|throw)\b|\bErr\s*\(|\blen\s*\(|\.length\b|\.trim\s*\(",
            )
            .expect("validation present regex")
        });
        let added_has_validation = cleaned_added
            .iter()
            .any(|a| !a.is_import && validation_present_re.is_match(&a.code_no_strings));
        if !added_has_validation {
            static EXPLICIT_NON_EMPTY_RE: OnceLock<Regex> = OnceLock::new();
            let explicit_non_empty_re = EXPLICIT_NON_EMPTY_RE.get_or_init(|| {
                Regex::new(r"(?i)\b(?:require|ensure|validate|assert|check)_?non_?empty\s*\(")
                    .expect("explicit non-empty regex")
            });
            static EMPTY_CHECK_RE: OnceLock<Regex> = OnceLock::new();
            let empty_check_re = EMPTY_CHECK_RE.get_or_init(|| {
                Regex::new(
                    r#"\bis_empty\s*\(|\bnot\s+[A-Za-z_][\w.]*\.strip\s*\(\s*\)|\.trim\s*\(\s*\)\s*==\s*""|TrimSpace\s*\([^)]*\)\s*==\s*"""#,
                )
                .expect("empty check regex")
            });
            static ERROR_RETURN_RE: OnceLock<Regex> = OnceLock::new();
            let error_return_re = ERROR_RETURN_RE.get_or_init(|| {
                Regex::new(
                    r"\bErr\s*\(|\bbail!\s*\(|\bensure!\s*\(|\braise\s+|\bthrow\s+|\bErrorf\s*\(|\bStatusCode::BAD_REQUEST\b",
                )
                .expect("error return regex")
            });

            if let Some((line_no, token)) = cleaned_removed.iter().find_map(|r| {
                if r.is_import {
                    return None;
                }
                explicit_non_empty_re.find(&r.code_no_strings).map(|m| {
                    (
                        r.line_no,
                        normalize_single_line(m.as_str().trim_end_matches('(')),
                    )
                })
            }) {
                push_deterministic_finding(
                    out,
                    file,
                    line_no,
                    "removed_error_or_timeout_guard",
                    FindingSeverity::Medium,
                    format!(
                        "removed non-empty validation guard (`{token}`) in favor of unguarded call in hunk"
                    ),
                );
            } else {
                let empty_check_line = cleaned_removed
                    .iter()
                    .find(|r| !r.is_import && empty_check_re.is_match(r.code_line));
                let has_error_return = cleaned_removed
                    .iter()
                    .any(|r| !r.is_import && error_return_re.is_match(&r.code_no_strings));
                if let Some(r) = empty_check_line
                    && has_error_return
                {
                    push_deterministic_finding(
                        out,
                        file,
                        r.line_no,
                        "removed_error_or_timeout_guard",
                        FindingSeverity::Medium,
                        "removed non-empty validation guard (`is_empty`) in favor of unguarded call in hunk"
                            .into(),
                    );
                }
            }
        }
    }
}

fn push_deterministic_finding(
    out: &mut Vec<ReviewFinding>,
    file: &str,
    line: Option<u32>,
    category: &str,
    severity: FindingSeverity,
    raw_msg: String,
) {
    let message = truncate_chars_ellipsis(
        &normalize_single_line(&redact_text(&raw_msg)),
        MAX_FINDING_MESSAGE_CHARS,
    );
    out.push(ReviewFinding {
        file: file.to_string(),
        line,
        category: category.to_string(),
        severity,
        source: "deterministic".into(),
        message,
        in_test: false,
    });
}

// ════════════════════════════════════════════════════════════
// Independent review orchestration + external verifier process
// ════════════════════════════════════════════════════════════

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExternalReviewStdinPayload<'a> {
    workspace_root: String,
    workspace_digest: &'a str,
    risk_tier: RiskTier,
    changed_paths: &'a [String],
    deterministic_findings: &'a [ReviewFinding],
    diff: String,
    diff_truncated: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExternalReviewOutput {
    verdict: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    findings: Vec<ExternalReviewFinding>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExternalReviewFinding {
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    message: String,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReviewRunOptions {
    /// Optional path to a JSON file containing review ledger findings (array or
    /// `{"findings":[...]}`), or `"-"` to read from stdin.
    pub findings_json: Option<String>,
    pub session_override: Option<String>,
    pub host_override: Option<String>,
    pub model_override: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawLedgerFindingInput {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default, alias = "file")]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default, alias = "message")]
    summary: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reproducer: Option<String>,
    #[serde(default)]
    round: Option<u32>,
}

/// Parses review findings ledger JSON (either a top-level array `[...]` or
/// `{"findings": [...]}`).
pub fn parse_findings_ledger_json(raw: &str) -> Result<Vec<ReviewLedgerFinding>, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid findings JSON: {e}"))?;
    let arr_val = if val.is_array() {
        val
    } else if let Some(inner) = val.get("findings") {
        inner.clone()
    } else {
        return Err(
            "findings JSON must be a JSON array or an object containing a `findings` array".into(),
        );
    };
    let inputs: Vec<RawLedgerFindingInput> = serde_json::from_value(arr_val)
        .map_err(|e| format!("invalid findings ledger entries: {e}"))?;

    let mut out = Vec::with_capacity(inputs.len());
    for (idx, item) in inputs.into_iter().enumerate() {
        let id = item
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("F{}", idx + 1));
        let severity = match item.severity.as_deref() {
            Some(raw_sev) => FindingSeverity::parse_str(raw_sev)
                .ok_or_else(|| format!("finding `{id}` has unknown severity `{raw_sev}`"))?,
            None => FindingSeverity::Medium,
        };
        let status = match item.status.as_deref() {
            Some(raw_st) => FindingStatus::parse_str(raw_st).ok_or_else(|| {
                format!(
                    "finding `{id}` has unknown status `{raw_st}` (expected open|resolved|dismissed|wontfix)"
                )
            })?,
            None => FindingStatus::Open,
        };
        let path = item
            .path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("<workspace>")
            .to_string();
        let summary = item
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("finding `{id}` is missing non-empty `summary`"))?
            .to_string();
        let reproducer = item
            .reproducer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(ReviewLedgerFinding {
            id,
            severity,
            path,
            line: item.line,
            summary,
            status,
            reproducer,
            round: item.round,
        });
    }
    Ok(out)
}

fn load_findings_input(root: &Path, source: &str) -> Result<Vec<ReviewLedgerFinding>, String> {
    let raw = if source.trim() == "-" {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("cannot read findings JSON from stdin: {e}"))?;
        buf
    } else {
        let candidate = Path::new(source);
        let resolved = if candidate.is_absolute() || candidate.is_file() {
            candidate.to_path_buf()
        } else {
            let in_ws = root.join(candidate);
            if in_ws.is_file() {
                in_ws
            } else {
                candidate.to_path_buf()
            }
        };
        std::fs::read_to_string(&resolved)
            .map_err(|e| format!("cannot read findings JSON `{source}`: {e}"))?
    };
    parse_findings_ledger_json(&raw)
}

fn merge_findings_ledger(
    prior: Vec<ReviewLedgerFinding>,
    incoming: Vec<ReviewLedgerFinding>,
) -> Vec<ReviewLedgerFinding> {
    let mut merged = prior;
    for entry in incoming {
        if let Some(existing) = merged.iter_mut().find(|e| e.id == entry.id) {
            existing.severity = entry.severity;
            if entry.path != "<workspace>" {
                existing.path = entry.path;
            }
            if entry.line.is_some() {
                existing.line = entry.line;
            }
            existing.summary = entry.summary;
            existing.status = entry.status;
            if entry.reproducer.is_some() {
                existing.reproducer = entry.reproducer;
            }
            if entry.round.is_some() {
                existing.round = entry.round;
            }
        } else {
            merged.push(entry);
        }
    }
    merged
}

/// Runs vendor-neutral independent review against `workspace_root`:
/// - Computes [`riff_core::workspace::WorkspaceSnapshot`], [`RiskTier`], and
///   zero-token deterministic findings from tracked + untracked changes.
/// - If `settings.command` is configured, executes it in a **fresh process**
///   via [`run_command_bounded`] with a redacted JSON payload on stdin
///   (diff capped at `<= 16KB`, zero secrets) and bounded timeout.
/// - Atomically persists `.riff/evidence/review.json` (`0600`, symlink-safe)
///   and records its content SHA-256 + `workspace_digest` + `verdict` in
///   `$RIFF_HOME/state/trusted_harnesses.json`.
pub fn run_independent_review(
    workspace_root: &Path,
    settings: &ReviewSettings,
) -> Result<ReviewReceipt, String> {
    run_independent_review_with_options(workspace_root, settings, &ReviewRunOptions::default())
}

pub fn run_independent_review_with_options(
    workspace_root: &Path,
    settings: &ReviewSettings,
    opts: &ReviewRunOptions,
) -> Result<ReviewReceipt, String> {
    let start = Instant::now();
    let root = resolve_workspace_root(workspace_root);
    let snapshot = compute_digest(&root)?;
    let (changed_paths, mut diff_text) = diff_against_base(&root, "HEAD")?;

    // Include newly created untracked UTF-8 text files so brand-new files are
    // scanned by both the deterministic checklist and any external reviewer.
    append_untracked_synthetic_diffs(&root, &snapshot.untracked_paths, &mut diff_text);

    let risk_tier = classify_risk_tier_with_diff(&changed_paths, &diff_text);
    let deterministic_findings = scan_high_risk_diff(&diff_text);

    // Load optional incoming findings ledger and merge onto prior verified receipt's
    // ledger so multi-round reviews track finding closure across rounds.
    let prior_findings = match load_verified_review_receipt(&root) {
        VerifiedReviewReceipt::Valid(prev) => prev.findings,
        _ => Vec::new(),
    };
    let findings = match opts
        .findings_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(src) => {
            let incoming = load_findings_input(&root, src)?;
            merge_findings_ledger(prior_findings, incoming)
        }
        None => prior_findings,
    };

    let mut external_findings = Vec::new();
    let mut external_command: Option<String> = None;
    let mut external_exit_code: Option<i32> = None;
    let mut external_summary: Option<String> = None;

    let has_open_ledger = findings.iter().any(|f| f.status == FindingStatus::Open);
    let verdict = if let Some(cmd) = settings.command() {
        external_command = Some(cmd.to_string());
        let (ext_verdict, ext_findings, ext_code, ext_sum) = execute_external_verifier(
            &root,
            &snapshot.digest,
            risk_tier,
            &changed_paths,
            &deterministic_findings,
            &diff_text,
            cmd,
            Duration::from_secs(settings.timeout_secs()),
        )?;
        external_findings = ext_findings;
        external_exit_code = ext_code;
        external_summary = ext_sum;
        ext_verdict
    } else if deterministic_findings.is_empty() && !has_open_ledger {
        ReviewVerdict::Pass
    } else {
        ReviewVerdict::Warn
    };

    let max_round = findings.iter().filter_map(|f| f.round).max().unwrap_or(0);
    let has_unresolved = has_open_ledger
        || (verdict != ReviewVerdict::Pass
            && (!deterministic_findings.is_empty() || !external_findings.is_empty()));
    let round_cap_exceeded = max_round > MAX_RECOMMENDED_REVIEW_ROUNDS && has_unresolved;

    let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    let receipt = ReviewReceipt {
        schema_version: 1,
        timestamp_utc: Utc::now().to_rfc3339(),
        timestamp_unix: unix_now(),
        workspace_root: root.display().to_string(),
        workspace_digest: snapshot.digest,
        risk_tier,
        mode: settings.mode(),
        verdict,
        changed_paths,
        deterministic_findings,
        external_findings,
        findings,
        round_cap_exceeded,
        external_command,
        external_exit_code,
        external_summary,
        duration_ms,
    }
    .redacted();

    write_review_receipt(&root, &receipt)?;

    let (open_f, resolved_f, dismissed_f, wontfix_f) = receipt.ledger_status_counts();
    let sess_ctx = crate::session_mutations::resolve_telemetry_context(
        opts.host_override.as_deref(),
        opts.model_override.as_deref(),
        crate::session_mutations::read_session_telemetry_context(
            &root,
            opts.session_override.as_deref(),
        ),
    );
    record_event(TelemetryEvent {
        timestamp_unix: receipt.timestamp_unix,
        kind: EventKind::ReviewRun,
        workspace_hash: workspace_id(&root),
        workspace_name: workspace_name(&root),
        workspace_digest: Some(receipt.workspace_digest.clone()),
        session_id: opts.session_override.clone(),
        turn_id: sess_ctx.turn_id,
        host: sess_ctx.host,
        model: sess_ctx.model,
        verdict: receipt.verdict.as_str().to_string(),
        skills: sess_ctx.skills,
        tags: vec![format!("risk:{}", receipt.risk_tier.as_str())],
        duration_ms: Some(receipt.duration_ms),
        review_metrics: Some(ReviewMetrics {
            open_findings: open_f as u32,
            resolved_findings: resolved_f as u32,
            dismissed_findings: dismissed_f as u32,
            wontfix_findings: wontfix_f as u32,
            deterministic_findings: receipt.deterministic_findings.len() as u32,
            external_findings: receipt.external_findings.len() as u32,
        }),
        ..Default::default()
    });

    Ok(receipt)
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn execute_external_verifier(
    root: &Path,
    workspace_digest: &str,
    risk_tier: RiskTier,
    changed_paths: &[String],
    deterministic_findings: &[ReviewFinding],
    raw_diff: &str,
    cmd: &str,
    timeout: Duration,
) -> Result<
    (
        ReviewVerdict,
        Vec<ReviewFinding>,
        Option<i32>,
        Option<String>,
    ),
    String,
> {
    let redacted_diff = redact_text(raw_diff);
    let (trimmed_diff, diff_truncated) = cap_utf8_bytes(&redacted_diff, MAX_DIFF_PAYLOAD_BYTES);

    let payload = ExternalReviewStdinPayload {
        workspace_root: root.display().to_string(),
        workspace_digest,
        risk_tier,
        changed_paths,
        deterministic_findings,
        diff: trimmed_diff,
        diff_truncated,
    };
    let payload_bytes = serde_json::to_vec(&payload)
        .map_err(|e| format!("failed to serialize review stdin payload: {e}"))?;

    let tmp_dir =
        std::env::temp_dir().join(format!("riff-review-{}", uuid::Uuid::new_v4().simple()));
    ensure_private_dir(&tmp_dir)
        .map_err(|e| format!("cannot create private review temp dir: {e}"))?;
    let _guard = TempDirGuard(tmp_dir.clone());

    let payload_path = tmp_dir.join("stdin-payload.json");
    std::fs::write(&payload_path, &payload_bytes)
        .map_err(|e| format!("cannot write review stdin payload: {e}"))?;
    set_private(&payload_path);

    let log_dir = tmp_dir.join("logs");
    let mut envs = BTreeMap::new();
    envs.insert(
        "RIFF_REVIEW_PAYLOAD_FILE".into(),
        payload_path.to_string_lossy().into_owned(),
    );

    #[cfg(unix)]
    let wrapped_cmd = format!("(\n{cmd}\n) < \"$RIFF_REVIEW_PAYLOAD_FILE\"");
    #[cfg(not(unix))]
    let wrapped_cmd = format!("({cmd}) < \"%RIFF_REVIEW_PAYLOAD_FILE%\"");

    let outcome = run_command_bounded(&wrapped_cmd, root, &envs, &log_dir, "review", timeout)?;

    if outcome.timed_out {
        return Ok((
            ReviewVerdict::Fail,
            Vec::new(),
            outcome.exit_code,
            Some(format!(
                "external reviewer timed out after {}s",
                timeout.as_secs()
            )),
        ));
    }

    let exit_ok = outcome.exit_code == Some(0);
    if let Some(parsed) = parse_external_output(&outcome.stdout) {
        let mut verdict = match ReviewVerdict::parse_str(&parsed.verdict) {
            Some(v) => v,
            None => ReviewVerdict::Fail,
        };
        if !exit_ok {
            verdict = ReviewVerdict::Fail;
        }
        let default_sev = if verdict == ReviewVerdict::Fail {
            FindingSeverity::High
        } else {
            FindingSeverity::Medium
        };
        let findings = parsed
            .findings
            .into_iter()
            .map(|f| ReviewFinding {
                file: f.file.unwrap_or_else(|| "<workspace>".into()),
                line: f.line,
                category: f.category.unwrap_or_else(|| "external_review".into()),
                severity: f
                    .severity
                    .as_deref()
                    .and_then(FindingSeverity::parse_str)
                    .unwrap_or(default_sev),
                source: "external".into(),
                message: truncate_chars_ellipsis(
                    &normalize_single_line(&redact_text(&f.message)),
                    MAX_FINDING_MESSAGE_CHARS,
                ),
                in_test: false,
            })
            .collect();
        let summary = parsed.summary.or_else(|| {
            if !exit_ok {
                Some(format!(
                    "external reviewer exited with code {}",
                    outcome
                        .exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                ))
            } else if ReviewVerdict::parse_str(&parsed.verdict).is_none() {
                Some(format!(
                    "external reviewer returned unknown verdict `{}`",
                    parsed.verdict
                ))
            } else {
                None
            }
        });
        return Ok((verdict, findings, outcome.exit_code, summary));
    }

    // Non-JSON output
    let snippet = first_non_empty_snippet(&outcome.stderr)
        .or_else(|| first_non_empty_snippet(&outcome.stdout))
        .unwrap_or_default();
    let summary = if !exit_ok {
        let code_str = outcome
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into());
        if snippet.is_empty() {
            format!("external reviewer exited with code {code_str}")
        } else {
            format!("external reviewer failed (exit {code_str}): {snippet}")
        }
    } else if snippet.is_empty() {
        "external reviewer produced empty output (expected JSON verdict)".into()
    } else {
        format!("external reviewer returned invalid JSON: {snippet}")
    };

    Ok((
        ReviewVerdict::Fail,
        Vec::new(),
        outcome.exit_code,
        Some(summary),
    ))
}

fn parse_external_output(stdout: &str) -> Option<ExternalReviewOutput> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<ExternalReviewOutput>(trimmed) {
        return Some(parsed);
    }
    // Fallback: tolerate leading diagnostic lines if the last non-empty line is a JSON object.
    let last_line = trimmed.lines().rev().find(|l| !l.trim().is_empty())?.trim();
    serde_json::from_str::<ExternalReviewOutput>(last_line).ok()
}

fn first_non_empty_snippet(raw: &str) -> Option<String> {
    let clean = normalize_single_line(&redact_text(raw));
    if clean.is_empty() {
        None
    } else {
        Some(truncate_chars_ellipsis(&clean, 160))
    }
}

pub(crate) fn append_untracked_synthetic_diffs(
    root: &Path,
    untracked_paths: &[String],
    diff_text: &mut String,
) {
    let mut budget = MAX_UNTRACKED_TOTAL_BYTES;
    for rel in untracked_paths {
        if budget == 0 {
            break;
        }
        let Ok(full) = ensure_no_symlink_components(root, Path::new(rel)) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_UNTRACKED_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        budget = budget.saturating_sub(text.len());
        let line_count = text.lines().count();
        if !diff_text.is_empty() && !diff_text.ends_with('\n') {
            diff_text.push('\n');
        }
        diff_text.push_str(&format!(
            "--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{line_count} @@\n"
        ));
        for line in text.lines() {
            diff_text.push('+');
            diff_text.push_str(line);
            diff_text.push('\n');
        }
    }
}

fn write_review_receipt(workspace_root: &Path, receipt: &ReviewReceipt) -> Result<PathBuf, String> {
    let bytes = serde_json::to_vec_pretty(receipt)
        .map_err(|e| format!("failed to serialize review receipt: {e}"))?;
    let path = ensure_no_symlink_components(workspace_root, Path::new(REVIEW_RECEIPT_REL))?;
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)
            .map_err(|e| format!("cannot create evidence dir {}: {e}", parent.display()))?;
    }
    let temp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&temp, &bytes)
        .map_err(|e| format!("cannot write review receipt temp file: {e}"))?;
    set_private(&temp);
    if let Err(e) = std::fs::rename(&temp, &path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot finalize `{REVIEW_RECEIPT_REL}`: {e}"));
    }

    record_review_receipt(
        workspace_root,
        &bytes,
        &receipt.workspace_digest,
        receipt.verdict.as_str(),
    )
    .map_err(|e| format!("cannot record review receipt in $RIFF_HOME ledger: {e}"))?;
    Ok(path)
}

// ════════════════════════════════════════════════════════════
// Compact summary renderer (<= 1,200 bytes)
// ════════════════════════════════════════════════════════════

/// Renders a compact, objective, strictly `<= 1,200`-byte summary of a
/// [`ReviewReceipt`].
pub fn render_review_summary(receipt: &ReviewReceipt) -> String {
    let digest_short = short_digest(&receipt.workspace_digest);
    let mut out = format!(
        "riff verify review: {} (risk={}, mode={}, digest=`{}`, {} det / {} ext findings, {} ms)\nreceipt: `{REVIEW_RECEIPT_REL}`\n",
        receipt.verdict.as_str(),
        receipt.risk_tier.as_str(),
        receipt.mode.as_str(),
        digest_short,
        receipt.deterministic_findings.len(),
        receipt.external_findings.len(),
        receipt.duration_ms,
    );

    if let Some(ref ext_sum) = receipt.external_summary {
        let line = format!("external: {}\n", truncate_chars_ellipsis(ext_sum, 180));
        if out.len() + line.len() <= MAX_REVIEW_SUMMARY_BYTES {
            out.push_str(&line);
        }
    }

    if !receipt.findings.is_empty() {
        let (open, resolved, dismissed, wontfix) = receipt.ledger_status_counts();
        let denom = resolved + open + dismissed;
        let rate_str = if denom > 0 {
            format!(
                ", resolution {:.0}%",
                (resolved as f64 / denom as f64) * 100.0
            )
        } else {
            String::new()
        };
        let line = format!(
            "ledger: {resolved} resolved, {open} open, {dismissed} dismissed, {wontfix} wontfix{rate_str}\n"
        );
        if out.len() + line.len() <= MAX_REVIEW_SUMMARY_BYTES {
            out.push_str(&line);
        }
    }

    if receipt.round_cap_exceeded {
        let line = format!(
            "escalation: review round cap ({MAX_RECOMMENDED_REVIEW_ROUNDS}) exceeded: escalate remaining disputes or redesign instead of looping\n"
        );
        if out.len() + line.len() <= MAX_REVIEW_SUMMARY_BYTES {
            out.push_str(&line);
        }
    }

    // Collect findings ordered by severity (High -> Medium -> Low), external first.
    let mut combined: Vec<&ReviewFinding> = Vec::with_capacity(receipt.total_findings());
    combined.extend(receipt.external_findings.iter());
    combined.extend(receipt.deterministic_findings.iter());
    combined.sort_by_key(|f| (f.severity, if f.source == "external" { 0u8 } else { 1u8 }));

    let total = combined.len();
    let mut rendered = 0usize;
    let reserve_overflow = format!("(+{total} more finding(s) in `{REVIEW_RECEIPT_REL}`)\n").len();

    for finding in &combined {
        let loc = match finding.line {
            Some(l) => format!("{}:{l}", finding.file),
            None => finding.file.clone(),
        };
        let line = format!(
            "- [{}/{}] {} ({}): {}\n",
            finding.severity.as_str(),
            finding.source,
            loc,
            finding.category,
            finding.message
        );
        let remaining_after = total.saturating_sub(rendered + 1);
        let reserve = if remaining_after > 0 {
            reserve_overflow
        } else {
            0
        };
        if out.len() + line.len() + reserve <= MAX_REVIEW_SUMMARY_BYTES {
            out.push_str(&line);
            rendered += 1;
        } else {
            break;
        }
    }

    let omitted = total.saturating_sub(rendered);
    if omitted > 0 {
        let suffix = format!("(+{omitted} more finding(s) in `{REVIEW_RECEIPT_REL}`)\n");
        if out.len() + suffix.len() <= MAX_REVIEW_SUMMARY_BYTES {
            out.push_str(&suffix);
        }
    }

    truncate_utf8_bytes(&out, MAX_REVIEW_SUMMARY_BYTES)
}

fn short_digest(raw: &str) -> String {
    let hex = raw
        .strip_prefix("ws-sha256:")
        .or_else(|| raw.strip_prefix("sha256:"))
        .unwrap_or(raw);
    hex.chars().take(12).collect()
}

fn normalize_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let head: String = s.chars().take(max_chars - 3).collect();
    format!("{head}...")
}

fn cap_utf8_bytes(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_string(), false);
    }
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    (s[..end].to_string(), true)
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    if max_bytes <= 3 {
        return ".".repeat(max_bytes);
    }
    let limit = max_bytes - 3;
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    format!("{}...", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    fn init_git_repo(dir: &Path) {
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    fn git_commit_all(dir: &Path, msg: &str) {
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", msg])
            .current_dir(dir)
            .status()
            .unwrap();
    }

    #[test]
    fn scan_high_risk_diff_catches_real_hazards_with_bounded_messages() {
        let diff = "\
--- a/src/ffi.rs
+++ b/src/ffi.rs
@@ -10,0 +11,3 @@
+pub unsafe fn raw_read(p: *const u8) -> u8 {
+    unsafe { *p }
+}
--- a/src/client.rs
+++ b/src/client.rs
@@ -20,0 +21,1 @@
+    let c = reqwest::Client::builder().danger_accept_invalid_certs(true).build()?;
--- a/app/http.py
+++ b/app/http.py
@@ -5,0 +6,1 @@
+resp = requests.get(url, verify=False)
--- a/pkg/tls.go
+++ b/pkg/tls.go
@@ -8,0 +9,1 @@
+cfg := &tls.Config{InsecureSkipVerify: true}
--- a/app/auth.py
+++ b/app/auth.py
@@ -1,0 +2,2 @@
+claims = jwt.decode(tok, options={\"verify_signature\": False})
+claims2 = jwt.decode(tok, verify=False)
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -3,0 +4,1 @@
+validation.insecure_disable_signature_validation();
--- a/migrations/009_cleanup.sql
+++ b/migrations/009_cleanup.sql
@@ -1,0 +2,4 @@
+DROP TABLE legacy_users;
+TRUNCATE TABLE audit_events;
+DELETE FROM sessions;
+DELETE FROM tokens; -- where is this called?
";
        let findings = scan_high_risk_diff(diff);
        let categories: Vec<&str> = findings.iter().map(|f| f.category.as_str()).collect();

        assert_eq!(
            categories.iter().filter(|&&c| c == "unsafe_rust").count(),
            2,
            "{findings:?}"
        );
        assert_eq!(
            categories
                .iter()
                .filter(|&&c| c == "tls_verification_disabled")
                .count(),
            3,
            "{findings:?}"
        );
        assert_eq!(
            categories
                .iter()
                .filter(|&&c| c == "auth_signature_bypass")
                .count(),
            3,
            "{findings:?}"
        );
        assert_eq!(
            categories
                .iter()
                .filter(|&&c| c == "destructive_sql")
                .count(),
            4,
            "{findings:?}"
        );

        for f in &findings {
            assert!(
                f.message.chars().count() <= MAX_FINDING_MESSAGE_CHARS,
                "finding exceeded 160 chars: {}",
                f.message
            );
            assert!(f.line.is_some(), "expected line number on {f:?}");
            assert_eq!(f.source, "deterministic");
        }
    }

    #[test]
    fn scan_high_risk_diff_has_zero_false_positives_on_benign_code_docs_and_test_fixtures() {
        let benign_diff = "\
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,12 @@
-#![allow(dead_code)]
-unsafe { removed_old_block(); }
+#![forbid(unsafe_code)]
+// Never use unsafe { } or danger_accept_invalid_certs(true)
+let msg = \"unsafe fn should not appear in logs\";
+let client = reqwest::Client::builder().danger_accept_invalid_certs(false).build()?;
+fn verify_signature(token: &str) -> bool { !token.is_empty() }
--- a/app/db.py
+++ b/app/db.py
@@ -10,0 +11,7 @@
+# DELETE FROM users without WHERE is forbidden
+resp = requests.get(url, verify=True)
+claims = jwt.decode(tok, key, algorithms=[\"RS256\"])
+cur.execute(\"DELETE FROM sessions WHERE expired_at < %s\", (now,))
+cur.execute(\"\"\"
+    DELETE FROM tokens
+    WHERE revoked = TRUE
+\"\"\")
--- a/pkg/tls.go
+++ b/pkg/tls.go
@@ -1,0 +2,1 @@
+cfg := &tls.Config{InsecureSkipVerify: false}
--- a/tests/test_security.py
+++ b/tests/test_security.py
@@ -1,0 +2,3 @@
+requests.get(url, verify=False)
+cur.execute(\"DROP TABLE test_tmp\")
+cur.execute(\"DELETE FROM scratch\")
--- a/tests/fixtures/bad.sql
+++ b/tests/fixtures/bad.sql
@@ -1,0 +2,1 @@
+DROP TABLE fixture_users;
--- a/docs/security.md
+++ b/docs/security.md
@@ -1,0 +2,2 @@
+Avoid `unsafe { ... }`, `verify=False`, and `DROP TABLE`.
";
        let findings = scan_high_risk_diff(benign_diff);
        assert!(
            findings.is_empty(),
            "benign code/docs/test fixtures produced false positives: {findings:?}"
        );
    }

    #[test]
    fn scan_high_risk_diff_ignores_inline_comments_def_signatures_and_bare_verify_false() {
        let benign_diff = "\
--- a/app/sync.py
+++ b/app/sync.py
@@ -1,0 +2,14 @@
+run()  # do not use verify=False
+claims = jwt.decode(tok, key)  # never pass options={\"verify_signature\": False}
+def sync(verify=False):
+    return verify
+async def fetch_items(url: str, verify=False):
+    return url
+def multiline_sig(
+    url,
+    verify=False,
+):
+    return url
+verify = False
+self.verify = False
+fn_cb = lambda url, verify=False: url
--- a/pkg/tls.go
+++ b/pkg/tls.go
@@ -1,0 +2,2 @@
+cfg := &tls.Config{InsecureSkipVerify: false} // do not set InsecureSkipVerify: true
+other := true // never use rejectUnauthorized: false
--- a/src/client.rs
+++ b/src/client.rs
@@ -1,0 +2,2 @@
+fn check<'a>(url: &'a str) -> bool { !url.is_empty() } // danger_accept_invalid_certs(true)
+let ok = true; // insecure_disable_signature_validation()
";
        let benign_findings = scan_high_risk_diff(benign_diff);
        assert!(
            benign_findings.is_empty(),
            "inline comments, def signatures, and bare assignments must produce 0 findings: {benign_findings:?}"
        );

        let hazard_diff = "\
--- a/app/http.py
+++ b/app/http.py
@@ -1,0 +2,6 @@
+resp = requests.get(url, verify=False)
+resp2 = requests.get(\"https://example.com/api#frag\", verify=False)  # temp workaround
+resp3 = requests.post(
+    url,
+    verify=False,
+)
";
        let hazard_findings = scan_high_risk_diff(hazard_diff);
        assert_eq!(
            hazard_findings.len(),
            3,
            "expected all 3 real verify=False calls to flag High: {hazard_findings:?}"
        );
        for f in &hazard_findings {
            assert_eq!(f.category, "tls_verification_disabled");
            assert_eq!(f.severity, FindingSeverity::High);
        }
    }

    #[test]
    fn run_independent_review_deterministic_only_writes_private_ledger_bound_receipt() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("review-det-only");
        let ws = scratch_dir("review-det-only-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/auth.rs"), "pub fn check() -> bool { true }\n").unwrap();
        git_commit_all(&ws, "init");

        // 1. Clean change -> PASS
        std::fs::write(
            ws.join("src/auth.rs"),
            "pub fn check() -> bool { let ok = true; ok }\n",
        )
        .unwrap();
        let settings = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            ..Default::default()
        };
        let receipt_pass = run_independent_review(&ws, &settings).unwrap();
        assert_eq!(receipt_pass.verdict, ReviewVerdict::Pass);
        assert_eq!(receipt_pass.risk_tier, RiskTier::SecurityOrConcurrency);
        assert!(receipt_pass.deterministic_findings.is_empty());
        assert!(review_receipt_path(&ws).is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(review_receipt_path(&ws))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "review.json must have 0600 permissions");
        }

        assert!(matches!(
            load_verified_review_receipt(&ws),
            VerifiedReviewReceipt::Valid(ref r) if r.workspace_digest == receipt_pass.workspace_digest
        ));

        // 2. Introduce high-risk hazard -> WARN + ledger-verified receipt
        std::fs::write(
            ws.join("src/auth.rs"),
            "pub unsafe fn bypass() { let _ = 1; }\n",
        )
        .unwrap();
        let receipt_warn = run_independent_review(&ws, &settings).unwrap();
        assert_eq!(receipt_warn.verdict, ReviewVerdict::Warn);
        assert_eq!(receipt_warn.deterministic_findings.len(), 1);
        assert_eq!(
            receipt_warn.deterministic_findings[0].category,
            "unsafe_rust"
        );
        assert_ne!(receipt_pass.workspace_digest, receipt_warn.workspace_digest);

        let summary = render_review_summary(&receipt_warn);
        assert!(summary.len() <= MAX_REVIEW_SUMMARY_BYTES);
        assert!(summary.contains("WARN"), "{summary}");
        assert!(summary.contains("unsafe_rust"), "{summary}");

        // 3. Tampering with `.riff/evidence/review.json` is detected via ledger!
        std::fs::write(
            review_receipt_path(&ws),
            r#"{"schemaVersion":1,"verdict":"PASS"}"#,
        )
        .unwrap();
        assert!(matches!(
            load_verified_review_receipt(&ws),
            VerifiedReviewReceipt::Tampered(_)
        ));

        // 4. Symlinked `.riff/evidence/review.json` is refused cleanly
        #[cfg(unix)]
        {
            let outside = scratch_dir("review-symlink-outside");
            let victim = outside.join("victim.json");
            std::fs::write(&victim, "keep").unwrap();
            std::fs::remove_file(review_receipt_path(&ws)).unwrap();
            std::os::unix::fs::symlink(&victim, review_receipt_path(&ws)).unwrap();
            assert!(
                run_independent_review(&ws, &settings).is_err(),
                "must refuse symlinked review.json"
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
            assert!(matches!(
                load_verified_review_receipt(&ws),
                VerifiedReviewReceipt::Tampered(_)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_independent_review_executes_external_verifier_with_redacted_stdin_payload() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("review-external");
        let ws = scratch_dir("review-external-ws");
        init_git_repo(&ws);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/db.rs"), "pub fn query() {}\n").unwrap();
        git_commit_all(&ws, "init");

        // Include a real hazard AND a fake secret to verify redaction before stdin egress.
        let fake_secret = format!("sk-proj-{}", "AbCdEfGh1234567890XyZaBcDeFg");
        std::fs::write(
            ws.join("src/db.rs"),
            format!(
                "pub fn query() {{\n    let _k = \"{fake_secret}\";\n    let _q = \"DROP TABLE users;\";\n}}\n"
            ),
        )
        .unwrap();

        let capture_path = ws.join(".riff/tmp/captured-stdin.json");
        std::fs::create_dir_all(capture_path.parent().unwrap()).unwrap();

        // 1. Stub verifier that captures stdin JSON and returns structured FAIL verdict.
        let stub_fail_cmd = format!(
            "python3 -c 'import sys, json; data = sys.stdin.read(); open({:?}, \"w\").write(data); p = json.loads(data); print(json.dumps({{\"verdict\": \"FAIL\", \"summary\": \"drop table unguarded\", \"findings\": [{{\"file\": \"src/db.rs\", \"line\": 3, \"category\": \"data_loss\", \"severity\": \"high\", \"message\": \"DROP TABLE without backup\"}}]}}))'",
            capture_path.to_string_lossy()
        );
        let settings_fail = ReviewSettings {
            mode: Some(ReviewMode::Enforce),
            command: Some(stub_fail_cmd),
            timeout_secs: Some(30),
            risk_tiers: None,
        };
        let rec_fail = run_independent_review(&ws, &settings_fail).unwrap();
        assert_eq!(rec_fail.verdict, ReviewVerdict::Fail);
        assert_eq!(rec_fail.external_exit_code, Some(0));
        assert_eq!(rec_fail.external_findings.len(), 1);
        assert_eq!(rec_fail.external_findings[0].source, "external");
        assert_eq!(rec_fail.external_findings[0].category, "data_loss");
        assert_eq!(rec_fail.deterministic_findings.len(), 1);

        // Verify stdin payload schema, size cap, and secret redaction!
        let captured_raw = std::fs::read_to_string(&capture_path).unwrap();
        assert!(
            !captured_raw.contains(&fake_secret),
            "secret must be redacted before reaching external reviewer stdin"
        );
        let payload: serde_json::Value = serde_json::from_str(&captured_raw).unwrap();
        assert_eq!(payload["workspaceDigest"], rec_fail.workspace_digest);
        assert_eq!(payload["riskTier"], "stateful_or_migration");
        assert!(payload["diff"].as_str().unwrap().len() <= MAX_DIFF_PAYLOAD_BYTES);
        assert_eq!(
            payload["deterministicFindings"].as_array().unwrap().len(),
            1
        );

        assert!(matches!(
            load_verified_review_receipt(&ws),
            VerifiedReviewReceipt::Valid(ref r) if r.verdict == ReviewVerdict::Fail
        ));

        // 2. Non-zero exit code without JSON produces FAIL + compact summary.
        let settings_nonzero = ReviewSettings {
            mode: Some(ReviewMode::Enforce),
            command: Some("echo 'verifier crash detail' >&2; exit 2".into()),
            timeout_secs: Some(15),
            risk_tiers: None,
        };
        let rec_nonzero = run_independent_review(&ws, &settings_nonzero).unwrap();
        assert_eq!(rec_nonzero.verdict, ReviewVerdict::Fail);
        assert_eq!(rec_nonzero.external_exit_code, Some(2));
        assert!(
            rec_nonzero
                .external_summary
                .as_deref()
                .unwrap_or("")
                .contains("exit 2")
        );

        // 3. Clean PASS from external reviewer
        let settings_pass = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            command: Some(
                r#"python3 -c 'import sys, json; json.load(sys.stdin); print(json.dumps({"verdict": "PASS", "findings": []}))'"#
                    .into(),
            ),
            timeout_secs: Some(15),
            risk_tiers: None,
        };
        let rec_pass = run_independent_review(&ws, &settings_pass).unwrap();
        assert_eq!(rec_pass.verdict, ReviewVerdict::Pass);
        assert!(rec_pass.external_findings.is_empty());

        // 4. Non-zero exit even with JSON `PASS` MUST still be `FAIL`
        let settings_nonzero_json = ReviewSettings {
            mode: Some(ReviewMode::Enforce),
            command: Some(
                r#"python3 -c 'import sys, json; json.load(sys.stdin); print(json.dumps({"verdict": "PASS"})); sys.exit(1)'"#
                    .into(),
            ),
            timeout_secs: Some(15),
            risk_tiers: None,
        };
        let rec_nz_json = run_independent_review(&ws, &settings_nonzero_json).unwrap();
        assert_eq!(rec_nz_json.verdict, ReviewVerdict::Fail);
        assert_eq!(rec_nz_json.external_exit_code, Some(1));

        // 5. Large diff > 16KB is truncated safely on stdin payload with `diffTruncated = true`
        let big_body = format!("pub fn big() {{ /* {} */ }}\n", "a".repeat(24 * 1024));
        std::fs::write(ws.join("src/big.rs"), &big_body).unwrap();
        let big_capture = ws.join(".riff/tmp/captured-big.json");
        let stub_big = format!(
            "python3 -c 'import sys, json; data = sys.stdin.read(); open({:?}, \"w\").write(data); print(json.dumps({{\"verdict\": \"PASS\"}}))'",
            big_capture.to_string_lossy()
        );
        let settings_big = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            command: Some(stub_big),
            timeout_secs: Some(15),
            risk_tiers: None,
        };
        let rec_big = run_independent_review(&ws, &settings_big).unwrap();
        assert_eq!(rec_big.verdict, ReviewVerdict::Pass);
        let big_payload: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&big_capture).unwrap()).unwrap();
        assert_eq!(big_payload["diffTruncated"], true);
        assert!(
            big_payload["diff"].as_str().unwrap().len() <= MAX_DIFF_PAYLOAD_BYTES,
            "stdin diff must stay <= 16KB"
        );

        // 6. Newly created untracked file with hazard is scanned without needing `git add`
        std::fs::write(
            ws.join("src/new_tls.rs"),
            "pub fn bad() { let _ = builder.danger_accept_invalid_certs(true); }\n",
        )
        .unwrap();
        let det_only = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            ..Default::default()
        };
        let rec_untracked = run_independent_review(&ws, &det_only).unwrap();
        assert_eq!(rec_untracked.verdict, ReviewVerdict::Warn);
        assert!(
            rec_untracked
                .deterministic_findings
                .iter()
                .any(|f| f.file == "src/new_tls.rs" && f.category == "tls_verification_disabled"),
            "{:?}",
            rec_untracked.deterministic_findings
        );
    }

    #[test]
    fn render_review_summary_enforces_strict_1200_byte_budget_with_unicode() {
        let findings: Vec<ReviewFinding> = (0..30)
            .map(|i| ReviewFinding {
                file: format!("src/module_{i}/安全_handler.rs"),
                line: Some(i as u32 + 10),
                category: "security_hazard".into(),
                severity: FindingSeverity::High,
                source: "deterministic".into(),
                message: format!("发现高风险安全问题 #{i} — 需要人工复核并验证边界不变量"),
                in_test: false,
            })
            .collect();

        let receipt = ReviewReceipt {
            schema_version: 1,
            timestamp_utc: "2026-12-19T00:00:00Z".into(),
            timestamp_unix: 1,
            workspace_root: "/tmp/ws".into(),
            workspace_digest: "ws-sha256:0123456789abcdef0123456789abcdef".into(),
            risk_tier: RiskTier::SecurityOrConcurrency,
            mode: ReviewMode::Advisory,
            verdict: ReviewVerdict::Warn,
            changed_paths: vec!["src/auth.rs".into()],
            deterministic_findings: findings,
            external_findings: Vec::new(),
            findings: Vec::new(),
            round_cap_exceeded: false,
            external_command: None,
            external_exit_code: None,
            external_summary: Some("外部独立验证器摘要：存在多处高风险变更".into()),
            duration_ms: 42,
        };

        let summary = render_review_summary(&receipt);
        assert!(
            summary.len() <= MAX_REVIEW_SUMMARY_BYTES,
            "summary exceeded 1200B: {} bytes",
            summary.len()
        );
        assert!(summary.contains("riff verify review: WARN"), "{summary}");
        assert!(summary.contains("more finding(s)"), "{summary}");
    }

    #[test]
    fn scan_high_risk_diff_catches_insecure_defaults_and_sharp_edges_without_false_positives() {
        let hazard_diff = "\
--- a/scripts/setup.sh
+++ b/scripts/setup.sh
@@ -1,0 +2,1 @@
+chmod 777 /var/app/data
--- a/src/perms.py
+++ b/src/perms.py
@@ -1,0 +2,2 @@
+os.chmod(target, 0o777)
+data = yaml.unsafe_load(raw)
--- a/src/server.ts
+++ b/src/server.ts
@@ -1,0 +2,6 @@
+const policy = { dangerouslyAllowAll: true };
+app.use(cors({
+  origin: '*',
+  credentials: true,
+}));
";
        let findings = scan_high_risk_diff(hazard_diff);
        let cats: Vec<&str> = findings.iter().map(|f| f.category.as_str()).collect();
        assert_eq!(
            cats.iter()
                .filter(|&&c| c == "insecure_permissions")
                .count(),
            2,
            "{findings:?}"
        );
        assert!(cats.contains(&"insecure_deserialization"), "{findings:?}");
        assert!(cats.contains(&"insecure_default"), "{findings:?}");
        assert!(cats.contains(&"insecure_cors_credentials"), "{findings:?}");

        // Benign equivalents must produce zero findings!
        let benign = "\
--- a/src/server.ts
+++ b/src/server.ts
@@ -1,0 +2,6 @@
+const policy = { dangerouslyAllowAll: false };
+app.use(cors({ origin: '*' }));
+// Never run chmod 777 or 0o777 in production
--- a/src/perms.py
+++ b/src/perms.py
@@ -1,0 +2,2 @@
+os.chmod(target, 0o600)
+data = yaml.safe_load(raw)
";
        let benign_findings = scan_high_risk_diff(benign);
        assert!(
            benign_findings.is_empty(),
            "benign code must not trigger insecure-defaults checks: {benign_findings:?}"
        );
    }

    #[test]
    fn review_findings_ledger_merges_multi_round_closure_and_records_telemetry() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("review-ledger");
        let ws = scratch_dir("review-ledger-ws");
        init_git_repo(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/auth.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        git_commit_all(&ws, "init");
        std::fs::write(ws.join("src/auth.rs"), "pub fn ok() -> bool { 1 == 1 }\n").unwrap();

        let r1_file = ws.join("round1.json");
        std::fs::write(
            &r1_file,
            r#"[
              {"id":"F1","severity":"high","path":"src/auth.rs","line":1,"summary":"Missing expiry check","status":"open","reproducer":"cargo test expiry","round":1},
              {"id":"F2","severity":"medium","path":"src/auth.rs","line":1,"summary":"Unclear error","status":"open","round":1}
            ]"#,
        )
        .unwrap();

        let settings = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            ..Default::default()
        };
        let rec1 = run_independent_review_with_options(
            &ws,
            &settings,
            &ReviewRunOptions {
                findings_json: Some(r1_file.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec1.verdict, ReviewVerdict::Warn);
        assert_eq!(rec1.findings.len(), 2);
        assert_eq!(rec1.ledger_status_counts(), (2, 0, 0, 0));

        // Round 2 resolves F1 and dismisses F2 -> merged ledger transitions to PASS!
        let r2_file = ws.join("round2.json");
        std::fs::write(
            &r2_file,
            r#"{"findings":[
              {"id":"F1","severity":"high","path":"src/auth.rs","line":1,"summary":"Fixed expiry check","status":"resolved","round":2},
              {"id":"F2","severity":"medium","path":"src/auth.rs","line":1,"summary":"Intentional message","status":"dismissed","round":2}
            ]}"#,
        )
        .unwrap();
        let rec2 = run_independent_review_with_options(
            &ws,
            &settings,
            &ReviewRunOptions {
                findings_json: Some(r2_file.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec2.verdict, ReviewVerdict::Pass);
        assert_eq!(rec2.findings.len(), 2);
        assert_eq!(rec2.ledger_status_counts(), (0, 1, 1, 0));
        assert_eq!(
            rec2.findings[0].reproducer.as_deref(),
            Some("cargo test expiry"),
            "merge must preserve prior reproducer when round 2 omits it"
        );
        let summary = render_review_summary(&rec2);
        assert!(
            summary.contains("1 resolved, 0 open, 1 dismissed"),
            "{summary}"
        );
        assert!(summary.contains("resolution 50%"), "{summary}");
    }

    #[test]
    fn scan_high_risk_diff_catches_removed_auth_guards_and_allows_refactors() {
        let removed_diff = "\
--- a/src/routes.rs
+++ b/src/routes.rs
@@ -10,4 +10,3 @@
 fn delete_account(req: &Request) -> Result<()> {
-    require_auth(req)?;
     purge_account(req)
 }
@@ -30,4 +29,3 @@
 fn admin_panel(user: &User) -> Result<()> {
-    if !user.is_admin() { return Err(Forbidden); }
     render_panel()
 }
@@ -50,4 +48,3 @@
 fn session_check() -> bool {
-    active_agent_session_env().is_some()
+    false
 }
--- a/app/api.py
+++ b/app/api.py
@@ -12,4 +12,4 @@
 def edit_doc(req):
-    verify_jwt(req.token)
+    # verify_jwt(req.token)
     return save_doc(req)
@@ -40,4 +40,4 @@
 def route_cfg():
-    require_auth = True
+    require_auth = False
--- a/src/rbac.rs
+++ b/src/rbac.rs
@@ -1,9 +1,9 @@
 fn endpoint_a(req: &Request) {
-    check_permission(req, \"write\");
     mutate(req);
 }
 fn endpoint_b(req: &Request) {
+    check_permission(req, \"read\");
     read(req);
 }
";
        let findings = scan_high_risk_diff(removed_diff);
        assert_eq!(
            findings.len(),
            6,
            "expected all 6 removed auth guards to fire: {findings:?}"
        );
        for f in &findings {
            assert_eq!(f.category, "removed_auth_guard", "{f:?}");
            assert_eq!(f.severity, FindingSeverity::High, "{f:?}");
            assert_eq!(f.source, "deterministic");
            assert!(
                f.message.chars().count() <= MAX_FINDING_MESSAGE_CHARS,
                "message too long: {}",
                f.message
            );
            assert!(f.line.is_some(), "expected old line number on {f:?}");
        }
        assert_eq!(findings[0].file, "src/routes.rs");
        assert_eq!(findings[0].line, Some(11));
        assert_eq!(findings[1].line, Some(31));
        assert_eq!(findings[2].line, Some(51));
        assert_eq!(findings[3].file, "app/api.py");
        assert_eq!(findings[3].line, Some(13));
        assert_eq!(findings[5].file, "src/rbac.rs");
        assert_eq!(findings[5].line, Some(2));

        // Refactors, renames, unused imports, comments, logs, and bool struct fields -> 0 findings!
        let refactor_diff = "\
--- a/src/routes.rs
+++ b/src/routes.rs
@@ -1,5 +1,4 @@
-use crate::auth::require_auth;
 use crate::auth::authenticate_request;
@@ -10,4 +9,4 @@
 fn handler_a(req: &Request) -> Result<()> {
-    require_auth(req)?;
+    authenticate_request(req)?;
     ok()
 }
@@ -20,4 +19,4 @@
 fn handler_b(req: &Request) -> Result<()> {
-    require_auth(req)?;
+    require_auth_v2(req, Scope::Admin)?;
     ok()
 }
@@ -30,5 +29,2 @@
-// Old note: call require_auth(req)
-log::info!(\"require_auth completed\");
-pub is_admin: bool,
-let require_auth = false;
+let ok = true;
";
        let refactor_findings = scan_high_risk_diff(refactor_diff);
        assert!(
            refactor_findings.is_empty(),
            "auth refactors/renames/imports/logs must produce 0 findings: {refactor_findings:?}"
        );
    }

    #[test]
    fn scan_high_risk_diff_catches_removed_tenant_isolation_and_allows_refactors() {
        let removed_diff = "\
--- a/queries/invoices.sql
+++ b/queries/invoices.sql
@@ -1,4 +1,3 @@
 SELECT * FROM invoices
 WHERE id = $1
-AND tenant_id = $2
 ORDER BY created_at DESC;
@@ -10,3 +9,3 @@
 SELECT * FROM projects
-WHERE tenant_id = $1 AND org_id = $2
+WHERE tenant_id = $1
 ORDER BY id;
@@ -20,3 +19,3 @@
 SELECT * FROM keys
-WHERE id = $1 AND tenant_id = $2
+WHERE id = $1 -- AND tenant_id = $2
--- a/src/repo.rs
+++ b/src/repo.rs
@@ -15,5 +15,2 @@
 fn get_doc(ctx: &Ctx, doc: &Doc) -> Result<()> {
-    if doc.workspace_id != ctx.workspace_id {
-        return Err(Forbidden);
-    }
     Ok(())
 }
--- a/src/repo.ts
+++ b/src/repo.ts
@@ -8,4 +8,3 @@
 const rows = await db.from('notes')
   .eq('id', noteId)
-  .eq('owner_id', ctx.ownerId);
+  ;
";
        let findings = scan_high_risk_diff(removed_diff);
        assert_eq!(
            findings.len(),
            5,
            "expected all 5 removed tenant/ownership isolation filters to fire: {findings:?}"
        );
        for f in &findings {
            assert_eq!(f.category, "removed_tenant_isolation", "{f:?}");
            assert_eq!(f.severity, FindingSeverity::High, "{f:?}");
            assert!(f.message.chars().count() <= MAX_FINDING_MESSAGE_CHARS);
        }
        assert_eq!(findings[0].file, "queries/invoices.sql");
        assert_eq!(findings[0].line, Some(3));
        assert!(findings[1].message.contains("org_id"), "{:?}", findings[1]);
        assert_eq!(findings[2].line, Some(21));
        assert_eq!(findings[3].file, "src/repo.rs");
        assert_eq!(findings[3].line, Some(16));
        assert_eq!(findings[4].file, "src/repo.ts");
        assert_eq!(findings[4].line, Some(10));

        // Refactors preserving the isolation identifier and benign non-guard lines -> 0 findings!
        let refactor_diff = "\
--- a/queries/invoices.sql
+++ b/queries/invoices.sql
@@ -1,3 +1,3 @@
 SELECT * FROM invoices
-WHERE tenant_id = $1
+WHERE tenant_id = $1 AND deleted_at IS NULL
 ORDER BY created_at DESC;
--- a/src/repo.rs
+++ b/src/repo.rs
@@ -10,6 +10,3 @@
-if doc.tenant_id != ctx.tenant_id {
-    return Err(Forbidden);
-}
+ensure_same_tenant(doc.tenant_id, ctx.tenant_id)?;
@@ -25,5 +22,2 @@
-log::debug!(\"loaded doc and tenant_id\");
-let owner_id = doc.owner_id;
-pub organization_id: String,
-let note = format!(\"and tenant_id\");
+let ok = true;
";
        let refactor_findings = scan_high_risk_diff(refactor_diff);
        assert!(
            refactor_findings.is_empty(),
            "tenant isolation refactors and benign lines must produce 0 findings: {refactor_findings:?}"
        );
    }

    #[test]
    fn scan_high_risk_diff_catches_removed_security_guards_and_allows_refactors() {
        let removed_diff = "\
--- a/src/schema.rs
+++ b/src/schema.rs
@@ -1,4 +1,3 @@
-#[serde(deny_unknown_fields)]
 pub struct RequestPayload {
     pub name: String,
 }
--- a/src/fs_util.rs
+++ b/src/fs_util.rs
@@ -12,4 +12,4 @@
 fn load_file(root: &Path, rel: &Path) -> Result<Vec<u8>> {
-    let safe = ensure_no_symlink_components(root, rel)?;
+    let safe = root.join(rel);
     Ok(std::fs::read(safe)?)
 }
--- a/src/net.rs
+++ b/src/net.rs
@@ -5,6 +5,3 @@
 fn proxy(url: &str, host: &str, req: &Req) -> Result<()> {
-    validate_browser_url(url)?;
-    check_csrf(req)?;
-    rate_limit(req)?;
     forward(url)
 }
--- a/src/server.rs
+++ b/src/server.rs
@@ -20,4 +20,3 @@
 let app = Router::new()
-    .layer(DefaultBodyLimit::max(max_body_size))
     .route(\"/upload\", post(upload));
--- a/.riff/contract.toml
+++ b/.riff/contract.toml
@@ -4,6 +4,6 @@
 [anti_weakening]
-forbid_test_skips = true
+forbid_test_skips = false
@@ -12,5 +12,3 @@
-forbid_assertion_reduction = true
 max_diff_lines = 500
-forbid_hollow_tests = true
--- a/src/loopback.rs
+++ b/src/loopback.rs
@@ -3,4 +3,3 @@
 fn connect(host: &str) -> Result<()> {
-    if !is_loopback_host(host) { return Err(Denied); }
     dial(host)
 }
--- a/src/cross_cat.rs
+++ b/src/cross_cat.rs
@@ -1,4 +1,4 @@
 fn read_cfg(root: &Path, rel: &Path, req: &Req) -> Result<()> {
-    ensure_no_symlink_components(root, rel)?;
+    rate_limit(req)?;
     Ok(())
 }
";
        let findings = scan_high_risk_diff(removed_diff);
        assert_eq!(
            findings.len(),
            11,
            "expected all 11 removed security guards to fire: {findings:?}"
        );
        for f in &findings {
            assert_eq!(f.category, "removed_security_guard", "{f:?}");
            assert_eq!(f.severity, FindingSeverity::High, "{f:?}");
            assert!(f.message.chars().count() <= MAX_FINDING_MESSAGE_CHARS);
        }
        assert_eq!(findings[0].file, "src/schema.rs");
        assert_eq!(findings[0].line, Some(1));
        assert!(findings[0].message.contains("deny_unknown_fields"));
        assert_eq!(findings[1].file, "src/fs_util.rs");
        assert_eq!(findings[1].line, Some(13));
        assert!(findings[1].message.contains("ensure_no_symlink_components"));
        assert_eq!(findings[9].file, "src/loopback.rs");
        assert!(findings[9].message.contains("is_loopback_host"));
        assert_eq!(findings[10].file, "src/cross_cat.rs");
        assert!(
            findings[10]
                .message
                .contains("ensure_no_symlink_components")
        );

        // Same-category refactors must emit 0 findings!
        let refactor_diff = "\
--- a/src/schema.rs
+++ b/src/schema.rs
@@ -1,3 +1,3 @@
-#[serde(deny_unknown_fields)]
+#[serde(rename_all = \"camelCase\", deny_unknown_fields)]
 pub struct RequestPayload {}
--- a/src/net.rs
+++ b/src/net.rs
@@ -1,6 +1,6 @@
-rate_limit(req)?;
-check_csrf(req)?;
-if !is_loopback_host(&host) { return Err(Denied); }
-ensure_no_symlink_components(root, rel)?;
+check_rate_limit(req)?;
+verify_csrf_token(req)?;
+validate_browser_url(&url)?;
+canonicalize_within(root, rel)?;
";
        let refactor_findings = scan_high_risk_diff(refactor_diff);
        assert!(
            refactor_findings.is_empty(),
            "same-category security guard refactors must produce 0 findings: {refactor_findings:?}"
        );
    }

    #[test]
    fn scan_high_risk_diff_catches_removed_error_or_timeout_guards_narrowly() {
        let removed_diff = "\
--- a/src/client.rs
+++ b/src/client.rs
@@ -10,3 +10,3 @@
 async fn send_req(client: &Client, req: Request) -> Result<Response> {
-    tokio::time::timeout(Duration::from_secs(5), client.send(req)).await??
+    client.send(req).await?
 }
--- a/app/http.py
+++ b/app/http.py
@@ -4,3 +4,3 @@
 def fetch(url):
-    return requests.get(url, timeout=10)
+    return requests.get(url)
--- a/src/verify.rs
+++ b/src/verify.rs
@@ -20,4 +20,3 @@
-#[must_use]
 pub fn check_result() -> bool {
     true
 }
--- a/src/input.rs
+++ b/src/input.rs
@@ -5,6 +5,3 @@
 fn save_name(name: &str) -> Result<()> {
-    if name.trim().is_empty() {
-        return Err(\"empty name\".into());
-    }
+    persist_name(name)
 }
@@ -20,3 +17,3 @@
 fn apply_token(tok: &str) -> Result<()> {
-    require_non_empty(tok)?;
+    store_token(tok)
 }
";
        let findings = scan_high_risk_diff(removed_diff);
        assert_eq!(
            findings.len(),
            5,
            "expected all 5 removed timeout/must_use/validation guards to fire: {findings:?}"
        );
        for f in &findings {
            assert_eq!(f.category, "removed_error_or_timeout_guard", "{f:?}");
            assert_eq!(f.severity, FindingSeverity::Medium, "{f:?}");
            assert!(f.message.chars().count() <= MAX_FINDING_MESSAGE_CHARS);
        }

        // Narrow anti-false-positive checks: timeout updates, dead-fn deletion, early-return refactors -> 0!
        let benign_diff = "\
--- a/src/client.rs
+++ b/src/client.rs
@@ -10,3 +10,3 @@
-    tokio::time::timeout(Duration::from_secs(5), client.send(req)).await??
+    with_timeout_ms(30_000, client.send(req)).await??
@@ -30,2 +30,2 @@
-    let timeout = Duration::from_secs(5);
+    let interval = Duration::from_secs(5);
--- a/src/verify.rs
+++ b/src/verify.rs
@@ -1,4 +1,0 @@
-#[must_use]
-fn deleted_dead_helper() -> bool {
-    true
-}
@@ -20,2 +16,2 @@
-#[must_use]
+#[must_use = \"inspect the verification verdict\"]
 pub fn check_result() -> bool {
--- a/src/list.rs
+++ b/src/list.rs
@@ -5,6 +5,3 @@
-    if items.is_empty() {
-        return Vec::new();
-    }
+    items.into_iter().map(transform).collect()
--- a/src/input.rs
+++ b/src/input.rs
@@ -5,6 +5,3 @@
-    if name.trim().is_empty() {
-        return Err(\"empty name\".into());
-    }
+    validate_name(name)?;
";
        let benign_findings = scan_high_risk_diff(benign_diff);
        assert!(
            benign_findings.is_empty(),
            "benign timeout/must_use/early-return refactors must produce 0 findings: {benign_findings:?}"
        );
    }

    #[test]
    fn scan_high_risk_diff_ignores_removed_guards_in_tests_docs_fixtures_and_handles_deleted_files()
    {
        let excluded_diff = "\
--- a/tests/auth_test.rs
+++ b/tests/auth_test.rs
@@ -1,5 +1,1 @@
-require_auth(req)?;
-#[serde(deny_unknown_fields)]
-ensure_no_symlink_components(root, rel)?;
-WHERE tenant_id = $1
+let ok = true;
--- a/tests/old_suite.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-fn test_auth() {
-    require_auth(req).unwrap();
-}
--- a/docs/security.md
+++ b/docs/security.md
@@ -1,3 +1,1 @@
-Always call `require_auth(req)` and filter `WHERE tenant_id = $1`.
-Use `#[serde(deny_unknown_fields)]` and `ensure_no_symlink_components`.
+Updated docs.
--- a/docs/old_guide.md
+++ /dev/null
@@ -1,2 +0,0 @@
-require_auth(req)
--- a/fixtures/contract.toml
+++ b/fixtures/contract.toml
@@ -1,2 +1,1 @@
-forbid_test_skips = true
+forbid_test_skips = false
";
        let excluded_findings = scan_high_risk_diff(excluded_diff);
        assert!(
            excluded_findings.is_empty(),
            "removed guards in tests/docs/fixtures must produce 0 findings: {excluded_findings:?}"
        );

        // Deleting an entire production auth middleware file MUST still fire!
        let deleted_prod = "\
diff --git a/src/auth_middleware.rs b/src/auth_middleware.rs
deleted file mode 100644
--- a/src/auth_middleware.rs
+++ /dev/null
@@ -1,3 +0,0 @@
-pub fn guard(req: &Request) -> Result<()> {
-    require_auth(req)
-}
";
        let deleted_findings = scan_high_risk_diff(deleted_prod);
        assert_eq!(deleted_findings.len(), 1, "{deleted_findings:?}");
        assert_eq!(deleted_findings[0].file, "src/auth_middleware.rs");
        assert_eq!(deleted_findings[0].line, Some(2));
        assert_eq!(deleted_findings[0].category, "removed_auth_guard");
        assert_eq!(deleted_findings[0].severity, FindingSeverity::High);
    }

    #[test]
    fn review_round_cap_exceeded_tracks_escalation_and_backward_compat() {
        assert_eq!(MAX_RECOMMENDED_REVIEW_ROUNDS, 2);

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("review-round-cap");
        let ws = scratch_dir("review-round-cap-ws");
        init_git_repo(&ws);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/auth.rs"), "pub fn ok() -> bool { true }\n").unwrap();
        git_commit_all(&ws, "init");
        std::fs::write(ws.join("src/auth.rs"), "pub fn ok() -> bool { 2 == 2 }\n").unwrap();

        let settings = ReviewSettings {
            mode: Some(ReviewMode::Advisory),
            ..Default::default()
        };

        // Round 1 open -> round_cap_exceeded = false, omitted from JSON & summary.
        let r1 = ws.join("r1.json");
        std::fs::write(
            &r1,
            r#"[{"id":"F1","severity":"high","path":"src/auth.rs","line":1,"summary":"Missing expiry check","status":"open","round":1}]"#,
        )
        .unwrap();
        let rec1 = run_independent_review_with_options(
            &ws,
            &settings,
            &ReviewRunOptions {
                findings_json: Some(r1.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec1.verdict, ReviewVerdict::Warn);
        assert_eq!(rec1.max_ledger_round(), 1);
        assert!(!rec1.round_cap_exceeded);
        let raw1 = std::fs::read_to_string(review_receipt_path(&ws)).unwrap();
        assert!(!raw1.contains("roundCapExceeded"), "{raw1}");
        let sum1 = render_review_summary(&rec1);
        assert!(!sum1.contains("review round cap"), "{sum1}");

        // Round 2 still open -> at cap (2 <= 2), round_cap_exceeded stays false.
        let r2 = ws.join("r2.json");
        std::fs::write(
            &r2,
            r#"[{"id":"F1","severity":"high","path":"src/auth.rs","line":1,"summary":"Expiry check still incomplete","status":"open","round":2}]"#,
        )
        .unwrap();
        let rec2 = run_independent_review_with_options(
            &ws,
            &settings,
            &ReviewRunOptions {
                findings_json: Some(r2.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec2.verdict, ReviewVerdict::Warn);
        assert_eq!(rec2.max_ledger_round(), 2);
        assert!(!rec2.round_cap_exceeded);
        let sum2 = render_review_summary(&rec2);
        assert!(!sum2.contains("review round cap"), "{sum2}");

        // Round 3 with unresolved finding -> round_cap_exceeded = true + escalation summary note!
        let r3_open = ws.join("r3_open.json");
        std::fs::write(
            &r3_open,
            r#"[{"id":"F1","severity":"high","path":"src/auth.rs","line":1,"summary":"Disputed expiry semantics","status":"open","round":3}]"#,
        )
        .unwrap();
        let rec3_open = run_independent_review_with_options(
            &ws,
            &settings,
            &ReviewRunOptions {
                findings_json: Some(r3_open.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec3_open.verdict, ReviewVerdict::Warn);
        assert_eq!(rec3_open.max_ledger_round(), 3);
        assert!(rec3_open.round_cap_exceeded);
        let raw3 = std::fs::read_to_string(review_receipt_path(&ws)).unwrap();
        assert!(raw3.contains("\"roundCapExceeded\": true"), "{raw3}");
        let sum3 = render_review_summary(&rec3_open);
        assert!(sum3.len() <= MAX_REVIEW_SUMMARY_BYTES);
        assert!(
            sum3.contains(
                "review round cap (2) exceeded: escalate remaining disputes or redesign instead of looping"
            ),
            "{sum3}"
        );
        assert!(matches!(
            load_verified_review_receipt(&ws),
            VerifiedReviewReceipt::Valid(ref r) if r.round_cap_exceeded
        ));

        // Round 3 clean PASS (all findings resolved) -> round_cap_exceeded = false!
        let r3_pass = ws.join("r3_pass.json");
        std::fs::write(
            &r3_pass,
            r#"[{"id":"F1","severity":"high","path":"src/auth.rs","line":1,"summary":"Expiry check resolved","status":"resolved","round":3}]"#,
        )
        .unwrap();
        let rec3_pass = run_independent_review_with_options(
            &ws,
            &settings,
            &ReviewRunOptions {
                findings_json: Some(r3_pass.to_string_lossy().into_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rec3_pass.verdict, ReviewVerdict::Pass);
        assert_eq!(rec3_pass.max_ledger_round(), 3);
        assert!(!rec3_pass.round_cap_exceeded);
        let sum3_pass = render_review_summary(&rec3_pass);
        assert!(!sum3_pass.contains("review round cap"), "{sum3_pass}");

        // Backward compatibility: older `review.json` without `roundCapExceeded` deserializes cleanly.
        let legacy_json = r#"{
            "schemaVersion": 1,
            "timestampUtc": "2026-12-19T00:00:00Z",
            "timestampUnix": 1,
            "workspaceRoot": "/tmp/ws",
            "workspaceDigest": "ws-sha256:0123456789abcdef",
            "riskTier": "security_or_concurrency",
            "mode": "advisory",
            "verdict": "PASS",
            "changedPaths": ["src/auth.rs"],
            "deterministicFindings": [],
            "durationMs": 12
        }"#;
        let legacy: ReviewReceipt = serde_json::from_str(legacy_json)
            .expect("legacy review.json without roundCapExceeded must deserialize");
        assert!(!legacy.round_cap_exceeded);
    }
}
