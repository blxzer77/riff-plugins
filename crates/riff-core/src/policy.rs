//! Host-only Autonomy Governor (`$RIFF_HOME/policy.toml`) and single-use
//! digest-bound approval ledger (`$RIFF_HOME/state/approvals.json`).
//!
//! Security boundary:
//! - Policy is loaded STRICTLY from `$RIFF_HOME/policy.toml` (never from the
//!   repository workspace) so untrusted repos or agent edits can never relax
//!   or disable host policy.
//! - When `$RIFF_HOME/policy.toml` is absent, the governor is a clean no-op.
//! - When `$RIFF_HOME/policy.toml` is present but malformed (syntax error,
//!   unknown field, invalid regex), evaluation fails closed.
//! - `kill_switch = true` blocks all non-read-only shell commands immediately.
//! - `require_approval` rules emit a compact Escalation Packet naming the
//!   rule ID, matched command, and exact `riff approve <digest>` command;
//!   approvals are single-use, TTL-bounded, workspace-bound, atomically
//!   consumed under an exclusive sidecar lock, and `riff approve` refuses to
//!   run inside detected coding-agent sessions (`AGENT_SESSION_ENV_VARS`).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::git_guard::{
    canonicalize_shell_command, extract_shell_command_surfaces,
    is_kill_switch_safe_read_only_command, shell_quote_posix,
};
use crate::home::riff_home;
use crate::state::{Locked, peek_json, state_dir, unix_now};
use crate::telemetry::workspace_id;
use crate::workspace::{resolve_workspace_root, sha256_hex};

pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 300;
const DIGEST_HEX_LEN: usize = 12;

/// Environment variables exported by coding-agent hosts when running commands
/// on behalf of an LLM session. Used to fail closed on human-only operations
/// (`riff approve`, `riff contract lock --approve-retirement`).
pub const AGENT_SESSION_ENV_VARS: &[&str] = &[
    "RIFF_SESSION",
    "CODEX_SESSION_ID",
    "CLAUDE_CODE",
    "CLAUDECODE",
    "ANTIGRAVITY_CONVERSATION_ID",
    "PI_SESSION_ID",
    "KETTU_SESSION_ID",
    "RIFF_AGENT",
];

/// Returns the first non-empty active agent session environment variable name,
/// or `None` when invoked from a plain human shell outside any agent session.
pub fn active_agent_session_env() -> Option<&'static str> {
    AGENT_SESSION_ENV_VARS.iter().copied().find(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
    })
}

/// Host-only policy path: strictly `$RIFF_HOME/policy.toml` (never workspace).
pub fn policy_path() -> PathBuf {
    riff_home().join("policy.toml")
}

