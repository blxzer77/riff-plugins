//! Host-only Autonomy Governor CLI (`riff approve` & `riff policy`).
//!
//! - `riff approve <digest> [--ttl-secs 300] [--note "..."] [--cwd <dir>]`
//!   Grants a single-use, TTL-bounded, workspace-bound approval in
//!   `$RIFF_HOME/state/approvals.json`. Fails closed inside any detected
//!   coding-agent session (`AGENT_SESSION_ENV_VARS`).
//! - `riff policy status [--json]`
//!   Read-only summary of `$RIFF_HOME/policy.toml`, kill switch, rule count,
//!   and active unexpired approvals.
//! - `riff policy revoke <digest> [--cwd <dir>]`
//!   Revokes active approval(s) matching `<digest>`.
//! - `riff policy check --command <cmd> [--cwd <dir>] [--consume] [--json]`
//!   Evaluates a shell command against `$RIFF_HOME/policy.toml` (used by host
//!   extensions such as Pi's `tool_call` hook and for operator dry-runs).

use std::path::{Path, PathBuf};

use serde_json::json;

use riff_core::policy::{
    AutonomyGovernor, DEFAULT_APPROVAL_TTL_SECS, PolicyDecision, grant_approval,
    inspect_policy_status, revoke_approval,
};
use riff_core::workspace::resolve_workspace_root;

pub const APPROVE_HELP: &str = "\
Usage: riff approve <digest> [--ttl-secs <secs>] [--note <text>] [--cwd <dir>]

Grants a single-use, workspace-bound approval for a command digest requested by
the host Autonomy Governor (`$RIFF_HOME/policy.toml`). Refuses to run inside
detected coding-agent sessions so unattended agents can never self-approve.

Options:
  --ttl-secs <secs>  Approval validity window in seconds (default: 300)
  --note <text>      Optional audit note stored alongside the approval
  --cwd <dir>        Workspace directory to bind the approval to (default: current dir)
  -h, --help         Show this help
";

pub const POLICY_HELP: &str = "\
Usage: riff policy <subcommand> [args...]

Subcommands:
  status [--json]                                         Read-only summary of $RIFF_HOME/policy.toml & active approvals
  revoke <digest> [--cwd <dir>]                           Revoke an active approval by digest
  check --command <cmd> [--cwd <dir>] [--consume] [--json] Evaluate a shell command against $RIFF_HOME/policy.toml
";

pub fn run_approve(args: &[String]) -> i32 {
    let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match execute_approve(args, &default_cwd) {
        Ok(Some(msg)) => {
            println!("{msg}");
            0
        }
        Ok(None) => 0,
        Err((code, msg)) => {
            eprintln!("{msg}");
            code
        }
    }
}

