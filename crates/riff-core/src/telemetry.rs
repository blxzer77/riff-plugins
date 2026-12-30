//! Privacy-safe local telemetry under `$RIFF_HOME/state/telemetry/events.jsonl`.
//!
//! Records structured verification, delivery-gate, contract, skill-activation,
//! and turn-summary events locally on disk without source code egress. Every
//! string field passes through [`crate::decision::egress::redact_text`] before
//! disk persistence.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::decision::egress::redact_text;
use crate::state::{lock_file, lock_path, set_private, state_dir, unix_now};

const COMPACT_TRIGGER_BYTES: u64 = 8 * 1024 * 1024;
const COMPACT_RETAIN_BYTES: usize = 4 * 1024 * 1024;

pub fn telemetry_dir() -> PathBuf {
    state_dir().join("telemetry")
}

pub fn events_log_path() -> PathBuf {
    telemetry_dir().join("events.jsonl")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    VerifyRun,
    GateCheck,
    ContractCheck,
    ReviewRun,
    DoctorRun,
    SkillRead,
    TurnSummary,
    #[default]
    #[serde(other)]
    Unknown,
}

impl EventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EventKind::VerifyRun => "verify_run",
            EventKind::GateCheck => "gate_check",
            EventKind::ContractCheck => "contract_check",
            EventKind::ReviewRun => "review_run",
            EventKind::DoctorRun => "doctor_run",
            EventKind::SkillRead => "skill_read",
            EventKind::TurnSummary => "turn_summary",
            EventKind::Unknown => "unknown",
        }
    }
}

/// Privacy-safe finding-status counts emitted on `EventKind::ReviewRun`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReviewMetrics {
    pub open_findings: u32,
    pub resolved_findings: u32,
    pub dismissed_findings: u32,
    pub wontfix_findings: u32,
    pub deterministic_findings: u32,
    pub external_findings: u32,
}

/// Structured numeric and git-anchor summary emitted on `EventKind::TurnSummary`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TurnMetrics {
    pub mutated_workspace: bool,
    pub skill_reads: u32,
    pub ref_reads: u32,
    pub write_ops: u32,
    pub shell_ops: u32,
    pub verify_runs: u32,
    pub verify_fails: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_pass_verify: Option<bool>,
    pub gate_blocks: u32,
    pub circuit_breakers: u32,
    pub weakening_detected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_base_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_head_sha: Option<String>,
}

impl TurnMetrics {
    fn redacted(mut self) -> Self {
        self.git_base_sha = self.git_base_sha.and_then(|s| sanitize_short_sha(&s));
        self.git_head_sha = self.git_head_sha.and_then(|s| sanitize_short_sha(&s));
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TelemetryEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    pub timestamp_unix: u64,
    pub kind: EventKind,
    pub workspace_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<TurnMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_metrics: Option<ReviewMetrics>,
}

impl TelemetryEvent {
    pub fn redacted(mut self) -> Self {
        self.event_id = self
            .event_id
            .map(|s| redact_text(&s))
            .filter(|s| !s.trim().is_empty());
        self.machine_id = self
            .machine_id
            .and_then(|s| sanitize_machine_label(&redact_text(&s)));
        self.workspace_name = self.workspace_name.map(|s| redact_text(&s));
        self.turn_id = self
            .turn_id
            .map(|s| redact_text(&s))
            .filter(|s| !s.trim().is_empty());
        self.host = self
            .host
            .map(|s| redact_text(&s))
            .filter(|s| !s.trim().is_empty());
        self.model = self
            .model
            .map(|s| redact_text(&s))
            .filter(|s| !s.trim().is_empty());
        self.verdict = redact_text(&self.verdict);
        self.skills = self
            .skills
            .iter()
            .filter_map(|s| {
                let clean = redact_text(s);
                is_valid_skill_slug(&clean).then_some(clean)
            })
            .collect();
        self.failed_items = self.failed_items.iter().map(|s| redact_text(s)).collect();
        self.tags = self.tags.iter().map(|s| redact_text(s)).collect();
        self.note = self.note.map(|s| redact_text(&s));
        self.metrics = self.metrics.map(TurnMetrics::redacted);
        self
    }

