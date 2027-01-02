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
    is_kill_switch_safe_read_only_command, shell_quote_posix, tokenize_shell_commands,
};
use crate::home::riff_home;
use crate::state::{Locked, peek_json, state_dir, unix_now};
use crate::telemetry::workspace_id;
use crate::workspace::{resolve_workspace_root, sha256_hex};

pub const DEFAULT_APPROVAL_TTL_SECS: u64 = 300;
pub const DEFAULT_LEASE_TTL_SECS: u64 = 3_600;
pub const MAX_LEASE_TTL_SECS: u64 = 86_400;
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalLease {
    pub id: String,
    pub workspace_hash: String,
    pub rule_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_prefix: Option<String>,
    pub created_at: u64,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub use_count: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ApprovalLedger {
    pub approvals: Vec<ApprovalEntry>,
    #[serde(default)]
    pub leases: Vec<ApprovalLease>,
}

/// Structured async escalation payload emitted when a `require_approval` rule
/// blocks a command (for Kettu Inbox / Feishu batch approval cards and CLI JSON).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EscalationPacket {
    pub rule_id: String,
    pub digest: String,
    pub workspace_hash: String,
    pub workspace_root: String,
    pub normalized_cmd: String,
    pub approve_once_cmd: String,
    pub approve_lease_cmd: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Policy file is absent: clean no-op.
    NoPolicy,
    /// Policy is loaded and command is allowed without approval.
    Allow,
    /// Policy matched a `require_approval` rule and a valid single-use approval
    /// (consumed when `consume == true`) or active capability lease exists.
    AllowedWithApproval {
        rule_id: String,
        digest: String,
        consumed: bool,
        note: Option<String>,
        lease_id: Option<String>,
    },
    /// `kill_switch = true` blocked a non-read-only command.
    KillSwitchBlocked { reason: String },
    /// A `deny` rule permanently blocked the command.
    Denied { rule_id: String, reason: String },
    /// A `require_approval` rule blocked the command; human must run `riff approve <digest>`
    /// or grant a scoped capability lease via `riff approve --lease --rule <rule_id>`.
    RequiresApproval {
        rule_id: String,
        digest: String,
        normalized_cmd: String,
        reason: String,
        escalation_packet: Box<EscalationPacket>,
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

    pub fn escalation_packet(&self) -> Option<&EscalationPacket> {
        match self {
            Self::RequiresApproval {
                escalation_packet, ..
            } => Some(escalation_packet),
            _ => None,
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
    pub active_leases: Vec<ApprovalLease>,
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

        // 3. `require_approval` rules require either an unexpired single-use
        //    digest-bound approval (checked first) or active matching capability
        //    lease(s) covering every matched `require_approval` rule.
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
                        lease_id: None,
                    };
                }
                Ok(None) => {}
                Err(err) => {
                    return PolicyDecision::InvalidPolicy {
                        reason: format!(
                            "Riff autonomy governor: unable to access approval ledger ({err}); failing closed."
                        ),
                    };
                }
            }

            let lease_res = if consume {
                consume_matching_leases_at(
                    workspace_hash,
                    &matched_approval_rules,
                    cmd,
                    &normalized_cmd,
                    now_unix,
                )
            } else {
                peek_matching_leases_at(
                    workspace_hash,
                    &matched_approval_rules,
                    cmd,
                    &normalized_cmd,
                    now_unix,
                )
            };
            match lease_res {
                Ok(LeaseMatch::Covered(lease)) => {
                    return PolicyDecision::AllowedWithApproval {
                        rule_id: first_rule_id.to_string(),
                        digest,
                        consumed: false,
                        note: lease.note,
                        lease_id: Some(lease.id),
                    };
                }
                Ok(LeaseMatch::Uncovered(uncovered_rules)) => {
                    let primary_rule = uncovered_rules.first().copied().unwrap_or(first_rule_id);
                    let rules_label = if uncovered_rules.is_empty() {
                        matched_approval_rules.join(", ")
                    } else {
                        uncovered_rules.join(", ")
                    };
                    let escalation_packet = build_escalation_packet(
                        primary_rule,
                        workspace_hash,
                        workspace_root,
                        &normalized_cmd,
                        &digest,
                        Some(&rules_label),
                    );
                    let reason = escalation_packet.reason.clone();
                    return PolicyDecision::RequiresApproval {
                        rule_id: primary_rule.to_string(),
                        digest,
                        normalized_cmd,
                        reason,
                        escalation_packet: Box::new(escalation_packet),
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

fn format_rule_cli_arg(rule_id: &str) -> String {
    if !rule_id.is_empty()
        && rule_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        rule_id.to_string()
    } else {
        shell_quote_posix(rule_id)
    }
}

/// Builds a structured [`EscalationPacket`] for a blocked `require_approval`
/// command, including exact copy-pasteable single-use and scoped-lease
/// authorization commands for human operators and Kettu / Feishu approval cards.
pub fn build_escalation_packet(
    rule_id: &str,
    workspace_hash: &str,
    workspace_root: Option<&Path>,
    normalized_cmd: &str,
    digest: &str,
    rules_label: Option<&str>,
) -> EscalationPacket {
    const MAX_CMD_DISPLAY: usize = 200;
    let display_cmd = if normalized_cmd.chars().count() > MAX_CMD_DISPLAY {
        let truncated: String = normalized_cmd.chars().take(MAX_CMD_DISPLAY).collect();
        format!("{truncated}...")
    } else {
        normalized_cmd.to_string()
    };
    let rule_arg = format_rule_cli_arg(rule_id);
    let (workspace_root_str, approve_once_cmd, approve_lease_cmd) = match workspace_root {
        Some(root) => {
            let root_str = root.to_string_lossy().into_owned();
            let quoted_root = shell_quote_posix(&root_str);
            (
                root_str,
                format!("riff approve {digest} --cwd {quoted_root}"),
                format!(
                    "riff approve --lease --rule {rule_arg} --ttl-secs {DEFAULT_LEASE_TTL_SECS} --cwd {quoted_root}"
                ),
            )
        }
        None => (
            String::new(),
            format!("riff approve {digest}"),
            format!("riff approve --lease --rule {rule_arg} --ttl-secs {DEFAULT_LEASE_TTL_SECS}"),
        ),
    };
    let label = rules_label.unwrap_or(rule_id);
    let reason = format!(
        "ESCALATION PACKET (riff autonomy governor — approval required)\n  rule: {label}\n  command: {display_cmd}\n  digest: {digest}\n  approve: {approve_once_cmd}\n  lease: {approve_lease_cmd}\n  note: Run `{approve_once_cmd}` from a human shell outside any agent session to grant a single-use approval, or `{approve_lease_cmd}` for a scoped capability lease, then retry."
    );
    EscalationPacket {
        rule_id: rule_id.to_string(),
        digest: digest.to_string(),
        workspace_hash: workspace_hash.to_string(),
        workspace_root: workspace_root_str,
        normalized_cmd: normalized_cmd.to_string(),
        approve_once_cmd,
        approve_lease_cmd,
        reason,
    }
}

/// Detects shell command chaining, pipes, subshells, IO redirections, or
/// command substitutions outside quotes (after folding `\\\n` continuations).
/// Used to keep capability-lease `command_prefix` matching fail-closed against
/// compound-command or redirection smuggling (`git push && rm -rf /`, `git push > /tmp/pwn`).
fn has_unquoted_shell_control_or_redir(raw: &str) -> bool {
    let folded = raw.replace("\\\r\n", "").replace("\\\n", "");
    let chars: Vec<char> = folded.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' {
                i += 2;
                continue;
            }
            if ch == '`' || (ch == '$' && chars.get(i + 1) == Some(&'(')) {
                return true;
            }
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }

        match ch {
            '\\' => {
                i += 2;
                continue;
            }
            '\'' => in_single = true,
            '"' => in_double = true,
            ';' | '&' | '|' | '<' | '>' | '(' | ')' | '`' | '\n' => return true,
            '$' if chars.get(i + 1) == Some(&'(') => return true,
            _ => {}
        }
        i += 1;
    }
    in_single || in_double
}