pub(crate) fn execute_approve(
    args: &[String],
    default_cwd: &Path,
) -> Result<Option<String>, (i32, String)> {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{APPROVE_HELP}");
        return Ok(None);
    }

    let mut digest: Option<String> = None;
    let mut ttl_secs = DEFAULT_APPROVAL_TTL_SECS;
    let mut note: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--ttl-secs" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err((2, "riff approve: `--ttl-secs` requires a value".into()));
                };
                match val.parse::<u64>() {
                    Ok(n) => ttl_secs = n,
                    Err(_) => {
                        return Err((
                            2,
                            format!("riff approve: invalid `--ttl-secs` value `{val}`"),
                        ));
                    }
                }
            }
            flag if flag.starts_with("--ttl-secs=") => {
                let val = &flag["--ttl-secs=".len()..];
                match val.parse::<u64>() {
                    Ok(n) => ttl_secs = n,
                    Err(_) => {
                        return Err((
                            2,
                            format!("riff approve: invalid `--ttl-secs` value `{val}`"),
                        ));
                    }
                }
            }
            "--note" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err((2, "riff approve: `--note` requires a value".into()));
                };
                note = Some(val.clone());
            }
            flag if flag.starts_with("--note=") => {
                note = Some(flag["--note=".len()..].to_string());
            }
            "--cwd" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err((2, "riff approve: `--cwd` requires a value".into()));
                };
                cwd = Some(PathBuf::from(val));
            }
            flag if flag.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&flag["--cwd=".len()..]));
            }
            flag if flag.starts_with('-') => {
                return Err((
                    2,
                    format!("riff approve: unexpected flag `{flag}`\n\n{APPROVE_HELP}"),
                ));
            }
            positional => {
                if digest.is_some() {
                    return Err((
                        2,
                        format!("riff approve: unexpected extra argument `{positional}`"),
                    ));
                }
                digest = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(digest) = digest else {
        return Err((
            2,
            format!("riff approve: missing <digest>\n\n{APPROVE_HELP}"),
        ));
    };

    let target_cwd = cwd.unwrap_or_else(|| default_cwd.to_path_buf());
    let resolved_root = resolve_workspace_root(&target_cwd);

    match grant_approval(&resolved_root, &digest, ttl_secs, note.as_deref()) {
        Ok(entry) => Ok(Some(format!(
            "riff approve: granted single-use approval `{}` for workspace `{}` ({}) (ttl={}s, expires_at={})",
            entry.digest,
            resolved_root.display(),
            entry.workspace_hash,
            ttl_secs,
            entry.expires_at
        ))),
        Err(err) => Err((1, format!("riff approve: {err}"))),
    }
}

pub fn run_policy(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        if args.is_empty() {
            eprint!("{POLICY_HELP}");
            return 2;
        }
        print!("{POLICY_HELP}");
        return 0;
    }

    match args[0].as_str() {
        "status" => run_policy_status(&args[1..]),
        "revoke" => run_policy_revoke(&args[1..]),
        "check" => run_policy_check(&args[1..]),
        other => {
            eprintln!("riff policy: unknown subcommand `{other}`\n\n{POLICY_HELP}");
            2
        }
    }
}

fn run_policy_status(args: &[String]) -> i32 {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                print!("{POLICY_HELP}");
                return 0;
            }
            other => {
                eprintln!("riff policy status: unexpected argument `{other}`");
                return 2;
            }
        }
    }

    let status = inspect_policy_status();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&status).unwrap());
    } else {
        println!("policy: {}", status.policy_path);
        if !status.policy_present {
            println!("  state:            absent (no-op)");
        } else if !status.valid {
            println!(
                "  state:            INVALID ({})",
                status.error.as_deref().unwrap_or("parse error")
            );
        } else {
            println!("  state:            active");
            println!(
                "  kill_switch:      {}",
                if status.kill_switch {
                    "ACTIVE (blocking non-read-only commands)"
                } else {
                    "inactive"
                }
            );
            println!(
                "  rules:            {} total ({} deny, {} require_approval)",
                status.rule_count, status.deny_rule_count, status.require_approval_rule_count
            );
            if !status.rule_ids.is_empty() {
                println!("  rule_ids:         {}", status.rule_ids.join(", "));
            }
        }
        println!("  active_approvals: {}", status.active_approvals.len());
        let now = riff_core::state::unix_now();
        for a in &status.active_approvals {
            let rem = a.expires_at.saturating_sub(now);
            let note_suffix = a
                .note
                .as_deref()
                .map(|n| format!(" note={n:?}"))
                .unwrap_or_default();
            println!(
                "    - {} (workspace={}, {}s left{})",
                a.digest, a.workspace_hash, rem, note_suffix
            );
        }
    }

    if status.valid { 0 } else { 1 }
}