    /// Stable deduplication key for idempotent multi-machine merges.
    ///
    /// Uses `eventId` when present (all v0.5.0+ events); falls back to a
    /// canonical SHA-256 content key for legacy pre-v0.5.0 events so
    /// overlapping windows never double-count.
    pub fn canonical_dedup_key(&self) -> String {
        if let Some(id) = self
            .event_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("id:{id}");
        }
        let mut h = Sha256::new();
        h.update(self.machine_id.as_deref().unwrap_or(""));
        h.update(b"\0");
        h.update(self.timestamp_unix.to_string().as_bytes());
        h.update(b"\0");
        h.update(self.kind.as_str().as_bytes());
        h.update(b"\0");
        h.update(self.workspace_hash.as_bytes());
        h.update(b"\0");
        h.update(self.session_id.as_deref().unwrap_or("").as_bytes());
        h.update(b"\0");
        h.update(self.verdict.as_bytes());
        h.update(b"\0");
        h.update(
            self.duration_ms
                .map(|d| d.to_string())
                .unwrap_or_default()
                .as_bytes(),
        );
        h.update(b"\0");
        for item in &self.failed_items {
            h.update(item.as_bytes());
            h.update(b",");
        }
        h.update(b"\0");
        for tag in &self.tags {
            h.update(tag.as_bytes());
            h.update(b",");
        }
        let digest = h.finalize();
        let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("hash:{hex}")
    }
}

/// A parsed skill or skill-reference read discovered from a tool input or shell command.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SkillReadRef {
    pub skill: String,
    pub reference: Option<String>,
}

/// Validates a canonical Agent Skills slug (`[a-z0-9][a-z0-9-]{0,63}`).
pub fn is_valid_skill_slug(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn is_valid_ref_filename(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 80 || raw.contains("..") {
        return false;
    }
    raw.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Pure in-memory skill-path extractor (zero filesystem I/O).
///
/// Recognizes skill reads across Antigravity, Codex, Claude Code, Pi, and
/// repository paths (including bash brace expansions such as
/// `skills/{debugging-failures,writing-tests}/SKILL.md`).
pub fn extract_skill_reads(input: &str) -> Vec<SkillReadRef> {
    if !input.contains("skills/") && !input.contains("skills\\") {
        return Vec::new();
    }
    let normalized = input.replace('\\', "/");
    let mut found = BTreeSet::new();

    for raw_token in normalized.split(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '|' | '&' | '(' | ')' | '<' | '>')
    }) {
        if !raw_token.contains("skills/") {
            continue;
        }
        for expanded in expand_simple_braces(raw_token, 16) {
            extract_skill_from_path_token(&expanded, &mut found);
        }
    }

    found.into_iter().collect()
}

fn expand_simple_braces(token: &str, max_items: usize) -> Vec<String> {
    let Some(open) = token.find('{') else {
        return vec![token.to_string()];
    };
    let Some(rel_close) = token[open + 1..].find('}') else {
        return vec![token.to_string()];
    };
    let close = open + 1 + rel_close;
    let body = &token[open + 1..close];
    if !body.contains(',') || body.contains('{') {
        return vec![token.to_string()];
    }
    let prefix = &token[..open];
    let suffix = &token[close + 1..];
    body.split(',')
        .take(max_items)
        .map(|part| format!("{prefix}{}{suffix}", part.trim()))
        .collect()
}

fn extract_skill_from_path_token(token: &str, out: &mut BTreeSet<SkillReadRef>) {
    let mut search_from = 0usize;
    while let Some(rel) = token[search_from..].find("skills/") {
        let start = search_from + rel;
        // Require start of token or path boundary before `skills/`.
        let valid_boundary = start == 0
            || matches!(
                token.as_bytes()[start - 1],
                b'/' | b'=' | b':' | b',' | b'['
            );
        let rest = &token[start + "skills/".len()..];
        search_from = start + "skills/".len();
        if !valid_boundary {
            continue;
        }
        let mut parts = rest.split('/');
        let Some(skill) = parts.next() else {
            continue;
        };
        if !is_valid_skill_slug(skill) {
            continue;
        }
        let Some(next) = parts.next() else {
            continue;
        };
        let next_clean = next.trim_end_matches([',', '.', ':', ')']);
        if next_clean == "SKILL.md" {
            out.insert(SkillReadRef {
                skill: skill.to_string(),
                reference: None,
            });
        } else if next_clean == "references"
            && let Some(ref_part) = parts.next()
        {
            let ref_clean = ref_part.trim_end_matches([',', ':', ')']);
            if is_valid_ref_filename(ref_clean) && ref_clean.ends_with(".md") {
                out.insert(SkillReadRef {
                    skill: skill.to_string(),
                    reference: Some(ref_clean.to_string()),
                });
            }
        }
    }
}

