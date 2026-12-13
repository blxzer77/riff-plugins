//! Idempotent project and `$RIFF_HOME` setup (`riff setup`).
//!
//! Initializes `$RIFF_HOME/config.json` (never overwriting an existing config)
//! and, when `--project <dir>` is passed, wires non-destructive project-scoped
//! MCP + Stop-hook + Git `pre-commit` delivery gates inside `<dir>` without
//! ever touching global `~/.claude` or `~/.codex` user settings implicitly.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use riff_core::workspace::{ensure_no_symlink_components, resolve_workspace_root};
use riff_verify::gate::{check_git_pre_commit_hook_installable, install_git_pre_commit_hook};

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
        if let Err(err) = init_starter_config_quiet(&cfg_path) {
            eprintln!("riff setup: {err}");
            return 1;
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

fn init_starter_config_quiet(cfg_path: &Path) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = cfg_path.parent() {
        riff_core::home::ensure_private_dir(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let starter = serde_json::to_string_pretty(&json!({
        "web": {},
        "verify": {},
        "gate": { "mode": "block" }
    }))
    .map_err(|e| e.to_string())?;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(cfg_path)
        .map_err(|e| format!("cannot create {}: {e}", cfg_path.display()))?;
    file.write_all(format!("{starter}\n").as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", cfg_path.display()))?;
    riff_core::state::set_private(cfg_path);
    Ok(())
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
        merge_json_file(
            root,
            Path::new(".mcp.json"),
            dry_run,
            actions,
            "register `riff mcp` stdio server",
            |doc| {
                let servers = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("mcpServers")
                    .or_insert_with(|| json!({}));
                let map = servers
                    .as_object_mut()
                    .ok_or_else(|| "expected `mcpServers` to be a JSON object".to_string())?;
                map.insert(
                    "riff".into(),
                    json!({
                        "command": "riff",
                        "args": ["mcp"]
                    }),
                );
                Ok(())
            },
        )?;
    }

    if include_cc {
        merge_json_file(
            root,
            Path::new(".claude/settings.local.json"),
            dry_run,
            actions,
            "wire Claude Code Stop delivery gate + PreToolUse web/commit hooks",
            |doc| {
                let hooks = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("hooks")
                    .or_insert_with(|| json!({}));
                let hmap = hooks
                    .as_object_mut()
                    .ok_or_else(|| "expected `hooks` to be a JSON object".to_string())?;
                upsert_hook_entry(
                    hmap,
                    "Stop",
                    "riff hook stop --agent claude-code",
                    json!({
                        "hooks": [{
                            "type": "command",
                            "command": "riff hook stop --agent claude-code",
                            "timeout": 15
                        }]
                    }),
                )?;
                upsert_hook_entry(
                    hmap,
                    "PreToolUse",
                    "riff hook pretooluse --agent claude-code",
                    json!({
                        "matcher": "WebSearch|WebFetch|Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "riff hook pretooluse --agent claude-code",
                            "timeout": 10
                        }]
                    }),
                )?;
                Ok(())
            },
        )?;
    }

    if include_codex {
        merge_json_file(
            root,
            Path::new(".codex/hooks.json"),
            dry_run,
            actions,
            "wire Codex Stop delivery gate + PreToolUse commit gate",
            |doc| {
                let hooks = doc
                    .as_object_mut()
                    .unwrap()
                    .entry("hooks")
                    .or_insert_with(|| json!({}));
                let hmap = hooks
                    .as_object_mut()
                    .ok_or_else(|| "expected `hooks` to be a JSON object".to_string())?;
                upsert_hook_entry(
                    hmap,
                    "Stop",
                    "riff hook stop --agent codex",
                    json!({
                        "hooks": [{
                            "type": "command",
                            "command": "riff hook stop --agent codex",
                            "timeout": 15
                        }]
                    }),
                )?;
                upsert_hook_entry(
                    hmap,
                    "PreToolUse",
                    "riff hook pretooluse --agent codex",
                    json!({
                        "matcher": "Bash",
                        "hooks": [{
                            "type": "command",
                            "command": "riff hook pretooluse --agent codex",
                            "timeout": 10
                        }]
                    }),
                )?;
                Ok(())
            },
        )?;
        merge_codex_mcp_toml(root, dry_run, actions)?;
    }

    if include_ag {
        merge_json_file(
            root,
            Path::new(".agents/hooks.json"),
            dry_run,
            actions,
            "wire Antigravity Stop delivery gate + PreToolUse web/commit hooks",
            |doc| {
                let obj = doc.as_object_mut().unwrap();
                obj.insert(
                    "riff-verify".into(),
                    json!({
                        "Stop": [{
                            "type": "command",
                            "command": "riff hook stop --agent antigravity",
                            "timeout": 15
                        }],
                        "PreToolUse": [{
                            "matcher": "search_web|read_url_content|run_command",
                            "hooks": [{
                                "type": "command",
                                "command": "riff hook pretooluse --agent antigravity",
                                "timeout": 10
                            }]
                        }]
                    }),
                );
                Ok(())
            },
        )?;
    }

    if git_hook {
        let (hook_target, already_riff) = check_git_pre_commit_hook_installable(root, false)?;
        if dry_run {
            actions.push(SetupAction {
                target: hook_target.display().to_string(),
                status: if already_riff { "unchanged" } else { "planned" },
                detail: "install Git pre-commit delivery gate".into(),
            });
        } else {
            let installed = install_git_pre_commit_hook(root, false)?;
            actions.push(SetupAction {
                target: installed.display().to_string(),
                status: if already_riff { "unchanged" } else { "written" },
                detail: "installed Git pre-commit delivery gate".into(),
            });
        }
    }

    Ok(())
}

