//! Multi-host hook dispatcher (`riff hook <event> --agent <host>`).
//!
//! - `pretooluse` (`claude-code`, `codex`, `antigravity`) intercepts built-in web
//!   tools (delegating to `riff_web::cli::hook`), enforces the universal Git
//!   safety guard unconditionally across all workspaces (blocking force pushes,
//!   direct push/delete of `main`/`master`, and `--no-verify`/`-n` bypasses),
//!   AND guards shell `git commit` calls with the PreCommit Delivery Gate when
//!   an active trusted harness or acceptance contract exists (skipping staging
//!   checks because `git add`/`-a` has not executed yet; benign `git push` to a
//!   feature branch is not gated by `PreCommit`).
//! - `sessionstart` (`claude-code`) delegates to `riff_web::cli::hook`.
//! - `userpromptsubmit` / `preinvocation` (`claude-code`, `codex`, `antigravity`)
//!   silently records the turn baseline workspace digest (never emitting
//!   `systemMessage` or mutating the prompt prefix).
//! - `posttooluse` (`claude-code`, `codex`, `antigravity`) marks write tools
//!   immediately and detects workspace-mutating shell commands for per-turn
//!   session attribution.
//! - `stop` / `afteragent` (`claude-code`, `codex`, `antigravity`) evaluate the
//!   deterministic Delivery Gate (`riff_verify::gate::evaluate_gate_with_options`)
//!   against the active workspace and emit the host's native block/allow JSON payload.

use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

use regex::Regex;
use serde_json::{Value, json};

use riff_verify::contract::{HOOK_INLINE_CMD_BUDGET, InlineCmdPolicy};
use riff_verify::gate::{
    GateDecision, GateOptions, GateStage, evaluate_continuity_nudge_with_policy,
    evaluate_gate_with_policy,
};
use riff_verify::session_mutations::{
    ExternalTurnSummaryInput, TurnContext, emit_turn_summary_once, query_session_mutated,
    record_external_turn_summary, record_post_tool_use_with_context,
    record_turn_baseline_with_context,
};

pub const HELP: &str = "\
Usage: riff hook pretooluse --agent <claude-code|codex|antigravity>
       riff hook posttooluse --agent <claude-code|codex|antigravity>
       riff hook userpromptsubmit --agent <claude-code|codex|antigravity>
       riff hook sessionstart --agent claude-code
       riff hook stop --agent <claude-code|codex|antigravity>
       riff hook afteragent --agent antigravity
       riff hook turn-summary --agent <pi|claude-code|codex|antigravity> [--cwd <dir>] [--session <id>] [--payload <json>]

