//! Vendor-neutral, risk-gated independent verification (`riff verify review`).
//!
//! Combines:
//! 1. A zero-token deterministic high-risk diff checklist (`scan_high_risk_diff`)
//!    detecting high-signal security, concurrency, and data-loss hazards on added
//!    production lines without false positives on normal code, docs, or test fixtures.
//! 2. An optional fresh-process external verifier command configured via
//!    `$RIFF_HOME/config.json` (`verify.review.command`), receiving a redacted,
//!    byte-capped JSON payload on stdin and returning a structured `PASS`/`WARN`/`FAIL`
//!    verdict.
//! 3. Digest-bound receipt persistence at `.riff/evidence/review.json` (`0600`,
//!    symlink-safe) authenticated against `$RIFF_HOME/state/trusted_harnesses.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};

use riff_core::decision::egress::redact_text;
use riff_core::home::ensure_private_dir;
use riff_core::settings::{ReviewMode, ReviewSettings};
use riff_core::state::{set_private, unix_now};
use riff_core::telemetry::{
    EventKind, ReviewMetrics, TelemetryEvent, record_event, workspace_id, workspace_name,
};
use riff_core::workspace::{
    RiskTier, classify_risk_tier_deterministic, compute_digest, diff_against_base,
    ensure_no_symlink_components, is_test_path, resolve_workspace_root,
};

use crate::process::run_command_bounded;
use crate::trust::{record_review_receipt, verify_review_receipt};

pub const REVIEW_RECEIPT_REL: &str = ".riff/evidence/review.json";
pub const MAX_FINDING_MESSAGE_CHARS: usize = 160;
pub const MAX_DIFF_PAYLOAD_BYTES: usize = 16 * 1024;
pub const MAX_REVIEW_SUMMARY_BYTES: usize = 1_200;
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

/// Scans added lines (`+`) of a unified diff for high-signal security,
/// concurrency, and data-loss hazards.
///
/// Documentation files (`.md`, `.txt`, `.rst`, `docs/**`), test files
/// ([`is_test_path`]), test fixture directories (`fixtures/`, `testdata/`,
/// `__fixtures__/`, `evals/`, `mocks/`), and comment-only lines are excluded
/// to keep false positives at zero on normal codebases.
///
/// Every returned [`ReviewFinding::message`] is redacted, single-line, and
/// strictly bounded to `<= 160` characters.
pub fn scan_high_risk_diff(diff_text: &str) -> Vec<ReviewFinding> {
    let mut findings = Vec::new();
    let mut current_file: Option<String> = None;
    let mut current_line: Option<u32> = None;
    let mut hunk_added: Vec<AddedHunkLine<'_>> = Vec::new();

    for line in diff_text.lines() {
        if line.starts_with("--- ") {
            flush_hunk_added(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            current_file = None;
            current_line = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("+++ b/") {
            flush_hunk_added(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            current_file = Some(rest.trim().to_string());
            current_line = None;
            continue;
        }
        if line.starts_with("+++ ") {
            flush_hunk_added(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            current_file = None;
            current_line = None;
            continue;
        }
        if line.starts_with("@@ ") {
            flush_hunk_added(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            current_line = parse_hunk_new_start(line);
            continue;
        }
        if let Some(added) = line.strip_prefix('+') {
            hunk_added.push(AddedHunkLine {
                line_no: current_line,
                text: added,
            });
            if let Some(n) = current_line {
                current_line = Some(n.saturating_add(1));
            }
        } else if line.starts_with(' ') {
            flush_hunk_added(current_file.as_deref(), &hunk_added, &mut findings);
            hunk_added.clear();
            if let Some(n) = current_line {
                current_line = Some(n.saturating_add(1));
            }
        }
        // Removed lines (`-`) and `\ No newline at end of file` are ignored.
    }

    flush_hunk_added(current_file.as_deref(), &hunk_added, &mut findings);
    findings
}

fn parse_hunk_new_start(header: &str) -> Option<u32> {
    static HUNK_RE: OnceLock<Regex> = OnceLock::new();
    let re = HUNK_RE.get_or_init(|| {
        Regex::new(r"^@@\s+-\d+(?:,\d+)?\s+\+(\d+)(?:,\d+)?\s+@@").expect("hunk regex")
    });
    re.captures(header)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())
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

fn is_comment_only_line(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with("* ")
        || trimmed == "*"
        || trimmed.starts_with("*/")
        || trimmed.starts_with('#')
        || trimmed.starts_with("--")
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
    let ext = Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let ext_str = ext.as_deref().unwrap_or("");
    let is_rust = ext_str == "rs";
    let is_slash_only = matches!(
        ext_str,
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
    );
    let is_hash_only = matches!(
        ext_str,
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
    );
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
        if is_comment_only_line(prev_trim) {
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

fn flush_hunk_added(
    file: Option<&str>,
    added_lines: &[AddedHunkLine<'_>],
    out: &mut Vec<ReviewFinding>,
) {
    let Some(file) = file else {
        return;
    };
    if added_lines.is_empty() || is_excluded_scan_path(file) {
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
        if is_comment_only_line(trimmed) {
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
                    .find(|t| !is_comment_only_line(t))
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
                    if is_comment_only_line(next_trim) {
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
                !is_comment_only_line(ct)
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

    let risk_tier = classify_risk_tier_deterministic(&changed_paths);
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

fn append_untracked_synthetic_diffs(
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
}
