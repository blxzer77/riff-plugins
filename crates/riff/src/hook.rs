//! Multi-host hook dispatcher (`riff hook <event> --agent <host>`).
//!
//! - `pretooluse` (`claude-code`, `codex`, `antigravity`) intercepts built-in web
//!   tools (delegating to `riff_web::cli::hook`) AND guards shell `git commit`
//!   calls with the PreCommit Delivery Gate when an active trusted harness or
//!   acceptance contract exists (skipping staging-state checks because `git add`
//!   / `-a` has not executed yet; `git push` is not intercepted here).
//! - `sessionstart` (`claude-code`) delegates to `riff_web::cli::hook`.
//! - `stop` / `afteragent` (`claude-code`, `codex`, `antigravity`) evaluate the
//!   deterministic Delivery Gate (`riff_verify::gate::evaluate_gate`) against
//!   the active workspace and emit the host's native block/allow JSON payload.

use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Value, json};

use riff_verify::gate::{
    GateDecision, GateOptions, GateStage, evaluate_gate, evaluate_gate_with_options,
};

pub const HELP: &str = "\
Usage: riff hook pretooluse --agent <claude-code|codex|antigravity>
       riff hook sessionstart --agent claude-code
       riff hook stop --agent <claude-code|codex|antigravity>
       riff hook afteragent --agent antigravity

Events:
  pretooluse    Intercepts built-in web tools (`riff web`) and guards `git commit`
                with the PreCommit delivery gate when `.riff/verify.toml` or `.riff/contract.toml` is active
  sessionstart  Exports RIFF_SESSION via CLAUDE_ENV_FILE and resets session state on /clear
  stop          Delivery gate: blocks premature task completion when `.riff/verify.toml` or
                `.riff/contract.toml` lacks a fresh PASS receipt for the current workspace digest
  afteragent    Alias of `stop` for Antigravity's AfterAgent lifecycle hook
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopHost {
    ClaudeCode,
    Codex,
    Antigravity,
}

impl StopHost {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }
}

fn extract_event(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--agent" {
            i += 2;
            continue;
        }
        if a.starts_with('-') {
            i += 1;
            continue;
        }
        return Some(a);
    }
    None
}

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return 0;
    }

    match extract_event(args) {
        Some("sessionstart") => riff_web::cli::hook::run(args),
        Some("pretooluse") => run_pretooluse_hook(args),
        Some("stop" | "afteragent") => run_stop_hook(args),
        _ => {
            eprintln!(
                "riff hook: expected `pretooluse|sessionstart|stop|afteragent --agent <host>`\n\n{HELP}"
            );
            2
        }
    }
}

fn parse_host_flag(args: &[String], expected_events: &[&str]) -> Result<StopHost, String> {
    let mut host = None;
    let mut event_seen = false;
    let mut iter = args.iter();
    while let Some(w) = iter.next() {
        match w.as_str() {
            "--agent" => host = iter.next().map(String::as_str).and_then(StopHost::parse),
            flag if flag.starts_with("--agent=") => {
                host = StopHost::parse(&flag["--agent=".len()..]);
            }
            ev if expected_events.contains(&ev) && !event_seen => event_seen = true,
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }
    host.ok_or_else(|| "expected `--agent <claude-code|codex|antigravity>`".to_string())
}

fn run_pretooluse_hook(args: &[String]) -> i32 {
    let host = match parse_host_flag(args, &["pretooluse"]) {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("riff hook pretooluse: {msg}\n\n{HELP}");
            return 2;
        }
    };

    if let Ok(cfg) = riff_core::home::load_config(None) {
        riff_core::runtime::set_config(Some(cfg));
    }

    let mut raw = String::new();
    let input = match std::io::stdin().read_to_string(&mut raw) {
        Ok(_) if raw.trim().is_empty() => Value::Object(Default::default()),
        Ok(_) => match serde_json::from_str::<Value>(&raw) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("riff hook pretooluse: invalid JSON on stdin ({err}); allowing tool");
                return emit(format_pretooluse_allow(host));
            }
        },
        Err(err) => {
            eprintln!("riff hook pretooluse: stdin read error ({err}); allowing tool");
            return emit(format_pretooluse_allow(host));
        }
    };

    emit(handle_pretooluse_payload(host, &input))
}