/// Single-use approval ledger path: `$RIFF_HOME/state/approvals.json`.
pub fn approvals_ledger_path() -> PathBuf {
    state_dir().join("approvals.json")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyConfig {
    #[serde(default)]
    pub kill_switch: bool,
    #[serde(default)]
    pub rules: Vec<PolicyRule>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyAction {
    Deny,
    RequireApproval,
}

impl PolicyAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::RequireApproval => "require_approval",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    pub id: String,
    pub action: PolicyAction,
    pub patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalEntry {
    pub workspace_hash: String,
    pub digest: String,
    pub created_at: u64,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ApprovalLedger {
    pub approvals: Vec<ApprovalEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Policy file is absent: clean no-op.
    NoPolicy,
    /// Policy is loaded and command is allowed without approval.
    Allow,
    /// Policy matched a `require_approval` rule and a valid approval exists
    /// (consumed when `consume == true`).
    AllowedWithApproval {
        rule_id: String,
        digest: String,
        consumed: bool,
        note: Option<String>,
    },
    /// `kill_switch = true` blocked a non-read-only command.
    KillSwitchBlocked { reason: String },
    /// A `deny` rule permanently blocked the command.
    Denied { rule_id: String, reason: String },
    /// A `require_approval` rule blocked the command; human must run `riff approve <digest>`.
    RequiresApproval {
        rule_id: String,
        digest: String,
        normalized_cmd: String,
        reason: String,
    },
    /// `$RIFF_HOME/policy.toml` exists but failed to read/parse/compile: fail closed.
    InvalidPolicy { reason: String },
}

impl PolicyDecision {
    pub fn is_blocked(&self) -> bool {
        matches!(
            self,
            Self::KillSwitchBlocked { .. }
                | Self::Denied { .. }
                | Self::RequiresApproval { .. }
                | Self::InvalidPolicy { .. }
        )
    }

    pub fn block_reason(&self) -> Option<&str> {
        match self {
            Self::KillSwitchBlocked { reason }
            | Self::Denied { reason, .. }
            | Self::RequiresApproval { reason, .. }
            | Self::InvalidPolicy { reason } => Some(reason),
            Self::NoPolicy | Self::Allow | Self::AllowedWithApproval { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyStatus {
    pub policy_path: String,
    pub policy_present: bool,
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub kill_switch: bool,
    pub rule_count: usize,
    pub deny_rule_count: usize,
    pub require_approval_rule_count: usize,
    pub rule_ids: Vec<String>,
    pub active_approvals: Vec<ApprovalEntry>,
}

struct CompiledRule {
    id: String,
    action: PolicyAction,
    patterns: Vec<Regex>,
}

impl CompiledRule {
    fn matches(&self, raw_cmd: &str, normalized_cmd: &str, surfaces: &[String]) -> bool {
        self.patterns.iter().any(|re| {
            re.is_match(raw_cmd)
                || re.is_match(normalized_cmd)
                || surfaces.iter().any(|surface| re.is_match(surface))
        })
    }
}

/// Compiled host-only policy governor loaded strictly from `$RIFF_HOME/policy.toml`.
pub struct AutonomyGovernor {
    config: PolicyConfig,
    compiled_rules: Vec<CompiledRule>,
}

impl AutonomyGovernor {
    /// Compiles and validates a [`PolicyConfig`].
    pub fn from_config(config: PolicyConfig) -> Result<Self, String> {
        let mut seen_ids = BTreeSet::new();
        let mut compiled_rules = Vec::with_capacity(config.rules.len());
        for rule in &config.rules {
            let id = rule.id.trim();
            if id.is_empty() {
                return Err("policy rule `id` cannot be empty".into());
            }
            if !seen_ids.insert(id.to_string()) {
                return Err(format!("duplicate policy rule id `{id}`"));
            }
            if rule.patterns.is_empty() {
                return Err(format!(
                    "policy rule `{id}` must specify at least one pattern"
                ));
            }
            let mut regexes = Vec::with_capacity(rule.patterns.len());
            for pat in &rule.patterns {
                if pat.is_empty() {
                    return Err(format!(
                        "policy rule `{id}` contains an empty pattern string"
                    ));
                }
                let re = RegexBuilder::new(pat)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| format!("policy rule `{id}` has invalid regex `{pat}`: {e}"))?;
                regexes.push(re);
            }
            compiled_rules.push(CompiledRule {
                id: id.to_string(),
                action: rule.action,
                patterns: regexes,
            });
        }
        Ok(Self {
            config,
            compiled_rules,
        })
    }

    pub fn config(&self) -> &PolicyConfig {
        &self.config
    }

    /// Loads `$RIFF_HOME/policy.toml` strictly from `$RIFF_HOME`.
    /// Returns `Ok(None)` when the file does not exist (clean no-op).
    /// Returns `Err(msg)` when the file exists but cannot be read, parsed, or compiled.
    pub fn load_from_home() -> Result<Option<Self>, String> {
        Self::load_from_path(&policy_path())
    }

    pub fn load_from_path(path: &Path) -> Result<Option<Self>, String> {
        let raw = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(format!("cannot read {}: {err}", path.display()));
            }
        };
        let cfg =
            parse_policy_toml(&raw).map_err(|e| format!("invalid {}: {e}", path.display()))?;
        Self::from_config(cfg)
            .map(Some)
            .map_err(|e| format!("invalid {}: {e}", path.display()))
    }

    /// Evaluates a shell command for `cwd` against `$RIFF_HOME/policy.toml` and
    /// `$RIFF_HOME/state/approvals.json`, consuming a valid single-use approval
    /// when `consume == true`.
    pub fn evaluate_for_cwd(cwd: &Path, cmd: &str, consume: bool) -> PolicyDecision {
        Self::evaluate_for_cwd_at(cwd, cmd, consume, unix_now())
    }

    pub fn evaluate_for_cwd_at(
        cwd: &Path,
        cmd: &str,
        consume: bool,
        now_unix: u64,
    ) -> PolicyDecision {
        let governor = match Self::load_from_home() {
            Ok(Some(gov)) => gov,
            Ok(None) => return PolicyDecision::NoPolicy,
            Err(err) => {
                return PolicyDecision::InvalidPolicy {
                    reason: format!(
                        "Riff autonomy governor: {err} (failing closed until `$RIFF_HOME/policy.toml` is fixed)."
                    ),
                };
            }
        };
        let workspace_root = resolve_workspace_root(cwd);
        let workspace_hash = workspace_id(&workspace_root);
        governor.evaluate_with_workspace_root(
            &workspace_hash,
            Some(&workspace_root),
            cmd,
            consume,
            now_unix,
        )
    }

    /// Evaluates `cmd` against this loaded policy and the host approval ledger.
    pub fn evaluate(
        &self,
        workspace_hash: &str,
        cmd: &str,
        consume: bool,
        now_unix: u64,
    ) -> PolicyDecision {
        self.evaluate_with_workspace_root(workspace_hash, None, cmd, consume, now_unix)
    }

    /// Evaluates `cmd` against this loaded policy and the host approval ledger,
    /// including `workspace_root` in emitted Escalation Packets when known.
    pub fn evaluate_with_workspace_root(
        &self,
        workspace_hash: &str,
        workspace_root: Option<&Path>,
        cmd: &str,
        consume: bool,
        now_unix: u64,
    ) -> PolicyDecision {
        let normalized_cmd = normalize_shell_command(cmd);

        // 1. Emergency kill switch: blocks every non-read-only command immediately
        //    under the strict tokenized kill-switch read-only security boundary.
        if self.config.kill_switch && !is_kill_switch_safe_read_only_command(cmd) {
            return PolicyDecision::KillSwitchBlocked {
                reason: "Riff autonomy governor: kill switch is active in `$RIFF_HOME/policy.toml`; all non-read-only shell commands are blocked. Set `kill_switch = false` in `$RIFF_HOME/policy.toml` to resume mutating operations.".into(),
            };
        }

        let surfaces = if self.compiled_rules.is_empty() {
            Vec::new()
        } else {
            extract_shell_command_surfaces(cmd)
        };

        // 2. Permanent `deny` rules take precedence over `require_approval`.
        for rule in &self.compiled_rules {
            if rule.action == PolicyAction::Deny && rule.matches(cmd, &normalized_cmd, &surfaces) {
                return PolicyDecision::Denied {
                    rule_id: rule.id.clone(),
                    reason: format!(
                        "Riff autonomy governor: command blocked permanently by policy rule `{}` (`$RIFF_HOME/policy.toml`).",
                        rule.id
                    ),
                };
            }
        }

        // 3. `require_approval` rules require an unexpired single-use digest-bound approval.
        let mut matched_approval_rules: Vec<&str> = Vec::new();
        for rule in &self.compiled_rules {
            if rule.action == PolicyAction::RequireApproval
                && rule.matches(cmd, &normalized_cmd, &surfaces)
            {
                matched_approval_rules.push(&rule.id);
            }
        }
        if let Some(&first_rule_id) = matched_approval_rules.first() {
            let digest = command_approval_digest(workspace_hash, cmd);
            let approval_res = if consume {
                consume_approval_at(workspace_hash, &digest, now_unix)
            } else {
                peek_approval_at(workspace_hash, &digest, now_unix)
            };
            match approval_res {
                Ok(Some(entry)) => {
                    return PolicyDecision::AllowedWithApproval {
                        rule_id: first_rule_id.to_string(),
                        digest,
                        consumed: consume,
                        note: entry.note,
                    };
                }
                Ok(None) => {
                    let rules_label = matched_approval_rules.join(", ");
                    let reason = format_escalation_packet(
                        &rules_label,
                        &normalized_cmd,
                        &digest,
                        workspace_root,
                    );
                    return PolicyDecision::RequiresApproval {
                        rule_id: first_rule_id.to_string(),
                        digest,
                        normalized_cmd,
                        reason,
                    };
                }
                Err(err) => {
                    return PolicyDecision::InvalidPolicy {
                        reason: format!(
                            "Riff autonomy governor: unable to access approval ledger ({err}); failing closed."
                        ),
                    };
                }
            }
        }

        PolicyDecision::Allow
    }
}

/// Computes the canonical workspace hash for `cwd` (resolved to its Git/workspace root).
pub fn workspace_hash_for_cwd(cwd: &Path) -> String {
    let root = resolve_workspace_root(cwd);
    workspace_id(&root)
}

/// Normalizes and canonicalizes a shell command by folding line continuations
/// and canonicalizing cosmetic quoting/escaping on simple commands without
/// collapsing redirections, command chaining, or argument boundaries.
pub fn normalize_shell_command(cmd: &str) -> String {
    canonicalize_shell_command(cmd)
}

/// Computes the deterministic 12-hex-char approval digest bound to `(workspace_hash, normalized_cmd)`.
pub fn command_approval_digest(workspace_hash: &str, cmd: &str) -> String {
    let normalized = normalize_shell_command(cmd);
    let payload = format!("{workspace_hash}\n{normalized}");
    let full = sha256_hex(payload.as_bytes());
    full[..DIGEST_HEX_LEN].to_string()
}

/// Validates and normalizes a 12-character hexadecimal approval digest.
pub fn normalize_approval_digest(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.len() != DIGEST_HEX_LEN || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid approval digest `{raw}`: expected a {DIGEST_HEX_LEN}-character hexadecimal digest"
        ));
    }
    Ok(trimmed)
}

fn format_escalation_packet(
    rule_id: &str,
    normalized_cmd: &str,
    digest: &str,
    workspace_root: Option<&Path>,
) -> String {
    const MAX_CMD_DISPLAY: usize = 200;
    let display_cmd = if normalized_cmd.chars().count() > MAX_CMD_DISPLAY {
        let truncated: String = normalized_cmd.chars().take(MAX_CMD_DISPLAY).collect();
        format!("{truncated}...")
    } else {
        normalized_cmd.to_string()
    };
    let approve_cmd = match workspace_root {
        Some(root) => {
            let quoted_root = shell_quote_posix(&root.to_string_lossy());
            format!("riff approve {digest} --cwd {quoted_root}")
        }
        None => format!("riff approve {digest}"),
    };
    format!(
        "ESCALATION PACKET (riff autonomy governor — approval required)\n  rule: {rule_id}\n  command: {display_cmd}\n  digest: {digest}\n  approve: {approve_cmd}\n  note: Run `{approve_cmd}` from a human shell outside any agent session to grant a single-use approval, then retry."
    )
}

/// Grants a single-use digest-bound approval in `$RIFF_HOME/state/approvals.json`.
/// Fails closed if any variable in [`AGENT_SESSION_ENV_VARS`] is set.
pub fn grant_approval(
    cwd: &Path,
    raw_digest: &str,
    ttl_secs: u64,
    note: Option<&str>,
) -> Result<ApprovalEntry, String> {
    grant_approval_at(cwd, raw_digest, ttl_secs, note, unix_now())
}

pub fn grant_approval_at(
    cwd: &Path,
    raw_digest: &str,
    ttl_secs: u64,
    note: Option<&str>,
    now_unix: u64,
) -> Result<ApprovalEntry, String> {
    if let Some(env_var) = active_agent_session_env() {
        return Err(format!(
            "refusing `riff approve` inside active agent session (`{env_var}` is set); single-use approvals require direct human authorization outside any agent session"
        ));
    }
    let digest = normalize_approval_digest(raw_digest)?;
    if ttl_secs == 0 {
        return Err("`--ttl-secs` must be greater than 0".into());
    }
    let workspace_hash = workspace_hash_for_cwd(cwd);
    let clean_note = note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut locked = Locked::<ApprovalLedger>::open(approvals_ledger_path())
        .map_err(|e| format!("cannot lock approvals ledger: {e}"))?;
    locked.value.approvals.retain(|e| {
        e.expires_at > now_unix && !(e.workspace_hash == workspace_hash && e.digest == digest)
    });
    let entry = ApprovalEntry {
        workspace_hash,
        digest,
        created_at: now_unix,
        expires_at: now_unix.saturating_add(ttl_secs),
        note: clean_note,
    };
    locked.value.approvals.push(entry.clone());
    locked
        .store()
        .map_err(|e| format!("cannot store approvals ledger: {e}"))?;
    Ok(entry)
}

/// Checks for a valid unexpired approval without consuming it (read-only).
pub fn peek_approval_at(
    workspace_hash: &str,
    digest: &str,
    now_unix: u64,
) -> Result<Option<ApprovalEntry>, String> {
    let ledger: ApprovalLedger = peek_json(&approvals_ledger_path());
    Ok(ledger.approvals.into_iter().find(|e| {
        e.workspace_hash == workspace_hash && e.digest == digest && e.expires_at > now_unix
    }))
}

/// Atomically consumes a valid unexpired approval for `(workspace_hash, digest)`
/// under the exclusive sidecar lock so replays are impossible.
pub fn consume_approval_at(
    workspace_hash: &str,
    digest: &str,
    now_unix: u64,
) -> Result<Option<ApprovalEntry>, String> {
    let path = approvals_ledger_path();
    if !path.is_file() {
        return Ok(None);
    }
    let mut locked = Locked::<ApprovalLedger>::open(path)
        .map_err(|e| format!("cannot lock approvals ledger: {e}"))?;
    let before_len = locked.value.approvals.len();
    locked.value.approvals.retain(|e| e.expires_at > now_unix);
    let pruned = locked.value.approvals.len() != before_len;

    if let Some(pos) = locked
        .value
        .approvals
        .iter()
        .position(|e| e.workspace_hash == workspace_hash && e.digest == digest)
    {
        let entry = locked.value.approvals.remove(pos);
        locked
            .store()
            .map_err(|e| format!("cannot store approvals ledger: {e}"))?;
        return Ok(Some(entry));
    }

    if pruned {
        let _ = locked.store();
    }
    Ok(None)
}

/// Revokes matching approval(s) from `$RIFF_HOME/state/approvals.json`.
/// When `cwd_filter` is `Some`, restricts revocation to that workspace's hash.
pub fn revoke_approval(cwd_filter: Option<&Path>, raw_digest: &str) -> Result<usize, String> {
    revoke_approval_at(cwd_filter, raw_digest, unix_now())
}

pub fn revoke_approval_at(
    cwd_filter: Option<&Path>,
    raw_digest: &str,
    now_unix: u64,
) -> Result<usize, String> {
    let digest = normalize_approval_digest(raw_digest)?;
    let ws_filter = cwd_filter.map(workspace_hash_for_cwd);
    let path = approvals_ledger_path();
    if !path.is_file() {
        return Ok(0);
    }
    let mut locked = Locked::<ApprovalLedger>::open(path)
        .map_err(|e| format!("cannot lock approvals ledger: {e}"))?;
    let before_len = locked.value.approvals.len();
    let mut removed = 0usize;
    locked.value.approvals.retain(|e| {
        if e.expires_at <= now_unix {
            return false;
        }
        let matches_digest = e.digest == digest;
        let matches_ws = ws_filter.as_deref().is_none_or(|ws| e.workspace_hash == ws);
        if matches_digest && matches_ws {
            removed += 1;
            false
        } else {
            true
        }
    });
    if removed > 0 || locked.value.approvals.len() != before_len {
        locked
            .store()
            .map_err(|e| format!("cannot store approvals ledger: {e}"))?;
    }
    Ok(removed)
}

/// Lists active unexpired approvals strictly read-only.
pub fn list_active_approvals_at(now_unix: u64) -> Vec<ApprovalEntry> {
    let ledger: ApprovalLedger = peek_json(&approvals_ledger_path());
    ledger
        .approvals
        .into_iter()
        .filter(|e| e.expires_at > now_unix)
        .collect()
}

/// Read-only status snapshot of `$RIFF_HOME/policy.toml` and active approvals.
pub fn inspect_policy_status() -> PolicyStatus {
    inspect_policy_status_at(unix_now())
}

pub fn inspect_policy_status_at(now_unix: u64) -> PolicyStatus {
    let path = policy_path();
    let active_approvals = list_active_approvals_at(now_unix);
    match AutonomyGovernor::load_from_path(&path) {
        Ok(None) => PolicyStatus {
            policy_path: path.display().to_string(),
            policy_present: false,
            valid: true,
            error: None,
            kill_switch: false,
            rule_count: 0,
            deny_rule_count: 0,
            require_approval_rule_count: 0,
            rule_ids: Vec::new(),
            active_approvals,
        },
        Ok(Some(gov)) => {
            let deny_count = gov
                .config
                .rules
                .iter()
                .filter(|r| r.action == PolicyAction::Deny)
                .count();
            let approval_count = gov
                .config
                .rules
                .iter()
                .filter(|r| r.action == PolicyAction::RequireApproval)
                .count();
            let rule_ids = gov.config.rules.iter().map(|r| r.id.clone()).collect();
            PolicyStatus {
                policy_path: path.display().to_string(),
                policy_present: true,
                valid: true,
                error: None,
                kill_switch: gov.config.kill_switch,
                rule_count: gov.config.rules.len(),
                deny_rule_count: deny_count,
                require_approval_rule_count: approval_count,
                rule_ids,
                active_approvals,
            }
        }
        Err(err) => PolicyStatus {
            policy_path: path.display().to_string(),
            policy_present: true,
            valid: false,
            error: Some(err),
            kill_switch: false,
            rule_count: 0,
            deny_rule_count: 0,
            require_approval_rule_count: 0,
            rule_ids: Vec::new(),
            active_approvals,
        },
    }
}

/// Parses `$RIFF_HOME/policy.toml` strictly via serde (`#[serde(deny_unknown_fields)]`).
///
/// Supports standard TOML syntax used in policy files: comments (`# ...`),
/// bare and quoted keys, top-level key/value pairs, `[table]` and `[[array]]`
/// headers, booleans, integers/floats, basic strings (`"..."`, `"""..."""`),
/// literal strings (`'...'`, `'''...'''`), single/multi-line arrays with
/// optional trailing commas and comments, and inline tables (`{ ... }`).
pub fn parse_policy_toml(input: &str) -> Result<PolicyConfig, String> {
    let trimmed = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut parser = TomlParser::new(trimmed);
    let root = parser.parse_document()?;
    serde_json::from_value::<PolicyConfig>(Value::Object(root)).map_err(|e| e.to_string())
}

struct TomlParser<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
}

