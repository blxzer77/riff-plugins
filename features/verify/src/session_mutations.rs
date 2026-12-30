//! Cross-host per-turn session mutation attribution & privacy-safe turn telemetry.
//!
//! Tracks whether the current coding-agent session mutated the workspace in the
//! active turn, plus per-turn skill activations, verify rework loops, and gate
//! outcomes, stored under `$RIFF_HOME/state/session_activity/<sid>-<ws>.json`.
//!
//! Three-state attribution returned by [`query_session_mutated`]:
//! - `Some(true)`: this session ran a write tool inside the workspace or a shell
//!   command that altered the workspace content digest since turn baseline.
//! - `Some(false)`: this session recorded a turn baseline and performed no
//!   workspace mutations in the turn (read-only turn); `GateStage::Stop` allows
//!   with tag `read_only_session`, while `PreCommit` and `Ci` remain strict.
//! - `None`: no session activity file exists (legacy host wiring or direct CLI
//!   invocation); delivery gates fall back to conservative enforcement.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use riff_core::state::{
    Locked, SESSION_RETENTION, SessionId, peek_json, prune_state_dir, state_dir, unix_now,
};
use riff_core::telemetry::{
    EventKind, SkillReadRef, TelemetryEvent, TurnMetrics, extract_skill_reads, is_valid_skill_slug,
    record_event, sanitize_short_sha, workspace_id, workspace_name,
};
use riff_core::workspace::{compute_digest, resolve_workspace_root};

const MAX_TOUCHED_PATHS: usize = 256;
const MAX_SKILLS_PER_TURN: usize = 32;
const MAX_REFS_PER_TURN: usize = 64;
const MAX_FAILED_PROBES_PER_TURN: usize = 16;
const TELEMETRY_FALLBACK_MAX_AGE_SECS: u64 = 5 * 60;
const CONCURRENT_COLLISION_MAX_AGE_SECS: u64 = 15 * 60;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionActivity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_base_sha: Option<String>,
    pub mutated_workspace: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub touched_paths: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_mutated_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills_loaded: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_refs_loaded: Vec<String>,
    pub write_ops: u32,
    pub shell_ops: u32,
    pub verify_runs: u32,
    pub verify_fails: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_pass_verify: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verify_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub last_failed_probes: Vec<String>,
    pub gate_blocks: u32,
    pub circuit_breakers: u32,
    pub weakening_detected: bool,
    pub turn_summary_emitted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub collision_warned: bool,
    pub updated_at: u64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Diagnostic details when another active session has unverified mutations in
/// the same workspace (`workspace_hash`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConcurrentSessionCollision {
    pub other_session_id: String,
    pub other_host: Option<String>,
    pub other_updated_at: u64,
}

/// Optional host/model/turn metadata supplied by host hooks (`hook.rs`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnContext<'a> {
    pub host: Option<&'a str>,
    pub model: Option<&'a str>,
    pub turn_key: Option<&'a str>,
}

/// Snapshot of active session attribution used to enrich `VerifyRun` and `GateCheck` events.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionTelemetryContext {
    pub host: Option<String>,
    pub model: Option<String>,
    pub turn_id: Option<String>,
    pub skills: Vec<String>,
}

/// Payload accepted from external in-process hosts (such as Pi's `agent_settled`
/// extension hook) to record a `TurnSummary` directly in `$RIFF_HOME/state/telemetry/`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExternalTurnSummaryInput {
    pub host: Option<String>,
    pub model: Option<String>,
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub mutated_workspace: bool,
    pub skills: Vec<String>,
    pub skill_refs: Vec<String>,
    pub write_ops: u32,
    pub shell_ops: u32,
    pub verify_runs: u32,
    pub verify_fails: u32,
    pub first_pass_verify: Option<bool>,
    pub failed_probes: Vec<String>,
    pub gate_blocks: u32,
    pub circuit_breakers: u32,
    pub weakening_detected: bool,
    pub duration_ms: Option<u64>,
    pub git_base_sha: Option<String>,
    pub git_head_sha: Option<String>,
    pub verdict: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostToolAction {
    MarkedWriteTool,
    OutsideWorkspaceWrite,
    RecordedSkillRead,
    SkippedReadOnlyShell,
    ShellUnchanged,
    MarkedShellMutation,
    IgnoredTool,
}

pub fn session_activity_dir() -> PathBuf {
    state_dir().join("session_activity")
}

pub fn activity_path(session_id: &SessionId, workspace_root: &Path) -> PathBuf {
    let key = format!("{}-{}", session_id.as_str(), workspace_id(workspace_root));
    session_activity_dir().join(format!("{key}.json"))
}

pub fn is_write_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "edit"
            | "write"
            | "multiedit"
            | "multi_edit"
            | "notebookedit"
            | "notebook_edit"
            | "apply_patch"
            | "write_file"
            | "edit_file"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "write_to_file"
    )
}

pub fn is_read_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "read" | "read_file" | "view_file" | "skill"
    )
}

pub fn is_shell_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "exec_command" | "run_command"
    )
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_else(|_| unix_now().saturating_mul(1_000))
}

