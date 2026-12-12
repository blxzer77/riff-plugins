//! Multi-host hook dispatcher (`riff hook <event> --agent <host>`).
//!
//! - `pretooluse` (`claude-code`, `antigravity`) and `sessionstart` (`claude-code`)
//!   delegate to `riff_web::cli::hook`.
//! - `stop` / `afteragent` (`claude-code`, `codex`, `antigravity`) evaluate the
//!   deterministic Delivery Gate (`riff_verify::gate::evaluate_gate`) against
//!   the active workspace and emit the host's native block/allow JSON payload.

use std::io::Read;
use std::path::PathBuf;

use serde_json::{Value, json};

use riff_verify::gate::{GateDecision, GateStage, evaluate_gate};

pub const HELP: &str = "\
Usage: riff hook pretooluse --agent <claude-code|antigravity>
       riff hook sessionstart --agent claude-code
       riff hook stop --agent <claude-code|codex|antigravity>
       riff hook afteragent --agent antigravity

Events:
  pretooluse    Intercepts built-in web tools and returns the equivalent `riff web` command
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

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return 0;
    }

    // Peek event name so `pretooluse` and `sessionstart` preserve 100% compatibility
    // with `riff_web::cli::hook::run`.
    let event = args
        .iter()
        .find(|w| !w.starts_with('-'))
        .map(String::as_str);
    match event {
        Some("pretooluse" | "sessionstart") => riff_web::cli::hook::run(args),
        Some("stop" | "afteragent") => run_stop_hook(args),
        _ => {
            eprintln!(
                "riff hook: expected `pretooluse|sessionstart|stop|afteragent --agent <host>`\n\n{HELP}"
            );
            2
        }
    }
}

fn run_stop_hook(args: &[String]) -> i32 {
    let mut host = None;
    let mut event_seen = false;
    let mut iter = args.iter();
    while let Some(w) = iter.next() {
        match w.as_str() {
            "--agent" => host = iter.next().map(String::as_str).and_then(StopHost::parse),
            flag if flag.starts_with("--agent=") => {
                host = StopHost::parse(&flag["--agent=".len()..]);
            }
            "stop" | "afteragent" if !event_seen => event_seen = true,
            other => {
                eprintln!("riff hook: unexpected argument `{other}`\n\n{HELP}");
                return 2;
            }
        }
    }

    let Some(host) = host else {
        eprintln!("riff hook stop: expected `--agent <claude-code|codex|antigravity>`\n\n{HELP}");
        return 2;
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
            StopHost::Antigravity => json!({
                "decision": "deny",
                "reason": reason,
            }),
        }),
    }
}

fn format_stop_allow(host: StopHost, note: Option<&str>) -> Option<Value> {
    match host {
        StopHost::ClaudeCode | StopHost::Codex => note.map(|msg| json!({ "systemMessage": msg })),
        StopHost::Antigravity => Some(match note {
            Some(msg) => json!({ "decision": "allow", "reason": msg }),
            None => json!({ "decision": "allow" }),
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
    fn stop_hook_blocks_unverified_workspace_across_all_three_json_hosts() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-stop");
        let ws = scratch_dir("hook-stop-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(
            ws.join(".riff/verify.toml"),
            "version = 1\n[[probes]]\nid = \"p\"\nkind = \"command\"\ncmd = \"true\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("app.py"), "print(1)\n").unwrap();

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
            &json!({ "conversationId": "ag-1", "workspacePath": ws }),
        )
        .expect("antigravity deny");
        assert_eq!(ag_out["decision"], "deny");
    }
}