Events:
  pretooluse        Intercepts built-in web tools (`riff web`), enforces universal Git safety
                    guards (blocking force push, `main`/`master` push/delete, and `--no-verify`),
                    and guards `git commit` with the PreCommit delivery gate when `.riff/verify.toml`
                    or `.riff/contract.toml` is active
  posttooluse       Records per-turn workspace mutations and skill reads (read tools use a
                    zero-I/O in-memory fast path for non-skill files)
  userpromptsubmit  Silently records the turn baseline digest, host/model, and git base SHA
                    (for Antigravity `PreInvocation`, only records when `invocationNum == 0`)
  sessionstart      Exports RIFF_SESSION via CLAUDE_ENV_FILE and resets session state on /clear
  stop              Delivery gate + once-per-turn `TurnSummary` emission when a turn settles
  afteragent        Alias of `stop` for Antigravity's AfterAgent lifecycle hook
  turn-summary      Records a privacy-safe `TurnSummary` from an in-process host extension (e.g. Pi)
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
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
        Some("posttooluse") => run_posttooluse_hook(args),
        Some("userpromptsubmit" | "preinvocation") => run_userpromptsubmit_hook(args),
        Some("stop" | "afteragent") => run_stop_hook(args),
        Some("turn-summary") => run_turn_summary_hook(args),
        _ => {
            eprintln!(
                "riff hook: expected `pretooluse|posttooluse|userpromptsubmit|sessionstart|stop|afteragent|turn-summary --agent <host>`\n\n{HELP}"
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

    // 1. Shell tool checks (`Bash`/`shell`/`exec_command` on Claude Code/Codex,
    //    `run_command` on Antigravity):
    //    (a) Universal Git safety guard — enforced unconditionally across ALL
    //        workspaces independent of `.riff/verify.toml` or `.riff/contract.toml`.
    //    (b) PreCommit delivery gate for `git commit` (staging checks skipped because
    //        `PreToolUse` runs before `git add && git commit` or `git commit -a`;
    //        benign `git push` to a feature branch is allowed after commit).
    let is_shell_tool = match host {
        StopHost::ClaudeCode | StopHost::Codex => {
            tool_name.eq_ignore_ascii_case("bash")
                || tool_name.eq_ignore_ascii_case("shell")
                || tool_name.eq_ignore_ascii_case("exec_command")
        }
        StopHost::Antigravity => tool_name == "run_command",
    };
    if is_shell_tool {
        if let Some(cmd) = extract_shell_command(input) {
            let cwd = extract_cwd(input)
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."));
            let current_branch = riff_core::workspace::read_git_branch(&cwd);
            if let Some(reason) =
                riff_core::git_guard::inspect_git_command(&cmd, current_branch.as_deref())
            {
                return Some(format_pretooluse_deny(host, &reason));
            }
            if is_git_commit(&cmd) {
                let pre_check =
                    riff_core::policy::AutonomyGovernor::evaluate_for_cwd(&cwd, &cmd, false);
                if let Some(reason) = pre_check.block_reason() {
                    return Some(format_pretooluse_deny(host, reason));
                }
                let session = extract_session_id(host, input);
                let decision = evaluate_gate_with_policy(
                    &cwd,
                    GateStage::PreCommit,
                    session.as_deref(),
                    GateOptions {
                        require_harness: false,
                        check_staging: false,
                        session_mutated: None,
                    },
                    None,
                    None,
                    InlineCmdPolicy::Budget(HOOK_INLINE_CMD_BUDGET),
                );
                if let GateDecision::Block { reason, .. } = decision {
                    return Some(format_pretooluse_deny(host, &reason));
                }
                if matches!(
                    pre_check,
                    riff_core::policy::PolicyDecision::AllowedWithApproval { .. }
                ) {
                    let final_check =
                        riff_core::policy::AutonomyGovernor::evaluate_for_cwd(&cwd, &cmd, true);
                    if let Some(reason) = final_check.block_reason() {
                        return Some(format_pretooluse_deny(host, reason));
                    }
                }
            } else {
                let policy_decision =
                    riff_core::policy::AutonomyGovernor::evaluate_for_cwd(&cwd, &cmd, true);
                if let Some(reason) = policy_decision.block_reason() {
                    return Some(format_pretooluse_deny(host, reason));
                }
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

fn format_silent_hook_ok(host: StopHost) -> Option<Value> {
    match host {
        StopHost::ClaudeCode | StopHost::Codex => None,
        StopHost::Antigravity => Some(json!({})),
    }
}

fn read_hook_stdin(hook_name: &str) -> Result<Value, String> {
    let mut raw = String::new();
    match std::io::stdin().read_to_string(&mut raw) {
        Ok(_) if raw.trim().is_empty() => Ok(Value::Object(Default::default())),
        Ok(_) => serde_json::from_str::<Value>(&raw)
            .map_err(|err| format!("riff hook {hook_name}: invalid JSON on stdin ({err})")),
        Err(err) => Err(format!("riff hook {hook_name}: stdin read error ({err})")),
    }
}

fn run_userpromptsubmit_hook(args: &[String]) -> i32 {
    let host = match parse_host_flag(args, &["userpromptsubmit", "preinvocation"]) {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("riff hook userpromptsubmit: {msg}\n\n{HELP}");
            return 2;
        }
    };

    let input = match read_hook_stdin("userpromptsubmit") {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}; continuing silently");
            return emit(format_silent_hook_ok(host));
        }
    };

    emit(handle_userpromptsubmit_payload(host, &input))
}

/// Silently records the turn baseline digest, host/model, and git base SHA.
///
/// For Antigravity `PreInvocation`, only records when `invocationNum == 0`
/// (or omitted), and NEVER emits `systemMessage` or modifies the prompt prefix.
pub fn handle_userpromptsubmit_payload(host: StopHost, input: &Value) -> Option<Value> {
    if host == StopHost::Antigravity
        && let Some(num) = input.get("invocationNum").and_then(Value::as_u64)
        && num != 0
    {
        return format_silent_hook_ok(host);
    }

    let cwd = extract_cwd(input)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let session = extract_session_id(host, input);
    let turn_key = extract_turn_key(host, input);
    let model = extract_model(host, input);
    let _ = record_turn_baseline_with_context(
        &cwd,
        session.as_deref(),
        TurnContext {
            host: Some(host.as_str()),
            model: model.as_deref(),
            turn_key: turn_key.as_deref(),
        },
    );
    format_silent_hook_ok(host)
}

fn run_posttooluse_hook(args: &[String]) -> i32 {
    let host = match parse_host_flag(args, &["posttooluse"]) {
        Ok(h) => h,
        Err(msg) => {
            eprintln!("riff hook posttooluse: {msg}\n\n{HELP}");
            return 2;
        }
    };

    if let Ok(cfg) = riff_core::home::load_config(None) {
        riff_core::runtime::set_config(Some(cfg));
    }

    let input = match read_hook_stdin("posttooluse") {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}; continuing silently");
            return emit(format_silent_hook_ok(host));
        }
    };

    emit(handle_posttooluse_payload(host, &input))
}