pub fn sanitize_short_sha(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 7 || trimmed.len() > 40 {
        return None;
    }
    if !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed[..trimmed.len().min(12)].to_ascii_lowercase())
}

pub fn sanitize_machine_label(raw: &str) -> Option<String> {
    let base = raw.trim().split('.').next().unwrap_or("").trim();
    let cleaned: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Resolves a privacy-safe short machine alias for telemetry stamping:
/// `config.telemetry.machineName` -> `RIFF_MACHINE_NAME` -> `/etc/hostname` ->
/// `HOSTNAME`/`COMPUTERNAME` -> `"local"`.
pub fn resolve_machine_id() -> String {
    if let Some(name) = crate::runtime::config().and_then(|c| {
        c.telemetry
            .as_ref()
            .and_then(|t| t.machine_name())
            .and_then(sanitize_machine_label)
    }) {
        return name;
    }
    for var in ["RIFF_MACHINE_NAME", "HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(var)
            && let Some(clean) = sanitize_machine_label(&val)
        {
            return clean;
        }
    }
    if let Ok(host) = std::fs::read_to_string("/etc/hostname")
        && let Some(clean) = sanitize_machine_label(&host)
    {
        return clean;
    }
    "local".to_string()
}

pub fn workspace_id_for_key(path_key: &str) -> String {
    format!("ws-{}", crate::state::short_hash(path_key.as_bytes()))
}

pub fn workspace_id(workspace_root: &Path) -> String {
    let canonical =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    workspace_id_for_key(&canonical.to_string_lossy())
}

/// Returns the privacy-safe basename (project directory name, never full path)
/// for a workspace root.
pub fn workspace_name(workspace_root: &Path) -> Option<String> {
    let canonical =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    canonical
        .file_name()
        .or_else(|| workspace_root.file_name())
        .map(|s| s.to_string_lossy().trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Appends one redacted JSONL telemetry record under an exclusive sidecar lock.
/// Best-effort: telemetry failure never aborts a user command.
pub fn record_event(event: TelemetryEvent) {
    let _ = try_record_event(event);
}

pub fn try_record_event(mut event: TelemetryEvent) -> std::io::Result<()> {
    if event.event_id.is_none() {
        event.event_id = Some(format!("ev-{}", uuid::Uuid::new_v4().simple()));
    }
    if event.machine_id.is_none() {
        event.machine_id = Some(resolve_machine_id());
    }
    let dir = telemetry_dir();
    crate::home::ensure_private_dir(&dir)?;
    let path = events_log_path();
    let _lock = lock_file(&lock_path(&path))?;
    let clean = event.redacted();
    let mut line = serde_json::to_vec(&clean).map_err(std::io::Error::other)?;
    line.push(b'\n');

    let file_len = {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        set_private(&path);
        file.write_all(&line)?;
        file.metadata().map(|m| m.len()).unwrap_or(0)
    };

    // Compact oversized logs (> 8 MiB) keeping records within retention window,
    // capped to the newest 4 MiB so subsequent writes do not compact every call.
    if file_len > COMPACT_TRIGGER_BYTES {
        let retention_days = crate::runtime::config()
            .map(|c| c.effective_telemetry_retention_days())
            .unwrap_or(30);
        let cutoff = unix_now().saturating_sub(u64::from(retention_days) * 86_400);
        let _ = compact_events(&path, cutoff, COMPACT_RETAIN_BYTES);
    }
    Ok(())
}

pub fn read_events(workspace_filter: Option<&str>) -> Vec<TelemetryEvent> {
    read_events_since(workspace_filter, None)
}

pub fn read_events_since(
    workspace_filter: Option<&str>,
    since_unix: Option<u64>,
) -> Vec<TelemetryEvent> {
    read_events_from_path(&events_log_path(), workspace_filter, since_unix)
}

pub fn read_events_from_path(
    path: &Path,
    workspace_filter: Option<&str>,
    since_unix: Option<u64>,
) -> Vec<TelemetryEvent> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut out = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<TelemetryEvent>(&line) {
            if let Some(ws) = workspace_filter
                && ev.workspace_hash != ws
            {
                continue;
            }
            if let Some(cutoff) = since_unix
                && ev.timestamp_unix < cutoff
            {
                continue;
            }
            out.push(ev);
        }
    }
    out
}

fn compact_events(path: &Path, cutoff_unix: u64, max_retained_bytes: usize) -> std::io::Result<()> {
    let mut kept_lines: Vec<Vec<u8>> = read_events_from_path(path, None, None)
        .into_iter()
        .filter(|e| e.timestamp_unix >= cutoff_unix)
        .filter_map(|ev| {
            let mut line = serde_json::to_vec(&ev).ok()?;
            line.push(b'\n');
            Some(line)
        })
        .collect();

    // Trim oldest entries if recent events alone still exceed max_retained_bytes.
    let mut total_bytes = 0usize;
    let mut start_idx = kept_lines.len();
    while start_idx > 0 {
        let next_len = kept_lines[start_idx - 1].len();
        if total_bytes + next_len > max_retained_bytes && start_idx < kept_lines.len() {
            break;
        }
        total_bytes += next_len;
        start_idx -= 1;
    }
    let slice = kept_lines.split_off(start_idx);

    let temp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let write_res = (|| -> std::io::Result<()> {
        let mut out = std::fs::File::create(&temp)?;
        set_private(&temp);
        for line in slice {
            out.write_all(&line)?;
        }
        out.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{TEST_ENV_LOCK, TempHome};

    #[test]
    fn telemetry_redacts_credentials_stamps_ids_and_round_trips() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("telemetry");
        try_record_event(TelemetryEvent {
            timestamp_unix: unix_now(),
            kind: EventKind::VerifyRun,
            workspace_hash: "ws-1234".into(),
            workspace_name: Some("demo-repo".into()),
            workspace_digest: Some("ws-sha256:abcd".into()),
            session_id: Some("s-1".into()),
            host: Some("antigravity".into()),
            model: Some("gemini-4-neon-medium".into()),
            verdict: "FAIL".into(),
            skills: vec!["debugging-failures".into(), "../bad".into()],
            failed_items: vec!["probe-auth".into()],
            tags: vec!["stale_evidence".into()],
            duration_ms: Some(42),
            note: Some("Authorization: Bearer secret_live_token_1234567890".into()),
            ..Default::default()
        })
        .unwrap();

        let events = read_events(Some("ws-1234"));
        assert_eq!(events.len(), 1);
        assert!(events[0].event_id.as_deref().unwrap().starts_with("ev-"));
        assert!(events[0].machine_id.is_some());
        assert_eq!(events[0].skills, vec!["debugging-failures"]);
        let note = events[0].note.as_deref().unwrap();
        assert!(!note.contains("secret_live_token_1234567890"), "{note}");
        assert!(note.contains("<redacted>"), "{note}");
    }

    #[test]
    fn legacy_v042_and_unknown_kind_records_deserialize_cleanly() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("telemetry-legacy");
        let dir = telemetry_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = events_log_path();
        std::fs::write(
            &path,
            concat!(
                r#"{"timestampUnix":1760000000,"kind":"verify_run","workspaceHash":"ws-old","workspaceName":"legacy-app","verdict":"PASS","durationMs":120}"#,
                "\n",
                r#"{"timestampUnix":1760000001,"kind":"future_event_v9","workspaceHash":"ws-old","verdict":"OK"}"#,
                "\n",
            ),
        )
        .unwrap();

        let events = read_events(Some("ws-old"));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, EventKind::VerifyRun);
        assert_eq!(events[0].event_id, None);
        assert_eq!(events[0].host, None);
        assert!(events[0].canonical_dedup_key().starts_with("hash:"));
        assert_eq!(events[1].kind, EventKind::Unknown);
    }

    #[test]
    fn extract_skill_reads_parses_single_brace_and_reference_paths() {
        assert!(extract_skill_reads("/root/Projects/app/src/main.rs").is_empty());

        let single = extract_skill_reads(
            "/root/.gemini/config/plugins/riff-web/skills/debugging-failures/SKILL.md",
        );
        assert_eq!(
            single,
            vec![SkillReadRef {
                skill: "debugging-failures".into(),
                reference: None,
            }]
        );

        let refs = extract_skill_reads(
            "cat ~/.agents/skills/reviewing-code/references/security.md && head -n 50 ~/.codex/skills/{writing-tests,checking-invariants}/SKILL.md",
        );
        assert_eq!(
            refs,
            vec![
                SkillReadRef {
                    skill: "checking-invariants".into(),
                    reference: None,
                },
                SkillReadRef {
                    skill: "reviewing-code".into(),
                    reference: Some("security.md".into()),
                },
                SkillReadRef {
                    skill: "writing-tests".into(),
                    reference: None,
                },
            ]
        );

        // Reject invalid traversal slugs.
        assert!(extract_skill_reads("skills/../etc/SKILL.md").is_empty());
        assert!(
            extract_skill_reads("skills/debugging-failures/references/../secret.md").is_empty()
        );
    }
}