enum TargetSection {
    Root,
    Table(Vec<String>),
    ArrayTable(Vec<String>, usize),
}

impl<'a> TomlParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            line: 1,
        }
    }

    fn err(&self, msg: impl Into<String>) -> String {
        format!("TOML parse error at line {}: {}", self.line, msg.into())
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn starts_with(&self, s: &str) -> bool {
        self.rest().starts_with(s)
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
        }
        Some(ch)
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
                self.bump();
            }
            if self.peek() == Some('#') {
                while let Some(c) = self.bump() {
                    if c == '\n' {
                        break;
                    }
                }
                continue;
            }
            break;
        }
    }

    fn expect_line_end(&mut self) -> Result<(), String> {
        self.skip_inline_ws();
        match self.peek() {
            None => Ok(()),
            Some('#') => {
                while let Some(c) = self.bump() {
                    if c == '\n' {
                        break;
                    }
                }
                Ok(())
            }
            Some('\n') => {
                self.bump();
                Ok(())
            }
            Some('\r') => {
                self.bump();
                if self.peek() == Some('\n') {
                    self.bump();
                }
                Ok(())
            }
            Some(other) => Err(self.err(format!("unexpected trailing character `{other}`"))),
        }
    }

    fn parse_document(&mut self) -> Result<Map<String, Value>, String> {
        let mut root = Map::new();
        let mut section = TargetSection::Root;

        loop {
            self.skip_ws_and_comments();
            let Some(ch) = self.peek() else {
                break;
            };
            if ch == '[' {
                if self.starts_with("[[") {
                    self.bump();
                    self.bump();
                    self.skip_inline_ws();
                    let path = self.parse_dotted_key()?;
                    self.skip_inline_ws();
                    if !self.starts_with("]]") {
                        return Err(self.err("expected `]]` closing array-of-tables header"));
                    }
                    self.bump();
                    self.bump();
                    self.expect_line_end()?;
                    let idx = Self::push_array_table(&mut root, &path).map_err(|m| self.err(m))?;
                    section = TargetSection::ArrayTable(path, idx);
                } else {
                    self.bump();
                    self.skip_inline_ws();
                    let path = self.parse_dotted_key()?;
                    self.skip_inline_ws();
                    if self.peek() != Some(']') {
                        return Err(self.err("expected `]` closing table header"));
                    }
                    self.bump();
                    self.expect_line_end()?;
                    Self::ensure_table(&mut root, &path).map_err(|m| self.err(m))?;
                    section = TargetSection::Table(path);
                }
                continue;
            }

            let key_path = self.parse_dotted_key()?;
            self.skip_inline_ws();
            if self.peek() != Some('=') {
                return Err(self.err("expected `=` after key"));
            }
            self.bump();
            self.skip_inline_ws();
            let val = self.parse_value()?;
            self.expect_line_end()?;

            let target = Self::resolve_section_mut(&mut root, &section).map_err(|m| self.err(m))?;
            Self::insert_dotted(target, &key_path, val).map_err(|m| self.err(m))?;
        }

        Ok(root)
    }

    fn ensure_table(root: &mut Map<String, Value>, path: &[String]) -> Result<(), String> {
        let mut cur = root;
        for seg in path {
            let entry = cur
                .entry(seg.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            cur = entry
                .as_object_mut()
                .ok_or_else(|| format!("key `{seg}` is not a table"))?;
        }
        Ok(())
    }

    fn push_array_table(root: &mut Map<String, Value>, path: &[String]) -> Result<usize, String> {
        let (last, parents) = path
            .split_last()
            .ok_or_else(|| "empty array-of-tables header".to_string())?;
        let mut cur = root;
        for seg in parents {
            let entry = cur
                .entry(seg.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            cur = entry
                .as_object_mut()
                .ok_or_else(|| format!("key `{seg}` is not a table"))?;
        }
        let entry = cur
            .entry(last.clone())
            .or_insert_with(|| Value::Array(Vec::new()));
        let arr = entry
            .as_array_mut()
            .ok_or_else(|| format!("key `{last}` cannot be redefined as array of tables"))?;
        arr.push(Value::Object(Map::new()));
        Ok(arr.len() - 1)
    }

    fn resolve_section_mut<'b>(
        root: &'b mut Map<String, Value>,
        section: &TargetSection,
    ) -> Result<&'b mut Map<String, Value>, String> {
        match section {
            TargetSection::Root => Ok(root),
            TargetSection::Table(path) => {
                let mut cur = root;
                for seg in path {
                    cur = cur
                        .get_mut(seg)
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| format!("table `{seg}` missing"))?;
                }
                Ok(cur)
            }
            TargetSection::ArrayTable(path, idx) => {
                let (last, parents) = path
                    .split_last()
                    .ok_or_else(|| "empty array-of-tables path".to_string())?;
                let mut cur = root;
                for seg in parents {
                    cur = cur
                        .get_mut(seg)
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| format!("table `{seg}` missing"))?;
                }
                cur.get_mut(last)
                    .and_then(Value::as_array_mut)
                    .and_then(|arr| arr.get_mut(*idx))
                    .and_then(Value::as_object_mut)
                    .ok_or_else(|| format!("array table `{last}[{idx}]` missing"))
            }
        }
    }

    fn insert_dotted(
        table: &mut Map<String, Value>,
        path: &[String],
        val: Value,
    ) -> Result<(), String> {
        let (last, parents) = path.split_last().ok_or_else(|| "empty key".to_string())?;
        let mut cur = table;
        for seg in parents {
            let entry = cur
                .entry(seg.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            cur = entry
                .as_object_mut()
                .ok_or_else(|| format!("key `{seg}` is not a table"))?;
        }
        if cur.contains_key(last) {
            return Err(format!("duplicate key `{last}`"));
        }
        cur.insert(last.clone(), val);
        Ok(())
    }

    fn parse_dotted_key(&mut self) -> Result<Vec<String>, String> {
        let mut parts = vec![self.parse_key_segment()?];
        loop {
            self.skip_inline_ws();
            if self.peek() == Some('.') {
                self.bump();
                self.skip_inline_ws();
                parts.push(self.parse_key_segment()?);
            } else {
                break;
            }
        }
        Ok(parts)
    }

    fn parse_key_segment(&mut self) -> Result<String, String> {
        match self.peek() {
            Some('"') => self.parse_basic_string(),
            Some('\'') => self.parse_literal_string(),
            Some(_) => {
                let start = self.pos;
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        self.bump();
                    } else {
                        break;
                    }
                }
                if self.pos == start {
                    return Err(self.err("expected key"));
                }
                Ok(self.src[start..self.pos].to_string())
            }
            None => Err(self.err("unexpected end of input while parsing key")),
        }
    }

    fn parse_value(&mut self) -> Result<Value, String> {
        match self.peek() {
            Some('"') => {
                let s = if self.starts_with("\"\"\"") {
                    self.parse_multiline_basic_string()?
                } else {
                    self.parse_basic_string()?
                };
                Ok(Value::String(s))
            }
            Some('\'') => {
                let s = if self.starts_with("'''") {
                    self.parse_multiline_literal_string()?
                } else {
                    self.parse_literal_string()?
                };
                Ok(Value::String(s))
            }
            Some('[') => self.parse_array(),
            Some('{') => self.parse_inline_table(),
            Some(_) => self.parse_bare_scalar(),
            None => Err(self.err("unexpected end of input while parsing value")),
        }
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
        if self.bump() != Some('"') {
            return Err(self.err("expected `\"`"));
        }
        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '"' => return Ok(out),
                '\n' | '\r' => return Err(self.err("unterminated basic string")),
                '\\' => out.push(self.parse_escape()?),
                other => out.push(other),
            }
        }
        Err(self.err("unterminated basic string"))
    }

    fn parse_multiline_basic_string(&mut self) -> Result<String, String> {
        for _ in 0..3 {
            self.bump();
        }
        if self.peek() == Some('\r') {
            self.bump();
        }
        if self.peek() == Some('\n') {
            self.bump();
        }
        let mut out = String::new();
        while self.peek().is_some() {
            if self.starts_with("\"\"\"") {
                self.bump();
                self.bump();
                self.bump();
                return Ok(out);
            }
            let ch = self.bump().unwrap();
            if ch == '\\' {
                // Line-ending backslash trims following whitespace and newlines.
                let saved_pos = self.pos;
                let saved_line = self.line;
                self.skip_inline_ws();
                if matches!(self.peek(), Some('\r' | '\n')) {
                    while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
                        self.bump();
                    }
                    continue;
                }
                self.pos = saved_pos;
                self.line = saved_line;
                out.push(self.parse_escape()?);
            } else {
                out.push(ch);
            }
        }
        Err(self.err("unterminated multiline basic string"))
    }

    fn parse_escape(&mut self) -> Result<char, String> {
        match self.bump() {
            Some('b') => Ok('\u{0008}'),
            Some('t') => Ok('\t'),
            Some('n') => Ok('\n'),
            Some('f') => Ok('\u{000c}'),
            Some('r') => Ok('\r'),
            Some('"') => Ok('"'),
            Some('\\') => Ok('\\'),
            Some('u') => self.parse_unicode_escape(4),
            Some('U') => self.parse_unicode_escape(8),
            Some(other) => Err(self.err(format!("invalid escape sequence `\\{other}`"))),
            None => Err(self.err("unterminated escape sequence")),
        }
    }

    fn parse_unicode_escape(&mut self, digits: usize) -> Result<char, String> {
        let mut hex = String::with_capacity(digits);
        for _ in 0..digits {
            match self.bump() {
                Some(c) if c.is_ascii_hexdigit() => hex.push(c),
                _ => return Err(self.err("invalid unicode escape")),
            }
        }
        let code = u32::from_str_radix(&hex, 16).map_err(|_| self.err("invalid unicode escape"))?;
        char::from_u32(code).ok_or_else(|| self.err("invalid unicode scalar value"))
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        if self.bump() != Some('\'') {
            return Err(self.err("expected `'`"));
        }
        let mut out = String::new();
        while let Some(ch) = self.bump() {
            match ch {
                '\'' => return Ok(out),
                '\n' | '\r' => return Err(self.err("unterminated literal string")),
                other => out.push(other),
            }
        }
        Err(self.err("unterminated literal string"))
    }

    fn parse_multiline_literal_string(&mut self) -> Result<String, String> {
        for _ in 0..3 {
            self.bump();
        }
        if self.peek() == Some('\r') {
            self.bump();
        }
        if self.peek() == Some('\n') {
            self.bump();
        }
        let mut out = String::new();
        while self.peek().is_some() {
            if self.starts_with("'''") {
                self.bump();
                self.bump();
                self.bump();
                return Ok(out);
            }
            out.push(self.bump().unwrap());
        }
        Err(self.err("unterminated multiline literal string"))
    }

    fn parse_array(&mut self) -> Result<Value, String> {
        self.bump(); // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.peek() == Some(']') {
                self.bump();
                return Ok(Value::Array(items));
            }
            items.push(self.parse_value()?);
            self.skip_ws_and_comments();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(Value::Array(items));
                }
                Some(other) => {
                    return Err(self.err(format!("expected `,` or `]` in array, found `{other}`")));
                }
                None => return Err(self.err("unterminated array")),
            }
        }
    }

    fn parse_inline_table(&mut self) -> Result<Value, String> {
        self.bump(); // '{'
        let mut map = Map::new();
        self.skip_inline_ws();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_inline_ws();
            let key_path = self.parse_dotted_key()?;
            self.skip_inline_ws();
            if self.peek() != Some('=') {
                return Err(self.err("expected `=` in inline table"));
            }
            self.bump();
            self.skip_inline_ws();
            let val = self.parse_value()?;
            Self::insert_dotted(&mut map, &key_path, val).map_err(|m| self.err(m))?;
            self.skip_inline_ws();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some('}') => {
                    self.bump();
                    return Ok(Value::Object(map));
                }
                Some(other) => {
                    return Err(self.err(format!(
                        "expected `,` or `}}` in inline table, found `{other}`"
                    )));
                }
                None => return Err(self.err("unterminated inline table")),
            }
        }
    }

    fn parse_bare_scalar(&mut self) -> Result<Value, String> {
        let start = self.pos;
        while let Some(c) = self.peek() {
            if matches!(c, ' ' | '\t' | '\r' | '\n' | '#' | ',' | ']' | '}') {
                break;
            }
            self.bump();
        }
        let token = &self.src[start..self.pos];
        if token.is_empty() {
            return Err(self.err("expected value"));
        }
        if token == "true" {
            return Ok(Value::Bool(true));
        }
        if token == "false" {
            return Ok(Value::Bool(false));
        }
        let clean = token.replace('_', "");
        if let Ok(n) = clean.parse::<i64>() {
            return Ok(Value::Number(n.into()));
        }
        if let Ok(f) = clean.parse::<f64>()
            && let Some(num) = serde_json::Number::from_f64(f)
        {
            return Ok(Value::Number(num));
        }
        Err(self.err(format!("invalid TOML value `{token}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::{EnvVarGuard, TEST_ENV_LOCK, TempHome, scratch_dir};

    #[test]
    fn absent_policy_is_clean_noop() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-absent");
        let ws = scratch_dir("policy-absent-ws");

        assert_eq!(
            AutonomyGovernor::evaluate_for_cwd(&ws, "rm -rf build", true),
            PolicyDecision::NoPolicy
        );
        let status = inspect_policy_status();
        assert!(!status.policy_present);
        assert!(status.valid);
        assert!(!status.kill_switch);
        assert_eq!(status.rule_count, 0);
    }

    #[test]
    fn workspace_local_policy_toml_is_completely_ignored() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-ws-ignored");
        let ws = scratch_dir("policy-ws-ignored-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        // Put strict policy.toml files inside workspace root and `.riff/`.
        let strict = "kill_switch = true\n[[rules]]\nid = \"ws-deny\"\naction = \"deny\"\npatterns = [\"echo\"]\n";
        std::fs::write(ws.join("policy.toml"), strict).unwrap();
        std::fs::write(ws.join(".riff/policy.toml"), strict).unwrap();

        // Without `$RIFF_HOME/policy.toml`, workspace files MUST be completely ignored.
        assert_eq!(
            AutonomyGovernor::evaluate_for_cwd(&ws, "cargo build", true),
            PolicyDecision::NoPolicy
        );

        // Now set `$RIFF_HOME/policy.toml` with kill_switch = true, and try to relax it in workspace.
        std::fs::write(policy_path(), "kill_switch = true\n").unwrap();
        std::fs::write(ws.join("policy.toml"), "kill_switch = false\n").unwrap();
        std::fs::write(ws.join(".riff/policy.toml"), "kill_switch = false\n").unwrap();

        let decision = AutonomyGovernor::evaluate_for_cwd(&ws, "cargo build", true);
        assert!(
            matches!(decision, PolicyDecision::KillSwitchBlocked { .. }),
            "host kill_switch must not be overridden by workspace policy.toml: {decision:?}"
        );
    }

    #[test]
    fn kill_switch_blocks_mutating_commands_and_allows_readonly_commands() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-kill-switch");
        let ws = scratch_dir("policy-kill-switch-ws");
        std::fs::write(policy_path(), "kill_switch = true\n").unwrap();

        // Read-only commands pass even under kill switch.
        for cmd in [
            "git status",
            "ls -la",
            "rg pattern src/",
            "riff policy status",
        ] {
            assert_eq!(
                AutonomyGovernor::evaluate_for_cwd(&ws, cmd, true),
                PolicyDecision::Allow,
                "read-only command `{cmd}` must remain allowed under kill_switch"
            );
        }

        // Mutating commands are immediately blocked.
        for cmd in [
            "cargo test",
            "rm -f tmp.txt",
            "git commit -m 'hi'",
            "echo hi > out.txt",
        ] {
            let dec = AutonomyGovernor::evaluate_for_cwd(&ws, cmd, true);
            assert!(
                matches!(dec, PolicyDecision::KillSwitchBlocked { .. }),
                "mutating command `{cmd}` must be blocked by kill_switch: {dec:?}"
            );
        }
    }

    #[test]
    fn deny_rule_blocks_permanently_and_cannot_be_approved() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-deny");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-deny-ws");
        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "no-prod-drop"
action = "deny"
patterns = ['drop\s+table', 'kubectl\s+delete\s+namespace']

[[rules]]
id = "approve-deploy"
action = "require_approval"
patterns = ["kubectl"]
"#,
        )
        .unwrap();

        let cmd = "kubectl delete namespace prod";
        let ws_hash = workspace_hash_for_cwd(&ws);
        let digest = command_approval_digest(&ws_hash, cmd);
        // Even if someone approves the digest, `deny` wins permanently.
        grant_approval_at(&ws, &digest, 300, None, 1_000).unwrap();

        let dec = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, 1_010);
        assert!(
            matches!(dec, PolicyDecision::Denied { ref rule_id, .. } if rule_id == "no-prod-drop"),
            "deny rule must block permanently: {dec:?}"
        );
    }

    #[test]
    fn require_approval_blocks_grants_single_use_and_enforces_agent_session_and_ttl() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-approval-lifecycle");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-approval-ws");
        let other_ws = scratch_dir("policy-approval-other-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(other_ws.join(".riff")).unwrap();
        assert_ne!(
            workspace_hash_for_cwd(&ws),
            workspace_hash_for_cwd(&other_ws)
        );

        std::fs::write(
            policy_path(),
            r#"
# Host policy with single-use approval for terraform apply
[[rules]]
id = "prod-terraform"
action = "require_approval"
patterns = [
  'terraform\s+apply',
  "pulumi up",
]
"#,
        )
        .unwrap();

        let cmd = "terraform   apply -auto-approve";
        let now = 1_750_000_000u64;

        // 1. Initial call blocks with compact Escalation Packet naming rule, cmd, and exact `riff approve <digest>`.
        let first = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now);
        let (rule_id, digest, packet) = match first {
            PolicyDecision::RequiresApproval {
                rule_id,
                digest,
                reason,
                ..
            } => (rule_id, digest, reason),
            other => panic!("expected RequiresApproval, got {other:?}"),
        };
        assert_eq!(rule_id, "prod-terraform");
        assert_eq!(digest.len(), 12);
        assert!(packet.contains("ESCALATION PACKET"), "{packet}");
        assert!(packet.contains("prod-terraform"), "{packet}");
        assert!(
            packet.contains(&format!("riff approve {digest}")),
            "{packet}"
        );

        // Verify deterministic digest formula: sha256("{workspace_hash}\n{normalized_cmd}")[..12].
        let ws_hash = workspace_hash_for_cwd(&ws);
        let expected_digest =
            &sha256_hex(format!("{ws_hash}\nterraform apply -auto-approve").as_bytes())[..12];
        assert_eq!(digest, expected_digest);

        // 2. Inside EVERY agent session env var, `grant_approval` MUST fail closed!
        for env_var in AGENT_SESSION_ENV_VARS {
            let _agent = EnvVarGuard::set(env_var, "session-123");
            let err = grant_approval_at(&ws, &digest, 300, Some("self-approve"), now)
                .expect_err(&format!("must fail closed when {env_var} is set"));
            assert!(err.contains(env_var), "{err}");
        }

        // 3. Outside agent session, approval succeeds and binds strictly to `(ws_hash, digest)`.
        let entry = grant_approval_at(&ws, &digest, 300, Some("reviewed plan"), now).unwrap();
        assert_eq!(entry.workspace_hash, ws_hash);
        assert_eq!(entry.digest, digest);
        assert_eq!(entry.expires_at, now + 300);

        // Different workspace MUST NOT reuse the approval!
        let other_dec = AutonomyGovernor::evaluate_for_cwd_at(&other_ws, cmd, true, now + 10);
        assert!(
            matches!(other_dec, PolicyDecision::RequiresApproval { .. }),
            "approval must be bound to workspace hash: {other_dec:?}"
        );

        // 4. First execution with normalized-equivalent command succeeds and consumes the approval!
        let allowed = AutonomyGovernor::evaluate_for_cwd_at(
            &ws,
            "terraform apply -auto-approve",
            true,
            now + 10,
        );
        assert!(
            matches!(
                allowed,
                PolicyDecision::AllowedWithApproval {
                    consumed: true,
                    ref rule_id,
                    ..
                } if rule_id == "prod-terraform"
            ),
            "first execution must be allowed and consumed: {allowed:?}"
        );

        // 5. Second replay is immediately blocked!
        let replay = AutonomyGovernor::evaluate_for_cwd_at(
            &ws,
            "terraform apply -auto-approve",
            true,
            now + 11,
        );
        assert!(
            matches!(replay, PolicyDecision::RequiresApproval { .. }),
            "replay must be blocked after single-use consumption: {replay:?}"
        );

        // 6. Expired TTL is blocked!
        grant_approval_at(&ws, &digest, 60, None, now + 100).unwrap();
        let expired = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 160);
        assert!(
            matches!(expired, PolicyDecision::RequiresApproval { .. }),
            "expired approval must be rejected: {expired:?}"
        );

        // 7. Revocation blocks before expiry!
        grant_approval_at(&ws, &digest, 300, None, now + 200).unwrap();
        assert_eq!(revoke_approval_at(None, &digest, now + 205).unwrap(), 1);
        let revoked = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 206);
        assert!(
            matches!(revoked, PolicyDecision::RequiresApproval { .. }),
            "revoked approval must be blocked: {revoked:?}"
        );
    }

    #[test]
    fn unknown_fields_and_invalid_toml_fail_closed() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-invalid");
        let ws = scratch_dir("policy-invalid-ws");

        assert!(parse_policy_toml("unknown_flag = true\n").is_err());
        assert!(
            parse_policy_toml("[[rules]]\nid = \"r1\"\naction = \"deny\"\npattern = [\"rm\"]\n")
                .is_err()
        );
        assert!(
            parse_policy_toml("[[rules]]\nid = \"r1\"\naction = \"allow\"\npatterns = [\"rm\"]\n")
                .is_err()
        );

        std::fs::write(policy_path(), "bogus_key = true\n").unwrap();
        let dec = AutonomyGovernor::evaluate_for_cwd(&ws, "git status", true);
        assert!(
            matches!(dec, PolicyDecision::InvalidPolicy { .. }),
            "malformed host policy must fail closed: {dec:?}"
        );
    }

    #[test]
    fn shell_aware_rule_matching_blocks_quoting_escaping_continuations_and_wrappers() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-shell-aware");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-shell-aware-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();

        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "no-prod-delete"