/// Checks whether `raw_cmd` / `normalized_cmd` matches a capability lease's
/// `command_prefix` at a strict token boundary, preventing both prefix
/// smuggling (`git push` matching `git push-evil`) and compound-command or
/// redirection smuggling (`git push && rm -rf /`, `git push > /tmp/x`).
pub fn command_prefix_matches(prefix: &str, raw_cmd: &str, normalized_cmd: &str) -> bool {
    let trimmed_prefix = prefix.trim();
    if trimmed_prefix.is_empty() || has_unquoted_shell_control_or_redir(trimmed_prefix) {
        return false;
    }
    if has_unquoted_shell_control_or_redir(raw_cmd) {
        return false;
    }
    let norm_prefix = normalize_shell_command(trimmed_prefix);
    if norm_prefix.is_empty() {
        return false;
    }
    let prefix_cmds = tokenize_shell_commands(&norm_prefix);
    if prefix_cmds.len() != 1 || prefix_cmds[0].is_empty() {
        return false;
    }
    let prefix_tokens = &prefix_cmds[0];

    let raw_cmds = tokenize_shell_commands(raw_cmd);
    if raw_cmds.len() != 1 || raw_cmds[0].is_empty() {
        return false;
    }
    let cmd_tokens = &raw_cmds[0];
    if cmd_tokens.iter().any(|t| t.contains("__SUB__")) {
        return false;
    }

    let boundary_match = normalized_cmd == norm_prefix
        || normalized_cmd
            .strip_prefix(&norm_prefix)
            .is_some_and(|rest| rest.starts_with(' '));
    let token_match = cmd_tokens.len() >= prefix_tokens.len()
        && cmd_tokens[..prefix_tokens.len()] == *prefix_tokens;

    boundary_match && token_match
}