fn clean_opt(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolves final telemetry attribution with precedence:
/// explicit override (`--host`/`--model`) -> `RIFF_HOST`/`RIFF_MODEL` env ->
/// `sess_ctx`. When an explicit/env host disagrees with `sess_ctx.host`,
/// `sess_ctx`'s model, turn id, and skills are not borrowed across hosts.
pub fn resolve_telemetry_context(
    host_override: Option<&str>,
    model_override: Option<&str>,
    sess_ctx: Option<SessionTelemetryContext>,
) -> SessionTelemetryContext {
    let explicit_host = clean_opt(host_override).or_else(|| env_non_empty("RIFF_HOST"));
    let explicit_model = clean_opt(model_override).or_else(|| env_non_empty("RIFF_MODEL"));
    let sess_host = sess_ctx.as_ref().and_then(|c| clean_opt(c.host.as_deref()));

    let host = explicit_host.or_else(|| sess_host.clone());
    let sess_matches = match (&host, &sess_host) {
        (Some(h), Some(sh)) => h == sh,
        _ => true,
    };

    if sess_matches {
        let (sess_model, turn_id, skills) = match sess_ctx {
            Some(c) => (clean_opt(c.model.as_deref()), c.turn_id, c.skills),
            None => (None, None, Vec::new()),
        };
        SessionTelemetryContext {
            host,
            model: explicit_model.or(sess_model),
            turn_id,
            skills,
        }
    } else {
        SessionTelemetryContext {
            host,
            model: explicit_model,
            turn_id: None,
            skills: Vec::new(),
        }
    }
}

/// Fast best-effort 12-char Git HEAD SHA reader. Reads `.git/HEAD` directly
/// when possible (`<0.2 ms`), falling back to `git rev-parse --short=12 HEAD`
/// only for packed refs or non-standard layouts.
pub fn read_git_short_head(workspace_root: &Path) -> Option<String> {
    let git_entry = workspace_root.join(".git");
    let git_dir = if git_entry.is_dir() {
        Some(git_entry)
    } else if git_entry.is_file() {
        let raw = std::fs::read_to_string(&git_entry).ok()?;
        let rel = raw.trim().strip_prefix("gitdir:")?.trim();
        let p = Path::new(rel);
        Some(if p.is_absolute() {
            p.to_path_buf()
        } else {
            workspace_root.join(p)
        })
    } else {
        None
    };

    if let Some(gdir) = git_dir
        && let Ok(head) = std::fs::read_to_string(gdir.join("HEAD"))
    {
        let trimmed = head.trim();
        if let Some(sha) = sanitize_short_sha(trimmed) {
            return Some(sha);
        }
        if let Some(ref_name) = trimmed.strip_prefix("ref:").map(str::trim) {
            if let Ok(ref_val) = std::fs::read_to_string(gdir.join(ref_name))
                && let Some(sha) = sanitize_short_sha(&ref_val)
            {
                return Some(sha);
            }
            // Linked worktree ref may live under commondir.
            if let Ok(common) = std::fs::read_to_string(gdir.join("commondir")) {
                let cpath = Path::new(common.trim());
                let resolved = if cpath.is_absolute() {
                    cpath.to_path_buf()
                } else {
                    gdir.join(cpath)
                };
                if let Ok(ref_val) = std::fs::read_to_string(resolved.join(ref_name))
                    && let Some(sha) = sanitize_short_sha(&ref_val)
                {
                    return Some(sha);
                }
            }
        }
    }

    let out = std::process::Command::new("git")
        .args([
            "-C",
            &workspace_root.to_string_lossy(),
            "rev-parse",
            "--short=12",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    sanitize_short_sha(&String::from_utf8_lossy(&out.stdout))
}

fn telemetry_record_skill_reads_enabled() -> bool {
    riff_core::runtime::config()
        .map(|c| c.telemetry_settings().record_skill_reads())
        .unwrap_or(true)
}

fn telemetry_record_turn_summary_enabled() -> bool {
    riff_core::runtime::config()
        .map(|c| c.telemetry_settings().record_turn_summary())
        .unwrap_or(true)
}

fn apply_skill_reads_to_activity(
    activity: &mut SessionActivity,
    workspace_root: &Path,
    sid: &SessionId,
    refs: &[SkillReadRef],
) -> bool {
    let mut newly_added_events: Vec<&SkillReadRef> = Vec::new();
    for item in refs {
        let mut is_new = false;
        if !activity.skills_loaded.contains(&item.skill)
            && activity.skills_loaded.len() < MAX_SKILLS_PER_TURN
        {
            activity.skills_loaded.push(item.skill.clone());
            is_new = true;
        }
        if let Some(ref ref_file) = item.reference {
            let key = format!("{}:{ref_file}", item.skill);
            if !activity.skill_refs_loaded.contains(&key)
                && activity.skill_refs_loaded.len() < MAX_REFS_PER_TURN
            {
                activity.skill_refs_loaded.push(key);
                is_new = true;
            }
        }
        if is_new {
            newly_added_events.push(item);
        }
    }

    if !newly_added_events.is_empty() && telemetry_record_skill_reads_enabled() {
        let ws_hash = workspace_id(workspace_root);
        let ws_name = workspace_name(workspace_root);
        let now = unix_now();
        for item in &newly_added_events {
            let mut tags = Vec::new();
            if let Some(ref ref_file) = item.reference {
                tags.push(format!("ref:{ref_file}"));
            }
            if activity.skills_loaded.first().map(String::as_str) == Some(item.skill.as_str())
                && item.reference.is_none()
            {
                tags.push("role:primary".into());
            } else if item.reference.is_none() {
                tags.push("role:secondary".into());
            }
            record_event(TelemetryEvent {
                timestamp_unix: now,
                kind: EventKind::SkillRead,
                workspace_hash: ws_hash.clone(),
                workspace_name: ws_name.clone(),
                session_id: Some(sid.as_str().to_string()),
                turn_id: activity.turn_key.clone(),
                host: activity.host.clone(),
                model: activity.model.clone(),
                verdict: "LOADED".into(),
                skills: vec![item.skill.clone()],
                tags,
                ..Default::default()
            });
        }
    }

    !newly_added_events.is_empty()
}

/// Records the workspace content digest at the start of a user turn
/// (`UserPromptSubmit` on Claude Code/Codex, `PreInvocation[invocationNum==0]`
/// on Antigravity) and resets per-turn accumulators for the new turn.
pub fn record_turn_baseline(
    cwd: &Path,
    session_override: Option<&str>,
    turn_key: Option<&str>,
) -> Result<SessionActivity, String> {
    record_turn_baseline_with_context(
        cwd,
        session_override,
        TurnContext {
            host: None,
            model: None,
            turn_key,
        },
    )
}

pub fn record_turn_baseline_with_context(
    cwd: &Path,
    session_override: Option<&str>,
    ctx: TurnContext<'_>,
) -> Result<SessionActivity, String> {
    let workspace_root = resolve_workspace_root(cwd);
    let snap = compute_digest(&workspace_root)?;
    let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
    let path = activity_path(&sid, &workspace_root);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();

    let git_base = snap
        .is_git
        .then(|| read_git_short_head(&workspace_root))
        .flatten();

    let mut locked = Locked::<SessionActivity>::open(path)
        .map_err(|e| format!("cannot lock session activity: {e}"))?;
    locked.value.baseline_digest = Some(snap.digest);
    locked.value.turn_key = clean_opt(ctx.turn_key);
    locked.value.turn_started_at_ms = Some(unix_now_ms());
    if let Some(h) = clean_opt(ctx.host) {
        locked.value.host = Some(h);
    }
    if let Some(m) = clean_opt(ctx.model) {
        locked.value.model = Some(m);
    }
    locked.value.git_base_sha = git_base;
    locked.value.mutated_workspace = false;
    locked.value.touched_paths.clear();
    locked.value.last_mutated_digest = None;
    locked.value.skills_loaded.clear();
    locked.value.skill_refs_loaded.clear();
    locked.value.write_ops = 0;
    locked.value.shell_ops = 0;
    locked.value.verify_runs = 0;
    locked.value.verify_fails = 0;
    locked.value.first_pass_verify = None;
    locked.value.last_verify_passed = None;
    locked.value.last_failed_probes.clear();
    locked.value.gate_blocks = 0;
    locked.value.circuit_breakers = 0;
    locked.value.weakening_detected = false;
    locked.value.turn_summary_emitted = false;
    locked.value.collision_warned = false;
    locked.value.updated_at = unix_now();
    let saved = locked.value.clone();
    locked
        .store()
        .map_err(|e| format!("cannot save session activity: {e}"))?;
    drop(locked);
    prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
    Ok(saved)
}

/// Records a `PostToolUse` event (legacy wrapper without host/model context).
pub fn record_post_tool_use(
    cwd: &Path,
    session_override: Option<&str>,
    turn_key: Option<&str>,
    tool_name: &str,
    touched_path: Option<&str>,
    shell_command: Option<&str>,
) -> Result<PostToolAction, String> {
    record_post_tool_use_with_context(
        cwd,
        session_override,
        TurnContext {
            host: None,
            model: None,
            turn_key,
        },
        tool_name,
        touched_path,
        shell_command,
        None,
    )
}

/// Records a `PostToolUse` event.
///
/// - Read / Skill tools run a pure in-memory skill-path check first. Non-skill
///   reads return `IgnoredTool` immediately with **zero filesystem I/O**.
/// - Write tools mark `mutated_workspace = true` immediately without invoking
///   `compute_digest` (`<2ms`). Absolute paths strictly outside `workspace_root`
///   do not taint the workspace.
/// - Shell tools extract skill reads **before** fast-skipping obvious read-only
///   commands so Codex `cat .../SKILL.md` is captured automatically; potentially
///   mutating commands compare `compute_digest` against `baseline_digest`.
#[allow(clippy::too_many_arguments)]
pub fn record_post_tool_use_with_context(
    cwd: &Path,
    session_override: Option<&str>,
    ctx: TurnContext<'_>,
    tool_name: &str,
    touched_path: Option<&str>,
    shell_command: Option<&str>,
    explicit_skill_name: Option<&str>,
) -> Result<PostToolAction, String> {
    if is_read_tool(tool_name) {
        let mut refs = Vec::new();
        if let Some(raw_skill) = explicit_skill_name.map(str::trim)
            && is_valid_skill_slug(raw_skill)
        {
            refs.push(SkillReadRef {
                skill: raw_skill.to_string(),
                reference: None,
            });
        }
        if let Some(path_str) = touched_path.map(str::trim).filter(|s| !s.is_empty()) {
            for r in extract_skill_reads(path_str) {
                if !refs.contains(&r) {
                    refs.push(r);
                }
            }
        }
        if refs.is_empty() {
            return Ok(PostToolAction::IgnoredTool);
        }

        let workspace_root = resolve_workspace_root(cwd);
        let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
        let path = activity_path(&sid, &workspace_root);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let mut locked = Locked::<SessionActivity>::open(path)
            .map_err(|e| format!("cannot lock session activity: {e}"))?;
        if let Some(tk) = clean_opt(ctx.turn_key) {
            locked.value.turn_key = Some(tk);
        }
        if let Some(h) = clean_opt(ctx.host) {
            locked.value.host = Some(h);
        }
        if let Some(m) = clean_opt(ctx.model) {
            locked.value.model = Some(m);
        }
        if locked.value.turn_started_at_ms.is_none() {
            locked.value.turn_started_at_ms = Some(unix_now_ms());
        }
        apply_skill_reads_to_activity(&mut locked.value, &workspace_root, &sid, &refs);
        locked.value.updated_at = unix_now();
        locked
            .store()
            .map_err(|e| format!("cannot save session activity: {e}"))?;
        drop(locked);
        prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
        return Ok(PostToolAction::RecordedSkillRead);
    }

    if is_write_tool(tool_name) {
        let workspace_root = resolve_workspace_root(cwd);
        let rel_touched = match touched_path.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match classify_touched_path(&workspace_root, raw) {
                TouchedPath::Inside(rel) => Some(rel),
                TouchedPath::Outside => return Ok(PostToolAction::OutsideWorkspaceWrite),
            },
            None => None,
        };

        let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
        let path = activity_path(&sid, &workspace_root);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let mut locked = Locked::<SessionActivity>::open(path)
            .map_err(|e| format!("cannot lock session activity: {e}"))?;
        locked.value.mutated_workspace = true;
        locked.value.last_verify_passed = None;
        locked.value.write_ops = locked.value.write_ops.saturating_add(1);
        if let Some(tk) = clean_opt(ctx.turn_key) {
            locked.value.turn_key = Some(tk);
        }
        if let Some(h) = clean_opt(ctx.host) {
            locked.value.host = Some(h);
        }
        if let Some(m) = clean_opt(ctx.model) {
            locked.value.model = Some(m);
        }
        if locked.value.turn_started_at_ms.is_none() {
            locked.value.turn_started_at_ms = Some(unix_now_ms());
        }
        if let Some(rel) = rel_touched
            && locked.value.touched_paths.len() < MAX_TOUCHED_PATHS
        {
            locked.value.touched_paths.insert(rel);
        }
        let warn_msg = if !locked.value.collision_warned {
            detect_concurrent_session_collision(&workspace_root, &sid).map(|collision| {
                locked.value.collision_warned = true;
                format_collision_warning(&workspace_root, &collision)
            })
        } else {
            None
        };
        locked.value.updated_at = unix_now();
        locked
            .store()
            .map_err(|e| format!("cannot save session activity: {e}"))?;
        drop(locked);
        if let Some(msg) = warn_msg {
            eprintln!("{msg}");
        }
        prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
        return Ok(PostToolAction::MarkedWriteTool);
    }

    if is_shell_tool(tool_name) {
        let cmd = shell_command.unwrap_or("");
        let skill_refs = extract_skill_reads(cmd);

        if is_obvious_readonly_shell_command(cmd) {
            if skill_refs.is_empty() {
                return Ok(PostToolAction::SkippedReadOnlyShell);
            }
            let workspace_root = resolve_workspace_root(cwd);
            let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
            let path = activity_path(&sid, &workspace_root);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            let mut locked = Locked::<SessionActivity>::open(path)
                .map_err(|e| format!("cannot lock session activity: {e}"))?;
            if let Some(tk) = clean_opt(ctx.turn_key) {
                locked.value.turn_key = Some(tk);
            }
            if let Some(h) = clean_opt(ctx.host) {
                locked.value.host = Some(h);
            }
            if let Some(m) = clean_opt(ctx.model) {
                locked.value.model = Some(m);
            }
            if locked.value.turn_started_at_ms.is_none() {
                locked.value.turn_started_at_ms = Some(unix_now_ms());
            }
            locked.value.shell_ops = locked.value.shell_ops.saturating_add(1);
            apply_skill_reads_to_activity(&mut locked.value, &workspace_root, &sid, &skill_refs);
            locked.value.updated_at = unix_now();
            locked
                .store()
                .map_err(|e| format!("cannot save session activity: {e}"))?;
            drop(locked);
            prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
            return Ok(PostToolAction::RecordedSkillRead);
        }

        let workspace_root = resolve_workspace_root(cwd);
        let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
        let path = activity_path(&sid, &workspace_root);
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let mut locked = Locked::<SessionActivity>::open(path)
            .map_err(|e| format!("cannot lock session activity: {e}"))?;
        if let Some(tk) = clean_opt(ctx.turn_key) {
            locked.value.turn_key = Some(tk);
        }
        if let Some(h) = clean_opt(ctx.host) {
            locked.value.host = Some(h);
        }
        if let Some(m) = clean_opt(ctx.model) {
            locked.value.model = Some(m);
        }
        if locked.value.turn_started_at_ms.is_none() {
            locked.value.turn_started_at_ms = Some(unix_now_ms());
        }
        locked.value.shell_ops = locked.value.shell_ops.saturating_add(1);
        if !skill_refs.is_empty() {
            apply_skill_reads_to_activity(&mut locked.value, &workspace_root, &sid, &skill_refs);
        }

        let snap = compute_digest(&workspace_root)?;
        let mutated = match locked.value.baseline_digest.as_deref() {
            Some(base) => snap.digest != base,
            None => !snap.changed_paths.is_empty(),
        };

        if mutated {
            locked.value.mutated_workspace = true;
            locked.value.last_verify_passed = None;
            locked.value.last_mutated_digest = Some(snap.digest);
            let warn_msg = if !locked.value.collision_warned {
                detect_concurrent_session_collision(&workspace_root, &sid).map(|collision| {
                    locked.value.collision_warned = true;
                    format_collision_warning(&workspace_root, &collision)
                })
            } else {
                None
            };
            locked.value.updated_at = unix_now();
            locked
                .store()
                .map_err(|e| format!("cannot save session activity: {e}"))?;
            drop(locked);
            if let Some(msg) = warn_msg {
                eprintln!("{msg}");
            }
            prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
            return Ok(PostToolAction::MarkedShellMutation);
        }

        if locked.value.baseline_digest.is_none() {
            locked.value.baseline_digest = Some(snap.digest);
        }
        locked.value.updated_at = unix_now();
        let _ = locked.store();
        drop(locked);
        prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
        if !skill_refs.is_empty() {
            return Ok(PostToolAction::RecordedSkillRead);
        }
        return Ok(PostToolAction::ShellUnchanged);
    }

    Ok(PostToolAction::IgnoredTool)
}

/// Reads host/model/turn/skill attribution for the current `(session_id, workspace)`
/// without creating or locking any state file.
///
/// When `session_override` is `None`, the resolved session fell back to a `cwd-...`
/// slot, and the direct lookup has no `host`, falls back **only for telemetry
/// attribution** (never for [`query_session_mutated`] gate safety) to the unique
/// fresh (<= 5 min) active (unsettled) named-session activity file in the same
/// `workspace_hash`. Mirrors [`resolve_writable_activity_path_at`]: when zero or
/// `>= 2` fresh active sessions exist in the workspace (ambiguous), returns `None`
/// so no `turn_id` or skill attribution is guessed across concurrent sessions.
pub fn read_session_telemetry_context(
    cwd: &Path,
    session_override: Option<&str>,
) -> Option<SessionTelemetryContext> {
    read_session_telemetry_context_at(cwd, session_override, unix_now())
}

fn read_session_telemetry_context_at(
    cwd: &Path,
    session_override: Option<&str>,
    now_unix: u64,
) -> Option<SessionTelemetryContext> {
    let workspace_root = resolve_workspace_root(cwd);
    let now_time = UNIX_EPOCH + Duration::from_secs(now_unix);
    let sid = SessionId::resolve(session_override, &workspace_root, now_time);
    let direct = read_activity_file(&activity_path(&sid, &workspace_root));

    if let Some(ref act) = direct
        && clean_opt(act.host.as_deref()).is_some()
    {
        return Some(SessionTelemetryContext {
            host: clean_opt(act.host.as_deref()),
            model: clean_opt(act.model.as_deref()),
            turn_id: act.turn_key.clone(),
            skills: act.skills_loaded.clone(),
        });
    }

    if clean_opt(session_override).is_none()
        && sid.as_str().starts_with("cwd-")
        && let Some(path) = find_unique_active_named_session_path_at(&workspace_root, now_unix)
        && let Some(act) = read_activity_file(&path)
        && clean_opt(act.host.as_deref()).is_some()
    {
        return Some(SessionTelemetryContext {
            host: clean_opt(act.host.as_deref()),
            model: clean_opt(act.model.as_deref()),
            turn_id: act.turn_key,
            skills: act.skills_loaded,
        });
    }

    direct.map(|act| SessionTelemetryContext {
        host: clean_opt(act.host.as_deref()),
        model: clean_opt(act.model.as_deref()),
        turn_id: act.turn_key,
        skills: act.skills_loaded,
    })
}

/// Returns the unique fresh (`<= 5 min`), unsettled named-session activity path
/// for `workspace_root`, or `None` when zero or `>= 2` fresh active sessions
/// exist in the same workspace (preventing cross-session misattribution).
fn find_unique_active_named_session_path_at(
    workspace_root: &Path,
    now_unix: u64,
) -> Option<PathBuf> {
    let entries = std::fs::read_dir(session_activity_dir()).ok()?;
    let suffix = format!("-{}.json", workspace_id(workspace_root));
    let cutoff = now_unix.saturating_sub(TELEMETRY_FALLBACK_MAX_AGE_SECS);
    let mut candidate: Option<PathBuf> = None;

    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.ends_with(&suffix) || name_str.starts_with("cwd-") {
            continue;
        }
        let path = entry.path();
        let Some(act) = read_activity_file(&path) else {
            continue;
        };
        if act.updated_at < cutoff || act.turn_summary_emitted {
            continue;
        }
        if candidate.is_some() {
            return None;
        }
        candidate = Some(path);
    }

    candidate
}

fn has_unverified_mutations(act: &SessionActivity) -> bool {
    act.mutated_workspace && !act.turn_summary_emitted && act.last_verify_passed != Some(true)
}

/// Detects whether another fresh, non-expired `SessionActivity` file for a
/// *different* `session_id` currently has unverified mutations in the same
/// `workspace_hash`. Purely diagnostic (non-blocking).
pub fn detect_concurrent_session_collision(
    workspace_root: &Path,
    current_session: &SessionId,
) -> Option<ConcurrentSessionCollision> {
    detect_concurrent_session_collision_at(workspace_root, current_session, unix_now())
}

pub fn detect_concurrent_session_collision_at(
    workspace_root: &Path,
    current_session: &SessionId,
    now_unix: u64,
) -> Option<ConcurrentSessionCollision> {
    let entries = std::fs::read_dir(session_activity_dir()).ok()?;
    let ws_hash = workspace_id(workspace_root);
    let suffix = format!("-{ws_hash}.json");
    let current_file = format!("{}-{ws_hash}.json", current_session.as_str());
    let cutoff = now_unix.saturating_sub(CONCURRENT_COLLISION_MAX_AGE_SECS);

    let mut newest: Option<ConcurrentSessionCollision> = None;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.ends_with(&suffix) || name_str == current_file {
            continue;
        }
        let Some(act) = read_activity_file(&entry.path()) else {
            continue;
        };
        if act.updated_at < cutoff || !has_unverified_mutations(&act) {
            continue;
        }
        let other_sid = name_str
            .strip_suffix(&suffix)
            .unwrap_or(name_str)
            .to_string();
        let replace = newest.as_ref().is_none_or(|prev| {
            (act.updated_at, other_sid.as_str())
                > (prev.other_updated_at, prev.other_session_id.as_str())
        });
        if replace {
            newest = Some(ConcurrentSessionCollision {
                other_session_id: other_sid,
                other_host: clean_opt(act.host.as_deref()),
                other_updated_at: act.updated_at,
            });
        }
    }
    newest
}