pub fn handle_pretooluse_payload(host: StopHost, input: &Value) -> Option<Value> {
    let tool_name = input
        .get("toolCall")
        .and_then(|tc| tc.get("name"))
        .or_else(|| input.get("tool_name"))
        .or_else(|| input.get("toolName"))
        .and_then(Value::as_str)
        .unwrap_or("");

    // 1. Shell commit delivery gate (`Bash` on Claude Code/Codex, `run_command` on Antigravity).
    //    `git push` is intentionally excluded (pushing already-committed history should not
    //    re-run `PreCommit` after `HEAD^{tree}` advances), and staging checks are skipped here
    //    because `PreToolUse` runs before `git add && git commit` or `git commit -a` executes.
    let is_shell_tool = match host {
        StopHost::ClaudeCode | StopHost::Codex => {
            tool_name.eq_ignore_ascii_case("bash") || tool_name.eq_ignore_ascii_case("shell")
        }
        StopHost::Antigravity => tool_name == "run_command",
    };
    if is_shell_tool {
        if let Some(cmd) = extract_shell_command(input)
            && is_git_commit(&cmd)
        {
            let cwd = extract_cwd(input)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let session = extract_session_id(host, input);
            let decision = evaluate_gate_with_options(
                &cwd,
                GateStage::PreCommit,
                session.as_deref(),
                GateOptions {
                    require_harness: false,
                    check_staging: false,
                },
            );
            if let GateDecision::Block { reason, .. } = decision {
                return Some(format_pretooluse_deny(host, &reason));
            }
        }
        return format_pretooluse_allow(host);
    }

    // 2. Delegate built-in web tools (`WebSearch`, `WebFetch`, `search_web`, `read_url_content`)
    //    to `riff_web::cli::hook::pretooluse`.
    match host {
        StopHost::ClaudeCode => {
            riff_web::cli::hook::pretooluse(riff_web::cli::hook::Agent::ClaudeCode, input)
        }
        StopHost::Antigravity => {
            riff_web::cli::hook::pretooluse(riff_web::cli::hook::Agent::Antigravity, input)
        }
        StopHost::Codex => None,
    }
}

fn extract_shell_command(input: &Value) -> Option<String> {
    let tool_input = input
        .get("toolCall")
        .and_then(|tc| tc.get("args"))
        .or_else(|| input.get("tool_input"))
        .or_else(|| input.get("toolInput"))
        .or_else(|| input.get("input"))?;
    for key in ["command", "CommandLine", "cmd"] {
        if let Some(s) = tool_input.get(key).and_then(Value::as_str)
            && !s.trim().is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn is_git_commit(cmd: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[;&|]\s*|\n\s*)git\s+(?:-[A-Za-z]\s+\S+\s+|--\S+\s+)*commit\b")
            .expect("git commit regex")
    });
    re.is_match(cmd)
}

fn format_pretooluse_deny(host: StopHost, reason: &str) -> Value {
    match host {
        StopHost::ClaudeCode => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        }),
        StopHost::Codex => json!({
            "decision": "block",
            "reason": reason,
        }),
        StopHost::Antigravity => json!({
            "decision": "deny",
            "reason": reason,
        }),
    }
}

fn format_pretooluse_allow(host: StopHost) -> Option<Value> {
    match host {
        StopHost::ClaudeCode | StopHost::Codex => None,
        StopHost::Antigravity => Some(json!({ "decision": "allow" })),
    }
}

fn run_stop_hook(args: &[String]) -> i32 {
    let host = match parse_host_flag(args, &["stop", "afteragent"]) {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("riff hook stop: {msg}\n\n{HELP}");
            return 2;
        }
    };

    if let Ok(cfg) = riff_core::home::load_config(None) {
        riff_core::runtime::set_config(Some(cfg));
    }

    let mut raw = String::new();
    let input = match std::io::stdin().read_to_string(&mut raw) {
        Ok(_) if raw.trim().is_empty() => Value::Object(Default::default()),
        Ok(_) => match serde_json::from_str::<Value>(&raw) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("riff hook stop: invalid JSON on stdin ({err}); allowing stop");
                return emit(format_stop_allow(host, None));
            }
        },
        Err(err) => {
            eprintln!("riff hook stop: stdin read error ({err}); allowing stop");
            return emit(format_stop_allow(host, None));
        }
    };

    emit(handle_stop_payload(host, &input))
}

