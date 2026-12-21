//! Privacy-safe local telemetry under `$RIFF_HOME/state/telemetry/events.jsonl`.
//!
//! Records structured verification, delivery-gate, contract, and doctor events
//! locally on disk without source code egress. Every string field passes
//! through [`crate::decision::egress::redact_text`] before disk persistence.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::decision::egress::redact_text;
use crate::state::{lock_file, lock_path, set_private, state_dir, unix_now};

pub fn telemetry_dir() -> PathBuf {
    state_dir().join("telemetry")
}

pub fn events_log_path() -> PathBuf {
    telemetry_dir().join("events.jsonl")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    VerifyRun,
    GateCheck,
    ContractCheck,
    DoctorRun,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryEvent {
    pub timestamp_unix: u64,
    pub kind: EventKind,
    pub workspace_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub verdict: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_items: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl TelemetryEvent {
    pub fn redacted(mut self) -> Self {
        self.workspace_name = self.workspace_name.map(|s| redact_text(&s));
        self.verdict = redact_text(&self.verdict);
        self.failed_items = self.failed_items.iter().map(|s| redact_text(s)).collect();
        self.tags = self.tags.iter().map(|s| redact_text(s)).collect();
        self.note = self.note.map(|s| redact_text(&s));
        self
    }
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

pub fn try_record_event(event: TelemetryEvent) -> std::io::Result<()> {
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

    // Compact oversized logs (> 4 MiB) keeping records within retention window,
    // capped to the newest 2 MiB so subsequent writes do not compact every call.
    if file_len > 4 * 1024 * 1024 {
        let retention_days = crate::runtime::config()
            .and_then(|c| c.verify.as_ref().map(|v| v.telemetry_retention_days()))
            .unwrap_or(30);
        let cutoff = unix_now().saturating_sub(u64::from(retention_days) * 86_400);
        let _ = compact_events(&path, cutoff, 2 * 1024 * 1024);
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
    let path = events_log_path();
    let Ok(file) = std::fs::File::open(&path) else {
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
    let mut kept_lines: Vec<Vec<u8>> = read_events(None)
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
    fn telemetry_redacts_credentials_and_round_trips() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("telemetry");
        try_record_event(TelemetryEvent {
            timestamp_unix: unix_now(),
            kind: EventKind::VerifyRun,
            workspace_hash: "ws-1234".into(),
            workspace_name: Some("demo-repo".into()),
            workspace_digest: Some("ws-sha256:abcd".into()),
            session_id: Some("s-1".into()),
            verdict: "FAIL".into(),
            failed_items: vec!["probe-auth".into()],
            tags: vec!["stale_evidence".into()],
            duration_ms: Some(42),
            note: Some("Authorization: Bearer secret_live_token_1234567890".into()),
        })
        .unwrap();

        let events = read_events(Some("ws-1234"));
        assert_eq!(events.len(), 1);
        let note = events[0].note.as_deref().unwrap();
        assert!(!note.contains("secret_live_token_1234567890"), "{note}");
        assert!(note.contains("<redacted>"), "{note}");
    }
}