pub fn format_collision_warning(
    workspace_root: &Path,
    collision: &ConcurrentSessionCollision,
) -> String {
    let project = workspace_name(workspace_root).unwrap_or_else(|| workspace_id(workspace_root));
    match collision.other_host.as_deref() {
        Some(host) => format!(
            "riff: warning: concurrent shared-worktree mutation in `{project}` (active unverified session `{}` on `{host}`); isolate parallel writers in separate git worktrees.",
            collision.other_session_id
        ),
        None => format!(
            "riff: warning: concurrent shared-worktree mutation in `{project}` (active unverified session `{}`); isolate parallel writers in separate git worktrees.",
            collision.other_session_id
        ),
    }
}

/// Resolves an existing writable `SessionActivity` path for outcome recording.
///
/// Mirrors [`read_session_telemetry_context_at`]: when `session_override` is
/// `None` and `SessionId::resolve` yields a `cwd-*` fallback (e.g. Antigravity
/// shell/MCP subprocesses where `ANTIGRAVITY_CONVERSATION_ID` is not exported),
/// falls back to the unique fresh unsettled named-session file in the same
/// workspace (`<= 5 min`). If zero or >=2 concurrent active sessions exist,
/// returns `None` to avoid cross-session misattribution.
fn resolve_writable_activity_path_at(
    workspace_root: &Path,
    session_override: Option<&str>,
    now_unix: u64,
) -> Option<PathBuf> {
    let now_time = UNIX_EPOCH + Duration::from_secs(now_unix);
    let sid = SessionId::resolve(session_override, workspace_root, now_time);
    let direct = activity_path(&sid, workspace_root);
    if direct.is_file() {
        return Some(direct);
    }

    if clean_opt(session_override).is_some() || !sid.as_str().starts_with("cwd-") {
        return None;
    }

    find_unique_active_named_session_path_at(workspace_root, now_unix)
}