pub fn handle_stop_payload(host: StopHost, input: &Value) -> Option<Value> {
    if host == StopHost::Antigravity {
        if let Some(reason) = input.get("terminationReason").and_then(Value::as_str)
            && !reason.is_empty()
            && reason != "NO_TOOL_CALL"
        {
            return format_stop_allow(host, None);
        }
        if input.get("fullyIdle").and_then(Value::as_bool) == Some(false) {
            return format_stop_allow(host, None);
        }
    }

    let cwd = extract_cwd(input)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let session = extract_session_id(host, input);

    let decision = evaluate_gate(&cwd, GateStage::Stop, session.as_deref(), false);
    format_stop_decision(host, &decision)
}

pub fn format_stop_decision(host: StopHost, decision: &GateDecision) -> Option<Value> {
    match decision {
        GateDecision::Allow { .. } => format_stop_allow(host, None),
        GateDecision::Warn { reason } | GateDecision::DegradedAllow { warning: reason } => {
            format_stop_allow(host, Some(reason))
        }
        GateDecision::Block { reason, .. } => Some(match host {
            StopHost::ClaudeCode | StopHost::Codex => json!({
                "decision": "block",
                "reason": reason,
            }),
            // Antigravity 1.5.30 StopHookResult: decision = "continue" blocks stopping and
            // re-enters the agent loop; "stop" allows termination.
            StopHost::Antigravity => json!({
                "decision": "continue",
                "reason": reason,
            }),
        }),
    }
}

fn format_stop_allow(host: StopHost, note: Option<&str>) -> Option<Value> {
    match host {
        StopHost::ClaudeCode | StopHost::Codex => note.map(|msg| json!({ "systemMessage": msg })),
        StopHost::Antigravity => Some(match note {
            Some(msg) => json!({ "decision": "stop", "reason": msg }),
            None => json!({ "decision": "stop" }),
        }),
    }
}

fn extract_cwd(input: &Value) -> Option<PathBuf> {
    for key in ["cwd", "workspacePath", "workspace_path"] {
        if let Some(s) = input.get(key).and_then(Value::as_str).map(str::trim)
            && !s.is_empty()
        {
            return Some(PathBuf::from(s));
        }
    }
    if let Some(first) = input
        .get("workspacePaths")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .map(str::trim)
        && !first.is_empty()
    {
        return Some(PathBuf::from(first));
    }
    None
}

