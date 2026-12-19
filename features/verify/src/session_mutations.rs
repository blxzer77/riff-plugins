//! Cross-host per-turn session mutation attribution.
//!
//! Tracks whether the current coding-agent session mutated the workspace in the
//! active turn, stored under `$RIFF_HOME/state/session_activity/<sid>-<ws>.json`.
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
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use riff_core::state::{
    Locked, SESSION_RETENTION, SessionId, peek_json, prune_state_dir, state_dir, unix_now,
};
use riff_core::telemetry::workspace_id;
use riff_core::workspace::{compute_digest, resolve_workspace_root};

const MAX_TOUCHED_PATHS: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SessionActivity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_key: Option<String>,
    pub mutated_workspace: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub touched_paths: BTreeSet<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_mutated_digest: Option<String>,
    pub updated_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostToolAction {
    MarkedWriteTool,
    OutsideWorkspaceWrite,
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

pub fn is_shell_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "bash" | "shell" | "exec_command" | "run_command"
    )
}

/// Records the workspace content digest at the start of a user turn
/// (`UserPromptSubmit` on Claude Code/Codex, `PreInvocation[invocationNum==0]`
/// on Antigravity) and resets `mutated_workspace` for the new turn.
pub fn record_turn_baseline(
    cwd: &Path,
    session_override: Option<&str>,
    turn_key: Option<&str>,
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

    let mut locked = Locked::<SessionActivity>::open(path)
        .map_err(|e| format!("cannot lock session activity: {e}"))?;
    locked.value.baseline_digest = Some(snap.digest);
    locked.value.turn_key = turn_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    locked.value.mutated_workspace = false;
    locked.value.touched_paths.clear();
    locked.value.updated_at = unix_now();
    let saved = locked.value.clone();
    locked
        .store()
        .map_err(|e| format!("cannot save session activity: {e}"))?;
    drop(locked);
    prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
    Ok(saved)
}

/// Records a `PostToolUse` event.
///
/// - Write tools mark `mutated_workspace = true` immediately without invoking
///   `compute_digest` (`<2ms`). Absolute paths strictly outside `workspace_root`
///   (e.g., agent artifacts or `/tmp`) do not taint the workspace.
/// - Shell tools fast-skip obvious read-only commands without touching disk;
///   potentially mutating commands compare `compute_digest` against the turn's
///   `baseline_digest`.
pub fn record_post_tool_use(
    cwd: &Path,
    session_override: Option<&str>,
    turn_key: Option<&str>,
    tool_name: &str,
    touched_path: Option<&str>,
    shell_command: Option<&str>,
) -> Result<PostToolAction, String> {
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
        if let Some(tk) = turn_key.map(str::trim).filter(|s| !s.is_empty()) {
            locked.value.turn_key = Some(tk.to_string());
        }
        if let Some(rel) = rel_touched
            && locked.value.touched_paths.len() < MAX_TOUCHED_PATHS
        {
            locked.value.touched_paths.insert(rel);
        }
        locked.value.updated_at = unix_now();
        locked
            .store()
            .map_err(|e| format!("cannot save session activity: {e}"))?;
        drop(locked);
        prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
        return Ok(PostToolAction::MarkedWriteTool);
    }

    if is_shell_tool(tool_name) {
        let cmd = shell_command.unwrap_or("");
        if is_obvious_readonly_shell_command(cmd) {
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
        if let Some(tk) = turn_key.map(str::trim).filter(|s| !s.is_empty()) {
            locked.value.turn_key = Some(tk.to_string());
        }

        let snap = compute_digest(&workspace_root)?;
        let mutated = match locked.value.baseline_digest.as_deref() {
            Some(base) => snap.digest != base,
            None => !snap.changed_paths.is_empty(),
        };

        if mutated {
            locked.value.mutated_workspace = true;
            locked.value.last_mutated_digest = Some(snap.digest);
            locked.value.updated_at = unix_now();
            locked
                .store()
                .map_err(|e| format!("cannot save session activity: {e}"))?;
            drop(locked);
            prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
            return Ok(PostToolAction::MarkedShellMutation);
        }

        if locked.value.baseline_digest.is_none() {
            locked.value.baseline_digest = Some(snap.digest);
            locked.value.updated_at = unix_now();
            let _ = locked.store();
        }
        drop(locked);
        prune_state_dir(&session_activity_dir(), &stem, SESSION_RETENTION);
        return Ok(PostToolAction::ShellUnchanged);
    }

    Ok(PostToolAction::IgnoredTool)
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

pub fn read_session_activity(
    cwd: &Path,
    session_override: Option<&str>,
) -> Option<SessionActivity> {
    let workspace_root = resolve_workspace_root(cwd);
    let sid = SessionId::resolve(session_override, &workspace_root, SystemTime::now());
    let path = activity_path(&sid, &workspace_root);
    if !path.is_file() {
        return None;
    }
    let activity: SessionActivity = peek_json(&path);
    if activity.updated_at == 0 && activity.baseline_digest.is_none() && !activity.mutated_workspace
    {
        return None;
    }
    Some(activity)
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
    // Reject any redirection, subshell, chaining, backgrounding, or multiline script.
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

        // 1. Unknown before any hook fires.
        assert_eq!(query_session_mutated(&ws, Some("s1")), None);

        // Pre-existing dirty edit from another session before s1 starts.
        std::fs::write(ws.join("app.rs"), "pub fn x() -> i32 { 2 }\n").unwrap();

        // 2. Turn baseline recorded -> read-only session (`Some(false)`).
        record_turn_baseline(&ws, Some("s1"), Some("turn-1")).unwrap();
        assert_eq!(query_session_mutated(&ws, Some("s1")), Some(false));

        // 3. Read-only shell command fast-skips and keeps `Some(false)`.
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

        // 4. Non-obvious but non-mutating shell command compares digest and keeps `Some(false)`.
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

        // 5. Write outside workspace (e.g. artifact or /tmp) does NOT taint workspace.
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

        // 6. Write tool inside workspace marks `Some(true)` immediately and records path.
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

        // 7. New turn resets baseline -> `Some(false)`, then mutating shell flips to `Some(true)`.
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

        // 8. Independent session `s2` stays isolated (`None`).
        assert_eq!(query_session_mutated(&ws, Some("s2")), None);
    }
}
