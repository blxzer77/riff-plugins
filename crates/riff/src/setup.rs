//! Idempotent `$RIFF_HOME`, user-global (`--global`), and project-local (`--project`) setup.
//!
//! - Without flags: initializes `$RIFF_HOME/config.json` (never overwriting an existing config).
//! - With `--global`: configures user-level persistent `Stop`/`PreToolUse` delivery gates
//!   and `riff mcp` stdio server registration for detected hosts (Claude Code, Codex,
//!   Antigravity), so individual repositories only need `.riff/verify.toml` without
//!   per-repo `.mcp.json`, `.codex/`, `.agents/hooks.json`, or `.claude/settings.local.json`.
//!   Automatically skips hosts whose installed riff plugin already provides the same hooks/MCP
//!   to prevent double-firing (override with `--force`).
//! - With `--project <dir>`: configures project-scoped hooks/MCP inside `<dir>` (and optionally
//!   `.git/hooks/pre-commit` with `--git-hook`) without touching global agent settings.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde_json::{Value, json};

use riff_core::workspace::{ensure_no_symlink_components, resolve_workspace_root};
use riff_verify::gate::{check_git_pre_commit_hook_installable, install_git_pre_commit_hook};

pub const HELP: &str = "\
Usage: riff setup [options]

Initializes $RIFF_HOME/config.json (never overwrites) and optionally configures
user-global (`--global`) or project-local (`--project <dir>`) multi-agent MCP
and Delivery Gate hooks.

Options:
  --global           Configure user-level persistent MCP & Stop/PreToolUse
                     delivery gate hooks across detected hosts (so repos only
                     need `.riff/verify.toml`). Skips hosts already covered by
                     an installed riff plugin to prevent double-firing.
  --project <dir>    Configure project-local MCP & Stop-hook wiring inside <dir>
  --host <name>      Target host(s): `all` (default), `claude-code`, `codex`,
                     `antigravity`, `mcp` (`mcp` applies to `--project`)
  --force            With `--global`: write user hooks/MCP even when an active
                     riff plugin already provides them (may double-fire hooks)
  --git-hook         With `--project`: also install `.git/hooks/pre-commit`
  --dry-run          Report planned actions without writing files
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

pub(crate) const CLAUDE_STOP_CMD: &str = "riff hook stop --agent claude-code";
pub(crate) const CLAUDE_PRETOOL_CMD: &str = "riff hook pretooluse --agent claude-code";
pub(crate) const CLAUDE_POSTTOOL_CMD: &str = "riff hook posttooluse --agent claude-code";
pub(crate) const CLAUDE_PROMPT_CMD: &str = "riff hook userpromptsubmit --agent claude-code";
pub(crate) const CLAUDE_POSTTOOL_MATCHER: &str =
    "Edit|Write|MultiEdit|NotebookEdit|Bash|Read|Skill";
pub(crate) const CODEX_STOP_CMD: &str = "riff hook stop --agent codex";
pub(crate) const CODEX_PRETOOL_CMD: &str = "riff hook pretooluse --agent codex";
pub(crate) const CODEX_POSTTOOL_CMD: &str = "riff hook posttooluse --agent codex";
pub(crate) const CODEX_PROMPT_CMD: &str = "riff hook userpromptsubmit --agent codex";
pub(crate) const CODEX_POSTTOOL_MATCHER: &str = "apply_patch|Edit|Write|Bash|Read|read_file";
pub(crate) const AG_STOP_CMD: &str = "riff hook stop --agent antigravity";
pub(crate) const AG_AFTERAGENT_CMD: &str = "riff hook afteragent --agent antigravity";
pub(crate) const AG_PRETOOL_CMD: &str = "riff hook pretooluse --agent antigravity";
pub(crate) const AG_POSTTOOL_CMD: &str = "riff hook posttooluse --agent antigravity";
pub(crate) const AG_PREINVOCATION_CMD: &str = "riff hook userpromptsubmit --agent antigravity";
pub(crate) const AG_POSTTOOL_MATCHER: &str = "write_file|edit_file|replace_file_content|multi_replace_file_content|write_to_file|run_command|read_file|view_file";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupAction {
    pub target: String,
    pub status: &'static str,
    pub detail: String,
}

/// Host directory locations resolved once from process env (or injected in tests).
#[derive(Clone, Debug)]
pub(crate) struct HostEnv {
    pub home: Option<PathBuf>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub pi_agent_dir: Option<PathBuf>,
}

impl HostEnv {
    pub(crate) fn from_process() -> Self {
        let home = riff_core::home::home_dir();
        let read_dir_var = |name: &str| -> Option<PathBuf> {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(|v| expand_tilde_with_home(PathBuf::from(v), home.as_deref()))
        };
        Self {
            claude_config_dir: read_dir_var("CLAUDE_CONFIG_DIR"),
            codex_home: read_dir_var("CODEX_HOME"),
            pi_agent_dir: read_dir_var("PI_CODING_AGENT_DIR"),
            home,
        }
    }

    pub(crate) fn claude_dir(&self) -> Option<PathBuf> {
        self.claude_config_dir
            .clone()
            .or_else(|| self.home.as_ref().map(|h| h.join(".claude")))
    }

    /// Claude Code user-scope MCP file (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`
    /// when `CLAUDE_CONFIG_DIR` is set — verified against code.claude.com/docs/en/mcp-quickstart).
    pub(crate) fn claude_mcp_root_and_rel(&self) -> Option<(PathBuf, PathBuf)> {
        self.claude_config_dir
            .clone()
            .or_else(|| self.home.clone())
            .map(|root| (root, PathBuf::from(".claude.json")))
    }

    pub(crate) fn codex_dir(&self) -> Option<PathBuf> {
        self.codex_home
            .clone()
            .or_else(|| self.home.as_ref().map(|h| h.join(".codex")))
    }

    pub(crate) fn antigravity_dir(&self) -> Option<PathBuf> {
        self.home.as_ref().map(|h| h.join(".gemini"))
    }

