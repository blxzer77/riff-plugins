//! CLI entrypoints for `riff verify`, `riff contract`, and `riff insights`,
//! plus structured status helpers shared with `riff mcp`.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use riff_core::workspace::{compute_digest, ensure_no_symlink_components, resolve_workspace_root};

use crate::contract::{
    CONTRACT_REL_PATH, contract_toml_path, evaluate_contract_with_receipt_error, parse_contract,
    starter_contract,
};
use crate::evidence::{EvidenceReceipt, Verdict, VerifiedReceipt, load_verified_latest_receipt};
use crate::gate::{
    GateDecision, GateOptions, GateStage, evaluate_gate_with_options, install_git_pre_commit_hook,
};
use crate::harness::{VERIFY_REL_PATH, detect_starter_manifest, parse_manifest, verify_toml_path};
use crate::insights::{build_insights, render_insights_markdown};
use crate::runner::{RunOptions, VerifyRunError, run_verification};
use crate::trust::{
    check_contract_lock, check_verify_trust, lock_contract_toml, trust_verify_toml,
    unlock_contract_toml,
};

pub const VERIFY_HELP: &str = "\
Usage: riff verify [subcommand] [options]

Subcommands:
  run                Run `.riff/verify.toml` services & probes and record receipt (default)
  status             Show current workspace digest vs latest verification receipt
  gate               Check delivery gate (`--stage stop|pre-commit|ci`)
  init               Generate a starter `.riff/verify.toml` (`--trust`, `--force`)
  trust              Trust the current `.riff/verify.toml` content hash in $RIFF_HOME
  install-git-hook   Install `riff verify gate --stage pre-commit` into `.git/hooks/pre-commit`

Options:
  --probe <id>       Run only one named probe (does not overwrite `latest.json`)
  --stage <stage>    Gate stage: `stop` (default), `pre-commit`, or `ci`
  --require-harness     Require `.riff/verify.toml` in `gate` even outside `--stage ci`
  --skip-staging-check  Skip Git index staging checks in `--stage pre-commit` (for PreToolUse hooks)
  --cwd <dir>        Target workspace directory (defaults to current working directory)
  --session <id>     Explicit session identifier
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

pub const CONTRACT_HELP: &str = "\
Usage: riff contract <subcommand> [options]

Subcommands:
  init               Generate `.riff/contract.toml` (`--goal <text>`, `--lock`, `--force`)
  check              Verify file-scope boundaries, anti-weakening rules, and criteria proofs
  lock               Lock `.riff/contract.toml` content hash in $RIFF_HOME against agent tampering
  unlock             Clear the contract hash lock in $RIFF_HOME

Options:
  --goal <text>      Goal statement for `riff contract init`
  --cwd <dir>        Target workspace directory
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

pub const INSIGHTS_HELP: &str = "\
Usage: riff insights [options]

Options:
  --workspace        Filter telemetry to the current workspace only
  --cwd <dir>        Target workspace directory (used with `--workspace`)
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyStatusPayload {
    pub workspace_root: String,
    pub workspace_digest: String,
    pub changed_paths: Vec<String>,
    pub harness_present: bool,
    pub harness_trusted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_trust_error: Option<String>,
    pub contract_present: bool,
    pub receipt_fresh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_receipt: Option<EvidenceReceipt>,
}