fn extract_session_id(host: StopHost, input: &Value) -> Option<String> {
    let keys: &[&str] = match host {
        StopHost::ClaudeCode => &["session_id"],
        StopHost::Codex => &["session_id", "conversation_id", "turn_id"],
        StopHost::Antigravity => &["conversationId", "session_id"],
    };
    for key in keys {
        if let Some(s) = input.get(*key).and_then(Value::as_str).map(str::trim)
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn emit(output: Option<Value>) -> i32 {
    if let Some(v) = output {
        println!("{v}");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    #[test]
    fn stop_hook_ignores_untrusted_harness_and_blocks_trusted_unverified_workspace() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-stop");
        let ws = scratch_dir("hook-stop-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = "version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n";
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        std::fs::write(ws.join("app.py"), "print(1)\n").unwrap();

        // Untrusted `.riff/verify.toml` must NEVER block Stop hooks on a freshly cloned repo.
        assert!(
            handle_stop_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-untrusted", "cwd": ws })
            )
            .is_none()
        );
        let ag_untrusted = handle_stop_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-u", "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true }),
        )
        .unwrap();
        assert_eq!(ag_untrusted["decision"], "stop");

        // Once explicitly trusted, Stop hook blocks across Claude Code, Codex, and Antigravity.
        riff_verify::trust::trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        let cc_out = handle_stop_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-1", "cwd": ws }),
        )
        .expect("cc block");
        assert_eq!(cc_out["decision"], "block");
        assert!(
            cc_out["reason"]
                .as_str()
                .unwrap()
                .contains("riff delivery gate blocked")
        );

        let codex_out =
            handle_stop_payload(StopHost::Codex, &json!({ "session_id": "cx-1", "cwd": ws }))
                .expect("codex block");
        assert_eq!(codex_out["decision"], "block");

        let ag_out = handle_stop_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-1", "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true }),
        )
        .expect("antigravity continue");
        assert_eq!(ag_out["decision"], "continue");

        let ag_cancel = handle_stop_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-1", "workspacePaths": [ws], "terminationReason": "USER_CANCELED" }),
        )
        .expect("antigravity cancel");
        assert_eq!(ag_cancel["decision"], "stop");

        // PreToolUse commit gate blocks `git commit` on unverified trusted workspace across all 3 hosts.
        let cc_commit = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git commit -m 'wip'" } }),
        )
        .expect("cc pretooluse deny");
        assert_eq!(
            cc_commit["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );

        let cx_commit = handle_pretooluse_payload(
            StopHost::Codex,
            &json!({ "session_id": "cx-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git commit -m 'wip'" } }),
        )
        .expect("codex pretooluse block");
        assert_eq!(cx_commit["decision"], "block");

        let ag_commit = handle_pretooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-1",
                "cwd": ws,
                "workspacePaths": [ws],
                "hookEventName": "PreToolUse",
                "toolCall": {
                    "id": "toolu_01",
                    "name": "run_command",
                    "args": { "CommandLine": "git commit -am 'x'" }
                }
            }),
        )
        .expect("ag pretooluse deny");
        assert_eq!(ag_commit["decision"], "deny");

        let ag_harmless = handle_pretooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-1",
                "cwd": ws,
                "workspacePaths": [ws],
                "toolCall": {
                    "id": "toolu_02",
                    "name": "run_command",
                    "args": { "CommandLine": "git status" }
                }
            }),
        )
        .expect("ag pretooluse allow");
        assert_eq!(ag_harmless["decision"], "allow");

        // Harmless shell commands are allowed.
        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git status" } })
            )
            .is_none()
        );

        // Flag-before-event argument ordering works.
        assert_eq!(
            extract_event(&["--agent".into(), "claude-code".into(), "pretooluse".into()]),
            Some("pretooluse")
        );
    }

    #[test]
    fn pretooluse_allows_git_push_after_commit_and_chained_git_add_or_commit_am() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-frictionless");
        let ws = scratch_dir("hook-frictionless-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = "version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n";
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        std::fs::write(ws.join("app.py"), "print(1)\n").unwrap();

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
        riff_verify::trust::trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        // Edit and verify, leaving `app.py` unstaged (simulating pre-`git add` state).
        std::fs::write(ws.join("app.py"), "print(2)\n").unwrap();
        std::fs::write(ws.join("untracked.tmp"), "note\n").unwrap();
        riff_verify::runner::run_verification(&ws, &riff_verify::runner::RunOptions::default())
            .unwrap();

        // 1. Chained `git add app.py && git commit` and `git commit -am` MUST be allowed by PreToolUse!
        let cc_chained = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git add app.py && git commit -m 'update'" } }),
        );
        assert!(
            cc_chained.is_none(),
            "chained git add && git commit should be allowed: {cc_chained:?}"
        );

        let ag_am = handle_pretooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-1",
                "cwd": ws,
                "workspacePaths": [ws],
                "toolCall": { "name": "run_command", "args": { "CommandLine": "git commit -am 'update'" } }
            }),
        )
        .unwrap();
        assert_eq!(
            ag_am["decision"], "allow",
            "git commit -am should be allowed after verify: {ag_am:?}"
        );

        // 2. Commit `app.py` (which mutates HEAD^{tree}) -> immediate `git push` MUST be allowed on all hosts!
        assert!(
            Command::new("git")
                .args(["add", "app.py"])
                .current_dir(&ws)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["commit", "-q", "-m", "update"])
                .current_dir(&ws)
                .status()
                .unwrap()
                .success()
        );

        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git push origin feat" } }),
            )
            .is_none(),
            "git push must not be blocked after commit on Claude Code"
        );
        assert!(
            handle_pretooluse_payload(
                StopHost::Codex,
                &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git push origin feat" } }),
            )
            .is_none(),
            "git push must not be blocked after commit on Codex"
        );
        let ag_push = handle_pretooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-1",
                "cwd": ws,
                "workspacePaths": [ws],
                "toolCall": { "name": "run_command", "args": { "CommandLine": "git push origin feat" } }
            }),
        )
        .unwrap();
        assert_eq!(
            ag_push["decision"], "allow",
            "git push must not be blocked after commit on Antigravity: {ag_push:?}"
        );

        // 3. Even when an edit is unverified, `git push` stays allowed while `git commit` is still denied.
        std::fs::write(ws.join("app.py"), "print(3)\n").unwrap();
        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git push origin feat" } }),
            )
            .is_none()
        );
        let unverified_commit = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git add app.py && git commit -m 'stale'" } }),
        )
        .expect("unverified commit must still be denied");
        assert_eq!(
            unverified_commit["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );
    }
}