    pub(crate) fn pi_dir(&self) -> Option<PathBuf> {
        self.pi_agent_dir
            .clone()
            .or_else(|| self.home.as_ref().map(|h| h.join(".pi").join("agent")))
    }
}

fn expand_tilde_with_home(path: PathBuf, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path;
    };
    let Some(raw) = path.to_str() else {
        return path;
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home.join(rest);
    }
    path
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ClaudeGlobalStatus {
    pub dir_exists: bool,
    pub verify_plugin_enabled: bool,
    pub web_plugin_enabled: bool,
    pub user_stop_hook: bool,
    pub user_mcp_configured: bool,
}

impl ClaudeGlobalStatus {
    pub(crate) fn stop_active(&self) -> bool {
        self.verify_plugin_enabled || self.user_stop_hook
    }

    pub(crate) fn mcp_active(&self) -> bool {
        self.verify_plugin_enabled || self.user_mcp_configured
    }

    pub(crate) fn has_duplicate_stop(&self) -> bool {
        self.verify_plugin_enabled && self.user_stop_hook
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CodexGlobalStatus {
    pub dir_exists: bool,
    pub user_stop_hook: bool,
    pub inline_toml_hooks: bool,
    pub user_mcp_configured: bool,
}

impl CodexGlobalStatus {
    pub(crate) fn stop_active(&self) -> bool {
        self.user_stop_hook
    }

    pub(crate) fn has_duplicate_hooks_source(&self) -> bool {
        self.user_stop_hook && self.inline_toml_hooks
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AntigravityGlobalStatus {
    pub dir_exists: bool,
    pub plugin_stop_sources: Vec<PathBuf>,
    pub plugin_web_sources: Vec<PathBuf>,
    pub plugin_mcp_sources: Vec<PathBuf>,
    pub user_stop_hook: bool,
    pub user_mcp_configured: bool,
}

impl AntigravityGlobalStatus {
    pub(crate) fn stop_active(&self) -> bool {
        !self.plugin_stop_sources.is_empty() || self.user_stop_hook
    }

    pub(crate) fn mcp_active(&self) -> bool {
        !self.plugin_mcp_sources.is_empty() || self.user_mcp_configured
    }

    pub(crate) fn has_duplicate_stop(&self) -> bool {
        !self.plugin_stop_sources.is_empty() && self.user_stop_hook
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PiGlobalStatus {
    pub dir_exists: bool,
    pub verify_extension_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GlobalHostsInspection {
    pub claude: ClaudeGlobalStatus,
    pub codex: CodexGlobalStatus,
    pub antigravity: AntigravityGlobalStatus,
    pub pi: PiGlobalStatus,
}

pub(crate) fn inspect_global_hosts(env: &HostEnv) -> GlobalHostsInspection {
    GlobalHostsInspection {
        claude: inspect_claude_global(env),
        codex: inspect_codex_global(env),
        antigravity: inspect_antigravity_global(env),
        pi: inspect_pi_global(env),
    }
}

fn inspect_claude_global(env: &HostEnv) -> ClaudeGlobalStatus {
    let mut st = ClaudeGlobalStatus::default();
    if let Some(dir) = env.claude_dir() {
        st.dir_exists = dir.is_dir();
        let settings_path = dir.join("settings.json");
        if let Some(doc) = read_json_silent(&settings_path) {
            if let Some(enabled) = doc.get("enabledPlugins").and_then(Value::as_object) {
                st.verify_plugin_enabled = enabled
                    .get("riff-verify@riff-plugins")
                    .and_then(Value::as_bool)
                    == Some(true);
                st.web_plugin_enabled = enabled
                    .get("riff-web@riff-plugins")
                    .and_then(Value::as_bool)
                    == Some(true);
            }
            st.user_stop_hook = claude_or_codex_hooks_has_command(&doc, "Stop", CLAUDE_STOP_CMD);
        }
    }
    if let Some((root, rel)) = env.claude_mcp_root_and_rel() {
        let mcp_path = root.join(rel);
        if let Some(doc) = read_json_silent(&mcp_path) {
            st.user_mcp_configured = json_has_riff_mcp_server(&doc);
        }
    }
    st
}

fn inspect_codex_global(env: &HostEnv) -> CodexGlobalStatus {
    let mut st = CodexGlobalStatus::default();
    if let Some(dir) = env.codex_dir() {
        st.dir_exists = dir.is_dir();
        if let Some(doc) = read_json_silent(&dir.join("hooks.json")) {
            st.user_stop_hook = claude_or_codex_hooks_has_command(&doc, "Stop", CODEX_STOP_CMD);
        }
        if let Ok(raw) = std::fs::read_to_string(dir.join("config.toml"))
            && let Ok(tbl) = toml::from_str::<toml::Table>(&raw)
        {
            st.user_mcp_configured = toml_has_riff_mcp_server(&tbl);
            st.inline_toml_hooks = tbl.contains_key("hooks");
        }
    }
    st
}

fn inspect_antigravity_global(env: &HostEnv) -> AntigravityGlobalStatus {
    let mut st = AntigravityGlobalStatus::default();
    let Some(dir) = env.antigravity_dir() else {
        return st;
    };
    st.dir_exists = dir.is_dir();

    let cfg_dir = dir.join("config");
    if let Some(doc) = read_json_silent(&cfg_dir.join("hooks.json")) {
        st.user_stop_hook = antigravity_hooks_has_command(&doc, "Stop", AG_STOP_CMD)
            || antigravity_hooks_has_command(&doc, "Stop", AG_AFTERAGENT_CMD);
    }
    if let Some(doc) = read_json_silent(&cfg_dir.join("mcp_config.json")) {
        st.user_mcp_configured = json_has_riff_mcp_server(&doc);
    }

    let plugins_dir = cfg_dir.join("plugins");
    if let Ok(entries) = std::fs::read_dir(&plugins_dir) {
        let mut plugin_paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        plugin_paths.sort();
        for pdir in plugin_paths {
            let hooks_path = pdir.join("hooks.json");
            if let Some(doc) = read_json_silent(&hooks_path) {
                if antigravity_hooks_has_command(&doc, "Stop", AG_STOP_CMD)
                    || antigravity_hooks_has_command(&doc, "Stop", AG_AFTERAGENT_CMD)
                {
                    st.plugin_stop_sources.push(hooks_path.clone());
                }
                if antigravity_hooks_has_command(&doc, "PreToolUse", AG_PRETOOL_CMD) {
                    st.plugin_web_sources.push(hooks_path);
                }
            }
            let mcp_path = pdir.join("mcp_config.json");
            if let Some(doc) = read_json_silent(&mcp_path)
                && json_has_riff_mcp_server(&doc)
            {
                st.plugin_mcp_sources.push(mcp_path);
            }
        }
    }
    st
}

fn inspect_pi_global(env: &HostEnv) -> PiGlobalStatus {
    let mut st = PiGlobalStatus::default();
    let Some(dir) = env.pi_dir() else {
        return st;
    };
    st.dir_exists = dir.is_dir();
    if !st.dir_exists {
        return st;
    }

    let direct = dir.join("extensions/riff-verify.ts");
    if direct.is_file() {
        st.verify_extension_path = Some(direct);
        return st;
    }

    // Standard `pi install git:github.com/<owner>/<repo>` checkout layout.
    let git_dir = dir.join("git");
    if let Ok(hosts) = std::fs::read_dir(&git_dir) {
        for host in hosts.flatten() {
            let Ok(owners) = std::fs::read_dir(host.path()) else {
                continue;
            };
            for owner in owners.flatten() {
                let Ok(repos) = std::fs::read_dir(owner.path()) else {
                    continue;
                };
                for repo in repos.flatten() {
                    let ext = repo.path().join("pi/extensions/riff-verify.ts");
                    if ext.is_file() {
                        st.verify_extension_path = Some(ext);
                        return st;
                    }
                }
            }
        }
    }
    st
}

fn read_json_silent(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn json_has_riff_mcp_server(doc: &Value) -> bool {
    doc.get("mcpServers")
        .and_then(|s| s.get("riff"))
        .and_then(|r| r.get("command"))
        .and_then(Value::as_str)
        == Some("riff")
}

fn claude_or_codex_hooks_has_command(doc: &Value, event: &str, cmd_sig: &str) -> bool {
    let Some(arr) = doc
        .get("hooks")
        .and_then(|h| h.get(event))
        .and_then(Value::as_array)
    else {
        return false;
    };
    arr.iter().any(|entry| {
        entry.get("command").and_then(Value::as_str) == Some(cmd_sig)
            || entry
                .get("hooks")
                .and_then(Value::as_array)
                .is_some_and(|hs| {
                    hs.iter()
                        .any(|h| h.get("command").and_then(Value::as_str) == Some(cmd_sig))
                })
    })
}

fn antigravity_hooks_has_command(doc: &Value, event: &str, cmd_sig: &str) -> bool {
    let Some(groups) = doc.as_object() else {
        return false;
    };
    for group in groups.values() {
        let Some(gobj) = group.as_object() else {
            continue;
        };
        if gobj.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(arr) = gobj.get(event).and_then(Value::as_array) else {
            continue;
        };
        let matched = arr.iter().any(|entry| {
            entry.get("command").and_then(Value::as_str) == Some(cmd_sig)
                || entry
                    .get("hooks")
                    .and_then(Value::as_array)
                    .is_some_and(|hs| {
                        hs.iter()
                            .any(|h| h.get("command").and_then(Value::as_str) == Some(cmd_sig))
                    })
        });
        if matched {
            return true;
        }
    }
    false
}

fn toml_has_riff_mcp_server(doc: &toml::Table) -> bool {
    doc.get("mcp_servers")
        .and_then(toml::Value::as_table)
        .and_then(|s| s.get("riff"))
        .and_then(toml::Value::as_table)
        .is_some_and(|r| {
            r.get("command").and_then(toml::Value::as_str) == Some("riff")
                && r.get("args")
                    .and_then(toml::Value::as_array)
                    .is_some_and(|a| a.len() == 1 && a[0].as_str() == Some("mcp"))
        })
}

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return 0;
    }

    let mut global = false;
    let mut project: Option<PathBuf> = None;
    let mut host = "all".to_string();
    let mut explicit_host = false;
    let mut force = false;
    let mut git_hook = false;
    let mut dry_run = false;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--global" => global = true,
            "--force" => force = true,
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
                explicit_host = true;
            }
            other if other.starts_with("--project=") => {
                project = Some(PathBuf::from(&other["--project=".len()..]));
            }
            other if other.starts_with("--host=") => {
                host = other["--host=".len()..].to_string();
                explicit_host = true;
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

    if global && project.is_none() && host == "mcp" {
        eprintln!(
            "riff setup: `--host mcp` writes a project-local `.mcp.json`; with `--global`, use `--host all|claude-code|codex|antigravity`"
        );
        return 2;
    }

    if git_hook && project.is_none() {
        eprintln!(
            "riff setup: `--git-hook` requires `--project <dir>` (refusing to override global Git `core.hooksPath`)"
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

    if global {
        let env = HostEnv::from_process();
        if let Err(err) = setup_global(&env, &host, explicit_host, force, dry_run, &mut actions) {
            eprintln!("riff setup: {err}");
            return 1;
        }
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
    riff_core::home::write_private_new(cfg_path, &format!("{starter}\n"))
        .map_err(|e| format!("cannot write {}: {e}", cfg_path.display()))?;
    riff_core::state::set_private(cfg_path);
    Ok(())
}

/// Configure user-global persistent `Stop`/`PreToolUse` delivery gates and `riff mcp`
/// across detected (or explicitly selected) coding-agent hosts.
pub(crate) fn setup_global(
    env: &HostEnv,
    host: &str,
    explicit_host: bool,
    force: bool,
    dry_run: bool,
    actions: &mut Vec<SetupAction>,
) -> Result<(), String> {
    let include_cc = matches!(host, "all" | "claude-code");
    let include_codex = matches!(host, "all" | "codex");
    let include_ag = matches!(host, "all" | "antigravity");
    let status = inspect_global_hosts(env);

    // 1. Claude Code: `$CLAUDE_CONFIG_DIR/settings.json` + `$CLAUDE_CONFIG_DIR/.claude.json` (or `~/.claude.json`)
    if include_cc {
        let Some(cc_dir) = env.claude_dir() else {
            return Err("cannot resolve user home directory for Claude Code".into());
        };
        if !status.claude.dir_exists && !explicit_host {
            actions.push(SetupAction {
                target: cc_dir.display().to_string(),
                status: "skipped",
                detail: "Claude Code directory not found (pass `--host claude-code` to create it)"
                    .into(),
            });
        } else if status.claude.verify_plugin_enabled && !force {
            actions.push(SetupAction {
                target: cc_dir.join("settings.json").display().to_string(),
                status: "skipped",
                detail: "Stop/PreToolUse hooks already provided by enabled plugin `riff-verify@riff-plugins` (pass `--force` to also write user settings)".into(),
            });
            if let Some((mcp_root, mcp_rel)) = env.claude_mcp_root_and_rel() {
                actions.push(SetupAction {
                    target: mcp_root.join(mcp_rel).display().to_string(),
                    status: "skipped",
                    detail: "`riff mcp` already provided by enabled plugin `riff-verify@riff-plugins` (pass `--force` to also write user MCP config)".into(),
                });
            }
        } else {
            let pretool_matcher = if status.claude.web_plugin_enabled && !force {
                "Bash"
            } else {
                "WebSearch|WebFetch|Bash"
            };
            merge_json_file(
                &cc_dir,
                Path::new("settings.json"),
                false,
                dry_run,
                actions,
                "wire global Claude Code Stop delivery gate + PreToolUse/PostToolUse/UserPromptSubmit hooks",
                |doc| {
                    apply_claude_or_codex_hooks(
                        doc,
                        CLAUDE_STOP_CMD,
                        CLAUDE_PRETOOL_CMD,
                        pretool_matcher,
                        CLAUDE_POSTTOOL_CMD,
                        CLAUDE_POSTTOOL_MATCHER,
                        CLAUDE_PROMPT_CMD,
                    )
                },
            )?;
            let Some((mcp_root, mcp_rel)) = env.claude_mcp_root_and_rel() else {
                return Err("cannot resolve user home directory for Claude Code MCP config".into());
            };
            merge_json_file(
                &mcp_root,
                &mcp_rel,
                true,
                dry_run,
                actions,
                "register global `riff mcp` stdio server for Claude Code",
                apply_mcp_server_riff,
            )?;
        }
    }

    // 2. Codex: `$CODEX_HOME/hooks.json` + `$CODEX_HOME/config.toml`
    if include_codex {
        let Some(codex_dir) = env.codex_dir() else {
            return Err("cannot resolve user home directory for Codex".into());
        };
        if !status.codex.dir_exists && !explicit_host {
            actions.push(SetupAction {
                target: codex_dir.display().to_string(),
                status: "skipped",
                detail: "Codex directory not found (pass `--host codex` to create it)".into(),
            });
        } else {
            let hook_detail = if status.codex.inline_toml_hooks {
                "wire global Codex Stop delivery gate + PreToolUse commit gate (note: inline `[hooks]` also exists in config.toml; Codex warns when both are present — review via `/hooks`)"
            } else {
                "wire global Codex Stop delivery gate + PreToolUse commit gate (approve once via `/hooks` in Codex)"
            };
            merge_json_file(
                &codex_dir,
                Path::new("hooks.json"),
                false,
                dry_run,
                actions,
                hook_detail,
                |doc| {
                    apply_claude_or_codex_hooks(
                        doc,
                        CODEX_STOP_CMD,
                        CODEX_PRETOOL_CMD,
                        "Bash",
                        CODEX_POSTTOOL_CMD,
                        CODEX_POSTTOOL_MATCHER,
                        CODEX_PROMPT_CMD,
                    )
                },
            )?;
            merge_codex_mcp_toml(
                &codex_dir,
                Path::new("config.toml"),
                dry_run,
                actions,
                "register global `riff mcp` stdio server in Codex `config.toml`",
            )?;
        }
    }

    // 3. Antigravity: `~/.gemini/config/hooks.json` + `~/.gemini/config/mcp_config.json`
    if include_ag {
        let Some(ag_dir) = env.antigravity_dir() else {
            return Err("cannot resolve user home directory for Antigravity".into());
        };
        if !status.antigravity.dir_exists && !explicit_host {
            actions.push(SetupAction {
                target: ag_dir.display().to_string(),
                status: "skipped",
                detail: "Antigravity directory not found (pass `--host antigravity` to create it)"
                    .into(),
            });
        } else {
            if !status.antigravity.plugin_stop_sources.is_empty() && !force {
                actions.push(SetupAction {
                    target: ag_dir.join("config/hooks.json").display().to_string(),
                    status: "skipped",
                    detail: format!(
                        "Stop/PreToolUse hooks already provided by Antigravity plugin `{}` (pass `--force` to also write user hooks)",
                        status.antigravity.plugin_stop_sources[0].display()
                    ),
                });
            } else {
                let pretool_matcher = if !status.antigravity.plugin_web_sources.is_empty() && !force
                {
                    "run_command"
                } else {
                    "search_web|read_url_content|run_command"
                };
                merge_json_file(
                    &ag_dir,
                    Path::new("config/hooks.json"),
                    false,
                    dry_run,
                    actions,
                    "wire global Antigravity Stop delivery gate + PreToolUse hook",
                    |doc| apply_antigravity_hooks(doc, pretool_matcher),
                )?;
            }

            if !status.antigravity.plugin_mcp_sources.is_empty() && !force {
                actions.push(SetupAction {
                    target: ag_dir.join("config/mcp_config.json").display().to_string(),
                    status: "skipped",
                    detail: format!(
                        "`riff mcp` already provided by Antigravity plugin `{}` (pass `--force` to also write user MCP config)",
                        status.antigravity.plugin_mcp_sources[0].display()
                    ),
                });
            } else {
                merge_json_file(
                    &ag_dir,
                    Path::new("config/mcp_config.json"),
                    false,
                    dry_run,
                    actions,
                    "register global `riff mcp` stdio server for Antigravity",
                    apply_mcp_server_riff,
                )?;
            }
        }
    }

    // 4. Pi (informational when `--host all` and `~/.pi/agent` exists)
    if host == "all" && status.pi.dir_exists {
        if let Some(ext) = &status.pi.verify_extension_path {
            actions.push(SetupAction {
                target: ext.display().to_string(),
                status: "unchanged",
                detail: "pi `riff-verify` global extension already installed".into(),
            });
        } else if let Some(pi_dir) = env.pi_dir() {
            actions.push(SetupAction {
                target: pi_dir.display().to_string(),
                status: "skipped",
                detail: "install pi global package with `pi install git:github.com/blxzer77/riff-plugins`".into(),
            });
        }
    }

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
            false,
            dry_run,
            actions,
            "register `riff mcp` stdio server",
            apply_mcp_server_riff,
        )?;
    }

    if include_cc {
        merge_json_file(
            root,
            Path::new(".claude/settings.local.json"),
            false,
            dry_run,
            actions,
            "wire Claude Code Stop delivery gate + PreToolUse/PostToolUse/UserPromptSubmit hooks",
            |doc| {
                apply_claude_or_codex_hooks(
                    doc,
                    CLAUDE_STOP_CMD,
                    CLAUDE_PRETOOL_CMD,
                    "WebSearch|WebFetch|Bash",
                    CLAUDE_POSTTOOL_CMD,
                    CLAUDE_POSTTOOL_MATCHER,
                    CLAUDE_PROMPT_CMD,
                )
            },
        )?;
    }

    if include_codex {
        merge_json_file(
            root,
            Path::new(".codex/hooks.json"),
            false,
            dry_run,
            actions,
            "wire Codex Stop delivery gate + PreToolUse commit gate",
            |doc| {
                apply_claude_or_codex_hooks(
                    doc,
                    CODEX_STOP_CMD,
                    CODEX_PRETOOL_CMD,
                    "Bash",
                    CODEX_POSTTOOL_CMD,
                    CODEX_POSTTOOL_MATCHER,
                    CODEX_PROMPT_CMD,
                )
            },
        )?;
        merge_codex_mcp_toml(
            root,
            Path::new(".codex/config.toml"),
            dry_run,
            actions,
            "register `riff mcp` stdio server in `.codex/config.toml`",
        )?;
    }

    if include_ag {
        merge_json_file(
            root,
            Path::new(".agents/hooks.json"),
            false,
            dry_run,
            actions,
            "wire Antigravity Stop delivery gate + PreToolUse web/commit hooks",
            |doc| apply_antigravity_hooks(doc, "search_web|read_url_content|run_command"),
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

fn apply_mcp_server_riff(doc: &mut Value) -> Result<(), String> {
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
}

fn apply_claude_or_codex_hooks(
    doc: &mut Value,
    stop_cmd: &str,
    pretool_cmd: &str,
    pretool_matcher: &str,
    posttool_cmd: &str,
    posttool_matcher: &str,
    prompt_cmd: &str,
) -> Result<(), String> {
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
        stop_cmd,
        json!({
            "hooks": [{
                "type": "command",
                "command": stop_cmd,
                "timeout": 15
            }]
        }),
    )?;
    upsert_hook_entry(
        hmap,
        "PreToolUse",
        pretool_cmd,
        json!({
            "matcher": pretool_matcher,
            "hooks": [{
                "type": "command",
                "command": pretool_cmd,
                "timeout": 10
            }]
        }),
    )?;
    upsert_hook_entry(
        hmap,
        "PostToolUse",
        posttool_cmd,
        json!({
            "matcher": posttool_matcher,
            "hooks": [{
                "type": "command",
                "command": posttool_cmd,
                "timeout": 10
            }]
        }),
    )?;
    upsert_hook_entry(
        hmap,
        "UserPromptSubmit",
        prompt_cmd,
        json!({
            "hooks": [{
                "type": "command",
                "command": prompt_cmd,
                "timeout": 10
            }]
        }),
    )?;
    Ok(())
}

fn apply_antigravity_hooks(doc: &mut Value, pretool_matcher: &str) -> Result<(), String> {
    let obj = doc.as_object_mut().unwrap();
    obj.insert(
        "riff-verify".into(),
        json!({
            "Stop": [{
                "type": "command",
                "command": AG_STOP_CMD,
                "timeout": 15
            }],
            "PreInvocation": [{
                "type": "command",
                "command": AG_PREINVOCATION_CMD,
                "timeout": 10
            }],
            "PreToolUse": [{
                "matcher": pretool_matcher,
                "hooks": [{
                    "type": "command",
                    "command": AG_PRETOOL_CMD,
                    "timeout": 10
                }]
            }],
            "PostToolUse": [{
                "matcher": AG_POSTTOOL_MATCHER,
                "hooks": [{
                    "type": "command",
                    "command": AG_POSTTOOL_CMD,
                    "timeout": 10
                }]
            }]
        }),
    );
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

/// Comment-preserving, schema-verified TOML upsert for `[mcp_servers.riff]`.
///
/// Preserves existing comments, blank lines, and key ordering in hand-edited
/// `~/.codex/config.toml` and `.codex/config.toml` files whenever possible,
/// falling back to structured `toml::Table` serialization only when the file
/// uses inline-table or dotted-key syntax that cannot be updated surgically.
fn upsert_codex_mcp_toml_text(existing: Option<&str>, path: &Path) -> Result<String, String> {
    const RIFF_BLOCK: &str = "[mcp_servers.riff]\ncommand = \"riff\"\nargs = [\"mcp\"]\n";

    let Some(raw) = existing else {
        return Ok(RIFF_BLOCK.to_string());
    };

    let mut doc: toml::Table = toml::from_str(raw)
        .map_err(|e| format!("cannot parse existing TOML at {}: {e}", path.display()))?;

    if let Some(servers) = doc.get("mcp_servers")
        && !servers.is_table()
    {
        return Err(format!(
            "expected `[mcp_servers]` table in {}",
            path.display()
        ));
    }

    if toml_has_riff_mcp_server(&doc) {
        return Ok(raw.to_string());
    }

    if raw.trim().is_empty() {
        return Ok(RIFF_BLOCK.to_string());
    }

    let already_has_riff = doc
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .is_some_and(|s| s.contains_key("riff"));

    if !already_has_riff {
        let mut candidate = raw.to_string();
        if !candidate.ends_with('\n') {
            candidate.push('\n');
        }
        if !candidate.ends_with("\n\n") {
            candidate.push('\n');
        }
        candidate.push_str(RIFF_BLOCK);
        if let Ok(parsed) = toml::from_str::<toml::Table>(&candidate)
            && toml_has_riff_mcp_server(&parsed)
        {
            return Ok(candidate);
        }
    } else if let Some(candidate) = replace_toml_table_section(raw, "mcp_servers.riff", RIFF_BLOCK)
        && let Ok(parsed) = toml::from_str::<toml::Table>(&candidate)
        && toml_has_riff_mcp_server(&parsed)
        && non_riff_entries_preserved(&doc, &parsed)
    {
        return Ok(candidate);
    }

    // Safe structured fallback (e.g. inline `mcp_servers = { ... }` or dotted keys).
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
    toml::to_string_pretty(&doc).map_err(|e| e.to_string())
}

fn non_riff_entries_preserved(before: &toml::Table, after: &toml::Table) -> bool {
    if before.len() != after.len() {
        return false;
    }
    for (k, v) in before {
        if k == "mcp_servers" {
            let (Some(bt), Some(at)) = (v.as_table(), after.get(k).and_then(toml::Value::as_table))
            else {
                return false;
            };
            for (sk, sv) in bt {
                if sk != "riff" && at.get(sk) != Some(sv) {
                    return false;
                }
            }
        } else if after.get(k) != Some(v) {
            return false;
        }
    }
    true
}

fn replace_toml_table_section(raw: &str, header_name: &str, replacement: &str) -> Option<String> {
    let lines: Vec<&str> = raw.split_inclusive('\n').collect();
    let expected = format!("[{header_name}]");
    let mut in_triple_double = false;
    let mut in_triple_single = false;
    let mut start_idx: Option<usize> = None;
    let mut end_idx: Option<usize> = None;

    for (idx, line) in lines.iter().enumerate() {
        if !in_triple_double && !in_triple_single {
            let trimmed = line.trim();
            if let Some(idx_start) = start_idx {
                if idx > idx_start && trimmed.starts_with('[') {
                    end_idx = Some(idx);
                    break;
                }
            } else {
                let header_part = trimmed.split('#').next().unwrap_or("").trim();
                if header_part == expected {
                    start_idx = Some(idx);
                }
            }
        }
        // Track multiline string delimiters so `[...]` inside strings isn't misread as a header.
        let mut rest = *line;
        while !rest.is_empty() {
            if !in_triple_single && rest.starts_with("\"\"\"") {
                in_triple_double = !in_triple_double;
                rest = &rest[3..];
            } else if !in_triple_double && rest.starts_with("'''") {
                in_triple_single = !in_triple_single;
                rest = &rest[3..];
            } else {
                let mut chars = rest.chars();
                chars.next();
                rest = chars.as_str();
            }
        }
    }

    let start = start_idx?;
    let mut end = end_idx.unwrap_or(lines.len());
    // Keep any blank lines or comment lines that belong to the following section header.
    if end < lines.len() {
        while end > start + 1 {
            let prev = lines[end - 1].trim();
            if prev.is_empty() || prev.starts_with('#') {
                end -= 1;
            } else {
                break;
            }
        }
    }
    let mut out = String::with_capacity(raw.len() + replacement.len());
    for line in &lines[..start] {
        out.push_str(line);
    }
    out.push_str(replacement);
    if end < lines.len() {
        if !lines[end].trim().is_empty() {
            out.push('\n');
        }
        for line in &lines[end..] {
            out.push_str(line);
        }
    }
    Some(out)
}

fn merge_codex_mcp_toml(
    root: &Path,
    rel_path: &Path,
    dry_run: bool,
    actions: &mut Vec<SetupAction>,
    detail: &str,
) -> Result<(), String> {
    let path = ensure_no_symlink_components(root, rel_path)?;
    let existing = std::fs::read_to_string(&path).ok();
    let rendered = upsert_codex_mcp_toml_text(existing.as_deref(), &path)?;

    if existing.as_deref() == Some(rendered.as_str()) {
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
    write_file_atomic(&path, rendered.as_bytes(), false)?;
    actions.push(SetupAction {
        target: path.display().to_string(),
        status: "written",
        detail: detail.into(),
    });
    Ok(())
}

fn merge_json_file(
    root: &Path,
    rel_path: &Path,
    private_if_new: bool,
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

    write_file_atomic(&path, rendered.as_bytes(), private_if_new)?;
    actions.push(SetupAction {
        target: path.display().to_string(),
        status: "written",
        detail: detail.into(),
    });
    Ok(())
}

fn write_file_atomic(path: &Path, bytes: &[u8], private_if_new: bool) -> Result<(), String> {
    use std::io::Write;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .ok_or_else(|| format!("cannot determine parent directory for {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;

    let existing_perms = std::fs::metadata(path).ok().map(|m| m.permissions());
    let fname = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{fname}.riff-tmp-{}-{seq}", std::process::id()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private_if_new && existing_perms.is_none() {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        if let Some(perms) = existing_perms {
            std::fs::set_permissions(&tmp_path, perms)?;
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("cannot write {}: {err}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    fn fake_env(home: &Path) -> HostEnv {
        HostEnv {
            home: Some(home.to_path_buf()),
            claude_config_dir: None,
            codex_home: None,
            pi_agent_dir: None,
        }
    }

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

    #[test]
    fn setup_global_wires_detected_hosts_preserves_comments_and_is_idempotent() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _riff_home = TempHome::new("setup-global-all");
        let uhome = scratch_dir("setup-global-uhome");
        std::fs::create_dir_all(uhome.join(".claude")).unwrap();
        std::fs::create_dir_all(uhome.join(".codex")).unwrap();
        std::fs::create_dir_all(uhome.join(".gemini/config")).unwrap();

        // Pre-populate user settings, MCP state, and commented Codex TOML.
        std::fs::write(
            uhome.join(".claude/settings.json"),
            r#"{"theme":"dark","hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-stop"}]}]}}"#,
        )
        .unwrap();
        std::fs::write(
            uhome.join(".claude.json"),
            r#"{"numStartups":42,"mcpServers":{"existing":{"command":"keep-me"}}}"#,
        )
        .unwrap();
        let codex_toml_orig = "\
# Personal Codex config — keep this comment!
model = \"gpt-5\"

[profiles.fast]
# profile comment
model = \"gpt-5-mini\"
";
        std::fs::write(uhome.join(".codex/config.toml"), codex_toml_orig).unwrap();
        std::fs::write(
            uhome.join(".gemini/config/hooks.json"),
            r#"{"custom-guard":{"Stop":[{"type":"command","command":"echo custom"}]}}"#,
        )
        .unwrap();

        let env = fake_env(&uhome);

        // Dry run touches nothing.
        let mut dry = Vec::new();
        setup_global(&env, "all", false, false, true, &mut dry).unwrap();
        assert!(dry.iter().all(|a| a.status == "planned"), "{dry:?}");
        assert_eq!(
            std::fs::read_to_string(uhome.join(".codex/config.toml")).unwrap(),
            codex_toml_orig
        );
        assert!(!uhome.join(".codex/hooks.json").exists());
        assert!(!uhome.join(".gemini/config/mcp_config.json").exists());

        // Real run writes all 3 hosts cleanly.
        let mut actions = Vec::new();
        setup_global(&env, "all", false, false, false, &mut actions).unwrap();
        assert_eq!(actions.len(), 6, "{actions:?}");
        assert!(actions.iter().all(|a| a.status == "written"), "{actions:?}");

        // Claude Code preserved theme, custom Stop hook, and `.claude.json` keys.
        let cc_settings: Value = serde_json::from_str(
            &std::fs::read_to_string(uhome.join(".claude/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cc_settings["theme"], "dark");
        assert_eq!(cc_settings["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert!(claude_or_codex_hooks_has_command(
            &cc_settings,
            "PostToolUse",
            CLAUDE_POSTTOOL_CMD
        ));
        assert!(claude_or_codex_hooks_has_command(
            &cc_settings,
            "UserPromptSubmit",
            CLAUDE_PROMPT_CMD
        ));
        let cc_mcp: Value =
            serde_json::from_str(&std::fs::read_to_string(uhome.join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(cc_mcp["numStartups"], 42);
        assert_eq!(cc_mcp["mcpServers"]["existing"]["command"], "keep-me");
        assert_eq!(cc_mcp["mcpServers"]["riff"]["command"], "riff");

        // Codex preserved comments + profiles AND wrote `$CODEX_HOME/hooks.json`.
        let codex_toml_after = std::fs::read_to_string(uhome.join(".codex/config.toml")).unwrap();
        assert!(
            codex_toml_after.contains("# Personal Codex config — keep this comment!"),
            "{codex_toml_after}"
        );
        assert!(
            codex_toml_after.contains("# profile comment"),
            "{codex_toml_after}"
        );
        let parsed_toml: toml::Table = toml::from_str(&codex_toml_after).unwrap();
        assert!(toml_has_riff_mcp_server(&parsed_toml));
        let cx_hooks: Value = serde_json::from_str(
            &std::fs::read_to_string(uhome.join(".codex/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(claude_or_codex_hooks_has_command(
            &cx_hooks,
            "Stop",
            CODEX_STOP_CMD
        ));
        assert!(claude_or_codex_hooks_has_command(
            &cx_hooks,
            "PreToolUse",
            CODEX_PRETOOL_CMD
        ));
        assert!(claude_or_codex_hooks_has_command(
            &cx_hooks,
            "PostToolUse",
            CODEX_POSTTOOL_CMD
        ));
        assert!(claude_or_codex_hooks_has_command(
            &cx_hooks,
            "UserPromptSubmit",
            CODEX_PROMPT_CMD
        ));

        // Antigravity preserved custom hook group and registered MCP.
        let ag_hooks: Value = serde_json::from_str(
            &std::fs::read_to_string(uhome.join(".gemini/config/hooks.json")).unwrap(),
        )
        .unwrap();
        assert!(ag_hooks.get("custom-guard").is_some());
        assert!(antigravity_hooks_has_command(
            &ag_hooks,
            "Stop",
            AG_STOP_CMD
        ));
        assert!(antigravity_hooks_has_command(
            &ag_hooks,
            "PostToolUse",
            AG_POSTTOOL_CMD
        ));
        assert!(antigravity_hooks_has_command(
            &ag_hooks,
            "PreInvocation",
            AG_PREINVOCATION_CMD
        ));
        let ag_mcp: Value = serde_json::from_str(
            &std::fs::read_to_string(uhome.join(".gemini/config/mcp_config.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(ag_mcp["mcpServers"]["riff"]["command"], "riff");

        // Second run is 100% idempotent ("unchanged").
        let mut second = Vec::new();
        setup_global(&env, "all", false, false, false, &mut second).unwrap();
        assert!(second.iter().all(|a| a.status == "unchanged"), "{second:?}");
        assert_eq!(
            std::fs::read_to_string(uhome.join(".codex/config.toml")).unwrap(),
            codex_toml_after
        );
    }

    #[test]
    fn setup_global_skips_hosts_already_covered_by_plugins_and_supports_force() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _riff_home = TempHome::new("setup-global-plugins");
        let uhome = scratch_dir("setup-global-plugins-uhome");
        std::fs::create_dir_all(uhome.join(".claude")).unwrap();
        std::fs::create_dir_all(uhome.join(".gemini/config/plugins/riff-web")).unwrap();

        std::fs::write(
            uhome.join(".claude/settings.json"),
            r#"{"enabledPlugins":{"riff-verify@riff-plugins":true,"riff-web@riff-plugins":true}}"#,
        )
        .unwrap();
        std::fs::write(
            uhome.join(".gemini/config/plugins/riff-web/hooks.json"),
            r#"{"riff-verify":{"Stop":[{"type":"command","command":"riff hook stop --agent antigravity","timeout":15}]}}"#,
        )
        .unwrap();
        std::fs::write(
            uhome.join(".gemini/config/plugins/riff-web/mcp_config.json"),
            r#"{"mcpServers":{"riff":{"command":"riff","args":["mcp"]}}}"#,
        )
        .unwrap();

        let env = fake_env(&uhome);
        let mut actions = Vec::new();
        setup_global(&env, "all", false, false, false, &mut actions).unwrap();
        assert!(
            actions.iter().all(|a| a.status == "skipped"),
            "all hosts covered by plugins or absent must be skipped: {actions:?}"
        );
        assert!(!uhome.join(".claude.json").exists());
        assert!(!uhome.join(".gemini/config/hooks.json").exists());
        assert!(!uhome.join(".gemini/config/mcp_config.json").exists());

        // With `--force`, user global configs are explicitly written for selected host.
        let mut forced = Vec::new();
        setup_global(&env, "claude-code", true, true, false, &mut forced).unwrap();
        assert!(forced.iter().all(|a| a.status == "written"), "{forced:?}");
        assert!(uhome.join(".claude.json").is_file());
    }

    #[test]
    fn setup_global_claude_web_plugin_only_wires_bash_pretooluse_and_respects_claude_config_dir() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _riff_home = TempHome::new("setup-global-ccdir");
        let uhome = scratch_dir("setup-global-ccdir-uhome");
        let custom_cc = uhome.join("custom-claude");
        std::fs::create_dir_all(&custom_cc).unwrap();
        std::fs::write(
            custom_cc.join("settings.json"),
            r#"{"enabledPlugins":{"riff-web@riff-plugins":true}}"#,
        )
        .unwrap();

        let env = HostEnv {
            home: Some(uhome.clone()),
            claude_config_dir: Some(custom_cc.clone()),
            codex_home: None,
            pi_agent_dir: None,
        };
        let mut actions = Vec::new();
        setup_global(&env, "claude-code", true, false, false, &mut actions).unwrap();
        let cc_settings: Value = serde_json::from_str(
            &std::fs::read_to_string(custom_cc.join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(cc_settings["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert!(
            custom_cc.join(".claude.json").is_file(),
            "CLAUDE_CONFIG_DIR must store .claude.json inside CLAUDE_CONFIG_DIR"
        );
        assert!(!uhome.join(".claude.json").exists());
    }

    #[test]
    fn setup_global_skips_missing_hosts_by_default_and_creates_when_explicit() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _riff_home = TempHome::new("setup-global-selective");
        let uhome = scratch_dir("setup-global-selective-uhome");
        std::fs::create_dir_all(uhome.join(".codex")).unwrap();

        let env = fake_env(&uhome);
        let mut actions = Vec::new();
        setup_global(&env, "all", false, false, false, &mut actions).unwrap();
        assert!(!uhome.join(".claude").exists());
        assert!(!uhome.join(".gemini").exists());
        assert!(uhome.join(".codex/hooks.json").is_file());
        assert!(uhome.join(".codex/config.toml").is_file());

        // Explicitly naming `--host antigravity` creates it even when absent.
        let mut explicit = Vec::new();
        setup_global(&env, "antigravity", true, false, false, &mut explicit).unwrap();
        assert!(uhome.join(".gemini/config/hooks.json").is_file());
        assert!(uhome.join(".gemini/config/mcp_config.json").is_file());
    }

    #[test]
    fn codex_toml_upsert_updates_outdated_riff_section_while_preserving_comments() {
        let raw = "\
# top comment
model = \"gpt-5\"

[mcp_servers.other]
command = \"other-mcp\"

[mcp_servers.riff]
command = \"/old/path/riff\"
args = [\"serve\"]

# bottom comment
[profiles.dev]
approval_policy = \"never\"
";
        let updated = upsert_codex_mcp_toml_text(Some(raw), Path::new("config.toml")).unwrap();
        assert!(updated.contains("# top comment"), "{updated}");
        assert!(updated.contains("# bottom comment"), "{updated}");
        let parsed: toml::Table = toml::from_str(&updated).unwrap();
        assert!(toml_has_riff_mcp_server(&parsed));
        assert_eq!(
            parsed["mcp_servers"]["other"]["command"].as_str(),
            Some("other-mcp")
        );
        assert_eq!(
            parsed["profiles"]["dev"]["approval_policy"].as_str(),
            Some("never")
        );
    }

    #[cfg(unix)]
    #[test]
    fn setup_global_refuses_symlinks_in_host_config_dir() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _riff_home = TempHome::new("setup-global-symlink");
        let uhome = scratch_dir("setup-global-symlink-uhome");
        let outside = scratch_dir("setup-global-outside");
        let target = outside.join("victim.toml");
        std::fs::write(&target, "untouched = true\n").unwrap();
        std::fs::create_dir_all(uhome.join(".codex")).unwrap();
        std::os::unix::fs::symlink(&target, uhome.join(".codex/config.toml")).unwrap();

        let env = fake_env(&uhome);
        let mut actions = Vec::new();
        let err = setup_global(&env, "codex", true, false, false, &mut actions).unwrap_err();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "untouched = true\n"
        );
    }
}
