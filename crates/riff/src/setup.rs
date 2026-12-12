//! Idempotent project and `$RIFF_HOME` setup (`riff setup`).
//!
//! Initializes `$RIFF_HOME/config.json` (never overwriting an existing config)
//! and, when `--project <dir>` is passed, wires non-destructive project-scoped
//! MCP + Stop-hook + Git `pre-commit` delivery gates inside `<dir>` without
//! ever touching global `~/.claude` or `~/.codex` user settings implicitly.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use riff_core::workspace::resolve_workspace_root;
use riff_verify::gate::install_git_pre_commit_hook;

pub const HELP: &str = "\
Usage: riff setup [options]

Initializes $RIFF_HOME/config.json (never overwrites) and optionally configures
project-local multi-agent MCP + Delivery Gate hooks inside `--project <dir>`.

Options:
  --project <dir>    Configure project-local MCP & Stop-hook wiring inside <dir>
  --host <name>      Target host(s): `all` (default), `claude-code`, `codex`, `antigravity`, `mcp`
  --git-hook         Also install `.git/hooks/pre-commit` (`riff verify gate --stage pre-commit`)
  --dry-run          Report planned actions without writing files
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupAction {
    pub target: String,
    pub status: &'static str,
    pub detail: String,
}

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return 0;
    }

    let mut project: Option<PathBuf> = None;
    let mut host = "all".to_string();
    let mut git_hook = false;
    let mut dry_run = false;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--git-hook" => git_hook = true,
            "--dry-run" => dry_run = true,
            "--json" => as_json = true,
            "--project" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("riff setup: `--project` requires a directory");
                    return 2;
                };
                project = Some(PathBuf::from(v));
            }
            "--host" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("riff setup: `--host` requires a value");
                    return 2;
                };
                host = v.clone();
            }
            other if other.starts_with("--project=") => {
                project = Some(PathBuf::from(&other["--project=".len()..]));
            }
            other if other.starts_with("--host=") => {
                host = other["--host=".len()..].to_string();
            }
            other => {
                eprintln!("riff setup: unknown option `{other}`\n\n{HELP}");
                return 2;
            }
        }
        i += 1;
    }

    if !matches!(
        host.as_str(),
        "all" | "claude-code" | "codex" | "antigravity" | "mcp"
    ) {
        eprintln!(
            "riff setup: unsupported `--host {host}` (expected all|claude-code|codex|antigravity|mcp)"
        );
        return 2;
    }

    let mut actions = Vec::new();
    let cfg_path = riff_core::home::config_path();
    if cfg_path.exists() {
        actions.push(SetupAction {
            target: cfg_path.display().to_string(),
            status: "unchanged",
            detail: "already exists".into(),
        });
    } else if dry_run {
        actions.push(SetupAction {
            target: cfg_path.display().to_string(),
            status: "planned",
            detail: "write starter $RIFF_HOME/config.json".into(),
        });
    } else {
        let code = riff_web::cli::setup::init(&[]);
        if code != 0 {
            return code;
        }
        actions.push(SetupAction {
            target: cfg_path.display().to_string(),
            status: "written",
            detail: "initialized $RIFF_HOME/config.json".into(),
        });
    }

    if let Some(proj_dir) = project {
        let root = resolve_workspace_root(&proj_dir);
        if let Err(err) = setup_project(&root, &host, git_hook, dry_run, &mut actions) {
            eprintln!("riff setup: {err}");
            return 1;
        }
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&actions).unwrap());
    } else {
        for act in &actions {
            println!("[{:<9}] {} — {}", act.status, act.target, act.detail);
        }
    }
    0
}