action = "deny"
patterns = ['kubectl\s+delete\s+namespace\s+prod']

[[rules]]
id = "approve-terraform"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        // All 6 Carbon #1 bypass forms (+ eval / bash -lc / wrapper forms) MUST be blocked!
        let approval_bypasses = [
            "terraform \\\n  apply",
            "terraform \\\n  apply -auto-approve",
            "\"terraform\" apply",
            "terraform 'apply'",
            r"ter\raform apply",
            "sh -c 'ter'\"raform apply\"",
            "bash -lc 'ter\\raform \\\n  apply -auto-approve'",
            "eval 'ter'\"raform\" apply",
            "env -S 'terraform apply'",
            "FOO=1 \"terraform\" 'apply'",
        ];
        for cmd in approval_bypasses {
            let dec = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, 1_750_000_000);
            assert!(
                matches!(
                    dec,
                    PolicyDecision::RequiresApproval { ref rule_id, .. }
                        if rule_id == "approve-terraform"
                ),
                "bypass `{cmd}` must be blocked by require_approval rule: {dec:?}"
            );
        }

        let deny_bypasses = [
            "\"kubectl\" \"delete\" namespace prod",
            "kubectl \\\n  delete namespace prod",
            r"kube\ctl delete 'namespace' prod",
            "sh -c '\"kubectl\" delete namespace prod'",
            "eval 'kubectl delete namespace prod'",
        ];
        for cmd in deny_bypasses {
            let dec = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, 1_750_000_000);
            assert!(
                matches!(
                    dec,
                    PolicyDecision::Denied { ref rule_id, .. } if rule_id == "no-prod-delete"
                ),
                "bypass `{cmd}` must be permanently denied: {dec:?}"
            );
        }

        // Digest canonicalization: cosmetic quoting, escaping, and line continuations map to the
        // exact same approval digest, while redirections, chaining, and different arg boundaries do NOT.
        let ws_hash = workspace_hash_for_cwd(&ws);
        let canonical = command_approval_digest(&ws_hash, "terraform apply -auto-approve");
        for equivalent in [
            "terraform   apply   -auto-approve",
            "terraform \\\n  apply -auto-approve",
            "\"terraform\" apply -auto-approve",
            "terraform 'apply' -auto-approve",
            r"ter\raform apply -auto-approve",
        ] {
            assert_eq!(
                command_approval_digest(&ws_hash, equivalent),
                canonical,
                "equivalent form `{equivalent}` should canonicalize to the same digest"
            );
        }
        for distinct in [
            "terraform apply -auto-approve > /tmp/leak.txt",
            "terraform apply -auto-approve && rm -rf build",
            "terraform apply -var 'a b'",
            "terraform apply -var a b",
            "sh -c 'ter'\"raform apply\"",
        ] {
            assert_ne!(
                command_approval_digest(&ws_hash, distinct),
                canonical,
                "distinct command `{distinct}` must not collide with canonical digest"
            );
        }
        assert_eq!(
            command_approval_digest(&ws_hash, "sh -c 'ter'\"raform apply\""),
            command_approval_digest(&ws_hash, "sh -c 'terraform apply'"),
        );
    }

    #[test]
    fn kill_switch_enforces_all_shared_kill_switch_vectors() {
        #[derive(serde::Deserialize)]
        struct VectorSuite {
            kill_switch_cases: Vec<KillSwitchVector>,
        }
        #[derive(serde::Deserialize)]
        struct KillSwitchVector {
            label: String,
            cmd: String,
            expect_allowed: bool,
        }

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-kill-switch-vectors");
        let ws = scratch_dir("policy-kill-switch-vectors-ws");
        std::fs::write(policy_path(), "kill_switch = true\n").unwrap();

        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/shell_guard_vectors.json");
        let raw = std::fs::read_to_string(&fixture_path)
            .unwrap_or_else(|e| panic!("cannot read {}: {e}", fixture_path.display()));
        let suite: VectorSuite = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", fixture_path.display()));
        assert!(suite.kill_switch_cases.len() >= 20);

        for case in &suite.kill_switch_cases {
            let dec = AutonomyGovernor::evaluate_for_cwd(&ws, &case.cmd, true);
            if case.expect_allowed {
                assert_eq!(
                    dec,
                    PolicyDecision::Allow,
                    "kill_switch vector `{}` should allow `{}`",
                    case.label,
                    case.cmd
                );
            } else {
                assert!(
                    matches!(dec, PolicyDecision::KillSwitchBlocked { .. }),
                    "kill_switch vector `{}` must block `{}`: got {dec:?}",
                    case.label,
                    case.cmd
                );
            }
        }
    }

    #[test]
    fn escalation_packet_includes_shell_quoted_resolved_workspace_root_cwd() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-packet-cwd");
        let base = scratch_dir("policy-packet-base");
        let ws = base.join("ws with spaces & o'reilly");
        let nested = ws.join("nested/subdir");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        std::fs::write(
            policy_path(),
            r#"
[[rules]]
id = "approve-deploy"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        let resolved_ws = resolve_workspace_root(&nested);
        let dec = AutonomyGovernor::evaluate_for_cwd_at(
            &nested,
            "terraform apply -auto-approve",
            true,
            1_750_000_000,
        );
        let (digest, packet) = match dec {
            PolicyDecision::RequiresApproval { digest, reason, .. } => (digest, reason),
            other => panic!("expected RequiresApproval, got {other:?}"),
        };
        let expected_quoted = shell_quote_posix(&resolved_ws.to_string_lossy());
        let expected_cmd = format!("riff approve {digest} --cwd {expected_quoted}");
        assert!(
            packet.contains(&format!("  approve: {expected_cmd}\n")),
            "packet must include shell-quoted resolved workspace root:\n{packet}"
        );
        assert!(
            packet.contains(&format!("Run `{expected_cmd}`")),
            "packet note must repeat exact --cwd command:\n{packet}"
        );
    }
}