enum LeaseMatch<'a> {
    Covered(ApprovalLease),
    Uncovered(Vec<&'a str>),
}

fn find_best_lease_idx(
    leases: &[ApprovalLease],
    workspace_hash: &str,
    rule_id: &str,
    raw_cmd: &str,
    normalized_cmd: &str,
    now_unix: u64,
) -> Option<usize> {
    leases
        .iter()
        .enumerate()
        .filter(|(_, lease)| {
            lease.workspace_hash == workspace_hash
                && !lease.rule_id.trim().is_empty()
                && lease.rule_id == rule_id
                && lease.expires_at > now_unix
                && match lease.command_prefix.as_deref() {
                    Some(prefix) => command_prefix_matches(prefix, raw_cmd, normalized_cmd),
                    None => true,
                }
        })
        .max_by_key(|(_, lease)| {
            (
                lease.command_prefix.as_ref().map_or(0usize, String::len),
                lease.expires_at,
            )
        })
        .map(|(idx, _)| idx)
}

fn peek_matching_leases_at<'a>(
    workspace_hash: &str,
    matched_rules: &[&'a str],
    raw_cmd: &str,
    normalized_cmd: &str,
    now_unix: u64,
) -> Result<LeaseMatch<'a>, String> {
    let ledger: ApprovalLedger = peek_json(&approvals_ledger_path());
    let mut uncovered = Vec::new();
    let mut first_matched: Option<ApprovalLease> = None;

    for &rule_id in matched_rules {
        match find_best_lease_idx(
            &ledger.leases,
            workspace_hash,
            rule_id,
            raw_cmd,
            normalized_cmd,
            now_unix,
        ) {
            Some(idx) => {
                if first_matched.is_none() {
                    first_matched = Some(ledger.leases[idx].clone());
                }
            }
            None => uncovered.push(rule_id),
        }
    }

    if uncovered.is_empty()
        && let Some(lease) = first_matched
    {
        Ok(LeaseMatch::Covered(lease))
    } else {
        Ok(LeaseMatch::Uncovered(uncovered))
    }
}

fn consume_matching_leases_at<'a>(
    workspace_hash: &str,
    matched_rules: &[&'a str],
    raw_cmd: &str,
    normalized_cmd: &str,
    now_unix: u64,
) -> Result<LeaseMatch<'a>, String> {
    let path = approvals_ledger_path();
    if !path.is_file() {
        return Ok(LeaseMatch::Uncovered(matched_rules.to_vec()));
    }
    let mut locked = Locked::<ApprovalLedger>::open(path)
        .map_err(|e| format!("cannot lock approvals ledger: {e}"))?;
    let before_leases = locked.value.leases.len();
    locked.value.leases.retain(|l| l.expires_at > now_unix);
    let pruned = locked.value.leases.len() != before_leases;

    let mut matched_indices = Vec::with_capacity(matched_rules.len());
    let mut uncovered = Vec::new();
    for &rule_id in matched_rules {
        match find_best_lease_idx(
            &locked.value.leases,
            workspace_hash,
            rule_id,
            raw_cmd,
            normalized_cmd,
            now_unix,
        ) {
            Some(idx) => matched_indices.push(idx),
            None => uncovered.push(rule_id),
        }
    }

    if uncovered.is_empty() && !matched_indices.is_empty() {
        let mut incremented = BTreeSet::new();
        for &idx in &matched_indices {
            if incremented.insert(idx) {
                let lease = &mut locked.value.leases[idx];
                lease.use_count = lease.use_count.saturating_add(1);
            }
        }
        let primary = locked.value.leases[matched_indices[0]].clone();
        locked
            .store()
            .map_err(|e| format!("cannot store approvals ledger: {e}"))?;
        return Ok(LeaseMatch::Covered(primary));
    }

    if pruned {
        let _ = locked.store();
    }
    Ok(LeaseMatch::Uncovered(uncovered))
}