fn run_policy_revoke(args: &[String]) -> i32 {
    let mut digest: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print!("{POLICY_HELP}");
                return 0;
            }
            "--cwd" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff policy revoke: `--cwd` requires a value");
                    return 2;
                };
                cwd = Some(PathBuf::from(val));
            }
            flag if flag.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&flag["--cwd=".len()..]));
            }
            flag if flag.starts_with('-') => {
                eprintln!("riff policy revoke: unexpected flag `{flag}`");
                return 2;
            }
            positional => {
                if digest.is_some() {
                    eprintln!("riff policy revoke: unexpected extra argument `{positional}`");
                    return 2;
                }
                digest = Some(positional.to_string());
            }
        }
        i += 1;
    }

    let Some(digest) = digest else {
        eprintln!("riff policy revoke: missing <digest>");
        return 2;
    };

    match revoke_approval(cwd.as_deref(), &digest) {
        Ok(0) => {
            eprintln!("riff policy revoke: no active approval found for digest `{digest}`");
            1
        }
        Ok(n) => {
            println!("riff policy revoke: revoked {n} active approval(s) for digest `{digest}`");
            0
        }
        Err(err) => {
            eprintln!("riff policy revoke: {err}");
            1
        }
    }
}

fn run_policy_check(args: &[String]) -> i32 {
    let mut command: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut consume = false;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print!("{POLICY_HELP}");
                return 0;
            }
            "--command" | "--cmd" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff policy check: `--command` requires a value");
                    return 2;
                };
                command = Some(val.clone());
            }
            flag if flag.starts_with("--command=") => {
                command = Some(flag["--command=".len()..].to_string());
            }
            flag if flag.starts_with("--cmd=") => {
                command = Some(flag["--cmd=".len()..].to_string());
            }
            "--cwd" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff policy check: `--cwd` requires a value");
                    return 2;
                };
                cwd = Some(PathBuf::from(val));
            }
            flag if flag.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&flag["--cwd=".len()..]));
            }
            "--consume" => consume = true,
            "--json" => as_json = true,
            other => {
                eprintln!("riff policy check: unexpected argument `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let Some(cmd) = command else {
        eprintln!("riff policy check: missing `--command <cmd>`");
        return 2;
    };

    let target_cwd = cwd
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let decision = AutonomyGovernor::evaluate_for_cwd(&target_cwd, &cmd, consume);
    let blocked = decision.is_blocked();

    if as_json {
        let payload = match &decision {
            PolicyDecision::NoPolicy => json!({
                "decision": "allow",
                "policyPresent": false,
                "approvalRequired": false,
                "consumed": false,
            }),
            PolicyDecision::Allow => json!({
                "decision": "allow",
                "policyPresent": true,
                "approvalRequired": false,
                "consumed": false,
            }),
            PolicyDecision::AllowedWithApproval {
                rule_id,
                digest,
                consumed,
                note,
            } => json!({
                "decision": "allow",
                "policyPresent": true,
                "approvalRequired": true,
                "consumed": consumed,
                "ruleId": rule_id,
                "digest": digest,
                "note": note,
            }),
            PolicyDecision::KillSwitchBlocked { reason } => json!({
                "decision": "block",
                "policyPresent": true,
                "approvalRequired": false,
                "killSwitch": true,
                "reason": reason,
            }),
            PolicyDecision::Denied { rule_id, reason } => json!({
                "decision": "block",
                "policyPresent": true,
                "approvalRequired": false,
                "ruleId": rule_id,
                "reason": reason,
            }),
            PolicyDecision::RequiresApproval {
                rule_id,
                digest,
                reason,
                ..
            } => json!({
                "decision": "block",
                "policyPresent": true,
                "approvalRequired": true,
                "ruleId": rule_id,
                "digest": digest,
                "reason": reason,
            }),
            PolicyDecision::InvalidPolicy { reason } => json!({
                "decision": "block",
                "policyPresent": true,
                "approvalRequired": false,
                "invalidPolicy": true,
                "reason": reason,
            }),
        };
        println!("{payload}");
    } else if let Some(reason) = decision.block_reason() {
        eprintln!("{reason}");
    } else {
        println!("ALLOW");
    }

    if blocked { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::policy::{
        AGENT_SESSION_ENV_VARS, PolicyConfig, command_approval_digest, parse_policy_toml,
        policy_path, workspace_hash_for_cwd,
    };
    use riff_core::test_env::{EnvVarGuard, TEST_ENV_LOCK, TempHome, scratch_dir};

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_string()).collect()
    }

    #[test]
    fn custom_toml_parser_matches_toml_crate_on_valid_and_invalid_policies() {
        let valid_docs = [
            "",
            "# comment only\nkill_switch = true\n",
            r#"
kill_switch = false

[[rules]]
id = "block-prod-delete"
action = "deny"
description = "Never delete prod"
patterns = [
  'kubectl\s+delete\s+.*prod',
  "DROP TABLE", # inline comment
]

[[rules]]
id = "approve-deploy"
action = "require_approval"
patterns = ['terraform\s+apply', "helm upgrade"]
"#,
        ];
        for doc in valid_docs {
            let from_crate: PolicyConfig = toml::from_str(doc).unwrap();
            let from_core = parse_policy_toml(doc).unwrap();
            assert_eq!(from_core, from_crate, "mismatch on:\n{doc}");
        }

        let invalid_docs = [
            "unknown_top_level = true\n",
            "kill_switch = \"yes\"\n",
            "[[rules]]\nid = \"r1\"\naction = \"deny\"\npattern = [\"x\"]\n",
            "[[rules]]\nid = \"r1\"\naction = \"allow\"\npatterns = [\"x\"]\n",
            "[[rules]]\nid = \"r1\"\naction = \"deny\"\n",
        ];
        for doc in invalid_docs {
            assert!(
                toml::from_str::<PolicyConfig>(doc).is_err(),
                "toml crate should reject:\n{doc}"
            );
            assert!(
                parse_policy_toml(doc).is_err(),
                "riff_core parser should reject:\n{doc}"
            );
        }
    }

    #[test]
    fn cli_approve_policy_status_check_and_revoke_lifecycle() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-policy-lifecycle");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("cli-policy-ws");
        let ws_str = ws.display().to_string();

        // Absent policy -> status ok, check allows.
        assert_eq!(run_policy(&args(&["status"])), 0);
        assert_eq!(
            run_policy(&args(&[
                "check",
                "--cwd",
                &ws_str,
                "--command",
                "terraform apply",
                "--consume",
                "--json",
            ])),
            0
        );

        // Write host-only `$RIFF_HOME/policy.toml`.
        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "deploy-approval"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        let cmd = "terraform apply";
        let ws_hash = workspace_hash_for_cwd(&ws);
        let digest = command_approval_digest(&ws_hash, cmd);

        // Blocked before approval.
        assert_eq!(
            run_policy(&args(&[
                "check",
                "--cwd",
                &ws_str,
                "--command",
                cmd,
                "--consume",
                "--json",
            ])),
            1
        );

        // Refused inside agent session!
        {
            let _agent = EnvVarGuard::set("CODEX_SESSION_ID", "codex-unattended");
            assert_eq!(
                run_approve(&args(&[&digest, "--cwd", &ws_str, "--ttl-secs", "120"])),
                1
            );
        }

        // Succeeds outside agent session.
        assert_eq!(
            run_approve(&args(&[
                &digest,
                "--cwd",
                &ws_str,
                "--ttl-secs",
                "120",
                "--note",
                "human verified"
            ])),
            0
        );
        assert_eq!(run_policy(&args(&["status", "--json"])), 0);

        // Dry-run check allows WITHOUT consuming.
        assert_eq!(
            run_policy(&args(&[
                "check",
                "--cwd",
                &ws_str,
                "--command",
                cmd,
                "--json",
            ])),
            0
        );

        // Consuming check allows ONCE, then second replay blocks!
        assert_eq!(
            run_policy(&args(&[
                "check",
                "--cwd",
                &ws_str,
                "--command",
                cmd,
                "--consume",
                "--json",
            ])),
            0
        );
        assert_eq!(
            run_policy(&args(&[
                "check",
                "--cwd",
                &ws_str,
                "--command",
                cmd,
                "--consume",
                "--json",
            ])),
            1
        );

        // Grant again, then revoke -> blocked again, and revoking a missing digest returns 1.
        assert_eq!(run_approve(&args(&[&digest, "--cwd", &ws_str])), 0);
        assert_eq!(run_policy(&args(&["revoke", &digest])), 0);
        assert_eq!(run_policy(&args(&["revoke", &digest])), 1);
        assert_eq!(
            run_policy(&args(&[
                "check",
                "--cwd",
                &ws_str,
                "--command",
                cmd,
                "--consume",
            ])),
            1
        );
    }

    #[test]
    fn approve_prints_resolved_workspace_path_and_exact_packet_cwd_works_from_tmp() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-approve-cwd-from-tmp");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let base = scratch_dir("cli-approve-cwd-base");
        let ws = base.join("team repo 'prod'");
        let nested = ws.join("services/api");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        std::fs::write(
            policy_path(),
            r#"
[[rules]]
id = "deploy-approval"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        let cmd = "terraform apply -auto-approve";
        let resolved_ws = resolve_workspace_root(&nested);
        let ws_hash = workspace_hash_for_cwd(&nested);

        // 1. Trigger Escalation Packet from nested dir inside workspace.
        let decision = AutonomyGovernor::evaluate_for_cwd(&nested, cmd, true);
        let (digest, packet) = match decision {
            PolicyDecision::RequiresApproval { digest, reason, .. } => (digest, reason),
            other => panic!("expected RequiresApproval, got {other:?}"),
        };

        // 2. Extract the exact `approve: ...` command printed in the Escalation Packet.
        let approve_line = packet
            .lines()
            .find_map(|line| line.trim().strip_prefix("approve: "))
            .expect("Escalation Packet must include an `approve:` command line");
        assert!(
            approve_line.starts_with(&format!("riff approve {digest} --cwd ")),
            "unexpected approve line: {approve_line}"
        );

        // 3. Parse the EXACT printed command using POSIX `/bin/sh` from `/tmp` (no writes to /tmp!).
        let sh_out = Command::new("sh")
            .current_dir("/tmp")
            .arg("-c")
            .arg(format!("set -- {approve_line}; printf '%s\\0' \"$@\""))
            .output()
            .expect("spawn sh to parse printed approve command");
        assert!(sh_out.status.success(), "{sh_out:?}");
        let parsed_argv: Vec<String> = sh_out
            .stdout
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8(s.to_vec()).unwrap())
            .collect();
        assert_eq!(parsed_argv[0], "riff");
        assert_eq!(parsed_argv[1], "approve");

        // 4. Running `riff approve <digest>` WITHOUT `--cwd` from `/tmp` binds to `/tmp`, NOT `ws`!
        let wrong_ws_msg = execute_approve(&args(&[&digest]), Path::new("/tmp"))
            .unwrap()
            .unwrap();
        assert!(wrong_ws_msg.contains("/tmp"), "{wrong_ws_msg}");
        assert!(
            matches!(
                AutonomyGovernor::evaluate_for_cwd(&nested, cmd, true),
                PolicyDecision::RequiresApproval { .. }
            ),
            "approval granted for /tmp must NOT unblock workspace"
        );

        // 5. Running the EXACT printed `--cwd <workspace>` command from `/tmp` displays BOTH
        //    the resolved workspace path and `ws-...` hash, and grants approval for `ws`!
        let ok_msg = execute_approve(&parsed_argv[2..], Path::new("/tmp"))
            .unwrap()
            .unwrap();
        assert!(
            ok_msg.contains(&resolved_ws.display().to_string()),
            "approve output must include resolved workspace path: {ok_msg}"
        );
        assert!(
            ok_msg.contains(&ws_hash),
            "approve output must include workspace hash: {ok_msg}"
        );

        let retried = AutonomyGovernor::evaluate_for_cwd(&nested, cmd, true);
        assert!(
            matches!(
                retried,
                PolicyDecision::AllowedWithApproval { consumed: true, .. }
            ),
            "retried command must be unblocked after running printed --cwd command from /tmp: {retried:?}"
        );
    }
}