/// Updates an existing `SessionActivity` after a `riff verify run` completes.
/// Does nothing if no active session file exists (preserving three-state
/// attribution when `riff verify` is run manually from a standalone shell).
pub fn record_verify_outcome_in_session(
    workspace_root: &Path,
    session_override: Option<&str>,
    passed: bool,
    failed_probes: &[String],
    weakening_detected: bool,
) {
    record_verify_outcome_in_session_at(
        workspace_root,
        session_override,
        passed,
        failed_probes,
        weakening_detected,
        unix_now(),
    );
}

fn record_verify_outcome_in_session_at(
    workspace_root: &Path,
    session_override: Option<&str>,
    passed: bool,
    failed_probes: &[String],
    weakening_detected: bool,
    now_unix: u64,
) {
    let Some(path) = resolve_writable_activity_path_at(workspace_root, session_override, now_unix)
    else {
        return;
    };
    if let Ok(mut locked) = Locked::<SessionActivity>::open(path) {
        locked.value.verify_runs = locked.value.verify_runs.saturating_add(1);
        if locked.value.first_pass_verify.is_none() {
            locked.value.first_pass_verify = Some(passed);
        }
        locked.value.last_verify_passed = Some(passed);
        if !passed {
            locked.value.verify_fails = locked.value.verify_fails.saturating_add(1);
            locked.value.last_failed_probes = failed_probes
                .iter()
                .take(MAX_FAILED_PROBES_PER_TURN)
                .cloned()
                .collect();
        }
        if weakening_detected {
            locked.value.weakening_detected = true;
        }
        locked.value.updated_at = now_unix;
        let _ = locked.store();
    }
}

/// Updates an existing `SessionActivity` when a delivery gate blocks or trips
/// the stop-hook circuit breaker.
pub fn record_gate_outcome_in_session(
    workspace_root: &Path,
    session_override: Option<&str>,
    blocked: bool,
    circuit_breaker: bool,
    weakening_detected: bool,
) {
    record_gate_outcome_in_session_at(
        workspace_root,
        session_override,
        blocked,
        circuit_breaker,
        weakening_detected,
        unix_now(),
    );
}

fn record_gate_outcome_in_session_at(
    workspace_root: &Path,
    session_override: Option<&str>,
    blocked: bool,
    circuit_breaker: bool,
    weakening_detected: bool,
    now_unix: u64,
) {
    if !blocked && !circuit_breaker && !weakening_detected {
        return;
    }
    let Some(path) = resolve_writable_activity_path_at(workspace_root, session_override, now_unix)
    else {
        return;
    };
    if let Ok(mut locked) = Locked::<SessionActivity>::open(path) {
        if blocked {
            locked.value.gate_blocks = locked.value.gate_blocks.saturating_add(1);
        }
        if circuit_breaker {
            locked.value.circuit_breakers = locked.value.circuit_breakers.saturating_add(1);
        }
        if weakening_detected {
            locked.value.weakening_detected = true;
        }
        locked.value.updated_at = now_unix;
        let _ = locked.store();
    }
}

/// Emits at most one `EventKind::TurnSummary` for the active turn when a host
/// `Stop` hook settles (`Allow` / `Warn` / `DegradedAllow`).
///
/// Works even in repositories WITHOUT `.riff/verify.toml` so skill-only
/// projects produce skill activation and turn telemetry. Trivial read-only chat
/// turns with zero skills, zero mutations, zero verifications, and zero gate
/// blocks are skipped to keep `events.jsonl` high-signal.
pub fn emit_turn_summary_once(
    cwd: &Path,
    session_override: Option<&str>,
    host: Option<&str>,
    model: Option<&str>,
    settled_verdict: &str,
) -> bool {
    if !telemetry_record_turn_summary_enabled() {
        return false;
    }
    let workspace_root = resolve_workspace_root(cwd);
    let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
    let path = activity_path(&sid, &workspace_root);
    if !path.is_file() {
        return false;
    }

    let Ok(mut locked) = Locked::<SessionActivity>::open(path) else {
        return false;
    };
    if locked.value.turn_summary_emitted {
        return false;
    }
    let has_signal = locked.value.mutated_workspace
        || !locked.value.skills_loaded.is_empty()
        || locked.value.verify_runs > 0
        || locked.value.gate_blocks > 0
        || locked.value.circuit_breakers > 0;
    if !has_signal {
        return false;
    }

    if let Some(h) = clean_opt(host) {
        locked.value.host = Some(h);
    }
    if let Some(m) = clean_opt(model) {
        locked.value.model = Some(m);
    }

    locked.value.turn_summary_emitted = true;
    locked.value.updated_at = unix_now();
    let act = locked.value.clone();
    if locked.store().is_err() {
        return false;
    }
    drop(locked);

    let duration_ms = act
        .turn_started_at_ms
        .map(|start| unix_now_ms().saturating_sub(start));
    let git_head_sha = read_git_short_head(&workspace_root);

    let verdict = if act.circuit_breakers > 0 || settled_verdict == "DEGRADED" {
        "DEGRADED"
    } else if act.verify_runs > 0 {
        if act.verify_fails == 0 || settled_verdict == "PASS" {
            "PASS"
        } else {
            "FAIL"
        }
    } else {
        "NO_VERIFY"
    };

    let mut tags = Vec::new();
    if act.mutated_workspace {
        tags.push("mutated:true".into());
    } else {
        tags.push("mutated:false".into());
    }
    if act.weakening_detected {
        tags.push("test_weakening".into());
    }
    if act.circuit_breakers > 0 {
        tags.push("stop_gate_circuit_breaker".into());
    }
    if act.verify_fails >= 2 || act.gate_blocks >= 2 {
        tags.push("high_rework".into());
    }
    for ref_key in &act.skill_refs_loaded {
        tags.push(format!("skill_ref:{ref_key}"));
    }

    record_event(TelemetryEvent {
        timestamp_unix: unix_now(),
        kind: EventKind::TurnSummary,
        workspace_hash: workspace_id(&workspace_root),
        workspace_name: workspace_name(&workspace_root),
        workspace_digest: act.last_mutated_digest.or(act.baseline_digest),
        session_id: Some(sid.as_str().to_string()),
        turn_id: act.turn_key,
        host: act.host,
        model: act.model,
        verdict: verdict.into(),
        skills: act.skills_loaded.clone(),
        failed_items: act.last_failed_probes,
        tags,
        duration_ms,
        note: None,
        metrics: Some(TurnMetrics {
            mutated_workspace: act.mutated_workspace,
            skill_reads: act.skills_loaded.len() as u32,
            ref_reads: act.skill_refs_loaded.len() as u32,
            write_ops: act.write_ops,
            shell_ops: act.shell_ops,
            verify_runs: act.verify_runs,
            verify_fails: act.verify_fails,
            first_pass_verify: act.first_pass_verify,
            gate_blocks: act.gate_blocks,
            circuit_breakers: act.circuit_breakers,
            weakening_detected: act.weakening_detected,
            git_base_sha: act.git_base_sha,
            git_head_sha,
        }),
        ..Default::default()
    });
    true
}