/// Records write-tool, workspace-mutating shell, and skill-read activity in
/// `$RIFF_HOME/state/session_activity/`. Always returns silently (never emits
/// `systemMessage`). Non-skill read tools exit immediately with zero disk I/O.
pub fn handle_posttooluse_payload(host: StopHost, input: &Value) -> Option<Value> {
    let tool_name = input
        .get("toolCall")
        .and_then(|tc| tc.get("name"))
        .or_else(|| input.get("tool_name"))
        .or_else(|| input.get("toolName"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if tool_name.is_empty() {
        return format_silent_hook_ok(host);
    }

    let cwd = extract_cwd(input)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let session = extract_session_id(host, input);
    let turn_key = extract_turn_key(host, input);
    let model = extract_model(host, input);
    let touched_path = extract_touched_file_path(input);
    let shell_command = extract_shell_command(input);
    let explicit_skill = extract_skill_tool_name(tool_name, input);

    let _ = record_post_tool_use_with_context(
        &cwd,
        session.as_deref(),
        TurnContext {
            host: Some(host.as_str()),
            model: model.as_deref(),
            turn_key: turn_key.as_deref(),
        },
        tool_name,
        touched_path.as_deref(),
        shell_command.as_deref(),
        explicit_skill.as_deref(),
    );
    format_silent_hook_ok(host)
}

fn extract_skill_tool_name(tool_name: &str, input: &Value) -> Option<String> {
    if !tool_name.eq_ignore_ascii_case("skill") {
        return None;
    }
    let tool_input = input
        .get("toolCall")
        .and_then(|tc| tc.get("args"))
        .or_else(|| input.get("tool_input"))
        .or_else(|| input.get("toolInput"))
        .or_else(|| input.get("input"))?;
    for key in ["skill", "name", "skill_name"] {
        if let Some(s) = tool_input.get(key).and_then(Value::as_str).map(str::trim)
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_model(host: StopHost, input: &Value) -> Option<String> {
    let keys: &[&str] = match host {
        StopHost::Antigravity => &["modelName", "model"],
        StopHost::Codex | StopHost::ClaudeCode => &["model", "modelName"],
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

fn extract_touched_file_path(input: &Value) -> Option<String> {
    let tool_input = input
        .get("toolCall")
        .and_then(|tc| tc.get("args"))
        .or_else(|| input.get("tool_input"))
        .or_else(|| input.get("toolInput"))
        .or_else(|| input.get("input"))?;
    for key in [
        "file_path",
        "filePath",
        "path",
        "Path",
        "TargetFile",
        "target_file",
        "notebook_path",
    ] {
        if let Some(s) = tool_input.get(key).and_then(Value::as_str).map(str::trim)
            && !s.is_empty()
        {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_turn_key(host: StopHost, input: &Value) -> Option<String> {
    let keys: &[&str] = match host {
        StopHost::ClaudeCode => &["prompt_id", "turn_id"],
        StopHost::Codex => &["turn_id", "prompt_id"],
        StopHost::Antigravity => &["turnId", "invocationId", "conversationId", "prompt_id"],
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

    let input = match read_hook_stdin("stop") {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("{msg}; allowing stop");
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
    let model = extract_model(host, input);

    // Respect host re-entry guard flags so a continuation turn never loops indefinitely.
    if input.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        emit_turn_summary_once(
            &cwd,
            session.as_deref(),
            Some(host.as_str()),
            model.as_deref(),
            "PASS",
        );
        return format_stop_allow(host, None);
    }
    if host == StopHost::Antigravity {
        if input.get("continuationActive").and_then(Value::as_bool) == Some(true) {
            emit_turn_summary_once(
                &cwd,
                session.as_deref(),
                Some(host.as_str()),
                model.as_deref(),
                "PASS",
            );
            return format_stop_allow(host, None);
        }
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

    let session_mutated = query_session_mutated(&cwd, session.as_deref());
    let hook_deadline = Instant::now() + HOOK_INLINE_CMD_BUDGET;

    let mut decision = evaluate_gate_with_policy(
        &cwd,
        GateStage::Stop,
        session.as_deref(),
        GateOptions {
            require_harness: false,
            check_staging: true,
            session_mutated,
        },
        None,
        None,
        InlineCmdPolicy::Budget(HOOK_INLINE_CMD_BUDGET),
    );

    // Opt-in unattended continuity nudge (`RIFF_CONTINUITY_NUDGE=1`):
    // ONLY when explicitly opted in, if the Stop gate allowed stopping (e.g. a
    // read-only turn or unmutated stop) while `.riff/task-contract.toml` still
    // has unmet criteria and no BLOCKED/escalation marker, block premature stop
    // once (respecting the Stop circuit breaker).
    if continuity_nudge_enabled()
        && matches!(
            decision,
            GateDecision::Allow { .. } | GateDecision::Warn { .. }
        )
    {
        let assistant_text = extract_assistant_text(input);
        let remaining_budget = hook_deadline.saturating_duration_since(Instant::now());
        if let Some(nudge_reason) = evaluate_continuity_nudge_with_policy(
            &cwd,
            session.as_deref(),
            assistant_text.as_deref(),
            InlineCmdPolicy::Budget(remaining_budget),
        ) {
            decision = GateDecision::Block {
                reason: nudge_reason.clone(),
                reasons: vec![nudge_reason],
            };
        }
    }

    match &decision {
        GateDecision::Allow { .. } | GateDecision::Warn { .. } => {
            emit_turn_summary_once(
                &cwd,
                session.as_deref(),
                Some(host.as_str()),
                model.as_deref(),
                "PASS",
            );
        }
        GateDecision::DegradedAllow { .. } => {
            emit_turn_summary_once(
                &cwd,
                session.as_deref(),
                Some(host.as_str()),
                model.as_deref(),
                "DEGRADED",
            );
        }
        GateDecision::Block { .. } => {}
    }
    format_stop_decision(host, &decision)
}

fn run_turn_summary_hook(args: &[String]) -> i32 {
    if let Ok(cfg) = riff_core::home::load_config(None) {
        riff_core::runtime::set_config(Some(cfg));
    }

    let mut agent: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut session: Option<String> = None;
    let mut payload_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "turn-summary" => {}
            "--agent" => {
                i += 1;
                agent = args.get(i).cloned();
            }
            "--cwd" => {
                i += 1;
                cwd = args.get(i).map(PathBuf::from);
            }
            "--session" => {
                i += 1;
                session = args.get(i).cloned();
            }
            "--payload" => {
                i += 1;
                payload_arg = args.get(i).cloned();
            }
            other if other.starts_with("--agent=") => {
                agent = Some(other["--agent=".len()..].to_string());
            }
            other if other.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
            }
            other if other.starts_with("--session=") => {
                session = Some(other["--session=".len()..].to_string());
            }
            other if other.starts_with("--payload=") => {
                payload_arg = Some(other["--payload=".len()..].to_string());
            }
            other => {
                eprintln!("riff hook turn-summary: unexpected argument `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let raw_json = match payload_arg {
        Some(s) => s,
        None => {
            let mut buf = String::new();
            if let Err(err) = std::io::stdin().read_to_string(&mut buf) {
                eprintln!("riff hook turn-summary: stdin read error ({err})");
                return 0;
            }
            buf
        }
    };
    if raw_json.trim().is_empty() {
        return 0;
    }
    let mut parsed: ExternalTurnSummaryInput = match serde_json::from_str(&raw_json) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("riff hook turn-summary: invalid JSON payload ({err})");
            return 2;
        }
    };
    if parsed.host.is_none() {
        parsed.host = agent;
    }
    if parsed.session_id.is_none() {
        parsed.session_id = session;
    }
    let target_cwd = cwd
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let _ = record_external_turn_summary(&target_cwd, parsed);
    0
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

fn continuity_nudge_enabled() -> bool {
    std::env::var("RIFF_CONTINUITY_NUDGE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn extract_assistant_text(input: &Value) -> Option<String> {
    for key in [
        "last_assistant_message",
        "lastAssistantMessage",
        "assistantMessage",
        "assistant_message",
        "finalResponse",
        "response",
        "message",
        "text",
    ] {
        if let Some(s) = input.get(key).and_then(Value::as_str).map(str::trim)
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

    #[test]
    fn multi_host_session_attribution_and_reentry_flags() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-attribution");
        let ws = scratch_dir("hook-attribution-ws");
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

        // Pre-existing dirty edit from another session before our sessions start.
        std::fs::write(ws.join("app.py"), "print(2)\n").unwrap();

        // 1. Claude Code: UserPromptSubmit is silent (no systemMessage), read-only Bash keeps Stop open,
        //    PreCommit git commit still denies, then Edit flips Stop to block, and stop_hook_active allows.
        let cc_prompt = handle_userpromptsubmit_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-ro", "prompt_id": "p1", "cwd": ws }),
        );
        assert!(
            cc_prompt.is_none(),
            "Claude UserPromptSubmit must stay completely silent: {cc_prompt:?}"
        );
        assert!(
            handle_posttooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-ro", "prompt_id": "p1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git status" } }),
            )
            .is_none()
        );
        assert!(
            handle_stop_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-ro", "cwd": ws }),
            )
            .is_none(),
            "read-only Claude session must allow Stop despite pre-existing dirty files"
        );
        let cc_precommit = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-ro", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git commit -m 'wip'" } }),
        )
        .expect("PreCommit must still deny even for read-only session");
        assert_eq!(
            cc_precommit["hookSpecificOutput"]["permissionDecision"],
            "deny"
        );

        // Now Claude edits app.py -> Stop blocks!
        assert!(
            handle_posttooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-ro", "prompt_id": "p1", "cwd": ws, "tool_name": "Edit", "tool_input": { "file_path": ws.join("app.py") } }),
            )
            .is_none()
        );
        let cc_blocked = handle_stop_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-ro", "cwd": ws }),
        )
        .expect("mutated Claude session must block Stop");
        assert_eq!(cc_blocked["decision"], "block");

        // Claude `stop_hook_active: true` prevents infinite re-entry.
        assert!(
            handle_stop_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-ro", "cwd": ws, "stop_hook_active": true }),
            )
            .is_none(),
            "stop_hook_active=true must allow Stop without re-entry loop"
        );

        // 2. Codex: UserPromptSubmit silent -> read-only Stop allowed -> apply_patch marks mutated -> Stop blocks.
        assert!(
            handle_userpromptsubmit_payload(
                StopHost::Codex,
                &json!({ "session_id": "cx-1", "turn_id": "t1", "cwd": ws }),
            )
            .is_none()
        );
        assert!(
            handle_stop_payload(StopHost::Codex, &json!({ "session_id": "cx-1", "cwd": ws }))
                .is_none()
        );
        assert!(
            handle_posttooluse_payload(
                StopHost::Codex,
                &json!({ "session_id": "cx-1", "turn_id": "t1", "cwd": ws, "tool_name": "apply_patch", "tool_input": {} }),
            )
            .is_none()
        );
        let cx_blocked =
            handle_stop_payload(StopHost::Codex, &json!({ "session_id": "cx-1", "cwd": ws }))
                .expect("mutated Codex session must block Stop");
        assert_eq!(cx_blocked["decision"], "block");

        // 3. Antigravity: PreInvocation(invocationNum==0) returns silent `{}` (NO systemMessage!),
        //    write_file marks mutated, PreInvocation(invocationNum==1) MUST NOT reset mutated state,
        //    Stop blocks (`continue`), and continuationActive=true allows (`stop`).
        let ag_p0 = handle_userpromptsubmit_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-attr", "invocationNum": 0, "workspacePaths": [ws] }),
        )
        .expect("antigravity silent {}");
        assert_eq!(ag_p0, json!({}));
        assert!(ag_p0.get("systemMessage").is_none());

        let ag_ro = handle_stop_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-attr", "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true }),
        )
        .unwrap();
        assert_eq!(ag_ro["decision"], "stop");

        let ag_post = handle_posttooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-attr",
                "workspacePaths": [ws],
                "toolCall": { "name": "write_file", "args": { "Path": ws.join("app.py") } }
            }),
        )
        .unwrap();
        assert_eq!(ag_post, json!({}));

        // Mid-turn model step (`invocationNum == 1`) MUST NOT reset `mutated_workspace`!
        let ag_p1 = handle_userpromptsubmit_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-attr", "invocationNum": 1, "workspacePaths": [ws] }),
        )
        .unwrap();
        assert_eq!(ag_p1, json!({}));

        let ag_blocked = handle_stop_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-attr", "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true }),
        )
        .unwrap();
        assert_eq!(
            ag_blocked["decision"], "continue",
            "invocationNum==1 must not clear turn mutation flag: {ag_blocked:?}"
        );

        let ag_cont = handle_stop_payload(
            StopHost::Antigravity,
            &json!({ "conversationId": "ag-attr", "workspacePaths": [ws], "terminationReason": "NO_TOOL_CALL", "fullyIdle": true, "continuationActive": true }),
        )
        .unwrap();
        assert_eq!(
            ag_cont["decision"], "stop",
            "continuationActive=true must allow Stop: {ag_cont:?}"
        );
    }

    #[test]
    fn skill_only_repo_without_verify_toml_records_skill_reads_and_turn_summary_across_hosts() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-skill-telemetry");
        let ws = scratch_dir("hook-skill-ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("main.py"), "print(1)\n").unwrap();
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

        // Antigravity: PreInvocation(0) with modelName + read_file(skill) + write_file + Stop
        handle_userpromptsubmit_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-sk-1",
                "invocationNum": 0,
                "modelName": "gemini-4-neon-medium",
                "workspacePaths": [ws],
            }),
        );
        handle_posttooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-sk-1",
                "modelName": "gemini-4-neon-medium",
                "workspacePaths": [ws],
                "toolCall": {
                    "name": "read_file",
                    "args": { "Path": "/root/.gemini/config/plugins/riff-web/skills/debugging-failures/SKILL.md" }
                }
            }),
        );
        handle_posttooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-sk-1",
                "modelName": "gemini-4-neon-medium",
                "workspacePaths": [ws],
                "toolCall": { "name": "write_file", "args": { "Path": ws.join("main.py") } }
            }),
        );
        let settled = handle_stop_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-sk-1",
                "modelName": "gemini-4-neon-medium",
                "workspacePaths": [ws],
                "terminationReason": "NO_TOOL_CALL",
                "fullyIdle": true,
            }),
        )
        .unwrap();
        assert_eq!(settled["decision"], "stop");

        // Codex: UserPromptSubmit + Bash reading skill + Stop
        handle_userpromptsubmit_payload(
            StopHost::Codex,
            &json!({ "session_id": "cx-sk-1", "turn_id": "t-cx", "model": "gpt-6.3-astra", "cwd": ws }),
        );
        handle_posttooluse_payload(
            StopHost::Codex,
            &json!({
                "session_id": "cx-sk-1",
                "turn_id": "t-cx",
                "model": "gpt-6.3-astra",
                "cwd": ws,
                "tool_name": "Bash",
                "tool_input": { "command": "cat ~/.agents/skills/writing-tests/SKILL.md" }
            }),
        );
        assert!(
            handle_stop_payload(
                StopHost::Codex,
                &json!({ "session_id": "cx-sk-1", "model": "gpt-6.3-astra", "cwd": ws }),
            )
            .is_none()
        );

        // Pi external turn-summary sub-event via `--payload`
        let pi_code = run_turn_summary_hook(&[
            "turn-summary".into(),
            "--agent".into(),
            "pi".into(),
            "--cwd".into(),
            ws.display().to_string(),
            "--session".into(),
            "pi-s1".into(),
            "--payload".into(),
            r#"{"model":"claude-sonnet","mutatedWorkspace":true,"skills":["reviewing-code"],"writeOps":2,"durationMs":4200}"#.into(),
        ]);
        assert_eq!(pi_code, 0);

        let events =
            riff_core::telemetry::read_events(Some(&riff_core::telemetry::workspace_id(&ws)));
        let summaries: Vec<_> = events
            .iter()
            .filter(|e| e.kind == riff_core::telemetry::EventKind::TurnSummary)
            .collect();
        assert_eq!(
            summaries.len(),
            3,
            "expected 3 TurnSummary events: {summaries:?}"
        );
        assert!(summaries.iter().any(|e| {
            e.host.as_deref() == Some("antigravity")
                && e.model.as_deref() == Some("gemini-4-neon-medium")
                && e.skills == vec!["debugging-failures"]
        }));
        assert!(summaries.iter().any(|e| {
            e.host.as_deref() == Some("codex")
                && e.model.as_deref() == Some("gpt-6.3-astra")
                && e.skills == vec!["writing-tests"]
        }));
        assert!(summaries.iter().any(|e| {
            e.host.as_deref() == Some("pi")
                && e.model.as_deref() == Some("claude-sonnet")
                && e.skills == vec!["reviewing-code"]
        }));
    }

    #[test]
    fn pretooluse_universal_git_safety_guard_blocks_dangerous_git_even_without_verify_toml() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-git-guard");
        let ws = scratch_dir("hook-git-guard-ws");
        std::fs::write(ws.join("README.md"), "# demo\n").unwrap();
        // Deliberately NO `.riff/verify.toml` or `.riff/contract.toml`!
        for args in [
            vec!["init", "-q", "-b", "main"],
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

        // Unsafe git commands must be blocked across all 3 hosts even without `.riff/verify.toml`.
        for unsafe_cmd in [
            "git push --force origin feat/x",
            "git push -f origin feat/x",
            "git push --force-with-lease origin feat/x",
            "git push origin +feat/x",
            "git push origin main",
            "git push origin :main",
            "git push origin --delete master",
            "git push --all",
            "git push", // checked out on `main`!
            "git -c push.default=mirror push origin",
            "git commit --no-verify -m 'bypass'",
            "git commit -anm 'bypass'",
            "git rebase --no-verify origin/main",
            "sh -c 'git push --force origin feat/x'",
        ] {
            let cc = handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-g", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": unsafe_cmd } }),
            )
            .unwrap_or_else(|| panic!("ClaudeCode must deny `{unsafe_cmd}`"));
            assert_eq!(cc["hookSpecificOutput"]["permissionDecision"], "deny");

            let cx = handle_pretooluse_payload(
                StopHost::Codex,
                &json!({ "session_id": "cx-g", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": unsafe_cmd } }),
            )
            .unwrap_or_else(|| panic!("Codex must block `{unsafe_cmd}`"));
            assert_eq!(cx["decision"], "block");

            let ag = handle_pretooluse_payload(
                StopHost::Antigravity,
                &json!({
                    "conversationId": "ag-g",
                    "cwd": ws,
                    "workspacePaths": [ws],
                    "toolCall": { "name": "run_command", "args": { "CommandLine": unsafe_cmd } }
                }),
            )
            .expect("Antigravity response");
            assert_eq!(
                ag["decision"], "deny",
                "Antigravity must deny `{unsafe_cmd}`: {ag:?}"
            );
        }

        // Benign feature-branch push, branch switch + push, and regular commit are allowed.
        for safe_cmd in [
            "git push origin feat/safe",
            "git checkout -b feat/safe && git push -u origin HEAD",
            "git commit -m 'normal commit mentioning --no-verify in text'",
            "git status",
        ] {
            assert!(
                handle_pretooluse_payload(
                    StopHost::ClaudeCode,
                    &json!({ "session_id": "cc-g", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": safe_cmd } }),
                )
                .is_none(),
                "ClaudeCode must allow `{safe_cmd}`"
            );
            let ag = handle_pretooluse_payload(
                StopHost::Antigravity,
                &json!({
                    "conversationId": "ag-g",
                    "cwd": ws,
                    "workspacePaths": [ws],
                    "toolCall": { "name": "run_command", "args": { "CommandLine": safe_cmd } }
                }),
            )
            .expect("Antigravity allow");
            assert_eq!(
                ag["decision"], "allow",
                "Antigravity must allow `{safe_cmd}`: {ag:?}"
            );
        }
    }

    #[test]
    fn stop_hook_continuity_nudge_is_opt_in_once_per_digest_and_respects_blocked_markers() {
        use riff_core::test_env::EnvVarGuard;
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-continuity-nudge");
        let ws = scratch_dir("hook-continuity-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("app.txt"), "v1\n").unwrap();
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

        let task_toml = r#"
version = 1
goal = "Create done.txt"
[[criteria]]
id = "T1"
requirement = "done.txt exists"
cmd = "test -f done.txt"
"#;
        std::fs::write(ws.join(".riff/task-contract.toml"), task_toml).unwrap();
        riff_verify::trust::lock_task_contract(&ws, task_toml.as_bytes()).unwrap();

        // Mark session read-only so normal Stop gate returns Allow.
        handle_userpromptsubmit_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-nudge", "cwd": ws }),
        );

        // 1. Default (RIFF_CONTINUITY_NUDGE unset): NEVER nags interactive users.
        {
            let _off = EnvVarGuard::unset("RIFF_CONTINUITY_NUDGE");
            assert!(
                handle_stop_payload(
                    StopHost::ClaudeCode,
                    &json!({ "session_id": "cc-nudge", "cwd": ws }),
                )
                .is_none()
            );
        }

        // 2. Opt-in RIFF_CONTINUITY_NUDGE=1 with BLOCKED marker -> allows stop cleanly!
        {
            let _on = EnvVarGuard::set("RIFF_CONTINUITY_NUDGE", "1");
            handle_userpromptsubmit_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-nudge-blocked", "cwd": ws }),
            );
            assert!(
                handle_stop_payload(
                    StopHost::ClaudeCode,
                    &json!({
                        "session_id": "cc-nudge-blocked",
                        "cwd": ws,
                        "last_assistant_message": "BLOCKED: missing prod credentials."
                    }),
                )
                .is_none()
            );
        }

        // 3. Opt-in RIFF_CONTINUITY_NUDGE=1 without blocker -> blocks ONCE, then allows on 2nd stop!
        {
            let _on = EnvVarGuard::set("RIFF_CONTINUITY_NUDGE", "1");
            handle_userpromptsubmit_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-nudge-once", "cwd": ws }),
            );
            let first = handle_stop_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-nudge-once", "cwd": ws }),
            )
            .expect("first premature stop should be nudged");
            assert_eq!(first["decision"], "block");
            assert!(
                first["reason"]
                    .as_str()
                    .unwrap()
                    .contains("continuity nudge"),
                "{first:?}"
            );

            // Second stop on the same digest must NOT loop (blocks at most once!).
            let second = handle_stop_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-nudge-once", "cwd": ws }),
            );
            assert!(
                second.is_none(),
                "second stop on same digest must be allowed: {second:?}"
            );
        }
    }

    #[test]
    fn pretooluse_host_policy_kill_switch_deny_single_use_approval_and_workspace_tamper_resistance()
    {
        use riff_core::policy::{
            AGENT_SESSION_ENV_VARS, command_approval_digest, grant_approval_at, policy_path,
            workspace_hash_for_cwd,
        };
        use riff_core::test_env::EnvVarGuard;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-policy-governor");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("hook-policy-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        // 1. Absent `$RIFF_HOME/policy.toml` -> clean no-op even if workspace contains a local `policy.toml`!
        std::fs::write(ws.join("policy.toml"), "kill_switch = true\n").unwrap();
        std::fs::write(ws.join(".riff/policy.toml"), "kill_switch = true\n").unwrap();
        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "cargo test" } }),
            )
            .is_none(),
            "workspace-local policy.toml must be completely ignored"
        );

        // 2. Host `$RIFF_HOME/policy.toml` with `kill_switch = true`:
        //    blocks mutating commands across all hosts, allows read-only commands!
        std::fs::write(policy_path(), "kill_switch = true\n").unwrap();
        std::fs::write(ws.join("policy.toml"), "kill_switch = false\n").unwrap();

        let ks_cc = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "cargo test" } }),
        )
        .expect("kill switch must block mutating command on ClaudeCode");
        assert_eq!(ks_cc["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            ks_cc["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("kill switch")
        );

        let ks_ag = handle_pretooluse_payload(
            StopHost::Antigravity,
            &json!({
                "conversationId": "ag-1",
                "cwd": ws,
                "workspacePaths": [ws],
                "toolCall": { "name": "run_command", "args": { "CommandLine": "rm -f temp.txt" } }
            }),
        )
        .expect("Antigravity kill switch response");
        assert_eq!(ks_ag["decision"], "deny");

        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "s1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "git status" } }),
            )
            .is_none(),
            "read-only commands must remain allowed under kill_switch"
        );

        // 3. `deny` rule blocks permanently; `require_approval` emits Escalation Packet,
        //    refuses `riff approve` inside agent session, allows ONCE outside agent session,
        //    and blocks second replay!
        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "no-prod-drop"