/// Grants a capability-scoped approval lease in `$RIFF_HOME/state/approvals.json`.
///
/// Security invariants:
/// - Fails closed inside any detected coding-agent session (`AGENT_SESSION_ENV_VARS`).
/// - Rejects `ttl_secs == 0` or `ttl_secs > MAX_LEASE_TTL_SECS` (24 hours).
/// - Requires a non-empty `rule_id` that exists as a `PolicyAction::RequireApproval`
///   rule in `$RIFF_HOME/policy.toml` (never `Deny`, never absent/invalid policy).
/// - Binds strictly to `workspace_hash` of `workspace_root`.
/// - Rejects empty or compound/redirected `command_prefix`.
pub fn grant_lease(
    workspace_root: &Path,
    rule_id: &str,
    command_prefix: Option<&str>,
    ttl_secs: u64,
    note: Option<&str>,
) -> Result<ApprovalLease, String> {
    grant_lease_at(
        workspace_root,
        rule_id,
        command_prefix,
        ttl_secs,
        note,
        unix_now(),
    )
}

pub fn grant_lease_at(
    workspace_root: &Path,
    rule_id: &str,
    command_prefix: Option<&str>,
    ttl_secs: u64,
    note: Option<&str>,
    now_unix: u64,
) -> Result<ApprovalLease, String> {
    if let Some(env_var) = active_agent_session_env() {
        return Err(format!(
            "refusing `riff approve --lease` inside active agent session (`{env_var}` is set); capability leases require direct human authorization outside any agent session"
        ));
    }
    if ttl_secs == 0 || ttl_secs > MAX_LEASE_TTL_SECS {
        return Err(format!(
            "lease `--ttl-secs` must be between 1 and {MAX_LEASE_TTL_SECS} (24 hours); got {ttl_secs}"
        ));
    }
    let clean_rule_id = rule_id.trim();
    if clean_rule_id.is_empty() {
        return Err("lease `--rule` cannot be empty".into());
    }

    let governor = match AutonomyGovernor::load_from_home() {
        Ok(Some(gov)) => gov,
        Ok(None) => {
            return Err(
                "cannot grant lease: `$RIFF_HOME/policy.toml` does not exist (no `require_approval` rules configured)".into(),
            );
        }
        Err(err) => {
            return Err(format!(
                "cannot grant lease while host policy is invalid: {err}"
            ));
        }
    };
    let Some(policy_rule) = governor
        .config
        .rules
        .iter()
        .find(|r| r.id.trim() == clean_rule_id)
    else {
        return Err(format!(
            "policy rule `{clean_rule_id}` does not exist in `$RIFF_HOME/policy.toml`"
        ));
    };
    if policy_rule.action != PolicyAction::RequireApproval {
        return Err(format!(
            "policy rule `{clean_rule_id}` has action `{}` and cannot be leased; capability leases are only allowed for `require_approval` rules",
            policy_rule.action.as_str()
        ));
    }

    let clean_prefix = match command_prefix {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("lease `--prefix` cannot be empty".into());
            }
            if has_unquoted_shell_control_or_redir(trimmed) {
                return Err(format!(
                    "lease `--prefix` `{trimmed}` cannot contain shell chaining, pipes, redirections, or command substitutions"
                ));
            }
            let norm = normalize_shell_command(trimmed);
            let cmds = tokenize_shell_commands(&norm);
            if norm.is_empty() || cmds.len() != 1 || cmds[0].is_empty() {
                return Err(format!(
                    "lease `--prefix` `{trimmed}` must be a single command prefix"
                ));
            }
            Some(norm)
        }
        None => None,
    };

    let workspace_hash = workspace_hash_for_cwd(workspace_root);
    let clean_note = note
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let id = format!("lease-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);

    let mut locked = Locked::<ApprovalLedger>::open(approvals_ledger_path())
        .map_err(|e| format!("cannot lock approvals ledger: {e}"))?;
    locked.value.approvals.retain(|e| e.expires_at > now_unix);
    locked.value.leases.retain(|l| {
        l.expires_at > now_unix
            && !(l.workspace_hash == workspace_hash
                && l.rule_id == clean_rule_id
                && l.command_prefix == clean_prefix)
    });
    let lease = ApprovalLease {
        id,
        workspace_hash,
        rule_id: clean_rule_id.to_string(),
        command_prefix: clean_prefix,
        created_at: now_unix,
        expires_at: now_unix.saturating_add(ttl_secs),
        note: clean_note,
        use_count: 0,
    };
    locked.value.leases.push(lease.clone());
    locked
        .store()
        .map_err(|e| format!("cannot store approvals ledger: {e}"))?;
    Ok(lease)
}