fn upsert_hook_entry(
    hmap: &mut serde_json::Map<String, Value>,
    event: &str,
    command_sig: &str,
    desired: Value,
) -> Result<(), String> {
    let slot = hmap.entry(event.to_string()).or_insert_with(|| json!([]));
    let arr = slot
        .as_array_mut()
        .ok_or_else(|| format!("expected `hooks.{event}` to be a JSON array"))?;
    let existing_pos = arr.iter().position(|entry| {
        entry
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|hs| {
                hs.iter()
                    .any(|h| h.get("command").and_then(Value::as_str) == Some(command_sig))
            })
    });
    match existing_pos {
        Some(idx) => arr[idx] = desired,
        None => arr.push(desired),
    }
    Ok(())
}

fn merge_codex_mcp_toml(
    root: &Path,
    dry_run: bool,
    actions: &mut Vec<SetupAction>,
) -> Result<(), String> {
    let path = ensure_no_symlink_components(root, Path::new(".codex/config.toml"))?;
    let existing = std::fs::read_to_string(&path).ok();
    let mut doc: toml::Table = match &existing {
        Some(raw) => toml::from_str(raw)
            .map_err(|e| format!("cannot parse existing TOML at {}: {e}", path.display()))?,
        None => toml::Table::new(),
    };
    let servers = doc
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let servers_tbl = servers
        .as_table_mut()
        .ok_or_else(|| format!("expected `[mcp_servers]` table in {}", path.display()))?;
    let mut riff_tbl = toml::Table::new();
    riff_tbl.insert("command".into(), toml::Value::String("riff".into()));
    riff_tbl.insert(
        "args".into(),
        toml::Value::Array(vec![toml::Value::String("mcp".into())]),
    );
    servers_tbl.insert("riff".into(), toml::Value::Table(riff_tbl));

    let rendered = toml::to_string_pretty(&doc).map_err(|e| e.to_string())?;
    if existing.as_deref() == Some(rendered.as_str()) {
        actions.push(SetupAction {
            target: path.display().to_string(),
            status: "unchanged",
            detail: "register `riff mcp` stdio server in `.codex/config.toml`".into(),
        });
        return Ok(());
    }
    if dry_run {
        actions.push(SetupAction {
            target: path.display().to_string(),
            status: "planned",
            detail: "register `riff mcp` stdio server in `.codex/config.toml`".into(),
        });
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    std::fs::write(&path, rendered.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    actions.push(SetupAction {
        target: path.display().to_string(),
        status: "written",
        detail: "register `riff mcp` stdio server in `.codex/config.toml`".into(),
    });
    Ok(())
}

fn merge_json_file(
    root: &Path,
    rel_path: &Path,
    dry_run: bool,
    actions: &mut Vec<SetupAction>,
    detail: &str,
    mutate: impl FnOnce(&mut Value) -> Result<(), String>,
) -> Result<(), String> {
    let path = ensure_no_symlink_components(root, rel_path)?;
    let existing_raw = std::fs::read_to_string(&path).ok();
    let mut doc: Value = match &existing_raw {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|e| format!("cannot parse existing JSON at {}: {e}", path.display()))?,
        None => json!({}),
    };
    if !doc.is_object() {
        return Err(format!("expected JSON object in {}", path.display()));
    }
    mutate(&mut doc)?;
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
    std::fs::write(&path, rendered.as_bytes())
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

        // Pre-populate `.mcp.json` AND `.claude/settings.local.json` with user entries
        // to prove non-destructive merge!
        std::fs::write(
            ws.join(".mcp.json"),
            r#"{"mcpServers":{"other":{"command":"other-mcp"}}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(ws.join(".claude")).unwrap();
        std::fs::write(
            ws.join(".claude/settings.local.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"my-custom-stop"}]}]}}"#,
        )
        .unwrap();

        let mut actions = Vec::new();
        setup_project(&ws, "all", true, false, &mut actions).unwrap();
        let mcp: Value =
            serde_json::from_str(&std::fs::read_to_string(ws.join(".mcp.json")).unwrap()).unwrap();
        assert_eq!(mcp["mcpServers"]["other"]["command"], "other-mcp");
        assert_eq!(mcp["mcpServers"]["riff"]["command"], "riff");

        let cc: Value = serde_json::from_str(
            &std::fs::read_to_string(ws.join(".claude/settings.local.json")).unwrap(),
        )
        .unwrap();
        let stop_arr = cc["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop_arr.len(), 2, "must preserve existing Stop hook: {cc}");
        assert!(ws.join(".codex/hooks.json").is_file());
        assert!(ws.join(".codex/config.toml").is_file());
        assert!(ws.join(".agents/hooks.json").is_file());
        assert!(ws.join(".git/hooks/pre-commit").is_file());

        // Second run must be idempotent ("unchanged").
        let mut second = Vec::new();
        setup_project(&ws, "all", false, false, &mut second).unwrap();
        assert!(second.iter().all(|a| a.status == "unchanged"), "{second:?}");
    }

    #[cfg(unix)]
    #[test]
    fn setup_project_refuses_symlinks_escaping_workspace() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("setup-symlink");
        let ws = scratch_dir("setup-symlink-ws");
        let outside = scratch_dir("setup-outside");
        let target = outside.join("victim.json");
        std::fs::write(&target, "{\"untouched\":true}\n").unwrap();
        std::os::unix::fs::symlink(&target, ws.join(".mcp.json")).unwrap();

        let mut actions = Vec::new();
        let err = setup_project(&ws, "mcp", false, false, &mut actions).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "{\"untouched\":true}\n"
        );
    }
}