action = "deny"
patterns = ['drop\s+table']

[[rules]]
id = "approve-deploy"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        let denied = handle_pretooluse_payload(
            StopHost::Codex,
            &json!({ "session_id": "cx-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": "psql -c 'DROP TABLE users'" } }),
        )
        .expect("deny rule must block on Codex");
        assert_eq!(denied["decision"], "block");
        assert!(denied["reason"].as_str().unwrap().contains("no-prod-drop"));

        let deploy_cmd = "terraform apply -auto-approve";
        let esc = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": deploy_cmd } }),
        )
        .expect("require_approval must block before approval");
        let esc_reason = esc["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        let ws_hash = workspace_hash_for_cwd(&ws);
        let digest = command_approval_digest(&ws_hash, deploy_cmd);
        assert!(esc_reason.contains("ESCALATION PACKET"), "{esc_reason}");
        assert!(esc_reason.contains("approve-deploy"), "{esc_reason}");
        assert!(
            esc_reason.contains(&format!("riff approve {digest}")),
            "{esc_reason}"
        );

        // Agent self-approval fails closed.
        {
            let _agent = EnvVarGuard::set("CLAUDE_CODE", "1");
            assert_eq!(
                crate::policy::run_approve(&[
                    digest.clone(),
                    "--cwd".into(),
                    ws.display().to_string(),
                ]),
                1
            );
        }

        // Human approval outside agent session succeeds.
        assert_eq!(
            crate::policy::run_approve(&[
                digest.clone(),
                "--cwd".into(),
                ws.display().to_string(),
                "--ttl-secs".into(),
                "300".into(),
                "--note".into(),
                "approved release".into(),
            ]),
            0
        );

        // First execution is allowed and consumes the single-use approval.
        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": deploy_cmd } }),
            )
            .is_none(),
            "first execution with valid approval must be allowed"
        );

        // Second replay is immediately blocked!
        let replay = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": deploy_cmd } }),
        )
        .expect("second replay must be blocked after consumption");
        assert_eq!(replay["hookSpecificOutput"]["permissionDecision"], "deny");

        // Expired approval is also blocked!
        let expired_now = riff_core::state::unix_now().saturating_sub(120);
        grant_approval_at(&ws, &digest, 60, None, expired_now).unwrap();
        let expired = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-1", "cwd": ws, "tool_name": "Bash", "tool_input": { "command": deploy_cmd } }),
        )
        .expect("expired approval must be blocked");
        assert_eq!(expired["hookSpecificOutput"]["permissionDecision"], "deny");
    }

    #[test]
    fn pretooluse_escalation_packet_cwd_unblocks_from_tmp_and_blocks_bypasses() {
        use riff_core::policy::{AGENT_SESSION_ENV_VARS, policy_path, workspace_hash_for_cwd};
        use riff_core::test_env::EnvVarGuard;
        use riff_core::workspace::resolve_workspace_root;
        use std::path::Path;
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("hook-policy-audit-fixes");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let base = scratch_dir("hook-policy-audit-base");
        let ws = base.join("app workspace");
        let subdir = ws.join("infra/prod");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(&subdir).unwrap();

        // 1. Strict kill_switch blocks quoted flags, env prefixes, and mutating riff subcommands.
        std::fs::write(policy_path(), "kill_switch = true\n").unwrap();
        for bypass in [
            "find . -maxdepth 0 '-exec' rm -rf build +",
            "find . \"-delete\"",
            "git diff \"--output=evil.patch\"",
            "GIT_EXTERNAL_DIFF=touch git diff",
            "LD_PRELOAD=/tmp/evil.so ls",
            "git grep -O sh foo",
            "git grep --open-files-in-pager=sh foo",
            "rg --pre sh foo",
            "sort -oout.txt file.txt",
            "riff verify run",
            "riff verify review",
            "riff verify install-git-hook",
            "riff contract check",
            "riff insights export --out /tmp/out.json",
        ] {
            let denied = handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-ks", "cwd": subdir, "tool_name": "Bash", "tool_input": { "command": bypass } }),
            )
            .unwrap_or_else(|| panic!("kill_switch must block `{bypass}`"));
            assert_eq!(denied["hookSpecificOutput"]["permissionDecision"], "deny");
        }

        // 2. Shell-aware rules block all 6 bypass forms AND exact printed `--cwd` command
        //    executed from `/tmp` unblocks the retried hook!
        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "no-prod-delete"