/// Records an externally tracked turn summary (e.g., Pi's in-process `agent_settled`
/// extension hook), optionally also emitting `SkillRead` events for loaded skills.
pub fn record_external_turn_summary(cwd: &Path, input: ExternalTurnSummaryInput) -> bool {
    if !telemetry_record_turn_summary_enabled() {
        return false;
    }
    let clean_skills: Vec<String> = input
        .skills
        .into_iter()
        .filter(|s| is_valid_skill_slug(s))
        .take(MAX_SKILLS_PER_TURN)
        .collect();
    let has_signal = input.mutated_workspace
        || !clean_skills.is_empty()
        || input.verify_runs > 0
        || input.gate_blocks > 0
        || input.circuit_breakers > 0;
    if !has_signal {
        return false;
    }

    let workspace_root = resolve_workspace_root(cwd);
    let sid = SessionId::resolve(
        input.session_id.as_deref(),
        &workspace_root,
        SystemTime::now(),
    );
    let ws_hash = workspace_id(&workspace_root);
    let ws_name = workspace_name(&workspace_root);
    let now = unix_now();
    let host = clean_opt(input.host.as_deref()).or_else(|| Some("pi".into()));
    let model = clean_opt(input.model.as_deref());
    let turn_id = clean_opt(input.turn_id.as_deref());

    if telemetry_record_skill_reads_enabled() {
        for (idx, skill) in clean_skills.iter().enumerate() {
            record_event(TelemetryEvent {
                timestamp_unix: now,
                kind: EventKind::SkillRead,
                workspace_hash: ws_hash.clone(),
                workspace_name: ws_name.clone(),
                session_id: Some(sid.as_str().to_string()),
                turn_id: turn_id.clone(),
                host: host.clone(),
                model: model.clone(),
                verdict: "LOADED".into(),
                skills: vec![skill.clone()],
                tags: vec![if idx == 0 {
                    "role:primary".into()
                } else {
                    "role:secondary".into()
                }],
                ..Default::default()
            });
        }
    }

    let git_head_sha = input
        .git_head_sha
        .as_deref()
        .and_then(sanitize_short_sha)
        .or_else(|| read_git_short_head(&workspace_root));
    let git_base_sha = input.git_base_sha.as_deref().and_then(sanitize_short_sha);

    let verdict = input.verdict.unwrap_or_else(|| {
        if input.circuit_breakers > 0 {
            "DEGRADED".into()
        } else if input.verify_runs > 0 {
            if input.verify_fails == 0 {
                "PASS".into()
            } else {
                "FAIL".into()
            }
        } else {
            "NO_VERIFY".into()
        }
    });

    let mut tags = vec![if input.mutated_workspace {
        "mutated:true".into()
    } else {
        "mutated:false".into()
    }];
    if input.weakening_detected {
        tags.push("test_weakening".into());
    }
    if input.circuit_breakers > 0 {
        tags.push("stop_gate_circuit_breaker".into());
    }
    if input.verify_fails >= 2 || input.gate_blocks >= 2 {
        tags.push("high_rework".into());
    }
    for ref_key in input.skill_refs.iter().take(MAX_REFS_PER_TURN) {
        tags.push(format!("skill_ref:{ref_key}"));
    }

    record_event(TelemetryEvent {
        timestamp_unix: now,
        kind: EventKind::TurnSummary,
        workspace_hash: ws_hash,
        workspace_name: ws_name,
        session_id: Some(sid.as_str().to_string()),
        turn_id,
        host,
        model,
        verdict,
        skills: clean_skills.clone(),
        failed_items: input
            .failed_probes
            .into_iter()
            .take(MAX_FAILED_PROBES_PER_TURN)
            .collect(),
        tags,
        duration_ms: input.duration_ms,
        metrics: Some(TurnMetrics {
            mutated_workspace: input.mutated_workspace,
            skill_reads: clean_skills.len() as u32,
            ref_reads: input.skill_refs.len().min(MAX_REFS_PER_TURN) as u32,
            write_ops: input.write_ops,
            shell_ops: input.shell_ops,
            verify_runs: input.verify_runs,
            verify_fails: input.verify_fails,
            first_pass_verify: input.first_pass_verify,
            gate_blocks: input.gate_blocks,
            circuit_breakers: input.circuit_breakers,
            weakening_detected: input.weakening_detected,
            git_base_sha,
            git_head_sha,
        }),
        ..Default::default()
    });
    true
}

/// Returns three-state session mutation attribution for `(session_id, workspace_id)`:
/// - `Some(true)` if the session mutated the workspace in the current turn,
/// - `Some(false)` if a turn baseline was recorded and no workspace mutation occurred,
/// - `None` if no session activity file exists (unknown/legacy fallback).
pub fn query_session_mutated(cwd: &Path, session_override: Option<&str>) -> Option<bool> {
    let activity = read_session_activity(cwd, session_override)?;
    if activity.mutated_workspace {
        Some(true)
    } else if activity.baseline_digest.is_some() {
        Some(false)
    } else {
        None
    }
}

fn read_activity_file(path: &Path) -> Option<SessionActivity> {
    if !path.is_file() {
        return None;
    }
    let activity: SessionActivity = peek_json(path);
    if activity.updated_at == 0 && activity.baseline_digest.is_none() && !activity.mutated_workspace
    {
        return None;
    }
    Some(activity)
}

pub fn read_session_activity(
    cwd: &Path,
    session_override: Option<&str>,
) -> Option<SessionActivity> {
    let workspace_root = resolve_workspace_root(cwd);
    let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
    let path = activity_path(&sid, &workspace_root);
    read_activity_file(&path)
}

pub fn clear_session_activity(cwd: &Path, session_override: Option<&str>) {
    let workspace_root = resolve_workspace_root(cwd);
    let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
    let path = activity_path(&sid, &workspace_root);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(riff_core::state::lock_path(&path));
}

enum TouchedPath {
    Inside(String),
    Outside,
}

fn classify_touched_path(workspace_root: &Path, raw: &str) -> TouchedPath {
    let candidate = Path::new(raw);
    if !candidate.is_absolute() {
        let norm = raw.trim_start_matches("./").replace('\\', "/");
        return TouchedPath::Inside(norm);
    }

    let canon_root =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let resolved = canonicalize_or_ancestor(candidate);
    if let Ok(rel) = resolved.strip_prefix(&canon_root) {
        let norm = rel.to_string_lossy().replace('\\', "/");
        TouchedPath::Inside(if norm.is_empty() { ".".into() } else { norm })
    } else {
        TouchedPath::Outside
    }
}

fn canonicalize_or_ancestor(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        cur = parent;
    }
    let mut base = std::fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    base
}

/// Strictly conservative fast-skip classifier for shell commands that are
/// unambiguously read-only. Any redirection, command chaining, subshell, or
/// unrecognized binary returns `false` so callers verify via `compute_digest`.
pub fn is_obvious_readonly_shell_command(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.contains('>')
        || trimmed.contains('<')
        || trimmed.contains('`')
        || trimmed.contains("$(")
        || trimmed.contains(';')
        || trimmed.contains('&')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return false;
    }

    let Some(segments) = split_unquoted_pipes(trimmed) else {
        return false;
    };
    if segments.is_empty() {
        return false;
    }

    segments
        .iter()
        .all(|seg| is_readonly_pipeline_segment(seg.trim()))
}