pub fn build_verify_status(cwd: &Path) -> Result<VerifyStatusPayload, String> {
    let root = resolve_workspace_root(cwd);
    let snap = compute_digest(&root)?;
    let vpath = verify_toml_path(&root);
    let harness_bytes = std::fs::read(&vpath).ok();
    let (harness_present, harness_trusted, harness_trust_error, expected_harness_sha) =
        match harness_bytes {
            None => (false, false, None, None),
            Some(bytes) => match check_verify_trust(&root, &bytes) {
                Ok(sha) => (true, true, None, Some(sha)),
                Err(e) => (true, false, Some(e.to_string()), None),
            },
        };
    let contract_present =
        contract_toml_path(&root).is_file() || check_contract_lock(&root, None).is_err();
    let (latest, receipt_error) = match load_verified_latest_receipt(&root) {
        VerifiedReceipt::Valid(r) => (Some(*r), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(err) => (None, Some(err)),
    };
    let receipt_fresh = latest.as_ref().is_some_and(|r| {
        r.workspace_digest == snap.digest
            && r.verdict == Verdict::Pass
            && expected_harness_sha
                .as_deref()
                .is_none_or(|sha| r.harness_sha256 == sha)
    });

    Ok(VerifyStatusPayload {
        workspace_root: root.display().to_string(),
        workspace_digest: snap.digest,
        changed_paths: snap.changed_paths,
        harness_present,
        harness_trusted,
        harness_trust_error,
        contract_present,
        receipt_fresh,
        receipt_error,
        latest_receipt: latest,
    })
}

pub fn run_verify_cli(args: Vec<String>) -> i32 {
    let _ = load_optional_config();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{VERIFY_HELP}");
        return 0;
    }

    let (sub, rest): (&str, &[String]) = match args.first().map(String::as_str) {
        None => ("run", &[]),
        Some(s) if s.starts_with('-') => ("run", &args),
        Some(s) => (s, &args[1..]),
    };

    let mut flags = CommonFlags::default();
    if let Err(msg) = flags.parse(rest) {
        eprintln!("riff verify: {msg}");
        return 2;
    }
    let cwd = flags.cwd_or_current();

    match sub {
        "run" => cmd_verify_run(&cwd, &flags),
        "status" => cmd_verify_status(&cwd, flags.json),
        "gate" => cmd_verify_gate(&cwd, &flags),
        "init" => cmd_verify_init(&cwd, &flags),
        "trust" => cmd_verify_trust(&cwd, flags.json),
        "install-git-hook" => cmd_install_git_hook(&cwd, flags.force),
        other => {
            eprintln!("riff verify: unknown subcommand `{other}`\n\n{VERIFY_HELP}");
            2
        }
    }
}

pub fn run_contract_cli(args: Vec<String>) -> i32 {
    let _ = load_optional_config();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{CONTRACT_HELP}");
        return 0;
    }

    let sub = args[0].as_str();
    let mut flags = CommonFlags::default();
    if let Err(msg) = flags.parse(&args[1..]) {
        eprintln!("riff contract: {msg}");
        return 2;
    }
    let cwd = flags.cwd_or_current();
    let root = resolve_workspace_root(&cwd);

    match sub {
        "init" => {
            let path = match ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH)) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("riff contract init: {e}");
                    return 1;
                }
            };
            if std::fs::symlink_metadata(&path).is_ok() && !flags.force {
                eprintln!(
                    "riff contract init: {} already exists (pass `--force` to overwrite)",
                    path.display()
                );
                return 1;
            }
            if let Some(parent) = path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                eprintln!("riff contract init: {e}");
                return 1;
            }
            let goal = flags
                .goal
                .as_deref()
                .unwrap_or("Deliver end-to-end verified behavior matching acceptance criteria");
            let content = starter_contract(goal);
            if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                eprintln!("riff contract init: cannot write {}: {e}", path.display());
                return 1;
            }
            if flags.lock {
                match lock_contract_toml(&root, content.as_bytes()) {
                    Ok(sha) => println!("wrote and locked {} (sha256={sha})", path.display()),
                    Err(e) => {
                        eprintln!("riff contract init: wrote file, failed to lock: {e}");
                        return 1;
                    }
                }
            } else {
                println!(
                    "wrote {} (run `riff contract lock` once criteria are finalized)",
                    path.display()
                );
            }
            0
        }
        "lock" => {
            let path = contract_toml_path(&root);
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("riff contract lock: cannot read {}: {e}", path.display());
                    return 1;
                }
            };
            let text = match String::from_utf8(bytes.clone()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("riff contract lock: invalid UTF-8: {e}");
                    return 1;
                }
            };
            if let Err(e) = parse_contract(&text) {
                eprintln!("riff contract lock: {e}");
                return 2;
            }
            match lock_contract_toml(&root, &bytes) {
                Ok(sha) => {
                    println!("locked {} (sha256={sha})", path.display());
                    0
                }
                Err(e) => {
                    eprintln!("riff contract lock: {e}");
                    1
                }
            }
        }
        "unlock" => match unlock_contract_toml(&root) {
            Ok(()) => {
                println!("unlocked contract for {}", root.display());
                0
            }
            Err(e) => {
                eprintln!("riff contract unlock: {e}");
                1
            }
        },
        "check" => {
            let snap = match compute_digest(&root) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("riff contract check: {e}");
                    return 1;
                }
            };
            let verified = load_verified_latest_receipt(&root);
            let (receipt_opt, receipt_err) = match &verified {
                VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
                VerifiedReceipt::Missing => (None, None),
                VerifiedReceipt::Tampered(e) => (None, Some(e.as_str())),
            };
            let report =
                evaluate_contract_with_receipt_error(&snap, receipt_opt, receipt_err, true);
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else if !report.present {
                println!("contract: none (`.riff/contract.toml` not present)");
            } else if report.passed {
                println!("contract: PASS");
            } else {
                println!("contract: FAIL");
                for v in &report.violations {
                    println!("  - {v}");
                }
            }
            if report.passed { 0 } else { 1 }
        }
        other => {
            eprintln!("riff contract: unknown subcommand `{other}`\n\n{CONTRACT_HELP}");
            2
        }
    }
}