action = "deny"
patterns = ['kubectl\s+delete\s+namespace\s+prod']

[[rules]]
id = "approve-deploy"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        for bypass in [
            "terraform \\\n  apply",
            "\"terraform\" apply",
            "terraform 'apply'",
            r"ter\raform apply",
            "\"kubectl\" \"delete\" namespace prod",
            "sh -c 'ter'\"raform apply\"",
        ] {
            let blocked = handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-bypass", "cwd": subdir, "tool_name": "Bash", "tool_input": { "command": bypass } }),
            )
            .unwrap_or_else(|| panic!("policy rule must block `{bypass}`"));
            assert_eq!(blocked["hookSpecificOutput"]["permissionDecision"], "deny");
        }

        let deploy_cmd = "terraform \\\n  apply -auto-approve";
        let esc = handle_pretooluse_payload(
            StopHost::ClaudeCode,
            &json!({ "session_id": "cc-esc", "cwd": subdir, "tool_name": "Bash", "tool_input": { "command": deploy_cmd } }),
        )
        .expect("deploy must require approval");
        let reason = esc["hookSpecificOutput"]["permissionDecisionReason"]
            .as_str()
            .unwrap();
        let approve_line = reason
            .lines()
            .find_map(|line| line.trim().strip_prefix("approve: "))
            .expect("Escalation Packet must contain `approve:` line");

        // Parse the exact printed command with POSIX `sh` from `/tmp` and run `execute_approve` from `/tmp`.
        let sh_out = Command::new("sh")
            .current_dir("/tmp")
            .arg("-c")
            .arg(format!("set -- {approve_line}; printf '%s\\0' \"$@\""))
            .output()
            .expect("sh parse printed approve command");
        assert!(sh_out.status.success(), "{sh_out:?}");
        let argv: Vec<String> = sh_out
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8(s.to_vec()).unwrap())
            .collect();
        assert_eq!(argv[0], "riff");
        assert_eq!(argv[1], "approve");

        let ok_msg = crate::policy::execute_approve(&argv[2..], Path::new("/tmp"))
            .unwrap()
            .unwrap();
        let resolved_ws = resolve_workspace_root(&subdir);
        let ws_hash = workspace_hash_for_cwd(&subdir);
        assert!(
            ok_msg.contains(&resolved_ws.display().to_string()),
            "{ok_msg}"
        );
        assert!(ok_msg.contains(&ws_hash), "{ok_msg}");

        // Retrying the hook (even with canonical equivalent quoting!) now succeeds and consumes approval!
        assert!(
            handle_pretooluse_payload(
                StopHost::ClaudeCode,
                &json!({ "session_id": "cc-esc", "cwd": subdir, "tool_name": "Bash", "tool_input": { "command": "terraform apply -auto-approve" } }),
            )
            .is_none(),
            "retried hook must be unblocked after running printed `--cwd` command from /tmp"
        );
    }
}