fn split_unquoted_pipes(input: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            current.push(ch);
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            current.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            current.push(ch);
            continue;
        }
        if ch == '|' && !in_single && !in_double {
            let trimmed = current.trim();
            if trimmed.is_empty() {
                return None;
            }
            segments.push(trimmed.to_string());
            current.clear();
            continue;
        }
        current.push(ch);
    }

    if in_single || in_double || escaped {
        return None;
    }
    let trimmed = current.trim();
    if trimmed.is_empty() {
        return None;
    }
    segments.push(trimmed.to_string());
    Some(segments)
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

fn is_readonly_pipeline_segment(seg: &str) -> bool {
    let tokens: Vec<&str> = seg.split_whitespace().collect();
    let mut idx = 0;
    while idx < tokens.len() && is_env_assignment(tokens[idx]) {
        idx += 1;
    }
    if idx >= tokens.len() {
        return false;
    }
    let bin = tokens[idx];
    let args = &tokens[idx + 1..];

    match bin {
        "git" => is_readonly_git_command(args),
        "riff" => is_readonly_riff_command(args),
        "env" => args.is_empty(),
        "tree" => !args.iter().any(|a| {
            *a == "-o" || a.starts_with("-o") || *a == "--output" || a.starts_with("--output=")
        }),
        "sort" => !args
            .iter()
            .any(|a| *a == "-o" || *a == "--output" || a.starts_with("--output=")),
        "find" => !args.iter().any(|a| {
            matches!(
                *a,
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "fd" => !args
            .iter()
            .any(|a| *a == "-x" || *a == "-X" || *a == "--exec" || *a == "--exec-batch"),
        "rg" | "grep" | "egrep" | "fgrep" | "ls" | "ll" | "la" | "cat" | "head" | "tail" | "wc"
        | "pwd" | "which" | "type" | "file" | "stat" | "readlink" | "realpath" | "basename"
        | "dirname" | "echo" | "printf" | "true" | "false" | "test" | "[" | "cut" | "tr" | "nl"
        | "bat" | "du" | "df" | "free" | "uname" | "whoami" | "id" | "date" | "printenv" | "ps"
        | "pgrep" => true,
        _ => false,
    }
}

fn is_readonly_git_command(args: &[&str]) -> bool {
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        if args[i] == "-c" || args[i].starts_with("-c") {
            return false;
        }
        if matches!(args[i], "-C" | "--git-dir" | "--work-tree") {
            i += 2;
        } else {
            i += 1;
        }
    }
    let Some(&sub) = args.get(i) else {
        return false;
    };
    if !matches!(
        sub,
        "status"
            | "diff"
            | "log"
            | "show"
            | "rev-parse"
            | "ls-files"
            | "blame"
            | "describe"
            | "shortlog"
            | "grep"
            | "cat-file"
            | "merge-base"
    ) {
        return false;
    }
    !args[i + 1..]
        .iter()
        .any(|a| *a == "-o" || *a == "--output" || a.starts_with("--output="))
}

fn is_readonly_riff_command(args: &[&str]) -> bool {
    let Some(&sub) = args.first() else {
        return true;
    };
    match sub {
        "doctor" | "web" | "insights" | "version" | "--version" | "-V" | "--help" | "-h" => true,
        "verify" => !matches!(args.get(1).copied(), Some("init" | "trust")),
        "contract" => matches!(args.get(1).copied(), Some("check" | "--help" | "-h")),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::telemetry::read_events;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use std::process::Command;

    fn init_git_repo(dir: &Path) {
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(dir)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(dir.join("app.rs"), "pub fn x() -> i32 { 1 }\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "app.rs"])
                .current_dir(dir)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "init"])
                .current_dir(dir)
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn readonly_shell_classifier_skips_safe_reads_and_never_skips_mutations() {
        for cmd in [
            "git status",
            "git -C /tmp/repo diff --stat",
            "git log -n 10 --oneline | head -n 5",
            "git show HEAD:app.rs",
            "rg \"foo|bar\" src/ | wc -l",
            "grep -n pattern file.rs",
            "ls -la",
            "cat README.md | tail -n 20",
            "env",
            "tree -L 2",
            "riff doctor",
            "riff verify status",
            "riff web search -- rust",
        ] {
            assert!(
                is_obvious_readonly_shell_command(cmd),
                "expected read-only: {cmd}"
            );
        }

        for cmd in [
            "git status && rm -f app.rs",
            "cat app.rs > out.rs",
            "rg foo | tee out.txt",
            "git diff --output=evil.patch",
            "sed -i 's/a/b/' app.rs",
            "python3 -c 'open(\"app.rs\", \"w\").write(\"x\")'",
            "echo $(touch evil)",
            "find . -delete",
            "find . -fprintf out.txt %p",
            "find . -fprint0 out.txt",
            "env rm -f app.rs",
            "env FOO=1 python3 fix.py",
            "tree -o out.txt",
            "tree -oout.txt",
            "uniq a.txt b.txt",
            "less -o out.txt app.rs",
            "git -c core.pager=tee diff",
            "riff verify init",
            "git commit -m 'hi'",
            "cargo fmt",
        ] {
            assert!(
                !is_obvious_readonly_shell_command(cmd),
                "must NOT fast-skip potentially mutating command: {cmd}"
            );
        }
    }

    #[test]
    fn session_activity_tracks_three_states_write_tools_and_shell_mutations() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("sess-mut");
        let ws = scratch_dir("sess-mut-ws");
        let outside = scratch_dir("sess-mut-outside");
        init_git_repo(&ws);

        assert_eq!(query_session_mutated(&ws, Some("s1")), None);

        std::fs::write(ws.join("app.rs"), "pub fn x() -> i32 { 2 }\n").unwrap();

        record_turn_baseline(&ws, Some("s1"), Some("turn-1")).unwrap();
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(false));

        assert_eq!(
            record_post_tool_use(
                &ws,
                Some("s1"),
                Some("turn-1"),
                "Bash",
                None,
                Some("git status")
            )
            .unwrap(),
            PostToolAction::SkippedReadOnlyShell
        );
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(false));

        assert_eq!(
            record_post_tool_use(
                &ws,
                Some("s1"),
                Some("turn-1"),
                "Bash",
                None,
                Some("python3 -c 'print(1)'")
            )
            .unwrap(),
            PostToolAction::ShellUnchanged
        );
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(false));

        let outside_file = outside.join("plan.md");
        std::fs::write(&outside_file, "notes\n").unwrap();
        assert_eq!(
            record_post_tool_use(
                &ws,
                Some("s1"),
                Some("turn-1"),
                "write_file",
                Some(&outside_file.to_string_lossy()),
                None
            )
            .unwrap(),
            PostToolAction::OutsideWorkspaceWrite
        );
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(false));

        assert_eq!(
            record_post_tool_use(
                &ws,
                Some("s1"),
                Some("turn-1"),
                "Edit",
                Some(&ws.join("app.rs").to_string_lossy()),
                None
            )
            .unwrap(),
            PostToolAction::MarkedWriteTool
        );
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(true));
        let act = read_session_activity(&ws, Some("s1")).unwrap();
        assert!(act.touched_paths.contains("app.rs"), "{act:?}");

        record_turn_baseline(&ws, Some("s1"), Some("turn-2")).unwrap();
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(false));
        std::fs::write(ws.join("app.rs"), "pub fn x() -> i32 { 3 }\n").unwrap();
        assert_eq!(
            record_post_tool_use(
                &ws,
                Some("s1"),
                Some("turn-2"),
                "Bash",
                None,
                Some("sed -i 's/2/3/' app.rs")
            )
            .unwrap(),
            PostToolAction::MarkedShellMutation
        );
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(true));
        let act2 = read_session_activity(&ws, Some("s1")).unwrap();
        assert!(act2.last_mutated_digest.is_some());

        assert_eq!(query_session_mutated(&ws, Some("s2")), None);
    }

    #[test]
    fn skill_reads_and_turn_summary_emit_once_and_non_skill_reads_do_zero_disk_io() {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("sess-skills");
        let ws = scratch_dir("sess-skills-ws");
        init_git_repo(&ws);

        // Non-skill read_file BEFORE any turn baseline must NOT create a session file.
        assert_eq!(
            record_post_tool_use_with_context(
                &ws,
                Some("s-sk"),
                TurnContext {
                    host: Some("antigravity"),
                    model: Some("gemini-4-neon-medium"),
                    turn_key: Some("t-1"),
                },
                "read_file",
                Some("/tmp/random.rs"),
                None,
                None,
            )
            .unwrap(),
            PostToolAction::IgnoredTool
        );
        assert!(read_session_activity(&ws, Some("s-sk")).is_none());

        // Start turn baseline and observe skill reads via read_file + Codex Bash cat.
        record_turn_baseline_with_context(
            &ws,
            Some("s-sk"),
            TurnContext {
                host: Some("codex"),
                model: Some("gpt-6.3-astra"),
                turn_key: Some("t-1"),
            },
        )
        .unwrap();

        assert_eq!(
            record_post_tool_use_with_context(
                &ws,
                Some("s-sk"),
                TurnContext {
                    host: Some("codex"),
                    model: Some("gpt-6.3-astra"),
                    turn_key: Some("t-1"),
                },
                "Bash",
                None,
                Some("cat ~/.agents/skills/debugging-failures/SKILL.md"),
                None,
            )
            .unwrap(),
            PostToolAction::RecordedSkillRead
        );
        assert_eq!(
            record_post_tool_use_with_context(
                &ws,
                Some("s-sk"),
                TurnContext {
                    host: Some("codex"),
                    model: Some("gpt-6.3-astra"),
                    turn_key: Some("t-1"),
                },
                "read_file",
                Some("/root/.gemini/config/plugins/riff-web/skills/reviewing-code/references/security.md"),
                None,
                None,
            )
            .unwrap(),
            PostToolAction::RecordedSkillRead
        );
        // Skill reads are read-only; workspace must NOT be marked mutated.
        assert_eq!(query_session_mutated(&ws, Some("s-sk")), Some(false));

        record_verify_outcome_in_session(&ws, Some("s-sk"), false, &["unit-tests".into()], false);
        record_verify_outcome_in_session(&ws, Some("s-sk"), true, &[], false);
        record_gate_outcome_in_session(&ws, Some("s-sk"), true, false, false);

        assert!(emit_turn_summary_once(
            &ws,
            Some("s-sk"),
            Some("codex"),
            Some("gpt-6.3-astra"),
            "PASS",
        ));
        // Second call in the same turn MUST be an idempotent no-op.
        assert!(!emit_turn_summary_once(
            &ws,
            Some("s-sk"),
            Some("codex"),
            Some("gpt-6.3-astra"),
            "PASS",
        ));

        let events = read_events(Some(&workspace_id(&ws)));
        let skill_events: Vec<_> = events
            .iter()
            .filter(|e| e.kind == EventKind::SkillRead)
            .collect();
        let summaries: Vec<_> = events
            .iter()
            .filter(|e| e.kind == EventKind::TurnSummary)
            .collect();
        assert_eq!(skill_events.len(), 2);
        assert_eq!(summaries.len(), 1);
        let s = summaries[0];
        assert_eq!(s.host.as_deref(), Some("codex"));
        assert_eq!(s.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(s.skills, vec!["debugging-failures", "reviewing-code"]);
        let m = s.metrics.as_ref().unwrap();
        assert_eq!(m.verify_runs, 2);
        assert_eq!(m.verify_fails, 1);
        assert_eq!(m.first_pass_verify, Some(false));
        assert_eq!(m.gate_blocks, 1);
        assert_eq!(m.ref_reads, 1);
        assert!(m.git_base_sha.is_some());
        assert!(m.git_head_sha.is_some());
    }

    #[test]
    fn legacy_v042_session_activity_json_deserializes_without_error() {
        let raw = r#"{"baselineDigest":"ws-sha256:abc","turnKey":"t1","mutatedWorkspace":true,"touchedPaths":["a.rs"],"updatedAt":1760000000}"#;
        let parsed: SessionActivity = serde_json::from_str(raw).unwrap();
        assert!(parsed.mutated_workspace);
        assert_eq!(parsed.skills_loaded.len(), 0);
        assert_eq!(parsed.verify_runs, 0);
        assert!(!parsed.turn_summary_emitted);
    }

    #[test]
    fn telemetry_context_falls_back_to_fresh_unambiguous_workspace_session_without_affecting_gate_mutation_safety()
     {
        use riff_core::test_env::EnvVarGuard;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("sess-telemetry-fallback");
        let _riff = EnvVarGuard::unset("RIFF_SESSION");
        let _codex = EnvVarGuard::unset("CODEX_SESSION_ID");
        let _agy = EnvVarGuard::unset("ANTIGRAVITY_CONVERSATION_ID");
        let _host = EnvVarGuard::unset("RIFF_HOST");
        let _model = EnvVarGuard::unset("RIFF_MODEL");

        let ws = scratch_dir("sess-fb-ws");
        let other_ws = scratch_dir("sess-fb-other-ws");
        init_git_repo(&ws);
        init_git_repo(&other_ws);

        // Fresh session in a DIFFERENT workspace must never bleed into `ws`.
        let other_act = record_turn_baseline_with_context(
            &other_ws,
            Some("other-sess"),
            TurnContext {
                host: Some("codex"),
                model: Some("gpt-6.3-astra"),
                turn_key: Some("t-other"),
            },
        )
        .unwrap();
        assert!(
            read_session_telemetry_context_at(&ws, None, other_act.updated_at).is_none(),
            "other workspace session must not leak attribution"
        );

        // Record a fresh mutated session in `ws` under an explicit host session id (`s-...`).
        let ag_act = record_turn_baseline_with_context(
            &ws,
            Some("ag-conv-1"),
            TurnContext {
                host: Some("antigravity"),
                model: Some("gemini-4-neon-medium"),
                turn_key: Some("t-ag-1"),
            },
        )
        .unwrap();
        record_post_tool_use_with_context(
            &ws,
            Some("ag-conv-1"),
            TurnContext {
                host: Some("antigravity"),
                model: Some("gemini-4-neon-medium"),
                turn_key: Some("t-ag-1"),
            },
            "Edit",
            Some("app.rs"),
            None,
            None,
        )
        .unwrap();
        let now = ag_act.updated_at.max(unix_now());

        // Without session env / --session, telemetry falls back to the fresh workspace session.
        let fb = read_session_telemetry_context_at(&ws, None, now)
            .expect("expected fresh workspace session fallback");
        assert_eq!(fb.host.as_deref(), Some("antigravity"));
        assert_eq!(fb.model.as_deref(), Some("gemini-4-neon-medium"));
        assert_eq!(fb.turn_id.as_deref(), Some("t-ag-1"));

        // CRITICAL: gate mutation safety (`query_session_mutated`) must remain completely untouched.
        assert_eq!(query_session_mutated(&ws, Some("ag-conv-1")), Some(true));
        assert_eq!(query_session_mutated(&ws, None), None);

        // Explicit --session that has no activity file must NOT borrow another session's context.
        assert!(read_session_telemetry_context_at(&ws, Some("pi-unrelated"), now).is_none());

        // Exact 5-minute freshness boundary is included; 1 second past expires.
        let latest_ts = read_session_activity(&ws, Some("ag-conv-1"))
            .unwrap()
            .updated_at;
        assert!(
            read_session_telemetry_context_at(
                &ws,
                None,
                latest_ts + TELEMETRY_FALLBACK_MAX_AGE_SECS
            )
            .is_some()
        );
        assert!(
            read_session_telemetry_context_at(
                &ws,
                None,
                latest_ts + TELEMETRY_FALLBACK_MAX_AGE_SECS + 1
            )
            .is_none()
        );

        // A second concurrent active session in the SAME workspace — even with the SAME
        // `(host, model)` — makes fallback ambiguous -> returns None (no turn_id or skill bleed)!
        let ag2_act = record_turn_baseline_with_context(
            &ws,
            Some("ag-conv-2"),
            TurnContext {
                host: Some("antigravity"),
                model: Some("gemini-4-neon-medium"),
                turn_key: Some("t-ag-2"),
            },
        )
        .unwrap();
        record_post_tool_use_with_context(
            &ws,
            Some("ag-conv-2"),
            TurnContext {
                host: Some("antigravity"),
                model: Some("gemini-4-neon-medium"),
                turn_key: Some("t-ag-2"),
            },
            "Read",
            Some("skills/debugging-failures/SKILL.md"),
            None,
            None,
        )
        .unwrap();
        assert!(
            read_session_telemetry_context_at(&ws, None, ag2_act.updated_at).is_none(),
            "two concurrent active sessions in the same workspace (even same host/model) must return None"
        );

        // Once the first session settles (`turn_summary_emitted = true`), the second
        // active session becomes unique again and returns its own turn_id and skills cleanly.
        assert!(emit_turn_summary_once(
            &ws,
            Some("ag-conv-1"),
            Some("antigravity"),
            Some("gemini-4-neon-medium"),
            "PASS",
        ));
        let fb_unique =
            read_session_telemetry_context_at(&ws, None, ag2_act.updated_at.max(unix_now()))
                .expect("unique remaining active session should resolve");
        assert_eq!(fb_unique.host.as_deref(), Some("antigravity"));
        assert_eq!(fb_unique.model.as_deref(), Some("gemini-4-neon-medium"));
        assert_eq!(fb_unique.turn_id.as_deref(), Some("t-ag-2"));
        assert_eq!(fb_unique.skills, vec!["debugging-failures"]);

        // A second concurrent active session with a DIFFERENT (host, model) in the same workspace
        // within 5 minutes also makes attribution ambiguous -> fallback returns None.
        let cx_act = record_turn_baseline_with_context(
            &ws,
            Some("cx-conv-2"),
            TurnContext {
                host: Some("codex"),
                model: Some("gpt-6.3-astra"),
                turn_key: Some("t-cx-1"),
            },
        )
        .unwrap();
        assert!(
            read_session_telemetry_context_at(&ws, None, cx_act.updated_at).is_none(),
            "concurrent distinct hosts in the same workspace must not guess"
        );
    }

    #[test]
    fn resolve_telemetry_context_applies_precedence_and_prevents_cross_host_model_bleed() {
        use riff_core::test_env::EnvVarGuard;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _host = EnvVarGuard::unset("RIFF_HOST");
        let _model = EnvVarGuard::unset("RIFF_MODEL");

        let sess = SessionTelemetryContext {
            host: Some("antigravity".into()),
            model: Some("gemini-4-neon-medium".into()),
            turn_id: Some("t-1".into()),
            skills: vec!["debugging-failures".into()],
        };

        // Explicit host override without model must NOT inherit a different host's model/skills.
        let cross = resolve_telemetry_context(Some("pi"), None, Some(sess.clone()));
        assert_eq!(cross.host.as_deref(), Some("pi"));
        assert_eq!(cross.model, None);
        assert_eq!(cross.turn_id, None);
        assert!(cross.skills.is_empty());

        // Matching host override preserves session model/turn/skills when model override is absent.
        let same = resolve_telemetry_context(Some("antigravity"), None, Some(sess.clone()));
        assert_eq!(same.host.as_deref(), Some("antigravity"));
        assert_eq!(same.model.as_deref(), Some("gemini-4-neon-medium"));
        assert_eq!(same.turn_id.as_deref(), Some("t-1"));
        assert_eq!(same.skills, vec!["debugging-failures"]);

        // RIFF_HOST / RIFF_MODEL env vars apply when explicit overrides are None.
        {
            let _env_h = EnvVarGuard::set("RIFF_HOST", "pi");
            let _env_m = EnvVarGuard::set("RIFF_MODEL", "tokenflow/gpt-6.3-astra");
            let from_env = resolve_telemetry_context(None, None, Some(sess.clone()));
            assert_eq!(from_env.host.as_deref(), Some("pi"));
            assert_eq!(from_env.model.as_deref(), Some("tokenflow/gpt-6.3-astra"));

            // Explicit overrides beat env vars.
            let from_cli =
                resolve_telemetry_context(Some("codex"), Some("gpt-6.3-astra"), Some(sess));
            assert_eq!(from_cli.host.as_deref(), Some("codex"));
            assert_eq!(from_cli.model.as_deref(), Some("gpt-6.3-astra"));
        }
    }

    #[test]
    fn antigravity_cwd_fallback_records_verify_and_gate_outcomes_into_unique_active_session() {
        use riff_core::test_env::EnvVarGuard;

        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("sess-ag-fallback");
        let _riff = EnvVarGuard::unset("RIFF_SESSION");
        let _codex = EnvVarGuard::unset("CODEX_SESSION_ID");
        let _agy = EnvVarGuard::unset("ANTIGRAVITY_CONVERSATION_ID");

        let ws = scratch_dir("sess-ag-fallback-ws");
        init_git_repo(&ws);

        // Antigravity PreInvocation creates a named session file keyed by `conversationId`.
        let act = record_turn_baseline_with_context(
            &ws,
            Some("ag-conv-42"),
            TurnContext {
                host: Some("antigravity"),
                model: Some("gemini-4-neon-medium"),
                turn_key: Some("ag-turn-1"),
            },
        )
        .unwrap();

        // Inside the shell/MCP subprocess, no session env var is set -> `session_override = None`.
        record_verify_outcome_in_session_at(&ws, None, true, &[], false, act.updated_at + 10);
        record_gate_outcome_in_session_at(&ws, None, true, false, false, act.updated_at + 12);

        let updated = read_session_activity(&ws, Some("ag-conv-42")).unwrap();
        assert_eq!(updated.verify_runs, 1);
        assert_eq!(updated.verify_fails, 0);
        assert_eq!(updated.first_pass_verify, Some(true));
        assert_eq!(updated.last_verify_passed, Some(true));
        assert_eq!(updated.gate_blocks, 1);

        // A second verify run (failure) must preserve `first_pass_verify = Some(true)`.
        record_verify_outcome_in_session_at(
            &ws,
            None,
            false,
            &["unit".into()],
            false,
            act.updated_at + 20,
        );
        let updated2 = read_session_activity(&ws, Some("ag-conv-42")).unwrap();
        assert_eq!(updated2.verify_runs, 2);
        assert_eq!(updated2.verify_fails, 1);
        assert_eq!(updated2.first_pass_verify, Some(true));
        assert_eq!(updated2.last_verify_passed, Some(false));

        // Ambiguity safety: a second concurrent active session in the same workspace
        // prevents fallback writes so outcomes are never misattributed across sessions.
        let act2 = record_turn_baseline_with_context(
            &ws,
            Some("ag-conv-99"),
            TurnContext {
                host: Some("antigravity"),
                model: Some("gemini-4-neon-medium"),
                turn_key: Some("ag-turn-2"),
            },
        )
        .unwrap();
        record_verify_outcome_in_session_at(&ws, None, true, &[], false, act2.updated_at + 5);
        assert_eq!(
            read_session_activity(&ws, Some("ag-conv-42"))
                .unwrap()
                .verify_runs,
            2
        );
        assert_eq!(
            read_session_activity(&ws, Some("ag-conv-99"))
                .unwrap()
                .verify_runs,
            0
        );

        // Once the first session settles (`turn_summary_emitted = true`), the second
        // active session becomes unique again and receives fallback outcomes cleanly.
        assert!(emit_turn_summary_once(
            &ws,
            Some("ag-conv-42"),
            Some("antigravity"),
            Some("gemini-4-neon-medium"),
            "PASS",
        ));
        record_verify_outcome_in_session_at(&ws, None, true, &[], false, act2.updated_at + 15);
        let second_after = read_session_activity(&ws, Some("ag-conv-99")).unwrap();
        assert_eq!(second_after.verify_runs, 1);
        assert_eq!(second_after.first_pass_verify, Some(true));
    }

    #[test]
    fn concurrent_session_collision_detects_other_unverified_session_and_clears_after_verify_or_expiry()
     {
        let _lock = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("sess-collision");
        let ws = scratch_dir("sess-collision-ws");
        let other_ws = scratch_dir("sess-collision-other-ws");
        init_git_repo(&ws);
        init_git_repo(&other_ws);

        // Session A mutates `ws` without verifying yet.
        record_turn_baseline_with_context(
            &ws,
            Some("sess-a"),
            TurnContext {
                host: Some("codex"),
                model: None,
                turn_key: Some("t-a"),
            },
        )
        .unwrap();
        record_post_tool_use_with_context(
            &ws,
            Some("sess-a"),
            TurnContext {
                host: Some("codex"),
                model: None,
                turn_key: Some("t-a"),
            },
            "Edit",
            Some("app.rs"),
            None,
            None,
        )
        .unwrap();
        let a_act = read_session_activity(&ws, Some("sess-a")).unwrap();
        let sid_a = SessionId::resolve(Some("sess-a"), &ws, SystemTime::now());
        let sid_b = SessionId::resolve(Some("sess-b"), &ws, SystemTime::now());

        // Same session does not collide with itself; another workspace does not collide.
        assert!(detect_concurrent_session_collision_at(&ws, &sid_a, a_act.updated_at).is_none());
        assert!(
            detect_concurrent_session_collision_at(&other_ws, &sid_b, a_act.updated_at).is_none()
        );

        // Session B in the same workspace DOES detect Session A's unverified mutation!
        let collision = detect_concurrent_session_collision_at(&ws, &sid_b, a_act.updated_at + 10)
            .expect("expected collision diagnostic");
        assert_eq!(collision.other_session_id, sid_a.as_str());
        assert_eq!(collision.other_host.as_deref(), Some("codex"));
        let msg = format_collision_warning(&ws, &collision);
        assert!(msg.contains("concurrent shared-worktree mutation"), "{msg}");
        assert!(msg.contains("codex"), "{msg}");

        // Expired session A (> 15 min old) does not collide.
        assert!(
            detect_concurrent_session_collision_at(
                &ws,
                &sid_b,
                a_act.updated_at + CONCURRENT_COLLISION_MAX_AGE_SECS + 1,
            )
            .is_none()
        );

        // Once Session A passes verification, it is no longer unverified.
        record_verify_outcome_in_session(&ws, Some("sess-a"), true, &[], false);
        let a_verified = read_session_activity(&ws, Some("sess-a")).unwrap();
        assert!(
            detect_concurrent_session_collision_at(&ws, &sid_b, a_verified.updated_at + 1)
                .is_none(),
            "cleanly verified sibling session should clear collision"
        );
    }
}