pub fn run_insights_cli(args: Vec<String>) -> i32 {
    let _ = load_optional_config();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{INSIGHTS_HELP}");
        return 0;
    }
    let mut flags = CommonFlags::default();
    if let Err(msg) = flags.parse(&args) {
        eprintln!("riff insights: {msg}");
        return 2;
    }
    let cwd = flags.cwd_or_current();
    let filter_cwd = if flags.workspace_only {
        Some(cwd.as_path())
    } else {
        None
    };
    let report = build_insights(filter_cwd);
    if flags.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        print!("{}", render_insights_markdown(&report));
    }
    0
}

fn cmd_verify_run(cwd: &Path, flags: &CommonFlags) -> i32 {
    let opts = RunOptions {
        probe_filter: flags.probe.clone(),
        session_override: flags.session.clone(),
        force_full: false,
    };
    match run_verification(cwd, &opts) {
        Ok(receipt) => {
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&receipt).unwrap());
            } else {
                print!("{}", render_receipt_markdown(&receipt));
            }
            match receipt.verdict {
                Verdict::Pass => 0,
                Verdict::Fail => 1,
                Verdict::Blocked => 5,
            }
        }
        Err(err) => {
            let code = match err {
                VerifyRunError::MissingHarness(_) => 3,
                VerifyRunError::Trust(_) => 4,
                VerifyRunError::InvalidManifest(_) => 2,
                VerifyRunError::Io(_) => 1,
            };
            if flags.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": err.to_string(),
                        "exitCode": code,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff verify: {err}");
            }
            code
        }
    }
}

fn cmd_verify_status(cwd: &Path, as_json: bool) -> i32 {
    match build_verify_status(cwd) {
        Ok(st) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&st).unwrap());
            } else {
                println!("Workspace: {}", st.workspace_root);
                println!("Digest:    {}", st.workspace_digest);
                println!(
                    "Harness:   {}",
                    if !st.harness_present {
                        "missing (`.riff/verify.toml`)"
                    } else if st.harness_trusted {
                        "present & trusted"
                    } else {
                        "present (UNTRUSTED — run `riff verify trust`)"
                    }
                );
                match &st.latest_receipt {
                    None => println!("Evidence:  none (run `riff verify`)"),
                    Some(rec) => println!(
                        "Evidence:  {} ({}, run {})",
                        rec.verdict.as_str(),
                        if st.receipt_fresh { "FRESH" } else { "STALE" },
                        rec.run_id
                    ),
                }
            }
            if st.receipt_fresh || !st.harness_present {
                0
            } else {
                1
            }
        }
        Err(e) => {
            eprintln!("riff verify status: {e}");
            1
        }
    }
}

fn cmd_verify_gate(cwd: &Path, flags: &CommonFlags) -> i32 {
    let stage = match flags.stage.as_deref() {
        Some(raw) => match GateStage::parse(raw) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("riff verify gate: {e}");
                return 2;
            }
        },
        None => GateStage::Stop,
    };

    let decision = evaluate_gate_with_options(
        cwd,
        stage,
        flags.session.as_deref(),
        GateOptions {
            require_harness: flags.require_harness,
            check_staging: !flags.skip_staging_check,
            session_mutated: None,
        },
    );

    if flags.json {
        println!("{}", serde_json::to_string_pretty(&decision).unwrap());
    } else {
        match &decision {
            GateDecision::Allow { note } => println!("gate ({}) ALLOW: {note}", stage.as_str()),
            GateDecision::Warn { reason } => eprintln!("gate ({}) WARN: {reason}", stage.as_str()),
            GateDecision::DegradedAllow { warning } => {
                eprintln!("gate ({}) DEGRADED: {warning}", stage.as_str())
            }
            GateDecision::Block { reason, .. } => {
                eprintln!("gate ({}) BLOCKED: {reason}", stage.as_str());
            }
        }
    }

    if decision.is_blocking() { 1 } else { 0 }
}