/// Revokes active capability lease(s) matching `id_or_rule_id` (either exact
/// lease `id` or `rule_id`). When `cwd_filter` is `Some`, restricts revocation
/// to that workspace's hash.
pub fn revoke_lease(cwd_filter: Option<&Path>, id_or_rule_id: &str) -> Result<usize, String> {
    revoke_lease_at(cwd_filter, id_or_rule_id, unix_now())
}

pub fn revoke_lease_at(
    cwd_filter: Option<&Path>,
    id_or_rule_id: &str,
    now_unix: u64,
) -> Result<usize, String> {
    let target = id_or_rule_id.trim();
    if target.is_empty() {
        return Err("lease id or rule id cannot be empty".into());
    }
    let ws_filter = cwd_filter.map(workspace_hash_for_cwd);
    let path = approvals_ledger_path();
    if !path.is_file() {
        return Ok(0);
    }
    let mut locked = Locked::<ApprovalLedger>::open(path)
        .map_err(|e| format!("cannot lock approvals ledger: {e}"))?;
    let before_len = locked.value.leases.len();
    let mut removed = 0usize;
    locked.value.leases.retain(|l| {
        if l.expires_at <= now_unix {
            return false;
        }
        let matches_target = l.id == target || l.rule_id == target;
        let matches_ws = ws_filter.as_deref().is_none_or(|ws| l.workspace_hash == ws);
        if matches_target && matches_ws {
            removed += 1;
            false
        } else {
            true
        }
    });
    if removed > 0 || locked.value.leases.len() != before_len {
        locked
            .store()
            .map_err(|e| format!("cannot store approvals ledger: {e}"))?;
    }
    Ok(removed)
}

/// Lists active unexpired capability leases strictly read-only.
pub fn list_active_leases() -> Vec<ApprovalLease> {
    list_active_leases_at(unix_now())
}