pub fn setup_project(
    root: &Path,
    host: &str,
    git_hook: bool,
    dry_run: bool,
    actions: &mut Vec<SetupAction>,
) -> Result<(), String> {
    let include_mcp = matches!(host, "all" | "claude-code" | "mcp");
    let include_cc = matches!(host, "all" | "claude-code");
    let include_codex = matches!(host, "all" | "codex");
    let include_ag = matches!(host, "all" | "antigravity");

    if include_mcp {
        let mcp_path = root.join(".mcp.json");
        merge_json_file(
            &mcp_path,
            dry_run,
            actions,
            "register `riff mcp` stdio server",
            |doc| {
                let servers = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("mcpServers")
                    .or_insert_with(|| json!({}));
                if let Some(map) = servers.as_object_mut() {
                    map.insert(
                        "riff".into(),
                        json!({
                            "command": "riff",
                            "args": ["mcp"]
                        }),
                    );
                }
            },
        )?;
    }

    if include_cc {
        let cc_path = root.join(".claude/settings.local.json");
        merge_json_file(
            &cc_path,
            dry_run,
            actions,
            "wire Claude Code Stop delivery gate + PreToolUse web hook",
            |doc| {
                let hooks = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("hooks")
                    .or_insert_with(|| json!({}));
                if let Some(hmap) = hooks.as_object_mut() {
                    hmap.insert(
                        "Stop".into(),
                        json!([{
                            "hooks": [{
                                "type": "command",
                                "command": "riff hook stop --agent claude-code",
                                "timeout": 15
                            }]
                        }]),
                    );
                    hmap.insert(
                        "PreToolUse".into(),
                        json!([{
                            "matcher": "WebSearch|WebFetch",
                            "hooks": [{
                                "type": "command",
                                "command": "riff hook pretooluse --agent claude-code",
                                "timeout": 10
                            }]
                        }]),
                    );
                }
            },
        )?;
    }

    if include_codex {
        let codex_path = root.join(".codex/hooks.json");
        merge_json_file(
            &codex_path,
            dry_run,
            actions,
            "wire Codex Stop delivery gate",
            |doc| {
                let hooks = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("hooks")
                    .or_insert_with(|| json!({}));
                if let Some(hmap) = hooks.as_object_mut() {
                    hmap.insert(
                        "Stop".into(),
                        json!([{
                            "hooks": [{
                                "type": "command",
                                "command": "riff hook stop --agent codex",
                                "timeout": 15
                            }]
                        }]),
                    );
                }
            },
        )?;
    }

    if include_ag {
        let ag_path = root.join(".antigravity/hooks.json");
        merge_json_file(
            &ag_path,
            dry_run,
            actions,
            "wire Antigravity AfterAgent delivery gate + PreToolUse web hook",
            |doc| {
                doc.as_object_mut().unwrap().insert(
                    "riff-verify".into(),
                    json!({
                        "AfterAgent": [{
                            "matcher": "",
                            "hooks": [{
                                "type": "command",
                                "command": "riff hook afteragent --agent antigravity",
                                "timeout": 15
                            }]
                        }]
                    }),
                );
            },
        )?;
    }

    if git_hook {
        let hook_target = root.join(".git/hooks/pre-commit");
        if dry_run {
            actions.push(SetupAction {
                target: hook_target.display().to_string(),
                status: "planned",
                detail: "install Git pre-commit delivery gate".into(),
            });
        } else {
            let installed = install_git_pre_commit_hook(root, false)?;
            actions.push(SetupAction {
                target: installed.display().to_string(),
                status: "written",
                detail: "installed Git pre-commit delivery gate".into(),
            });
        }
    }

    Ok(())
}

fn merge_json_file(
    path: &Path,
    dry_run: bool,
    actions: &mut Vec<SetupAction>,
    detail: &str,
    mutate: impl FnOnce(&mut Value),
) -> Result<(), String> {
    let existing_raw = std::fs::read_to_string(path).ok();
    let mut doc: Value = match &existing_raw {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| format!("cannot parse existing JSON at {}: {e}", path.display()))?,
        None => json!({}),
    };
    if !doc.is_object() {
        return Err(format!("expected JSON object in {}", path.display()));
    }
    mutate(&mut doc);
    let rendered = format!(
        "{}\n",
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
    );

    if existing_raw.as_deref() == Some(rendered.as_str()) {
        actions.push(SetupAction {
            target: path.display().to_string(),
            status: "unchanged",
            detail: detail.into(),
        });
        return Ok(());
    }

    if dry_run {
        actions.push(SetupAction {
            target: path.display().to_string(),
            status: "planned",
            detail: detail.into(),
        });
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, rendered.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    actions.push(SetupAction {
        target: path.display().to_string(),
        status: "written",
        detail: detail.into(),
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    #[test]
    fn setup_project_merges_existing_mcp_json_idempotently_and_installs_git_hook() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("setup-proj");
        let ws = scratch_dir("setup-ws");
        std::process::Command::new("git")
            .args(["init"])
            .current_dir(&ws)
            .output()
            .unwrap();

        // Pre-populate `.mcp.json` with an existing server to prove non-destructive merge!
        std::fs::write(
            ws.join(".mcp.json"),
            r#"{"mcpServers":{"other":{"command":"other-mcp"}}}"#,
        )
        .unwrap();

        let mut actions = Vec::new();
        setup_project(&ws, "all", true, false, &mut actions).unwrap();
        let mcp: Value =
            serde_json::from_str(&std::fs::read_to_string(ws.join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(mcp["mcpServers"]["riff"]["command"], "riff");
        assert!(ws.join(".claude/settings.local.json").is_file());
        assert!(ws.join(".codex/hooks.json").is_file());
        assert!(ws.join(".git/hooks/pre-commit").is_file());

        // Second run must be idempotent ("unchanged").
        let mut second = Vec::new();
        setup_project(&ws, "all", false, false, &mut second).unwrap();
        assert!(second.iter().all(|a| a.status == "unchanged"));
    }
}