fn cmd_verify_init(cwd: &Path, flags: &CommonFlags) -> i32 {
    let root = resolve_workspace_root(cwd);
    let path = match ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("riff verify init: {e}");
            return 1;
        }
    };
    if std::fs::symlink_metadata(&path).is_ok() && !flags.force {
        eprintln!(
            "riff verify init: {} already exists (pass `--force` to overwrite)",
            path.display()
        );
        return 1;
    }
    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        eprintln!("riff verify init: cannot create {}: {e}", parent.display());
        return 1;
    }
    let starter = detect_starter_manifest(&root);
    if let Err(e) = std::fs::write(&path, starter.as_bytes()) {
        eprintln!("riff verify init: cannot write {}: {e}", path.display());
        return 1;
    }
    if flags.trust {
        match trust_verify_toml(&root, starter.as_bytes()) {
            Ok(sha) => println!("wrote and trusted {} (sha256={sha})", path.display()),
            Err(e) => {
                eprintln!("riff verify init: wrote file, failed to trust: {e}");
                return 1;
            }
        }
    } else {
        println!(
            "wrote {} (inspect it, then run `riff verify trust`)",
            path.display()
        );
    }
    0
}

fn cmd_verify_trust(cwd: &Path, as_json: bool) -> i32 {
    let root = resolve_workspace_root(cwd);
    let path = verify_toml_path(&root);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("riff verify trust: cannot read {}: {e}", path.display());
            return 3;
        }
    };
    let text = match String::from_utf8(bytes.clone()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("riff verify trust: invalid UTF-8: {e}");
            return 2;
        }
    };
    if let Err(e) = parse_manifest(&text) {
        eprintln!("riff verify trust: {e}");
        return 2;
    }
    match trust_verify_toml(&root, &bytes) {
        Ok(sha) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "trusted": true,
                        "path": path.display().to_string(),
                        "sha256": sha,
                    }))
                    .unwrap()
                );
            } else {
                println!("trusted {} (sha256={sha})", path.display());
            }
            0
        }
        Err(e) => {
            eprintln!("riff verify trust: {e}");
            1
        }
    }
}

fn cmd_install_git_hook(cwd: &Path, force: bool) -> i32 {
    let root = resolve_workspace_root(cwd);
    match install_git_pre_commit_hook(&root, force) {
        Ok(hook_path) => {
            println!(
                "installed pre-commit delivery gate at {}",
                hook_path.display()
            );
            0
        }
        Err(e) => {
            eprintln!("riff verify install-git-hook: {e}");
            1
        }
    }
}

pub fn render_receipt_markdown(receipt: &EvidenceReceipt) -> String {
    let mut out = format!(
        "riff verify: **{}** ({} ms, digest `{}`, risk `{}`)\n",
        receipt.verdict.as_str(),
        receipt.duration_ms,
        &receipt.workspace_digest[..receipt.workspace_digest.len().min(22)],
        receipt.risk_tier.as_str()
    );
    for p in &receipt.probes {
        let badge = if p.blocked {
            "BLOCKED"
        } else if p.passed {
            "PASS"
        } else {
            "FAIL"
        };
        out.push_str(&format!(
            "  [{badge}] {} ({}, {} ms): {}\n",
            p.id, p.kind, p.duration_ms, p.summary
        ));
        if let Some(ref err) = p.stderr_excerpt {
            for line in err.lines().take(12) {
                out.push_str(&format!("         | {line}\n"));
            }
        }
    }
    for v in &receipt.contract_violations {
        out.push_str(&format!("  [CONTRACT] {v}\n"));
    }
    for (svc, tail) in &receipt.service_logs_tail {
        out.push_str(&format!("  [SERVICE `{svc}` LOGS]\n"));
        for line in tail.lines().take(15) {
            out.push_str(&format!("    {line}\n"));
        }
    }
    out
}