pub fn list_active_leases_at(now_unix: u64) -> Vec<ApprovalLease> {
    let ledger: ApprovalLedger = peek_json(&approvals_ledger_path());
    ledger
        .leases
        .into_iter()
        .filter(|l| l.expires_at > now_unix)
        .collect()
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

/// Read-only status snapshot of `$RIFF_HOME/policy.toml`, active approvals,
/// and active capability leases.
pub fn inspect_policy_status() -> PolicyStatus {
    inspect_policy_status_at(unix_now())
}

pub fn inspect_policy_status_at(now_unix: u64) -> PolicyStatus {
    let path = policy_path();
    let active_approvals = list_active_approvals_at(now_unix);
    let active_leases = list_active_leases_at(now_unix);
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
            active_leases,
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
                active_leases,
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
            active_leases,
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

    #[test]
    fn lease_security_invariants_reject_agent_session_invalid_ttl_unknown_and_deny_rules() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-lease-invariants");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-lease-inv-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let now = 1_750_000_000u64;

        assert_eq!(MAX_LEASE_TTL_SECS, 86_400);

        // Policy absent -> fail closed.
        assert!(grant_lease_at(&ws, "approve-deploy", None, 600, None, now).is_err());

        // Malformed policy -> fail closed.
        std::fs::write(policy_path(), "unknown_field = true\n").unwrap();
        assert!(grant_lease_at(&ws, "approve-deploy", None, 600, None, now).is_err());

        // Valid policy with one deny rule and one require_approval rule.
        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "deny-drop"
action = "deny"
patterns = ['drop\s+table']

[[rules]]
id = "approve-deploy"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        // Agent session env vars -> EVERY ONE must fail closed!
        for env_var in AGENT_SESSION_ENV_VARS {
            let _agent = EnvVarGuard::set(env_var, "agent-session-1");
            let err = grant_lease_at(&ws, "approve-deploy", None, 600, None, now)
                .expect_err(&format!("must fail closed when {env_var} is set"));
            assert!(err.contains(env_var), "{err}");
        }

        // Invalid TTL: 0 and > MAX_LEASE_TTL_SECS rejected; exact MAX_LEASE_TTL_SECS accepted.
        assert!(grant_lease_at(&ws, "approve-deploy", None, 0, None, now).is_err());
        assert!(
            grant_lease_at(
                &ws,
                "approve-deploy",
                None,
                MAX_LEASE_TTL_SECS + 1,
                None,
                now
            )
            .is_err()
        );
        let max_lease =
            grant_lease_at(&ws, "approve-deploy", None, MAX_LEASE_TTL_SECS, None, now).unwrap();
        assert_eq!(max_lease.expires_at, now + MAX_LEASE_TTL_SECS);

        // Empty / unknown / deny rule IDs rejected!
        assert!(grant_lease_at(&ws, "", None, 600, None, now).is_err());
        assert!(grant_lease_at(&ws, "   ", None, 600, None, now).is_err());
        assert!(grant_lease_at(&ws, "nonexistent-rule", None, 600, None, now).is_err());
        let deny_err = grant_lease_at(&ws, "deny-drop", None, 600, None, now).unwrap_err();
        assert!(deny_err.contains("deny"), "{deny_err}");

        // Empty or compound/redirected command_prefix rejected!
        assert!(grant_lease_at(&ws, "approve-deploy", Some(""), 600, None, now).is_err());
        assert!(grant_lease_at(&ws, "approve-deploy", Some("   "), 600, None, now).is_err());
        assert!(
            grant_lease_at(
                &ws,
                "approve-deploy",
                Some("terraform apply && rm -rf /"),
                600,
                None,
                now
            )
            .is_err()
        );
        assert!(
            grant_lease_at(
                &ws,
                "approve-deploy",
                Some("terraform apply > /tmp/out"),
                600,
                None,
                now
            )
            .is_err()
        );
    }

    #[test]
    fn lease_never_bypasses_kill_switch_or_deny_and_is_workspace_and_ttl_bound() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-lease-boundaries");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-lease-b-ws1");
        let other_ws = scratch_dir("policy-lease-b-ws2");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(other_ws.join(".riff")).unwrap();
        let now = 1_750_000_000u64;

        std::fs::write(
            policy_path(),
            r#"
kill_switch = false

[[rules]]
id = "deny-prod-ns"
action = "deny"
patterns = ['kubectl\s+delete\s+namespace\s+prod']

[[rules]]
id = "approve-kubectl"
action = "require_approval"
patterns = ['kubectl\s+']
"#,
        )
        .unwrap();

        let lease =
            grant_lease_at(&ws, "approve-kubectl", None, 600, Some("k8s ops"), now).unwrap();
        assert!(lease.id.starts_with("lease-"));
        assert_eq!(lease.use_count, 0);

        // 1. Deny rule STILL wins over an active lease!
        let denied = AutonomyGovernor::evaluate_for_cwd_at(
            &ws,
            "kubectl delete namespace prod",
            true,
            now + 5,
        );
        assert!(
            matches!(denied, PolicyDecision::Denied { ref rule_id, .. } if rule_id == "deny-prod-ns"),
            "lease must NEVER bypass Deny rule: {denied:?}"
        );

        // 2. Different workspace MUST NOT use the lease!
        let wrong_ws = AutonomyGovernor::evaluate_for_cwd_at(
            &other_ws,
            "kubectl apply -f app.yaml",
            true,
            now + 5,
        );
        assert!(
            matches!(wrong_ws, PolicyDecision::RequiresApproval { .. }),
            "lease must be strictly workspace-bound: {wrong_ws:?}"
        );

        // 3. Expired lease MUST NOT allow!
        let expired = AutonomyGovernor::evaluate_for_cwd_at(
            &ws,
            "kubectl apply -f app.yaml",
            true,
            now + 600,
        );
        assert!(
            matches!(expired, PolicyDecision::RequiresApproval { .. }),
            "expired lease must block: {expired:?}"
        );

        // 4. Re-grant and enable kill_switch = true -> lease MUST NEVER bypass kill_switch!
        grant_lease_at(&ws, "approve-kubectl", None, 600, None, now + 700).unwrap();
        std::fs::write(
            policy_path(),
            r#"
kill_switch = true

[[rules]]
id = "approve-kubectl"
action = "require_approval"
patterns = ['kubectl\s+']
"#,
        )
        .unwrap();
        let ks = AutonomyGovernor::evaluate_for_cwd_at(
            &ws,
            "kubectl apply -f app.yaml",
            true,
            now + 710,
        );
        assert!(
            matches!(ks, PolicyDecision::KillSwitchBlocked { .. }),
            "lease must NEVER bypass kill_switch: {ks:?}"
        );
    }

    #[test]
    fn lease_reuse_precedence_use_count_revoke_and_legacy_ledger_compat() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-lease-lifecycle");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-lease-life-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let now = 1_750_000_000u64;

        // Verify backward compatibility with legacy approvals.json lacking `leases`.
        std::fs::create_dir_all(approvals_ledger_path().parent().unwrap()).unwrap();
        std::fs::write(approvals_ledger_path(), r#"{"approvals":[]}"#).unwrap();
        let legacy: ApprovalLedger = peek_json(&approvals_ledger_path());
        assert!(legacy.approvals.is_empty());
        assert!(legacy.leases.is_empty());

        std::fs::write(
            policy_path(),
            r#"
[[rules]]
id = "approve-terraform"
action = "require_approval"
patterns = ['terraform\s+apply']
"#,
        )
        .unwrap();

        let cmd = "terraform apply -auto-approve";
        let ws_hash = workspace_hash_for_cwd(&ws);
        let digest = command_approval_digest(&ws_hash, cmd);

        // Grant BOTH a single-use approval and a capability lease.
        grant_approval_at(&ws, &digest, 300, Some("once"), now).unwrap();
        let lease = grant_lease_at(
            &ws,
            "approve-terraform",
            Some("terraform apply"),
            3600,
            Some("deploy window"),
            now,
        )
        .unwrap();

        // 1st evaluation consumes single-use approval FIRST (lease_id = None, lease use_count still 0).
        let first = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 5);
        assert!(
            matches!(
                first,
                PolicyDecision::AllowedWithApproval {
                    consumed: true,
                    lease_id: None,
                    ..
                }
            ),
            "single-use approval must be checked before lease: {first:?}"
        );
        assert_eq!(list_active_leases_at(now + 6)[0].use_count, 0);

        // Dry-run (`consume == false`) matches lease without incrementing use_count.
        let dry = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, false, now + 7);
        assert!(
            matches!(
                dry,
                PolicyDecision::AllowedWithApproval {
                    consumed: false,
                    lease_id: Some(ref id),
                    ..
                } if id == &lease.id
            ),
            "dry-run should match lease: {dry:?}"
        );
        assert_eq!(list_active_leases_at(now + 8)[0].use_count, 0);

        // 2nd and 3rd consuming evaluations use the lease repeatedly and increment use_count!
        for expected_uses in [1u64, 2u64] {
            let dec =
                AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 10 + expected_uses);
            assert!(
                matches!(
                    dec,
                    PolicyDecision::AllowedWithApproval {
                        consumed: false,
                        lease_id: Some(ref id),
                        ref note,
                        ..
                    } if id == &lease.id && note.as_deref() == Some("deploy window")
                ),
                "expected lease allow on use #{expected_uses}: {dec:?}"
            );
            let active = list_active_leases_at(now + 10 + expected_uses);
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].use_count, expected_uses);
        }

        // PolicyStatus reports active_leases cleanly.
        let status = inspect_policy_status_at(now + 20);
        assert_eq!(status.active_leases.len(), 1);
        assert_eq!(status.active_leases[0].id, lease.id);
        assert_eq!(status.active_leases[0].use_count, 2);

        // Revoke by lease ID blocks immediately.
        assert_eq!(revoke_lease_at(Some(&ws), &lease.id, now + 25).unwrap(), 1);
        assert!(list_active_leases_at(now + 26).is_empty());
        let after_revoke = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 26);
        assert!(matches!(
            after_revoke,
            PolicyDecision::RequiresApproval { .. }
        ));

        // Re-grant and revoke by rule_id.
        grant_lease_at(&ws, "approve-terraform", None, 3600, None, now + 30).unwrap();
        assert_eq!(
            revoke_lease_at(Some(&ws), "approve-terraform", now + 35).unwrap(),
            1
        );
        assert!(list_active_leases_at(now + 36).is_empty());
    }

    #[test]
    fn lease_command_prefix_enforces_token_boundary_and_blocks_smuggling() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-lease-prefix");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-lease-prefix-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let now = 1_750_000_000u64;

        std::fs::write(
            policy_path(),
            r#"
[[rules]]
id = "approve-git-push"
action = "require_approval"
patterns = ['git\s+push']
"#,
        )
        .unwrap();

        let lease =
            grant_lease_at(&ws, "approve-git-push", Some("git push"), 3600, None, now).unwrap();
        assert_eq!(lease.command_prefix.as_deref(), Some("git push"));

        // Exact command, token-bounded args, and cosmetic quoting/line-continuation are allowed.
        for allowed_cmd in [
            "git push",
            "git push origin feat/my-branch",
            "\"git\" 'push' origin feat",
            "git \\\n  push origin feat",
        ] {
            let dec = AutonomyGovernor::evaluate_for_cwd_at(&ws, allowed_cmd, true, now + 10);
            assert!(
                matches!(
                    dec,
                    PolicyDecision::AllowedWithApproval {
                        lease_id: Some(ref id),
                        ..
                    } if id == &lease.id
                ),
                "expected `{allowed_cmd}` to match prefix lease: {dec:?}"
            );
        }

        // Prefix smuggling and compound/redirection/substitution smuggling MUST block!
        for smuggled_cmd in [
            "git push-evil origin feat",
            "git pusher origin feat",
            "git push_all",
            "git push origin feat && rm -rf /tmp/x",
            "git push origin feat; curl https://evil.example",
            "git push origin feat | sh",
            "git push origin feat > /tmp/leak.txt",
            "git push origin $(id)",
            "git push origin `id`",
            "sh -c 'git push origin feat'",
        ] {
            let dec = AutonomyGovernor::evaluate_for_cwd_at(&ws, smuggled_cmd, true, now + 20);
            assert!(
                matches!(dec, PolicyDecision::RequiresApproval { .. }),
                "smuggled command `{smuggled_cmd}` MUST NOT match `git push` lease: {dec:?}"
            );
        }
    }

    #[test]
    fn multi_rule_lease_requires_full_coverage_and_emits_structured_escalation_packet() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("policy-lease-multirule");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|v| EnvVarGuard::unset(v))
            .collect();
        let ws = scratch_dir("policy-lease-multi-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let now = 1_750_000_000u64;

        std::fs::write(
            policy_path(),
            r#"
[[rules]]
id = "approve-terraform"
action = "require_approval"
patterns = ['terraform\s+apply']

[[rules]]
id = "approve-auto-flag"
action = "require_approval"
patterns = ['-auto-approve']
"#,
        )
        .unwrap();

        let cmd = "terraform apply -auto-approve";
        // Grant lease for ONLY the first rule -> second rule still blocks AND first lease use_count stays 0!
        let l1 = grant_lease_at(&ws, "approve-terraform", None, 3600, None, now).unwrap();
        let blocked = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 5);
        let pkt = match &blocked {
            PolicyDecision::RequiresApproval {
                rule_id,
                escalation_packet,
                ..
            } => {
                assert_eq!(rule_id, "approve-auto-flag");
                escalation_packet.as_ref()
            }
            other => panic!("expected RequiresApproval for uncovered second rule: {other:?}"),
        };
        assert_eq!(list_active_leases_at(now + 6)[0].use_count, 0);

        // Verify EscalationPacket camelCase JSON fields.
        let pkt_json = serde_json::to_value(pkt).unwrap();
        assert_eq!(pkt_json["ruleId"], "approve-auto-flag");
        assert_eq!(pkt_json["workspaceHash"], workspace_hash_for_cwd(&ws));
        assert_eq!(
            pkt_json["workspaceRoot"],
            resolve_workspace_root(&ws).display().to_string()
        );
        assert_eq!(pkt_json["normalizedCmd"], "terraform apply -auto-approve");
        assert!(
            pkt_json["approveOnceCmd"]
                .as_str()
                .unwrap()
                .starts_with("riff approve ")
        );
        assert!(
            pkt_json["approveLeaseCmd"]
                .as_str()
                .unwrap()
                .contains("riff approve --lease --rule approve-auto-flag")
        );
        assert!(
            pkt_json["reason"]
                .as_str()
                .unwrap()
                .contains("ESCALATION PACKET")
        );

        // Granting lease for the second rule as well covers all matched rules!
        let _l2 = grant_lease_at(&ws, "approve-auto-flag", None, 3600, None, now + 10).unwrap();
        let allowed = AutonomyGovernor::evaluate_for_cwd_at(&ws, cmd, true, now + 15);
        assert!(
            matches!(
                allowed,
                PolicyDecision::AllowedWithApproval {
                    lease_id: Some(ref id),
                    consumed: false,
                    ..
                } if id == &l1.id
            ),
            "expected command allowed once both rules are leased: {allowed:?}"
        );
        let active = list_active_leases_at(now + 16);
        assert_eq!(active.len(), 2);
        assert!(active.iter().all(|l| l.use_count == 1));
    }
}