/// Used by `riff mcp` to execute `verify_run`, `verify_status`, or `contract_check`.
pub fn mcp_verify_run(cwd: &Path, probe: Option<&str>) -> Result<Value, String> {
    let _ = load_optional_config();
    let receipt = run_verification(
        cwd,
        &RunOptions {
            probe_filter: probe.map(str::to_string),
            session_override: None,
            force_full: false,
        },
    )
    .map_err(|e| e.to_string())?;
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

pub fn mcp_verify_status(cwd: &Path) -> Result<Value, String> {
    let _ = load_optional_config();
    let status = build_verify_status(cwd)?;
    serde_json::to_value(status).map_err(|e| e.to_string())
}

pub fn mcp_contract_check(cwd: &Path) -> Result<Value, String> {
    let _ = load_optional_config();
    let root = resolve_workspace_root(cwd);
    let snap = compute_digest(&root)?;
    let verified = load_verified_latest_receipt(&root);
    let (receipt_opt, receipt_err) = match &verified {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(e) => (None, Some(e.as_str())),
    };
    let report = evaluate_contract_with_receipt_error(&snap, receipt_opt, receipt_err, true);
    serde_json::to_value(report).map_err(|e| e.to_string())
}

pub fn mcp_insights(cwd: Option<&Path>) -> Result<Value, String> {
    let _ = load_optional_config();
    let report = build_insights(cwd);
    serde_json::to_value(report).map_err(|e| e.to_string())
}

fn load_optional_config() -> Result<(), ()> {
    if riff_core::runtime::config().is_none()
        && let Ok(cfg) = riff_core::home::load_config(None)
    {
        riff_core::runtime::set_config(Some(cfg));
    }
    Ok(())
}

#[derive(Default)]
struct CommonFlags {
    probe: Option<String>,
    stage: Option<String>,
    cwd: Option<PathBuf>,
    session: Option<String>,
    goal: Option<String>,
    json: bool,
    trust: bool,
    lock: bool,
    force: bool,
    require_harness: bool,
    skip_staging_check: bool,
    workspace_only: bool,
}

impl CommonFlags {
    fn cwd_or_current(&self) -> PathBuf {
        self.cwd
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn parse(&mut self, args: &[String]) -> Result<(), String> {
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            match a {
                "--json" => self.json = true,
                "--trust" => self.trust = true,
                "--lock" => self.lock = true,
                "--force" | "-f" => self.force = true,
                "--require-harness" => self.require_harness = true,
                "--skip-staging-check" => self.skip_staging_check = true,
                "--workspace" => self.workspace_only = true,
                "--probe" => {
                    i += 1;
                    self.probe = Some(
                        args.get(i)
                            .ok_or_else(|| "`--probe` requires a probe id".to_string())?
                            .clone(),
                    );
                }
                "--stage" => {
                    i += 1;
                    self.stage = Some(
                        args.get(i)
                            .ok_or_else(|| {
                                "`--stage` requires `stop`, `pre-commit`, or `ci`".to_string()
                            })?
                            .clone(),
                    );
                }
                "--cwd" => {
                    i += 1;
                    self.cwd =
                        Some(PathBuf::from(args.get(i).ok_or_else(|| {
                            "`--cwd` requires a directory path".to_string()
                        })?));
                }
                "--session" => {
                    i += 1;
                    self.session = Some(
                        args.get(i)
                            .ok_or_else(|| "`--session` requires a session id".to_string())?
                            .clone(),
                    );
                }
                "--goal" => {
                    i += 1;
                    self.goal = Some(
                        args.get(i)
                            .ok_or_else(|| "`--goal` requires text".to_string())?
                            .clone(),
                    );
                }
                other if other.starts_with("--probe=") => {
                    self.probe = Some(other["--probe=".len()..].to_string());
                }
                other if other.starts_with("--stage=") => {
                    self.stage = Some(other["--stage=".len()..].to_string());
                }
                other if other.starts_with("--cwd=") => {
                    self.cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
                }
                other if other.starts_with("--session=") => {
                    self.session = Some(other["--session=".len()..].to_string());
                }
                other if other.starts_with("--goal=") => {
                    self.goal = Some(other["--goal=".len()..].to_string());
                }
                other => return Err(format!("unknown option `{other}`")),
            }
            i += 1;
        }
        Ok(())
    }
}
