//! CLI entrypoints for `riff verify`, `riff contract`, and `riff insights`,
//! plus structured status helpers shared with `riff mcp`.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Value, json};

use riff_core::state::unix_now;
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event, workspace_id, workspace_name};
use riff_core::workspace::{compute_digest, ensure_no_symlink_components, resolve_workspace_root};

use crate::browser::write_private_file_atomic;
use crate::canary::{CanaryOptions, render_canary_report, run_downstream_canaries};
use crate::contract::{
    CONTRACT_REL_PATH, VAULT_CONTRACT_FILENAME, contract_toml_path,
    evaluate_contract_with_receipt_error, parse_contract, resolve_contract_toml, starter_contract,
    validate_contract_probe_refs,
};
use crate::evidence::{
    EvidenceReceipt, Verdict, VerifiedReceipt, build_verification_bundle,
    load_verified_latest_receipt, render_bundle_markdown,
};
use crate::feedback::render_cli_summary;
use crate::gate::{
    AutoMergeOptions, DEFAULT_AUTO_MERGE_MAX_DIFF_LINES, GateDecision, GateOptions, GateStage,
    evaluate_auto_merge_eligibility, evaluate_continuity_nudge, evaluate_gate_with_attribution,
    install_git_pre_commit_hook, render_auto_merge_report,
};
use crate::harness::{
    HarnessSource, ProbeTier, VAULT_HELPERS_DIRNAME, VAULT_VERIFY_FILENAME, VERIFY_REL_PATH,
    detect_starter_manifest_with_options, parse_manifest, read_resolved_file, repo_vault_dir,
    repo_vault_key, resolve_verify_toml, sibling_main_workspace_root, sync_vault_helpers,
    verify_toml_path,
};
use crate::insights::{
    InsightsOptions, TelemetryBundle, build_insights_with_options, export_telemetry_bundle,
    merge_telemetry_bundles, render_insights_markdown,
};
use crate::observe::{
    DEFAULT_OBSERVE_MAX_BYTES, DEFAULT_OBSERVE_MAX_LINES, ObserveOptions, ObserveSourceStatus,
    query_observability, render_observe_report,
};
use crate::overlay::{
    TASK_CONTRACT_REL_PATH, clear_task_contract, parse_task_contract, starter_task_contract,
    task_contract_locked_or_present, task_contract_path,
};
use crate::remote::{
    RemoteRunOptions, RemoteTarget, RemoteVerifyResult, run_remote_verification, validate_ssh_host,
};
use crate::review::{
    ReviewRunOptions, ReviewVerdict, render_review_summary, run_independent_review_with_options,
};
use crate::runner::{RunOptions, VerifyRunError, run_verification};
use crate::session_mutations::{read_session_telemetry_context, resolve_telemetry_context};
use crate::trust::{
    check_contract_lock, check_task_contract_lock, check_verify_trust, is_contract_human_locked,
    is_retired_globs_human_approved, is_task_contract_locked, lock_contract_toml,
    lock_contract_toml_with_retirement_approval, lock_task_contract, trust_verify_toml,
    unlock_contract_toml,
};

pub const VERIFY_HELP: &str = "\
Usage: riff verify [subcommand] [options]

Subcommands:
  run                Run `.riff/verify.toml` services & probes and record receipt (default)
  status             Show current workspace digest vs latest verification receipt
  review             Run risk-gated deterministic checklist & optional external reviewer
  bundle             Render compact proof-of-work summary (receipt, contract, review, artifacts)
  gate               Check delivery gate (`--stage stop|pre-commit|ci` or `--auto-merge-eligible`)
  init               Generate a starter `.riff/verify.toml` (`--trust`, `--force`, `--with-fitness`)
  trust              Trust the current `.riff/verify.toml` content hash in $RIFF_HOME
  vault              Manage host-side harness vault (`sync`, `status`, `path`)
  cache              Inspect or clear per-probe verification cache (`status`, `clear`)
  canary             Run downstream consumer canaries (`--name <id>`, `--all`)
  observe            Alias for `riff observe` (query read-only runtime observability sources)
  install-git-hook   Install `riff verify gate --stage pre-commit` into `.git/hooks/pre-commit`

Options:
  --tier <fast|full> Select probe tier (`fast`: fast probes + deps; `full`: all probes)
  --full             Disable incremental skipping and run all probes & services
  --no-cache           Bypass per-probe cache and re-execute cached command probes
  --probe <id>         Run only one named probe (does not overwrite `latest.json`)
  --remote <host|auto> Offload `verify run` over SSH (`auto` uses `verify.remoteRunner.host`)
  --target-url <url>   Export `RIFF_TARGET_URL` to target an already-running app URL
  --findings-json <p> Merge multi-round review findings JSON file (or `-` for stdin) on `review`
  --browser-mode <m> Browser engine mode: `auto`, `headed`, or `headless`
  --headed           Require real headed Chrome (attached CDP or local GUI window)
  --headless         Force spawned desktop-parity headless Chrome
  --cdp-url <url>    Attach browser probes to an existing loopback Chrome CDP URL
  --verbose          Include full probe details & changed paths in `status` output
  --with-fitness     Append stack-appropriate architecture-fitness probes on `init`
  --stage <stage>    Gate stage: `stop` (default), `pre-commit`, or `ci`
  --auto-merge-eligible Evaluate risk-stratified auto-merge eligibility on `gate`
  --base <ref>       Git base ref for `gate --auto-merge-eligible` (default: `HEAD`)
  --max-lines <N>    Max added+deleted diff lines for `gate --auto-merge-eligible` (default: 400)
  --require-harness     Require `.riff/verify.toml` in `gate` even outside `--stage ci`
  --skip-staging-check  Skip Git index staging checks in `--stage pre-commit` (for PreToolUse hooks)
  --continuity-nudge    Opt-in once-per-digest nudge on `gate --stage stop` when task criteria remain unmet
  --read-only           Signal a read-only turn to `gate --stage stop` (pairs with `--continuity-nudge`)
  --cwd <dir>        Target workspace directory (defaults to current working directory)
  --session <id>     Explicit session identifier
  --host <name>      Explicit host identifier for telemetry attribution (default $RIFF_HOST)
  --model <name>     Explicit model identifier for telemetry attribution (default $RIFF_MODEL)
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

pub const VERIFY_CANARY_HELP: &str = "\
Usage: riff verify canary [options]

Runs configured `[[downstream_canaries]]` from trusted `.riff/verify.toml` against
downstream consumer repositories before publishing shared libraries or SDKs, and
persists a redacted report at `.riff/evidence/canary.json`.

Options:
  --name <id>        Run only the named downstream canary (ignores `when_changed`)
  --all              Run all configured downstream canaries (ignores `when_changed`)
  --cwd <dir>        Target workspace directory (defaults to current working directory)
  --json             Emit machine-readable JSON
  --help, -h         Print this help

Exit codes:
  0  All executed downstream canaries passed
  1  One or more canaries failed, or `.riff/verify.toml` is missing/untrusted
  2  Invalid CLI arguments
";

pub const OBSERVE_HELP: &str = "\
Usage: riff observe [options]

Queries read-only runtime observability sources: the built-in `browser_report`
source (`.riff/evidence/browser-report.json` or latest run's `browser-report.json`)
plus any optional `[[observability]]` entries in `.riff/verify.toml`. All output
is secret-redacted and bounded before filtering and display.

Options:
  --source <id>      Query only the named observability source
  --query <text>     Filter redacted lines by case-insensitive regex (literal fallback)
  --max-lines <N>    Maximum total lines returned (default 80, positive integer >= 1)
  --max-bytes <N>    Maximum total bytes returned (default 8000, positive integer >= 1)
  --cwd <dir>        Target workspace directory (defaults to current working directory)
  --json             Emit machine-readable JSON
  --help, -h         Print this help

Exit codes:
  0  Query succeeded with no source errors
  1  A queried source errored (e.g. untrusted manifest, symlink, command/HTTP failure)
     or an explicitly requested `--source <id>` is missing
  2  Invalid CLI arguments or unknown `--source <id>`
";

pub const VERIFY_VAULT_HELP: &str = "\
Usage: riff verify vault <sync|status|path> [options]

Subcommands:
  sync               Copy local `.riff/verify.toml` (plus `.riff/contract.toml` and safe
                     top-level helper scripts inside `.riff/` if present) into
                     `$RIFF_HOME/harnesses/<repo-key>/`, trust it in `$RIFF_HOME`,
                     and print the vault directory path
  status             Show active resolution source (`local`, `vault`, `sibling_main`, or `none`)
                     and paths for `verify.toml` and `contract.toml`
  path               Print the repository's host-side vault directory path

Options:
  --dir <dir>        Target workspace directory (alias: `--cwd <dir>`)
  --cwd <dir>        Target workspace directory (defaults to current working directory)
  --json             Emit machine-readable JSON
  --help, -h         Print this help
";

pub const VERIFY_CACHE_HELP: &str = "\
Usage: riff verify cache <status|clear> [options]

Subcommands:
  status             Show repository probe cache directory, cached entry count, and total bytes
  clear              Remove all cached probe entries for this repository

Options:
  --dir <dir>        Target workspace directory (alias: `--cwd <dir>`)
  --cwd <dir>        Target workspace directory (defaults to current working directory)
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
  task-init          Generate ephemeral `.riff/task-contract.toml` (`--goal <text>`, `--lock`, `--force`)
  task-lock          Lock `.riff/task-contract.toml` content hash in $RIFF_HOME
  task-clear         Remove `.riff/task-contract.toml` and clear its hash lock in $RIFF_HOME

Options:
  --goal <text>          Goal statement for `riff contract init` or `task-init`
  --lock                 Immediately lock the contract hash in $RIFF_HOME
  --approve-retirement   Human-only flag on `lock` to approve `retired_globs` (rejected inside agent sessions)
  --force, -f            Overwrite an existing contract file on `init` / `task-init`
  --cwd <dir>            Target workspace directory
  --json                 Emit machine-readable JSON
  --help, -h             Print this help
";

pub const INSIGHTS_HELP: &str = "\
Usage: riff insights [options]
       riff insights export [--days <N>] [--machine <alias>] [--workspace] [--cwd <dir>] [--out <path>]
       riff insights merge <bundle1.json> [<bundle2.json> ...] [--days <N>] [--json]

Subcommands:
  export             Export a privacy-safe JSON telemetry bundle for multi-machine rollups
  merge              Idempotently merge one or more exported bundles into a unified report

Options:
  --days <N>         Filter telemetry to the last N days (positive integer >= 1)
  --machine <alias>  Override privacy-safe machine alias on `export`
  --out <path>       Write exported bundle JSON to `<path>` instead of stdout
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_source: Option<HarnessSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_path: Option<String>,
    pub harness_trusted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness_trust_error: Option<String>,
    pub contract_present: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_source: Option<HarnessSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_path: Option<String>,
    pub receipt_fresh: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_receipt: Option<EvidenceReceipt>,
}

pub fn build_verify_status(cwd: &Path) -> Result<VerifyStatusPayload, String> {
    let root = resolve_workspace_root(cwd);
    let snap = compute_digest(&root)?;
    let local_verify_symlink_err =
        ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH)).err();
    let resolved_verify = if local_verify_symlink_err.is_none() {
        resolve_verify_toml(&root)
    } else {
        None
    };
    let (
        harness_present,
        harness_source,
        harness_path,
        harness_trusted,
        harness_trust_error,
        expected_harness_sha,
    ) = if let Some(err) = local_verify_symlink_err {
        (
            true,
            Some(HarnessSource::Local),
            None,
            false,
            Some(err),
            None,
        )
    } else {
        match resolved_verify {
            None => (false, None, None, false, None, None),
            Some(resolved) => {
                let path_str = resolved.path.display().to_string();
                match read_resolved_file(&root, VERIFY_REL_PATH, &resolved) {
                    Err(e) => (
                        true,
                        Some(resolved.source),
                        Some(path_str),
                        false,
                        Some(e),
                        None,
                    ),
                    Ok(bytes) => match check_verify_trust(&root, &bytes) {
                        Ok(sha) => (
                            true,
                            Some(resolved.source),
                            Some(path_str),
                            true,
                            None,
                            Some(sha),
                        ),
                        Err(e) => (
                            true,
                            Some(resolved.source),
                            Some(path_str),
                            false,
                            Some(e.to_string()),
                            None,
                        ),
                    },
                }
            }
        }
    };
    let resolved_contract =
        if ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH)).is_ok() {
            resolve_contract_toml(&root)
        } else {
            None
        };
    let contract_source = resolved_contract.as_ref().map(|r| r.source);
    let contract_path = resolved_contract
        .as_ref()
        .map(|r| r.path.display().to_string());
    let contract_present = resolved_contract.is_some()
        || check_contract_lock(&root, None).is_err()
        || task_contract_locked_or_present(&root);
    let (latest, receipt_error) = match load_verified_latest_receipt(&root) {
        VerifiedReceipt::Valid(r) => (Some(*r), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(err) => (None, Some(err)),
    };
    let receipt_fresh = latest.as_ref().is_some_and(|r| {
        r.workspace_digest == snap.digest
            && r.verdict == Verdict::Pass
            && r.tier != Some(ProbeTier::Fast)
            && expected_harness_sha
                .as_deref()
                .is_none_or(|sha| r.harness_sha256 == sha)
    });

    Ok(VerifyStatusPayload {
        workspace_root: root.display().to_string(),
        workspace_digest: snap.digest,
        changed_paths: snap.changed_paths,
        harness_present,
        harness_source,
        harness_path,
        harness_trusted,
        harness_trust_error,
        contract_present,
        contract_source,
        contract_path,
        receipt_fresh,
        receipt_error,
        latest_receipt: latest,
    })
}

pub fn run_verify_cli(args: Vec<String>) -> i32 {
    let _ = load_optional_config();
    if args.first().map(String::as_str) == Some("vault") {
        return cmd_verify_vault(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("cache") {
        return cmd_verify_cache(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("canary") {
        return cmd_verify_canary(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("observe") {
        return run_observe(&args[1..]);
    }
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
        "status" => cmd_verify_status(&cwd, flags.json, flags.verbose),
        "review" => cmd_verify_review(&cwd, &flags),
        "bundle" => cmd_verify_bundle(&cwd, flags.json),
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
            if let Err(e) = ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH)) {
                eprintln!("riff contract lock: {e}");
                return 1;
            }
            let Some(resolved) = resolve_contract_toml(&root) else {
                let path = contract_toml_path(&root);
                eprintln!(
                    "riff contract lock: cannot read {}: No such file or directory",
                    path.display()
                );
                return 1;
            };
            let path = resolved.path.clone();
            let bytes = match read_resolved_file(&root, CONTRACT_REL_PATH, &resolved) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("riff contract lock: {e}");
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
            let spec = match parse_contract(&text) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("riff contract lock: {e}");
                    return 2;
                }
            };
            if flags.approve_retirement {
                match lock_contract_toml_with_retirement_approval(&root, &bytes) {
                    Ok(sha) => {
                        println!(
                            "locked {} with retired_globs approval (sha256={sha})",
                            path.display()
                        );
                        0
                    }
                    Err(e) => {
                        eprintln!("riff contract lock: {e}");
                        1
                    }
                }
            } else {
                match lock_contract_toml(&root, &bytes) {
                    Ok(sha) => {
                        println!("locked {} (sha256={sha})", path.display());
                        if !spec.boundaries.retired_globs.is_empty()
                            && !is_retired_globs_human_approved(&root, &bytes)
                        {
                            eprintln!(
                                "riff contract lock: note: `retired_globs` is not approved by ordinary lock; run `riff contract lock --approve-retirement` from a human shell outside any agent session"
                            );
                        }
                        0
                    }
                    Err(e) => {
                        eprintln!("riff contract lock: {e}");
                        1
                    }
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
        "task-init" => {
            let path = match ensure_no_symlink_components(&root, Path::new(TASK_CONTRACT_REL_PATH))
            {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("riff contract task-init: {e}");
                    return 1;
                }
            };
            if std::fs::symlink_metadata(&path).is_ok() && !flags.force {
                eprintln!(
                    "riff contract task-init: {} already exists (pass `--force` to overwrite)",
                    path.display()
                );
                return 1;
            }
            if let Some(parent) = path.parent()
                && let Err(e) = std::fs::create_dir_all(parent)
            {
                eprintln!("riff contract task-init: {e}");
                return 1;
            }
            let goal = flags
                .goal
                .as_deref()
                .unwrap_or("Deliver task-scoped verified behavior matching acceptance criteria");
            let content = starter_task_contract(goal);
            if let Err(e) = std::fs::write(&path, content.as_bytes()) {
                eprintln!(
                    "riff contract task-init: cannot write {}: {e}",
                    path.display()
                );
                return 1;
            }
            if flags.lock {
                if let Ok(spec) = parse_task_contract(&content)
                    && let Err(e) = validate_contract_probe_refs(&root, &spec)
                {
                    eprintln!("riff contract task-init: wrote file, failed to lock: {e}");
                    return 2;
                }
                match lock_task_contract(&root, content.as_bytes()) {
                    Ok(sha) => println!("wrote and locked {} (sha256={sha})", path.display()),
                    Err(e) => {
                        eprintln!("riff contract task-init: wrote file, failed to lock: {e}");
                        return 1;
                    }
                }
            } else {
                println!(
                    "wrote {} (run `riff contract task-lock` once task criteria are finalized)",
                    path.display()
                );
            }
            0
        }
        "task-lock" => {
            let path = match ensure_no_symlink_components(&root, Path::new(TASK_CONTRACT_REL_PATH))
            {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("riff contract task-lock: {e}");
                    return 1;
                }
            };
            let bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!(
                        "riff contract task-lock: cannot read {}: {e}",
                        path.display()
                    );
                    return 1;
                }
            };
            let text = match String::from_utf8(bytes.clone()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("riff contract task-lock: invalid UTF-8: {e}");
                    return 1;
                }
            };
            let spec = match parse_task_contract(&text) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("riff contract task-lock: {e}");
                    return 2;
                }
            };
            if let Err(e) = validate_contract_probe_refs(&root, &spec) {
                eprintln!("riff contract task-lock: {e}");
                return 2;
            }
            match lock_task_contract(&root, &bytes) {
                Ok(sha) => {
                    println!("locked {} (sha256={sha})", path.display());
                    0
                }
                Err(e) => {
                    eprintln!("riff contract task-lock: {e}");
                    1
                }
            }
        }
        "task-clear" => match clear_task_contract(&root) {
            Ok(true) => {
                println!(
                    "cleared {} and removed task contract lock for {}",
                    TASK_CONTRACT_REL_PATH,
                    root.display()
                );
                0
            }
            Ok(false) => {
                println!(
                    "no {} present; ensured task contract lock is cleared for {}",
                    TASK_CONTRACT_REL_PATH,
                    root.display()
                );
                0
            }
            Err(e) => {
                eprintln!("riff contract task-clear: {e}");
                1
            }
        },
        "check" => {
            let report = match evaluate_and_record_contract_check(
                &root,
                flags.session.as_deref(),
                flags.host.as_deref(),
                flags.model.as_deref(),
            ) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("riff contract check: {e}");
                    return 1;
                }
            };
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else if !report.present {
                println!("contract: none (`.riff/contract.toml` not present)");
            } else if report.passed {
                let src_label = match report.contract_source {
                    Some(src) if src != HarnessSource::Local => {
                        format!(" [from {}]", src.as_str())
                    }
                    _ => String::new(),
                };
                if report.warnings.is_empty() {
                    println!("contract: PASS{src_label}");
                } else {
                    println!(
                        "contract: PASS{src_label} ({} warning(s))",
                        report.warnings.len()
                    );
                    for w in &report.warnings {
                        println!("    - {w}");
                    }
                }
            } else {
                let src_label = match report.contract_source {
                    Some(src) if src != HarnessSource::Local => {
                        format!(" [from {}]", src.as_str())
                    }
                    _ => String::new(),
                };
                println!("contract: FAIL{src_label}");
                if !report.violations.is_empty() {
                    println!("  violations:");
                    for v in &report.violations {
                        println!("    - {v}");
                    }
                }
                if !report.unmet_criteria.is_empty() {
                    println!("  unmet criteria:");
                    for c in &report.unmet_criteria {
                        println!("    - {c}");
                    }
                }
                if !report.warnings.is_empty() {
                    println!("  warnings:");
                    for w in &report.warnings {
                        println!("    - {w}");
                    }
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

/// CLI entrypoint for `riff observe` (and `riff verify observe`).
pub fn run_observe(args: &[String]) -> i32 {
    let _ = load_optional_config();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{OBSERVE_HELP}");
        return 0;
    }

    let mut source_filter: Option<String> = None;
    let mut query: Option<String> = None;
    let mut max_lines = DEFAULT_OBSERVE_MAX_LINES;
    let mut max_bytes = DEFAULT_OBSERVE_MAX_BYTES;
    let mut cwd: Option<PathBuf> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--source" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff observe: `--source` requires a source id");
                    return 2;
                };
                if val.trim().is_empty() {
                    eprintln!("riff observe: `--source` cannot be empty");
                    return 2;
                }
                source_filter = Some(val.clone());
            }
            "--query" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff observe: `--query` requires a search pattern");
                    return 2;
                };
                query = Some(val.clone());
            }
            "--max-lines" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("riff observe: `--max-lines` requires a positive integer (>= 1)");
                    return 2;
                };
                match parse_positive_usize("--max-lines", raw) {
                    Ok(n) => max_lines = n,
                    Err(e) => {
                        eprintln!("riff observe: {e}");
                        return 2;
                    }
                }
            }
            "--max-bytes" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("riff observe: `--max-bytes` requires a positive integer (>= 1)");
                    return 2;
                };
                match parse_positive_usize("--max-bytes", raw) {
                    Ok(n) => max_bytes = n,
                    Err(e) => {
                        eprintln!("riff observe: {e}");
                        return 2;
                    }
                }
            }
            "--cwd" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff observe: `--cwd` requires a directory path");
                    return 2;
                };
                cwd = Some(PathBuf::from(val));
            }
            other if other.starts_with("--source=") => {
                let val = &other["--source=".len()..];
                if val.trim().is_empty() {
                    eprintln!("riff observe: `--source` cannot be empty");
                    return 2;
                }
                source_filter = Some(val.to_string());
            }
            other if other.starts_with("--query=") => {
                query = Some(other["--query=".len()..].to_string());
            }
            other if other.starts_with("--max-lines=") => {
                match parse_positive_usize("--max-lines", &other["--max-lines=".len()..]) {
                    Ok(n) => max_lines = n,
                    Err(e) => {
                        eprintln!("riff observe: {e}");
                        return 2;
                    }
                }
            }
            other if other.starts_with("--max-bytes=") => {
                match parse_positive_usize("--max-bytes", &other["--max-bytes=".len()..]) {
                    Ok(n) => max_bytes = n,
                    Err(e) => {
                        eprintln!("riff observe: {e}");
                        return 2;
                    }
                }
            }
            other if other.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
            }
            other => {
                eprintln!("riff observe: unknown option `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let resolved_cwd = cwd
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let opts = ObserveOptions {
        source_filter,
        query,
        max_lines,
        max_bytes,
    };

    match query_observability(&resolved_cwd, &opts) {
        Ok(report) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                print!("{}", render_observe_report(&report));
            }
            let has_error = report
                .sources
                .iter()
                .any(|s| s.status == ObserveSourceStatus::Error);
            let explicit_missing = opts.source_filter.is_some()
                && report
                    .sources
                    .iter()
                    .all(|s| s.status == ObserveSourceStatus::Missing);
            if has_error || explicit_missing { 1 } else { 0 }
        }
        Err(err) => {
            let code = if err.contains("unknown observability source") {
                2
            } else {
                1
            };
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": err,
                        "exitCode": code,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff observe: {err}");
            }
            code
        }
    }
}

pub fn run_insights_cli(args: Vec<String>) -> i32 {
    let _ = load_optional_config();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{INSIGHTS_HELP}");
        return 0;
    }

    match args.first().map(String::as_str) {
        Some("export") => return cmd_insights_export(&args[1..]),
        Some("merge") => return cmd_insights_merge(&args[1..]),
        _ => {}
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
    let report = build_insights_with_options(&InsightsOptions {
        workspace_cwd: filter_cwd,
        days: flags.days,
    });
    if flags.json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        print!("{}", render_insights_markdown(&report));
    }
    0
}

fn cmd_insights_export(args: &[String]) -> i32 {
    let mut days: Option<u32> = None;
    let mut machine: Option<String> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut workspace_only = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--workspace" => workspace_only = true,
            "--days" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("riff insights export: `--days` requires a positive integer (>= 1)");
                    return 2;
                };
                match parse_days(raw) {
                    Ok(n) => days = Some(n),
                    Err(e) => {
                        eprintln!("riff insights export: {e}");
                        return 2;
                    }
                }
            }
            "--machine" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("riff insights export: `--machine` requires a machine alias");
                    return 2;
                };
                machine = Some(v.clone());
            }
            "--out" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("riff insights export: `--out` requires a file path");
                    return 2;
                };
                out_path = Some(PathBuf::from(v));
            }
            "--cwd" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("riff insights export: `--cwd` requires a directory path");
                    return 2;
                };
                cwd = Some(PathBuf::from(v));
            }
            other if other.starts_with("--days=") => match parse_days(&other["--days=".len()..]) {
                Ok(n) => days = Some(n),
                Err(e) => {
                    eprintln!("riff insights export: {e}");
                    return 2;
                }
            },
            other if other.starts_with("--machine=") => {
                machine = Some(other["--machine=".len()..].to_string());
            }
            other if other.starts_with("--out=") => {
                out_path = Some(PathBuf::from(&other["--out=".len()..]));
            }
            other if other.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
            }
            other => {
                eprintln!("riff insights export: unknown option `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let resolved_cwd = cwd
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let filter_cwd = workspace_only.then_some(resolved_cwd.as_path());
    let bundle = export_telemetry_bundle(days, machine.as_deref(), filter_cwd);
    let rendered = match serde_json::to_string_pretty(&bundle) {
        Ok(s) => format!("{s}\n"),
        Err(e) => {
            eprintln!("riff insights export: failed to serialize bundle: {e}");
            return 1;
        }
    };

    if let Some(path) = out_path {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            eprintln!(
                "riff insights export: cannot create {}: {e}",
                parent.display()
            );
            return 1;
        }
        if let Err(e) = std::fs::write(&path, rendered.as_bytes()) {
            eprintln!("riff insights export: cannot write {}: {e}", path.display());
            return 1;
        }
        riff_core::state::set_private(&path);
        eprintln!(
            "exported {} event(s) for `{}` to {}",
            bundle.events.len(),
            bundle.machine,
            path.display()
        );
    } else {
        print!("{rendered}");
    }
    0
}

fn cmd_insights_merge(args: &[String]) -> i32 {
    let mut days: Option<u32> = None;
    let mut as_json = false;
    let mut paths: Vec<PathBuf> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--days" => {
                i += 1;
                let Some(raw) = args.get(i) else {
                    eprintln!("riff insights merge: `--days` requires a positive integer (>= 1)");
                    return 2;
                };
                match parse_days(raw) {
                    Ok(n) => days = Some(n),
                    Err(e) => {
                        eprintln!("riff insights merge: {e}");
                        return 2;
                    }
                }
            }
            other if other.starts_with("--days=") => match parse_days(&other["--days=".len()..]) {
                Ok(n) => days = Some(n),
                Err(e) => {
                    eprintln!("riff insights merge: {e}");
                    return 2;
                }
            },
            other if other.starts_with('-') => {
                eprintln!("riff insights merge: unknown option `{other}`");
                return 2;
            }
            path => paths.push(PathBuf::from(path)),
        }
        i += 1;
    }

    if paths.is_empty() {
        eprintln!("riff insights merge: provide at least one exported bundle JSON file");
        return 2;
    }

    let mut bundles = Vec::with_capacity(paths.len());
    for path in &paths {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("riff insights merge: cannot read {}: {e}", path.display());
                return 1;
            }
        };
        let bundle: TelemetryBundle = match serde_json::from_str(&raw) {
            Ok(b) => b,
            Err(e) => {
                eprintln!(
                    "riff insights merge: invalid bundle {}: {e}",
                    path.display()
                );
                return 2;
            }
        };
        bundles.push(bundle);
    }

    let (report, stats) = merge_telemetry_bundles(&bundles, days, unix_now());
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "mergeStats": stats,
                "report": report,
            }))
            .unwrap()
        );
    } else {
        print!("{}", render_insights_markdown(&report));
        println!(
            "\n_Merged {} bundle(s) ({}) — {} unique event(s), {} duplicate(s) dropped._",
            stats.bundles_read,
            stats.machines.join(", "),
            stats.unique_events,
            stats.duplicates_dropped
        );
    }
    0
}

fn evaluate_and_record_contract_check(
    root: &Path,
    session_override: Option<&str>,
    host_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<crate::contract::ContractCheckReport, String> {
    let snap = compute_digest(root)?;
    let verified = load_verified_latest_receipt(root);
    let (receipt_opt, receipt_err) = match &verified {
        VerifiedReceipt::Valid(r) => (Some(r.as_ref()), None),
        VerifiedReceipt::Missing => (None, None),
        VerifiedReceipt::Tampered(e) => (None, Some(e.as_str())),
    };
    let report = evaluate_contract_with_receipt_error(&snap, receipt_opt, receipt_err, true);
    if report.present {
        let sess_ctx = resolve_telemetry_context(
            host_override,
            model_override,
            read_session_telemetry_context(root, session_override),
        );
        let mut tags = Vec::new();
        if !report.weakening_findings.is_empty() {
            tags.push("test_weakening".into());
        }
        if !report.violations.is_empty() {
            tags.push("contract_violation".into());
        }
        if !report.unmet_criteria.is_empty() {
            tags.push("criteria_unmet".into());
        }
        record_event(TelemetryEvent {
            timestamp_unix: unix_now(),
            kind: EventKind::ContractCheck,
            workspace_hash: workspace_id(root),
            workspace_name: workspace_name(root),
            workspace_digest: Some(snap.digest),
            session_id: session_override.map(str::to_string),
            turn_id: sess_ctx.turn_id,
            host: sess_ctx.host,
            model: sess_ctx.model,
            verdict: if report.passed { "PASS" } else { "FAIL" }.into(),
            skills: sess_ctx.skills,
            tags,
            ..Default::default()
        });
    }
    Ok(report)
}

fn format_remote_cli_summary(res: &RemoteVerifyResult, workspace_root: Option<&Path>) -> String {
    let summary = render_cli_summary(&res.receipt, workspace_root);
    let mut out = if let Some(rest) = summary.strip_prefix("riff verify:") {
        format!("riff verify [remote:{}]:{rest}", res.remote_host)
    } else {
        format!("riff verify [remote:{}]: {summary}", res.remote_host)
    };
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&format!(
        "remote: {} (sync={} {}ms, run={}ms)\n",
        res.remote_host,
        res.sync_method.as_str(),
        res.sync_duration_ms,
        res.run_duration_ms
    ));
    out
}

fn cmd_verify_run_remote(cwd: &Path, flags: &CommonFlags, remote_arg: &str) -> i32 {
    let root = resolve_workspace_root(cwd);
    let host_override = if remote_arg.eq_ignore_ascii_case("auto") {
        None
    } else {
        Some(remote_arg)
    };
    let active_cfg = riff_core::runtime::config();
    let remote_settings = active_cfg
        .as_ref()
        .and_then(|c| c.verify.as_ref().and_then(|v| v.remote_runner()));
    let target = match RemoteTarget::from_host_and_settings(host_override, remote_settings) {
        Ok(t) => t,
        Err(e) => {
            if flags.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": e,
                        "exitCode": 2,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff verify --remote: {e}");
            }
            return 2;
        }
    };

    let opts = RemoteRunOptions {
        probe_filter: flags.probe.clone(),
        force_full: flags.full,
        tier: flags.tier,
        no_cache: flags.no_cache,
        session_override: flags.session.clone(),
        host_override: flags.host.clone(),
        model_override: flags.model.clone(),
        ..Default::default()
    };

    match run_remote_verification(cwd, &target, &opts) {
        Ok(res) => {
            if flags.json {
                let mut val = serde_json::to_value(&res.receipt).unwrap();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("remoteHost".into(), json!(res.remote_host));
                    obj.insert("remoteWorkspaceDir".into(), json!(res.remote_workspace_dir));
                    obj.insert("remoteSyncMethod".into(), json!(res.sync_method));
                    obj.insert("remoteSyncDurationMs".into(), json!(res.sync_duration_ms));
                    obj.insert("remoteRunDurationMs".into(), json!(res.run_duration_ms));
                }
                println!("{}", serde_json::to_string_pretty(&val).unwrap());
            } else {
                print!("{}", format_remote_cli_summary(&res, Some(&root)));
            }
            match res.receipt.verdict {
                Verdict::Pass => 0,
                Verdict::Fail => 1,
                Verdict::Blocked => 5,
            }
        }
        Err(err) => {
            let code = if err.contains("missing `.riff/verify.toml`") {
                3
            } else if err.contains("is not trusted yet")
                || err.contains("changed since it was trusted")
                || err.contains("was modified after `riff contract lock`")
            {
                4
            } else if err.contains("invalid SSH host")
                || err.contains("invalid `--probe`")
                || err.contains("no remote SSH host configured")
            {
                2
            } else {
                1
            };
            if flags.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": err,
                        "exitCode": code,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff verify [remote:{}]: {err}", target.host);
            }
            code
        }
    }
}

fn cmd_verify_run(cwd: &Path, flags: &CommonFlags) -> i32 {
    if let Some(ref remote_arg) = flags.remote {
        return cmd_verify_run_remote(cwd, flags, remote_arg);
    }
    let root = resolve_workspace_root(cwd);
    let opts = RunOptions {
        probe_filter: flags.probe.clone(),
        session_override: flags.session.clone(),
        host_override: flags.host.clone(),
        model_override: flags.model.clone(),
        force_full: flags.full,
        no_cache: flags.no_cache,
        tier: flags.tier,
        target_url: flags.target_url.clone(),
        browser_mode_override: flags.browser_mode_override(),
        cdp_url_override: flags.cdp_url.clone(),
    };
    match run_verification(cwd, &opts) {
        Ok(receipt) => {
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&receipt).unwrap());
            } else {
                if let Some(resolved) = resolve_verify_toml(&root)
                    && resolved.source != HarnessSource::Local
                {
                    println!(
                        "riff verify: inherited harness from {} ({})",
                        resolved.source.as_str(),
                        resolved.path.display()
                    );
                }
                print!("{}", render_cli_summary(&receipt, Some(&root)));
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

fn compact_verify_status_json(st: &VerifyStatusPayload) -> Value {
    let mut passed_probes = 0usize;
    let mut failed_probes = 0usize;
    let mut skipped_probes = 0usize;
    let mut failed_probe_ids: Vec<String> = Vec::new();
    if let Some(ref rec) = st.latest_receipt {
        for p in &rec.probes {
            if p.skipped {
                skipped_probes += 1;
            } else if p.passed && !p.blocked {
                passed_probes += 1;
            } else {
                failed_probes += 1;
                if failed_probe_ids.len() < 10 {
                    failed_probe_ids.push(p.id.clone());
                }
            }
        }
    }

    let mut map = serde_json::Map::new();
    map.insert("workspaceRoot".into(), json!(st.workspace_root));
    map.insert("workspaceDigest".into(), json!(st.workspace_digest));
    map.insert("changedPathCount".into(), json!(st.changed_paths.len()));
    map.insert("harnessPresent".into(), json!(st.harness_present));
    if let Some(src) = st.harness_source {
        map.insert("harnessSource".into(), json!(src));
    }
    map.insert("harnessTrusted".into(), json!(st.harness_trusted));
    if let Some(ref err) = st.harness_trust_error {
        map.insert("harnessTrustError".into(), json!(err));
    }
    map.insert("contractPresent".into(), json!(st.contract_present));
    if let Some(src) = st.contract_source {
        map.insert("contractSource".into(), json!(src));
    }
    map.insert("receiptFresh".into(), json!(st.receipt_fresh));
    if let Some(ref err) = st.receipt_error {
        map.insert("receiptError".into(), json!(err));
    }
    if let Some(ref rec) = st.latest_receipt {
        map.insert("verdict".into(), json!(rec.verdict));
        map.insert("runId".into(), json!(rec.run_id));
        map.insert("durationMs".into(), json!(rec.duration_ms));
        if rec.incremental {
            map.insert("incremental".into(), json!(true));
        }
        if let Some(tier) = rec.tier {
            map.insert("tier".into(), json!(tier));
        }
        if !rec.contract_violations.is_empty() {
            map.insert(
                "contractViolationCount".into(),
                json!(rec.contract_violations.len()),
            );
        }
        if !rec.unmet_criteria.is_empty() {
            map.insert("unmetCriteriaCount".into(), json!(rec.unmet_criteria.len()));
        }
    } else {
        map.insert("verdict".into(), Value::Null);
    }
    map.insert("passedProbes".into(), json!(passed_probes));
    map.insert("failedProbes".into(), json!(failed_probes));
    map.insert("skippedProbes".into(), json!(skipped_probes));
    map.insert("failedProbeIds".into(), json!(failed_probe_ids));
    Value::Object(map)
}

fn cmd_verify_status(cwd: &Path, as_json: bool, verbose: bool) -> i32 {
    match build_verify_status(cwd) {
        Ok(st) => {
            if as_json {
                if verbose {
                    println!("{}", serde_json::to_string_pretty(&st).unwrap());
                } else {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&compact_verify_status_json(&st)).unwrap()
                    );
                }
            } else {
                println!("Workspace: {}", st.workspace_root);
                println!("Digest:    {}", st.workspace_digest);
                let harness_source_note = match st.harness_source {
                    Some(src) if src != HarnessSource::Local => {
                        format!(" (from {})", src.as_str())
                    }
                    _ => String::new(),
                };
                println!(
                    "Harness:   {}",
                    if !st.harness_present {
                        "missing (`.riff/verify.toml`)".to_string()
                    } else if st.harness_trusted {
                        format!("present & trusted{harness_source_note}")
                    } else {
                        format!(
                            "present{harness_source_note} (UNTRUSTED — run `riff verify trust`)"
                        )
                    }
                );
                if verbose && let Some(ref path) = st.harness_path {
                    println!("  path:    {path}");
                }
                if st.contract_present {
                    let contract_source_note = match st.contract_source {
                        Some(src) if src != HarnessSource::Local => {
                            format!(" (from {})", src.as_str())
                        }
                        _ => String::new(),
                    };
                    println!("Contract:  present{contract_source_note}");
                    if verbose && let Some(ref path) = st.contract_path {
                        println!("  path:    {path}");
                    }
                }
                match &st.latest_receipt {
                    None => println!("Evidence:  none (run `riff verify`)"),
                    Some(rec) => {
                        let skipped = rec.skipped_count();
                        let passed = rec
                            .probes
                            .iter()
                            .filter(|p| !p.skipped && p.passed && !p.blocked)
                            .count();
                        let failed = rec
                            .probes
                            .iter()
                            .filter(|p| !p.skipped && (!p.passed || p.blocked))
                            .count();
                        let inc_label = if rec.incremental { ", incremental" } else { "" };
                        let tier_label = match rec.tier {
                            Some(t) => format!(", tier={}", t.as_str()),
                            None => String::new(),
                        };
                        println!(
                            "Evidence:  {} ({}{inc_label}{tier_label}, {passed} passed, {failed} failed, {skipped} skipped, run {})",
                            rec.verdict.as_str(),
                            if st.receipt_fresh { "FRESH" } else { "STALE" },
                            rec.run_id
                        );
                        if verbose {
                            println!("Changed:   {} path(s)", st.changed_paths.len());
                            for path in &st.changed_paths {
                                println!("  - {path}");
                            }
                            for p in &rec.probes {
                                let badge = if p.skipped {
                                    "SKIP"
                                } else if p.blocked {
                                    "BLOCKED"
                                } else if p.passed {
                                    "PASS"
                                } else {
                                    "FAIL"
                                };
                                println!(
                                    "  [{badge}] {} ({}, {} ms): {}",
                                    p.id, p.kind, p.duration_ms, p.summary
                                );
                            }
                            for v in &rec.contract_violations {
                                println!("  [CONTRACT] {v}");
                            }
                            for c in &rec.unmet_criteria {
                                println!("  [CRITERION] {c}");
                            }
                        }
                    }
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

fn cmd_verify_review(cwd: &Path, flags: &CommonFlags) -> i32 {
    let root = resolve_workspace_root(cwd);
    let review_settings = riff_core::runtime::config()
        .and_then(|c| c.verify.as_ref().map(|v| v.review()))
        .unwrap_or_default();
    let opts = ReviewRunOptions {
        findings_json: flags.findings_json.clone(),
        session_override: flags.session.clone(),
        host_override: flags.host.clone(),
        model_override: flags.model.clone(),
    };
    match run_independent_review_with_options(&root, &review_settings, &opts) {
        Ok(receipt) => {
            if flags.json {
                println!("{}", serde_json::to_string_pretty(&receipt).unwrap());
            } else {
                print!("{}", render_review_summary(&receipt));
            }
            match receipt.verdict {
                ReviewVerdict::Fail => 1,
                ReviewVerdict::Pass | ReviewVerdict::Warn => 0,
            }
        }
        Err(e) => {
            if flags.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": e,
                        "exitCode": 1,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff verify review: {e}");
            }
            1
        }
    }
}

fn cmd_verify_bundle(cwd: &Path, as_json: bool) -> i32 {
    match build_verification_bundle(cwd) {
        Ok(bundle) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&bundle).unwrap());
            } else {
                print!("{}", render_bundle_markdown(&bundle));
            }
            0
        }
        Err(e) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": e,
                        "exitCode": 1,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff verify bundle: {e}");
            }
            1
        }
    }
}

fn cmd_verify_gate(cwd: &Path, flags: &CommonFlags) -> i32 {
    if flags.auto_merge_eligible {
        if flags.stage.is_some()
            || flags.continuity_nudge
            || flags.read_only
            || flags.skip_staging_check
        {
            eprintln!(
                "riff verify gate: `--auto-merge-eligible` cannot be combined with `--stage`, `--continuity-nudge`, `--read-only`, or `--skip-staging-check`"
            );
            return 2;
        }
        let opts = AutoMergeOptions {
            base_ref: flags.base_ref.clone(),
            max_diff_lines: flags.max_lines.unwrap_or(DEFAULT_AUTO_MERGE_MAX_DIFF_LINES),
        };
        let report = evaluate_auto_merge_eligibility(cwd, &opts);
        let root = resolve_workspace_root(cwd);
        if (report.receipt_id.is_some() || root.join(".riff/evidence").is_dir())
            && let Ok(auto_merge_path) =
                ensure_no_symlink_components(&root, Path::new(".riff/evidence/auto-merge.json"))
            && let Ok(json_bytes) = serde_json::to_vec_pretty(&report)
        {
            let _ = write_private_file_atomic(&auto_merge_path, &json_bytes);
        }
        if flags.json {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        } else {
            print!("{}", render_auto_merge_report(&report));
        }
        return if report.eligible { 0 } else { 1 };
    }

    if flags.base_ref.is_some() || flags.max_lines.is_some() {
        eprintln!("riff verify gate: `--base` and `--max-lines` require `--auto-merge-eligible`");
        return 2;
    }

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

    let mut decision = evaluate_gate_with_attribution(
        cwd,
        stage,
        flags.session.as_deref(),
        GateOptions {
            require_harness: flags.require_harness,
            check_staging: !flags.skip_staging_check,
            session_mutated: if flags.read_only { Some(false) } else { None },
        },
        flags.host.as_deref(),
        flags.model.as_deref(),
    );

    if flags.continuity_nudge
        && stage == GateStage::Stop
        && matches!(
            decision,
            GateDecision::Allow { .. } | GateDecision::Warn { .. }
        )
        && let Some(nudge) = evaluate_continuity_nudge(cwd, flags.session.as_deref(), None)
    {
        decision = GateDecision::Block {
            reason: nudge.clone(),
            reasons: vec![nudge],
        };
    }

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
    let starter = detect_starter_manifest_with_options(&root, flags.with_fitness);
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
    if let Err(e) = ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH)) {
        eprintln!("riff verify trust: {e}");
        return 1;
    }
    let Some(resolved) = resolve_verify_toml(&root) else {
        let path = verify_toml_path(&root);
        eprintln!(
            "riff verify trust: cannot read {}: No such file or directory",
            path.display()
        );
        return 3;
    };
    let path = resolved.path.clone();
    let bytes = match read_resolved_file(&root, VERIFY_REL_PATH, &resolved) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("riff verify trust: {e}");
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
                        "source": resolved.source.as_str(),
                        "path": path.display().to_string(),
                        "sha256": sha,
                    }))
                    .unwrap()
                );
            } else if resolved.source == HarnessSource::Local {
                println!("trusted {} (sha256={sha})", path.display());
            } else {
                println!(
                    "trusted {} [{}] (sha256={sha})",
                    path.display(),
                    resolved.source.as_str()
                );
            }
            0
        }
        Err(e) => {
            eprintln!("riff verify trust: {e}");
            1
        }
    }
}

fn parse_vault_flags(args: &[String]) -> Result<(PathBuf, bool), String> {
    let mut dir: Option<PathBuf> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--dir" | "--cwd" => {
                let flag = args[i].as_str();
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(format!("`{flag}` requires a directory path"));
                };
                dir = Some(PathBuf::from(val));
            }
            other if other.starts_with("--dir=") => {
                dir = Some(PathBuf::from(&other["--dir=".len()..]));
            }
            other if other.starts_with("--cwd=") => {
                dir = Some(PathBuf::from(&other["--cwd=".len()..]));
            }
            other => return Err(format!("unknown option `{other}`")),
        }
        i += 1;
    }
    let cwd = dir
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    Ok((cwd, as_json))
}

fn cmd_verify_vault(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{VERIFY_VAULT_HELP}");
        return 0;
    }
    let sub = args[0].as_str();
    let (cwd, as_json) = match parse_vault_flags(&args[1..]) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("riff verify vault {sub}: {msg}");
            return 2;
        }
    };

    match sub {
        "sync" => cmd_verify_vault_sync(&cwd, as_json),
        "status" => cmd_verify_vault_status(&cwd, as_json),
        "path" => cmd_verify_vault_path(&cwd, as_json),
        other => {
            eprintln!("riff verify vault: unknown subcommand `{other}`\n\n{VERIFY_VAULT_HELP}");
            2
        }
    }
}

fn cmd_verify_vault_path(cwd: &Path, as_json: bool) -> i32 {
    let root = resolve_workspace_root(cwd);
    let (Some(vault_key), Some(vault_dir)) = (repo_vault_key(&root), repo_vault_dir(&root)) else {
        eprintln!(
            "riff verify vault path: cannot compute vault key for {}",
            root.display()
        );
        return 1;
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "workspaceRoot": root.display().to_string(),
                "vaultKey": vault_key,
                "vaultDir": vault_dir.display().to_string(),
            }))
            .unwrap()
        );
    } else {
        println!("{}", vault_dir.display());
    }
    0
}

fn cmd_verify_vault_status(cwd: &Path, as_json: bool) -> i32 {
    let root = resolve_workspace_root(cwd);
    let vault_key = repo_vault_key(&root);
    let vault_dir = repo_vault_dir(&root);

    let verify_resolved = if ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH)).is_ok()
    {
        resolve_verify_toml(&root)
    } else {
        None
    };
    let verify_trusted = verify_resolved.as_ref().is_some_and(|r| {
        read_resolved_file(&root, VERIFY_REL_PATH, r)
            .ok()
            .is_some_and(|bytes| check_verify_trust(&root, &bytes).is_ok())
    });

    let contract_resolved =
        if ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH)).is_ok() {
            resolve_contract_toml(&root)
        } else {
            None
        };
    let contract_locked = contract_resolved.as_ref().is_some_and(|r| {
        read_resolved_file(&root, CONTRACT_REL_PATH, r)
            .ok()
            .is_some_and(|bytes| is_contract_human_locked(&root, &bytes))
    });

    let verify_source = verify_resolved
        .as_ref()
        .map(|r| r.source.as_str())
        .unwrap_or("none");
    let contract_source = contract_resolved
        .as_ref()
        .map(|r| r.source.as_str())
        .unwrap_or("none");

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "workspaceRoot": root.display().to_string(),
                "vaultKey": vault_key,
                "vaultDir": vault_dir.as_ref().map(|p| p.display().to_string()),
                "verify": {
                    "source": verify_source,
                    "path": verify_resolved.as_ref().map(|r| r.path.display().to_string()),
                    "trusted": verify_trusted,
                },
                "contract": {
                    "source": contract_source,
                    "path": contract_resolved.as_ref().map(|r| r.path.display().to_string()),
                    "locked": contract_locked,
                },
            }))
            .unwrap()
        );
    } else {
        println!("Workspace:     {}", root.display());
        if let Some(ref dir) = vault_dir {
            println!("Vault:         {}", dir.display());
        }
        match &verify_resolved {
            Some(r) => println!(
                "verify.toml:   {} ({}{})",
                r.source.as_str(),
                r.path.display(),
                if verify_trusted { "" } else { ", UNTRUSTED" }
            ),
            None => println!("verify.toml:   none"),
        }
        match &contract_resolved {
            Some(r) => println!(
                "contract.toml: {} ({}{})",
                r.source.as_str(),
                r.path.display(),
                if contract_locked { ", locked" } else { "" }
            ),
            None => println!("contract.toml: none"),
        }
    }
    0
}

fn cmd_verify_vault_sync(cwd: &Path, as_json: bool) -> i32 {
    let root = resolve_workspace_root(cwd);
    let local_verify = match ensure_no_symlink_components(&root, Path::new(VERIFY_REL_PATH)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("riff verify vault sync: {e}");
            return 1;
        }
    };
    let verify_bytes = match std::fs::read(&local_verify) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!(
                "riff verify vault sync: missing local {} (create `.riff/verify.toml` first or pass `--dir` pointing to the checkout that has it)",
                local_verify.display()
            );
            return 3;
        }
        Err(e) => {
            eprintln!(
                "riff verify vault sync: cannot read {}: {e}",
                local_verify.display()
            );
            return 1;
        }
    };
    let verify_text = match String::from_utf8(verify_bytes.clone()) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("riff verify vault sync: invalid UTF-8 in `.riff/verify.toml`: {e}");
            return 2;
        }
    };
    if let Err(e) = parse_manifest(&verify_text) {
        eprintln!("riff verify vault sync: {e}");
        return 2;
    }

    let local_contract = match ensure_no_symlink_components(&root, Path::new(CONTRACT_REL_PATH)) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("riff verify vault sync: {e}");
            return 1;
        }
    };
    let contract_payload: Option<(Vec<u8>, bool)> = match std::fs::read(&local_contract) {
        Ok(bytes) => {
            if let Err(e) = check_contract_lock(&root, Some(&bytes)) {
                eprintln!("riff verify vault sync: {e}");
                return 4;
            }
            let text = match String::from_utf8(bytes.clone()) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!(
                        "riff verify vault sync: invalid UTF-8 in `.riff/contract.toml`: {e}"
                    );
                    return 2;
                }
            };
            if let Err(e) = parse_contract(&text) {
                eprintln!("riff verify vault sync: {e}");
                return 2;
            }
            let was_locked = is_contract_human_locked(&root, &bytes);
            Some((bytes, was_locked))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            eprintln!(
                "riff verify vault sync: cannot read {}: {e}",
                local_contract.display()
            );
            return 1;
        }
    };

    let (Some(vault_key), Some(vault_dir)) = (repo_vault_key(&root), repo_vault_dir(&root)) else {
        eprintln!(
            "riff verify vault sync: cannot compute vault key for {}",
            root.display()
        );
        return 1;
    };
    if let Err(e) = riff_core::home::ensure_harnesses_dir()
        .and_then(|_| riff_core::home::ensure_private_dir(&vault_dir))
    {
        eprintln!(
            "riff verify vault sync: cannot create vault dir {}: {e}",
            vault_dir.display()
        );
        return 1;
    }

    let vault_verify_path = vault_dir.join(VAULT_VERIFY_FILENAME);
    if let Err(e) = write_private_file_atomic(&vault_verify_path, &verify_bytes) {
        eprintln!("riff verify vault sync: failed to write vault verify.toml: {e}");
        return 1;
    }
    let verify_sha = match trust_verify_toml(&root, &verify_bytes) {
        Ok(sha) => sha,
        Err(e) => {
            eprintln!("riff verify vault sync: failed to record harness trust: {e}");
            return 1;
        }
    };
    // If syncing from a linked worktree, also anchor trust on the primary checkout
    // (when it has no conflicting local override) so deleting the temporary worktree
    // never drops vault trust on ledger pruning.
    let sibling_main = sibling_main_workspace_root(&root).map(|(_, _, main_ws)| main_ws);
    if let Some(ref main_ws) = sibling_main {
        let main_local_verify = main_ws.join(VERIFY_REL_PATH);
        let conflicts = std::fs::read(&main_local_verify)
            .ok()
            .is_some_and(|existing| existing != verify_bytes);
        if !conflicts {
            let _ = trust_verify_toml(main_ws, &verify_bytes);
        }
    }

    let mut contract_synced = false;
    let mut contract_locked = false;
    let mut vault_contract_path: Option<PathBuf> = None;
    if let Some((contract_bytes, was_locked)) = contract_payload {
        let dest = vault_dir.join(VAULT_CONTRACT_FILENAME);
        if let Err(e) = write_private_file_atomic(&dest, &contract_bytes) {
            eprintln!("riff verify vault sync: failed to write vault contract.toml: {e}");
            return 1;
        }
        contract_synced = true;
        vault_contract_path = Some(dest);
        if was_locked {
            if let Err(e) = lock_contract_toml(&root, &contract_bytes) {
                eprintln!("riff verify vault sync: failed to record contract lock: {e}");
                return 1;
            }
            if let Some(ref main_ws) = sibling_main {
                let main_local_contract = main_ws.join(CONTRACT_REL_PATH);
                let conflicts = std::fs::read(&main_local_contract)
                    .ok()
                    .is_some_and(|existing| existing != contract_bytes);
                if !conflicts {
                    let _ = lock_contract_toml(main_ws, &contract_bytes);
                }
            }
            contract_locked = true;
        }
    }

    let helpers_synced = match sync_vault_helpers(&root, &vault_dir) {
        Ok(list) => list,
        Err(e) => {
            eprintln!("riff verify vault sync: failed to sync helper scripts: {e}");
            return 1;
        }
    };
    let helpers_dir = (!helpers_synced.is_empty()).then(|| vault_dir.join(VAULT_HELPERS_DIRNAME));

    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "synced": true,
                "vaultKey": vault_key,
                "vaultDir": vault_dir.display().to_string(),
                "verifyPath": vault_verify_path.display().to_string(),
                "verifySha256": verify_sha,
                "contractSynced": contract_synced,
                "contractPath": vault_contract_path.as_ref().map(|p| p.display().to_string()),
                "contractLocked": contract_locked,
                "helpersSynced": helpers_synced,
                "helpersDir": helpers_dir.as_ref().map(|p| p.display().to_string()),
            }))
            .unwrap()
        );
    } else {
        println!("{}", vault_dir.display());
    }
    0
}

fn cmd_verify_cache(args: &[String]) -> i32 {
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{VERIFY_CACHE_HELP}");
        return 0;
    }
    let sub = args[0].as_str();
    let (cwd, as_json) = match parse_vault_flags(&args[1..]) {
        Ok(pair) => pair,
        Err(msg) => {
            eprintln!("riff verify cache {sub}: {msg}");
            return 2;
        }
    };

    match sub {
        "status" => match crate::cache::cache_status(&cwd) {
            Ok(st) => {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&st).unwrap());
                } else {
                    println!("Workspace: {}", st.workspace_root);
                    println!("Cache dir: {}", st.cache_dir);
                    println!("Entries:   {}", st.entry_count);
                    println!("Size:      {} bytes", st.total_bytes);
                }
                0
            }
            Err(e) => {
                eprintln!("riff verify cache status: {e}");
                1
            }
        },
        "clear" => match crate::cache::clear_repo_cache(&cwd) {
            Ok((cache_dir, removed, freed)) => {
                let root = resolve_workspace_root(&cwd);
                let repo_key = repo_vault_key(&root);
                if as_json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({
                            "cleared": true,
                            "workspaceRoot": root.display().to_string(),
                            "repoKey": repo_key,
                            "cacheDir": cache_dir.display().to_string(),
                            "removedEntries": removed,
                            "freedBytes": freed,
                        }))
                        .unwrap()
                    );
                } else {
                    println!(
                        "cleared {removed} cached probe {} ({freed} bytes) in {}",
                        if removed == 1 { "entry" } else { "entries" },
                        cache_dir.display()
                    );
                }
                0
            }
            Err(e) => {
                eprintln!("riff verify cache clear: {e}");
                1
            }
        },
        other => {
            eprintln!("riff verify cache: unknown subcommand `{other}`\n\n{VERIFY_CACHE_HELP}");
            2
        }
    }
}

fn cmd_verify_canary(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{VERIFY_CANARY_HELP}");
        return 0;
    }

    let mut name_filter: Option<String> = None;
    let mut force_all = false;
    let mut cwd: Option<PathBuf> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => force_all = true,
            "--json" => as_json = true,
            "--name" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff verify canary: `--name` requires a canary name");
                    return 2;
                };
                if val.trim().is_empty() {
                    eprintln!("riff verify canary: `--name` cannot be empty");
                    return 2;
                }
                name_filter = Some(val.clone());
            }
            "--cwd" | "--dir" => {
                let flag = args[i].as_str();
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("riff verify canary: `{flag}` requires a directory path");
                    return 2;
                };
                cwd = Some(PathBuf::from(val));
            }
            other if other.starts_with("--name=") => {
                let val = &other["--name=".len()..];
                if val.trim().is_empty() {
                    eprintln!("riff verify canary: `--name` cannot be empty");
                    return 2;
                }
                name_filter = Some(val.to_string());
            }
            other if other.starts_with("--cwd=") => {
                cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
            }
            other if other.starts_with("--dir=") => {
                cwd = Some(PathBuf::from(&other["--dir=".len()..]));
            }
            other => {
                eprintln!("riff verify canary: unknown option `{other}`");
                return 2;
            }
        }
        i += 1;
    }

    let resolved_cwd = cwd
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let opts = CanaryOptions {
        name_filter,
        force_all,
    };

    match run_downstream_canaries(&resolved_cwd, &opts) {
        Ok(report) => {
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                print!("{}", render_canary_report(&report));
            }
            if report.passed { 0 } else { 1 }
        }
        Err(err) => {
            if as_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "error": err,
                        "exitCode": 1,
                    }))
                    .unwrap()
                );
            } else {
                eprintln!("riff verify canary: {err}");
            }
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
        let badge = if p.skipped {
            "SKIP"
        } else if p.blocked {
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
        if let Some(ref rem) = p.remediation {
            out.push_str(&format!("         remediation: {rem}\n"));
        }
        if let Some(ref err) = p.stderr_excerpt {
            for line in err.lines().take(12) {
                out.push_str(&format!("         | {line}\n"));
            }
        }
    }
    for v in &receipt.contract_violations {
        out.push_str(&format!("  [CONTRACT] {v}\n"));
    }
    for c in &receipt.unmet_criteria {
        out.push_str(&format!("  [CRITERION] {c}\n"));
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
    mcp_verify_run_with_options(cwd, probe, false)
}

pub fn mcp_verify_run_with_options(
    cwd: &Path,
    probe: Option<&str>,
    force_full: bool,
) -> Result<Value, String> {
    mcp_verify_run_full_options(cwd, probe, force_full, None)
}

pub fn mcp_verify_run_full_options(
    cwd: &Path,
    probe: Option<&str>,
    force_full: bool,
    browser_mode: Option<riff_core::settings::BrowserMode>,
) -> Result<Value, String> {
    mcp_verify_run_with_target_url(cwd, probe, force_full, browser_mode, None)
}

pub fn mcp_verify_run_with_target_url(
    cwd: &Path,
    probe: Option<&str>,
    force_full: bool,
    browser_mode: Option<riff_core::settings::BrowserMode>,
    target_url: Option<&str>,
) -> Result<Value, String> {
    let _ = load_optional_config();
    let receipt = run_verification(
        cwd,
        &RunOptions {
            probe_filter: probe.map(str::to_string),
            session_override: None,
            host_override: None,
            model_override: None,
            force_full,
            no_cache: false,
            tier: None,
            target_url: target_url
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            browser_mode_override: browser_mode,
            cdp_url_override: None,
        },
    )
    .map_err(|e| e.to_string())?;
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

pub fn mcp_verify_review(cwd: &Path, findings_json: Option<&str>) -> Result<Value, String> {
    let _ = load_optional_config();
    let root = resolve_workspace_root(cwd);
    let review_settings = riff_core::runtime::config()
        .and_then(|c| c.verify.as_ref().map(|v| v.review()))
        .unwrap_or_default();
    let receipt = run_independent_review_with_options(
        &root,
        &review_settings,
        &ReviewRunOptions {
            findings_json: findings_json
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            ..Default::default()
        },
    )?;
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

pub fn mcp_contract_task(cwd: &Path, action: &str) -> Result<Value, String> {
    let _ = load_optional_config();
    let root = resolve_workspace_root(cwd);
    match action.trim().to_ascii_lowercase().as_str() {
        "lock" => {
            let path = ensure_no_symlink_components(&root, Path::new(TASK_CONTRACT_REL_PATH))?;
            let bytes = std::fs::read(&path)
                .map_err(|e| format!("cannot read `{TASK_CONTRACT_REL_PATH}`: {e}"))?;
            let text = String::from_utf8(bytes.clone())
                .map_err(|e| format!("`{TASK_CONTRACT_REL_PATH}` is not valid UTF-8: {e}"))?;
            let spec = parse_task_contract(&text)?;
            validate_contract_probe_refs(&root, &spec)?;
            let sha = lock_task_contract(&root, &bytes).map_err(|e| e.to_string())?;
            Ok(json!({
                "action": "lock",
                "present": true,
                "locked": true,
                "path": TASK_CONTRACT_REL_PATH,
                "sha256": sha,
                "goal": spec.goal,
                "criteriaCount": spec.criteria.len(),
            }))
        }
        "clear" => {
            let removed = clear_task_contract(&root)?;
            Ok(json!({
                "action": "clear",
                "removed": removed,
                "present": false,
                "locked": false,
                "path": TASK_CONTRACT_REL_PATH,
            }))
        }
        "status" => {
            let path = task_contract_path(&root);
            let bytes = ensure_no_symlink_components(&root, Path::new(TASK_CONTRACT_REL_PATH))
                .ok()
                .and_then(|p| std::fs::read(&p).ok());
            let present = bytes.is_some();
            let is_locked = bytes
                .as_deref()
                .is_some_and(|b| is_task_contract_locked(&root, b));
            let (locked_sha256, lock_error) =
                match check_task_contract_lock(&root, bytes.as_deref()) {
                    Ok(sha) => (is_locked.then_some(sha).flatten(), None),
                    Err(e) => (None, Some(e.to_string())),
                };
            let parsed = bytes
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
                .and_then(|t| parse_task_contract(t).ok());
            let mut obj = serde_json::Map::new();
            obj.insert("action".into(), json!("status"));
            obj.insert("present".into(), json!(present));
            obj.insert("locked".into(), json!(is_locked && lock_error.is_none()));
            obj.insert("path".into(), json!(TASK_CONTRACT_REL_PATH));
            obj.insert("fileExists".into(), json!(path.is_file()));
            if let Some(sha) = locked_sha256 {
                obj.insert("lockedSha256".into(), json!(sha));
            }
            if let Some(err) = lock_error {
                obj.insert("lockError".into(), json!(err));
            }
            if let Some(spec) = parsed {
                obj.insert("goal".into(), json!(spec.goal));
                obj.insert("criteriaCount".into(), json!(spec.criteria.len()));
            }
            Ok(Value::Object(obj))
        }
        other => Err(format!(
            "unknown `contract_task` action `{other}` (expected `lock`, `clear`, or `status`)"
        )),
    }
}

pub fn mcp_verify_status(cwd: &Path) -> Result<Value, String> {
    let _ = load_optional_config();
    let status = build_verify_status(cwd)?;
    serde_json::to_value(status).map_err(|e| e.to_string())
}

pub fn mcp_contract_check(cwd: &Path) -> Result<Value, String> {
    let _ = load_optional_config();
    let root = resolve_workspace_root(cwd);
    let report = evaluate_and_record_contract_check(&root, None, None, None)?;
    serde_json::to_value(report).map_err(|e| e.to_string())
}

pub fn mcp_insights(cwd: Option<&Path>, days: Option<u32>) -> Result<Value, String> {
    if days == Some(0) {
        return Err("`days` must be a positive integer (>= 1)".into());
    }
    let _ = load_optional_config();
    let report = build_insights_with_options(&InsightsOptions {
        workspace_cwd: cwd,
        days,
    });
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

fn parse_days(raw: &str) -> Result<u32, String> {
    match raw.trim().parse::<u32>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "`--days` requires a positive integer (>= 1), got `{raw}`"
        )),
    }
}

fn parse_positive_usize(flag: &str, raw: &str) -> Result<usize, String> {
    match raw.trim().parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => Err(format!(
            "`{flag}` requires a positive integer (>= 1), got `{raw}`"
        )),
    }
}

#[derive(Default)]
struct CommonFlags {
    probe: Option<String>,
    remote: Option<String>,
    target_url: Option<String>,
    findings_json: Option<String>,
    cdp_url: Option<String>,
    browser_mode: Option<riff_core::settings::BrowserMode>,
    stage: Option<String>,
    base_ref: Option<String>,
    max_lines: Option<usize>,
    cwd: Option<PathBuf>,
    session: Option<String>,
    host: Option<String>,
    model: Option<String>,
    goal: Option<String>,
    days: Option<u32>,
    tier: Option<ProbeTier>,
    json: bool,
    full: bool,
    no_cache: bool,
    headed: bool,
    headless: bool,
    verbose: bool,
    with_fitness: bool,
    auto_merge_eligible: bool,
    trust: bool,
    lock: bool,
    approve_retirement: bool,
    force: bool,
    require_harness: bool,
    skip_staging_check: bool,
    continuity_nudge: bool,
    read_only: bool,
    workspace_only: bool,
}

impl CommonFlags {
    fn browser_mode_override(&self) -> Option<riff_core::settings::BrowserMode> {
        if let Some(m) = self.browser_mode {
            Some(m)
        } else if self.headed {
            Some(riff_core::settings::BrowserMode::Headed)
        } else if self.headless {
            Some(riff_core::settings::BrowserMode::Headless)
        } else {
            None
        }
    }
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
                "--full" => self.full = true,
                "--no-cache" => self.no_cache = true,
                "--headed" => self.headed = true,
                "--headless" => self.headless = true,
                "--verbose" => self.verbose = true,
                "--with-fitness" => self.with_fitness = true,
                "--auto-merge-eligible" => self.auto_merge_eligible = true,
                "--trust" => self.trust = true,
                "--lock" => self.lock = true,
                "--approve-retirement" => self.approve_retirement = true,
                "--force" | "-f" => self.force = true,
                "--require-harness" => self.require_harness = true,
                "--skip-staging-check" => self.skip_staging_check = true,
                "--continuity-nudge" => self.continuity_nudge = true,
                "--read-only" => self.read_only = true,
                "--workspace" => self.workspace_only = true,
                "--findings-json" => {
                    i += 1;
                    self.findings_json = Some(
                        args.get(i)
                            .ok_or_else(|| {
                                "`--findings-json` requires a JSON file path or `-`".to_string()
                            })?
                            .clone(),
                    );
                }
                "--probe" => {
                    i += 1;
                    self.probe = Some(
                        args.get(i)
                            .ok_or_else(|| "`--probe` requires a probe id".to_string())?
                            .clone(),
                    );
                }
                "--remote" => {
                    i += 1;
                    let raw = args.get(i).ok_or_else(|| {
                        "`--remote` requires an SSH host or `auto` (using `verify.remoteRunner.host`)"
                            .to_string()
                    })?;
                    self.remote = Some(parse_remote_flag(raw)?);
                }
                "--target-url" => {
                    i += 1;
                    self.target_url = Some(
                        args.get(i)
                            .ok_or_else(|| "`--target-url` requires a URL".to_string())?
                            .clone(),
                    );
                }
                "--cdp-url" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or_else(|| "`--cdp-url` requires a loopback HTTP URL".to_string())?;
                    if raw.trim().is_empty() {
                        return Err("`--cdp-url` cannot be empty".to_string());
                    }
                    self.cdp_url = Some(raw.clone());
                }
                "--browser-mode" => {
                    i += 1;
                    let raw = args.get(i).ok_or_else(|| {
                        "`--browser-mode` requires `auto`, `headed`, or `headless`".to_string()
                    })?;
                    self.browser_mode = Some(riff_core::settings::BrowserMode::parse_str(raw)?);
                }
                "--tier" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or_else(|| "`--tier` requires `fast` or `full`".to_string())?;
                    self.tier = Some(ProbeTier::parse_str(raw)?);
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
                "--base" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or_else(|| "`--base` requires a Git ref".to_string())?;
                    if raw.trim().is_empty() {
                        return Err("`--base` cannot be empty".to_string());
                    }
                    self.base_ref = Some(raw.clone());
                }
                "--max-lines" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or_else(|| "`--max-lines` requires a positive integer".to_string())?;
                    let parsed = raw
                        .parse::<usize>()
                        .map_err(|_| format!("invalid `--max-lines` value `{raw}`"))?;
                    if parsed == 0 {
                        return Err("`--max-lines` must be >= 1".to_string());
                    }
                    self.max_lines = Some(parsed);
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
                "--host" => {
                    i += 1;
                    self.host = Some(
                        args.get(i)
                            .ok_or_else(|| "`--host` requires a host name".to_string())?
                            .clone(),
                    );
                }
                "--model" => {
                    i += 1;
                    self.model = Some(
                        args.get(i)
                            .ok_or_else(|| "`--model` requires a model name".to_string())?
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
                "--days" => {
                    i += 1;
                    let raw = args
                        .get(i)
                        .ok_or_else(|| "`--days` requires a positive integer (>= 1)".to_string())?;
                    self.days = Some(parse_days(raw)?);
                }
                other if other.starts_with("--probe=") => {
                    self.probe = Some(other["--probe=".len()..].to_string());
                }
                other if other.starts_with("--remote=") => {
                    let raw = &other["--remote=".len()..];
                    self.remote = Some(parse_remote_flag(raw)?);
                }
                other if other.starts_with("--target-url=") => {
                    self.target_url = Some(other["--target-url=".len()..].to_string());
                }
                other if other.starts_with("--findings-json=") => {
                    self.findings_json = Some(other["--findings-json=".len()..].to_string());
                }
                other if other.starts_with("--cdp-url=") => {
                    let raw = &other["--cdp-url=".len()..];
                    if raw.trim().is_empty() {
                        return Err("`--cdp-url` cannot be empty".to_string());
                    }
                    self.cdp_url = Some(raw.to_string());
                }
                other if other.starts_with("--browser-mode=") => {
                    let raw = &other["--browser-mode=".len()..];
                    self.browser_mode = Some(riff_core::settings::BrowserMode::parse_str(raw)?);
                }
                other if other.starts_with("--tier=") => {
                    let raw = &other["--tier=".len()..];
                    self.tier = Some(ProbeTier::parse_str(raw)?);
                }
                other if other.starts_with("--stage=") => {
                    self.stage = Some(other["--stage=".len()..].to_string());
                }
                other if other.starts_with("--base=") => {
                    let raw = &other["--base=".len()..];
                    if raw.trim().is_empty() {
                        return Err("`--base` cannot be empty".to_string());
                    }
                    self.base_ref = Some(raw.to_string());
                }
                other if other.starts_with("--max-lines=") => {
                    let raw = &other["--max-lines=".len()..];
                    let parsed = raw
                        .parse::<usize>()
                        .map_err(|_| format!("invalid `--max-lines` value `{raw}`"))?;
                    if parsed == 0 {
                        return Err("`--max-lines` must be >= 1".to_string());
                    }
                    self.max_lines = Some(parsed);
                }
                other if other.starts_with("--cwd=") => {
                    self.cwd = Some(PathBuf::from(&other["--cwd=".len()..]));
                }
                other if other.starts_with("--session=") => {
                    self.session = Some(other["--session=".len()..].to_string());
                }
                other if other.starts_with("--host=") => {
                    self.host = Some(other["--host=".len()..].to_string());
                }
                other if other.starts_with("--model=") => {
                    self.model = Some(other["--model=".len()..].to_string());
                }
                other if other.starts_with("--goal=") => {
                    self.goal = Some(other["--goal=".len()..].to_string());
                }
                other if other.starts_with("--days=") => {
                    self.days = Some(parse_days(&other["--days=".len()..])?);
                }
                other => return Err(format!("unknown option `{other}`")),
            }
            i += 1;
        }
        if self.headed && self.headless {
            return Err("cannot combine `--headed` and `--headless`".to_string());
        }
        if self.browser_mode.is_some() && (self.headed || self.headless) {
            return Err(
                "cannot combine `--browser-mode` with `--headed` or `--headless`".to_string(),
            );
        }
        if self.full && self.tier == Some(ProbeTier::Fast) {
            return Err("cannot combine `--tier fast` with `--full`".to_string());
        }
        if self.remote.is_some() {
            if self.target_url.is_some() {
                return Err("cannot combine `--remote` with `--target-url`".to_string());
            }
            if self.cdp_url.is_some() || self.headed || self.headless || self.browser_mode.is_some()
            {
                return Err(
                    "cannot combine `--remote` with local browser options (`--headed`, `--headless`, `--browser-mode`, `--cdp-url`)"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

fn parse_remote_flag(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Err(
            "`--remote` requires a non-empty SSH host or `auto` (using `verify.remoteRunner.host`)"
                .to_string(),
        );
    }
    if raw.eq_ignore_ascii_case("auto") {
        return Ok("auto".to_string());
    }
    validate_ssh_host(raw)?;
    Ok(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trust::trust_verify_toml;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};

    #[test]
    fn compact_verify_status_json_omits_probes_while_verbose_payload_preserves_them() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-status-compact");
        let ws = scratch_dir("cli-status-compact-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = r#"
version = 1
[[probes]]
id = "p1"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();
        run_verification(&ws, &RunOptions::default()).unwrap();

        let status = build_verify_status(&ws).unwrap();
        let compact = compact_verify_status_json(&status);
        let verbose = serde_json::to_value(&status).unwrap();

        assert_eq!(compact["receiptFresh"], true);
        assert_eq!(compact["verdict"], "PASS");
        assert_eq!(compact["passedProbes"], 1);
        assert_eq!(compact["failedProbes"], 0);
        assert_eq!(compact["skippedProbes"], 0);
        assert!(compact.get("latestReceipt").is_none());
        assert_eq!(
            verbose["latestReceipt"]["probes"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn insights_cli_parses_and_validates_days_flag_and_mcp_insights_includes_by_project() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-insights-days");

        let mut f1 = CommonFlags::default();
        f1.parse(&["--days".into(), "7".into()]).unwrap();
        assert_eq!(f1.days, Some(7));

        let mut f2 = CommonFlags::default();
        f2.parse(&["--days=1".into()]).unwrap();
        assert_eq!(f2.days, Some(1));

        for bad in [
            vec!["--days".into()],
            vec!["--days".into(), "0".into()],
            vec!["--days=0".into()],
            vec!["--days".into(), "-3".into()],
            vec!["--days=abc".into()],
        ] {
            let mut f = CommonFlags::default();
            assert!(f.parse(&bad).is_err(), "expected error for {bad:?}");
            assert_eq!(run_insights_cli(bad), 2);
        }

        assert!(mcp_insights(None, Some(0)).is_err());

        let ws = scratch_dir("cli-insights-proj").join("demo-service");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();
        run_verification(&ws, &RunOptions::default()).unwrap();

        assert_eq!(
            run_insights_cli(vec!["--days".into(), "7".into(), "--json".into()]),
            0
        );
        let val = mcp_insights(None, Some(7)).unwrap();
        assert_eq!(val["daysFilter"], 7);
        assert_eq!(val["totalEvents"], 1);
        let projects = val["byProject"].as_array().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["project"], "demo-service");
    }

    #[test]
    fn verify_cli_parses_host_and_model_flags_and_stamps_run_and_gate_telemetry() {
        use riff_core::telemetry::read_events;
        use riff_core::test_env::EnvVarGuard;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-host-model");
        let _riff = EnvVarGuard::unset("RIFF_SESSION");
        let _codex = EnvVarGuard::unset("CODEX_SESSION_ID");
        let _agy = EnvVarGuard::unset("ANTIGRAVITY_CONVERSATION_ID");
        let _host = EnvVarGuard::unset("RIFF_HOST");
        let _model = EnvVarGuard::unset("RIFF_MODEL");

        let mut f1 = CommonFlags::default();
        f1.parse(&[
            "--host".into(),
            "pi".into(),
            "--model".into(),
            "tokenflow/gpt-6.3-astra".into(),
        ])
        .unwrap();
        assert_eq!(f1.host.as_deref(), Some("pi"));
        assert_eq!(f1.model.as_deref(), Some("tokenflow/gpt-6.3-astra"));

        let mut f2 = CommonFlags::default();
        f2.parse(&["--host=codex".into(), "--model=gpt-6.3-astra".into()])
            .unwrap();
        assert_eq!(f2.host.as_deref(), Some("codex"));
        assert_eq!(f2.model.as_deref(), Some("gpt-6.3-astra"));

        assert_eq!(run_verify_cli(vec!["run".into(), "--host".into()]), 2);
        assert_eq!(run_verify_cli(vec!["run".into(), "--model".into()]), 2);

        let ws = scratch_dir("cli-host-model-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = r#"
version = 1
[[probes]]
id = "ok"
kind = "command"
cmd = "echo ok"
stdout_contains = ["ok"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        let cwd_str = ws.to_string_lossy().into_owned();
        assert_eq!(
            run_verify_cli(vec![
                "run".into(),
                "--cwd".into(),
                cwd_str.clone(),
                "--session".into(),
                "pi-s1".into(),
                "--host".into(),
                "pi".into(),
                "--model".into(),
                "tokenflow/gpt-6.3-astra".into(),
                "--json".into(),
            ]),
            0
        );
        assert_eq!(
            run_verify_cli(vec![
                "gate".into(),
                "--stage".into(),
                "ci".into(),
                "--cwd".into(),
                cwd_str,
                "--session".into(),
                "pi-s1".into(),
                "--host=pi".into(),
                "--model=tokenflow/gpt-6.3-astra".into(),
                "--json".into(),
            ]),
            0
        );

        let events = read_events(Some(&workspace_id(&ws)));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, EventKind::VerifyRun);
        assert_eq!(events[0].host.as_deref(), Some("pi"));
        assert_eq!(events[0].model.as_deref(), Some("tokenflow/gpt-6.3-astra"));
        assert_eq!(events[1].kind, EventKind::GateCheck);
        assert_eq!(events[1].host.as_deref(), Some("pi"));
        assert_eq!(events[1].model.as_deref(), Some("tokenflow/gpt-6.3-astra"));
    }

    #[test]
    fn contract_check_splits_criteria_unmet_and_contract_violation_tags_and_renders_receipt() {
        use riff_core::telemetry::read_events;
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-contract-split");
        let ws = scratch_dir("cli-contract-split-ws");
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@example.com"])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&ws)
            .status()
            .unwrap();

        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("app.txt"), "PASS\n").unwrap();
        let verify = r#"version = 1
[[probes]]
id = "unit-tests"
kind = "file"
path = "app.txt"
contains = ["PASS"]
"#;
        let contract = r#"version = 1
goal = "Split criteria_unmet and contract_violation in CLI"

[boundaries]
allowed_globs = ["app.txt"]

[[criteria]]
id = "C1"
requirement = "Unit tests pass"
probes = ["unit-tests"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), verify).unwrap();
        std::fs::write(ws.join(".riff/contract.toml"), contract).unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&ws)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&ws)
            .status()
            .unwrap();
        trust_verify_toml(&ws, verify.as_bytes()).unwrap();

        // 1. Missing receipt -> `contract check` fails with `contract_violation` (NOT `criteria_unmet`).
        let r_missing = evaluate_and_record_contract_check(&ws, None, None, None).unwrap();
        assert!(!r_missing.passed);
        assert!(!r_missing.violations.is_empty());
        assert!(r_missing.unmet_criteria.is_empty());
        let events = read_events(Some(&workspace_id(&ws)));
        let ev_missing = events.last().expect("missing event");
        assert_eq!(ev_missing.kind, EventKind::ContractCheck);
        assert!(ev_missing.tags.iter().any(|t| t == "contract_violation"));
        assert!(!ev_missing.tags.iter().any(|t| t == "criteria_unmet"));

        // 2. Failing probe -> `contract check` fails with `criteria_unmet` (NOT `contract_violation`).
        std::fs::write(ws.join("app.txt"), "BROKEN\n").unwrap();
        let rec = run_verification(&ws, &RunOptions::default()).unwrap();
        assert_eq!(rec.verdict, Verdict::Fail);
        let md = render_receipt_markdown(&rec);
        assert!(md.contains("[CRITERION]"), "{md}");
        assert!(!md.contains("[CONTRACT]"), "{md}");

        let status = build_verify_status(&ws).unwrap();
        let compact = compact_verify_status_json(&status);
        assert_eq!(compact["unmetCriteriaCount"], 1);
        assert!(compact.get("contractViolationCount").is_none());

        let r_probe = evaluate_and_record_contract_check(&ws, None, None, None).unwrap();
        assert!(!r_probe.passed);
        assert!(r_probe.violations.is_empty());
        assert_eq!(r_probe.unmet_criteria.len(), 1);
        let events = read_events(Some(&workspace_id(&ws)));
        let ev_probe = events.last().expect("probe event");
        assert_eq!(ev_probe.kind, EventKind::ContractCheck);
        assert!(ev_probe.tags.iter().any(|t| t == "criteria_unmet"));
        assert!(!ev_probe.tags.iter().any(|t| t == "contract_violation"));
    }

    #[test]
    fn verify_cli_parses_browser_mode_flags_and_rejects_conflicting_combinations() {
        use riff_core::settings::BrowserMode;

        for (args, expected) in [
            (vec!["--browser-mode", "auto"], Some(BrowserMode::Auto)),
            (vec!["--browser-mode=headed"], Some(BrowserMode::Headed)),
            (vec!["--browser-mode=headless"], Some(BrowserMode::Headless)),
            (vec!["--headed"], Some(BrowserMode::Headed)),
            (vec!["--headless"], Some(BrowserMode::Headless)),
            (vec![], None),
        ] {
            let mut f = CommonFlags::default();
            let owned: Vec<String> = args.into_iter().map(str::to_string).collect();
            f.parse(&owned).unwrap();
            assert_eq!(f.browser_mode_override(), expected);
        }

        for bad in [
            vec!["--headed", "--headless"],
            vec!["--browser-mode", "auto", "--headed"],
            vec!["--browser-mode=headless", "--headless"],
            vec!["--browser-mode", "invalid"],
            vec!["--cdp-url", ""],
            vec!["--tier", "invalid"],
            vec!["--tier", "fast", "--full"],
        ] {
            let mut f = CommonFlags::default();
            let owned: Vec<String> = bad.into_iter().map(str::to_string).collect();
            assert!(f.parse(&owned).is_err(), "expected error for {owned:?}");
        }

        for (args, expected) in [
            (vec!["--tier", "fast"], Some(ProbeTier::Fast)),
            (vec!["--tier=full"], Some(ProbeTier::Full)),
            (vec!["--tier", "full", "--full"], Some(ProbeTier::Full)),
        ] {
            let mut f = CommonFlags::default();
            let owned: Vec<String> = args.into_iter().map(str::to_string).collect();
            f.parse(&owned).unwrap();
            assert_eq!(f.tier, expected);
        }
    }

    #[test]
    fn verify_bundle_and_task_lock_probe_validation_work_end_to_end() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-bundle-tasklock");
        let ws = scratch_dir("cli-bundle-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("app.txt"), "ok\n").unwrap();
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
        let cwd_str = ws.to_string_lossy().into_owned();

        // 1. `task-lock` rejects `probe = "missing"` when `.riff/verify.toml` does not exist.
        std::fs::write(
            ws.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"test\"\n[[criteria]]\nid = \"T1\"\nrequirement = \"req\"\nprobe = \"missing\"\n",
        )
        .unwrap();
        assert_eq!(
            run_contract_cli(vec!["task-lock".into(), "--cwd".into(), cwd_str.clone()]),
            2
        );

        // 2. Add `.riff/verify.toml` with probe `unit`, trust & run it; `task-lock` still rejects `missing`!
        let manifest = "version = 1\n[[probes]]\nid = \"unit\"\nkind = \"command\"\ncmd = \"echo ok\"\nstdout_contains = [\"ok\"]\n";
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();
        assert_eq!(
            run_contract_cli(vec!["task-lock".into(), "--cwd".into(), cwd_str.clone()]),
            2
        );

        // 3. Valid `probe = "unit"` locks cleanly; run verify + review + bundle!
        std::fs::write(
            ws.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"test\"\n[[criteria]]\nid = \"T1\"\nrequirement = \"unit passes\"\nprobe = \"unit\"\n",
        )
        .unwrap();
        assert_eq!(
            run_contract_cli(vec!["task-lock".into(), "--cwd".into(), cwd_str.clone()]),
            0
        );
        assert_eq!(
            run_verify_cli(vec!["run".into(), "--cwd".into(), cwd_str.clone()]),
            0
        );
        assert_eq!(
            run_verify_cli(vec!["review".into(), "--cwd".into(), cwd_str.clone()]),
            0
        );
        assert_eq!(
            run_verify_cli(vec!["bundle".into(), "--cwd".into(), cwd_str.clone()]),
            0
        );
        assert_eq!(
            run_verify_cli(vec![
                "bundle".into(),
                "--cwd".into(),
                cwd_str.clone(),
                "--json".into(),
            ]),
            0
        );

        let bundle = build_verification_bundle(&ws).unwrap();
        assert!(bundle.receipt_fresh);
        assert!(bundle.contract.present && bundle.contract.passed);
        assert!(bundle.review.present && bundle.review.fresh);
        assert!(
            bundle.artifacts.iter().any(|a| a.ends_with("receipt.json")),
            "{:?}",
            bundle.artifacts
        );
        assert!(
            bundle
                .artifacts
                .iter()
                .any(|a| a == ".riff/evidence/review.json"),
            "{:?}",
            bundle.artifacts
        );
        let md = render_bundle_markdown(&bundle);
        assert!(md.contains("## Verification Proof-of-Work"), "{md}");
        assert!(md.contains("- **Verification:** `PASS`"), "{md}");
        assert!(md.contains("- **Contract:** `PASS`"), "{md}");
        assert!(md.contains("- **Review:** `PASS`"), "{md}");
        assert!(md.contains("- **Artifacts:**"), "{md}");
    }

    #[test]
    fn contract_lock_cli_enforces_human_only_approve_retirement_flag() {
        use crate::trust::{
            AGENT_SESSION_ENV_VARS, is_contract_human_locked, is_retired_globs_human_approved,
        };
        use riff_core::test_env::EnvVarGuard;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-approve-retirement");
        let _env_guards: Vec<EnvVarGuard> = AGENT_SESSION_ENV_VARS
            .iter()
            .map(|name| EnvVarGuard::unset(name))
            .collect();

        let ws = scratch_dir("cli-approve-retirement-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let contract = r#"version = 1
goal = "Retire legacy tests"
[boundaries]
retired_globs = ["tests/legacy/**"]
"#;
        std::fs::write(ws.join(".riff/contract.toml"), contract).unwrap();
        let cwd_str = ws.to_string_lossy().into_owned();

        // 1. Ordinary `riff contract lock` locks contract hash but does NOT approve `retired_globs`.
        assert_eq!(
            run_contract_cli(vec!["lock".into(), "--cwd".into(), cwd_str.clone()]),
            0
        );
        assert!(is_contract_human_locked(&ws, contract.as_bytes()));
        assert!(!is_retired_globs_human_approved(&ws, contract.as_bytes()));

        // 2. Inside an agent session, `--approve-retirement` fails closed with non-zero exit.
        {
            let _agent = EnvVarGuard::set("RIFF_AGENT", "claude");
            assert_eq!(
                run_contract_cli(vec![
                    "lock".into(),
                    "--approve-retirement".into(),
                    "--cwd".into(),
                    cwd_str.clone(),
                ]),
                1
            );
            assert!(!is_retired_globs_human_approved(&ws, contract.as_bytes()));
        }

        // 3. Outside any agent session, `--approve-retirement` succeeds and approves `retired_globs`.
        assert_eq!(
            run_contract_cli(vec![
                "lock".into(),
                "--approve-retirement".into(),
                "--cwd".into(),
                cwd_str,
            ]),
            0
        );
        assert!(is_retired_globs_human_approved(&ws, contract.as_bytes()));
    }

    #[test]
    fn vault_sync_worktree_inheritance_local_override_and_tamper_detection_end_to_end() {
        use crate::contract::evaluate_contract;
        use crate::gate::{GateDecision, GateStage, evaluate_gate};
        use crate::trust::{TrustError, check_verify_trust};
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-vault-e2e");

        let main_wt = scratch_dir("cli-vault-main");
        let wt_parent = scratch_dir("cli-vault-wts");
        let wt1 = wt_parent.join("feat-vault");

        std::fs::create_dir_all(main_wt.join("src")).unwrap();
        std::fs::write(
            main_wt.join("src/app.rs"),
            "pub fn tag() -> &'static str { \"VAULT_OK\" }\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "src/app.rs"],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        // Keep `.riff/` completely out of Git (clean-git workflow).
        std::fs::write(main_wt.join(".git/info/exclude"), ".riff/\n").unwrap();

        let verify_toml = r#"version = 1
[[probes]]
id = "vault-probe"
kind = "file"
path = "src/app.rs"
contains = ["VAULT_OK"]
"#;
        let contract_toml = r#"version = 1
goal = "Verify via host vault across every worktree"

[boundaries]
allowed_globs = ["src/**"]

[[criteria]]
id = "C1"
requirement = "vault-probe passes"
probes = ["vault-probe"]
"#;
        std::fs::create_dir_all(main_wt.join(".riff")).unwrap();
        std::fs::write(main_wt.join(".riff/verify.toml"), verify_toml).unwrap();
        std::fs::write(main_wt.join(".riff/contract.toml"), contract_toml).unwrap();
        lock_contract_toml(&main_wt, contract_toml.as_bytes()).unwrap();

        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/vault",
                    &wt1.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        let main_str = main_wt.to_string_lossy().into_owned();
        let wt1_str = wt1.to_string_lossy().into_owned();

        // 1. Help text exposes `vault`, and `vault path` / `vault status` succeed.
        assert!(VERIFY_HELP.contains("vault"));
        assert_eq!(run_verify_cli(vec!["vault".into(), "--help".into()]), 0);
        assert_eq!(
            run_verify_cli(vec![
                "vault".into(),
                "path".into(),
                "--dir".into(),
                main_str.clone()
            ]),
            0
        );
        assert_eq!(
            run_verify_cli(vec![
                "vault".into(),
                "status".into(),
                "--dir".into(),
                wt1_str.clone()
            ]),
            0
        );

        // 2. `riff verify vault sync --dir <main>` copies into `$RIFF_HOME/harnesses/<key>/`
        //    with private permissions (0600), records trust, and preserves contract lock.
        assert_eq!(
            run_verify_cli(vec![
                "vault".into(),
                "sync".into(),
                "--dir".into(),
                main_str.clone(),
            ]),
            0
        );

        let vault_dir = repo_vault_dir(&main_wt).expect("vault dir");
        assert_eq!(repo_vault_dir(&wt1).as_ref(), Some(&vault_dir));
        let vault_verify = vault_dir.join(VAULT_VERIFY_FILENAME);
        let vault_contract = vault_dir.join(VAULT_CONTRACT_FILENAME);
        assert!(vault_verify.is_file());
        assert!(vault_contract.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let v_mode = std::fs::metadata(&vault_verify)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let c_mode = std::fs::metadata(&vault_contract)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                v_mode, 0o600,
                "vault verify.toml must be 0600, got {v_mode:o}"
            );
            assert_eq!(
                c_mode, 0o600,
                "vault contract.toml must be 0600, got {c_mode:o}"
            );
        }

        // 3. Remove local `.riff/` completely from main checkout — ZERO `.riff/` in either checkout!
        std::fs::remove_dir_all(main_wt.join(".riff")).unwrap();
        assert!(!main_wt.join(".riff").exists());
        assert!(!wt1.join(".riff").exists());

        // 4. BOTH main checkout AND linked worktree resolve from Vault, report `vault`
        //    in `build_verify_status`, and pass `run_verification` + `contract` + `gate`!
        for (label, dir, dir_str) in [("main", &main_wt, &main_str), ("wt1", &wt1, &wt1_str)] {
            assert_eq!(
                resolve_verify_toml(dir).unwrap().source,
                HarnessSource::Vault,
                "{label} verify should come from Vault"
            );
            assert_eq!(
                resolve_contract_toml(dir).unwrap().source,
                HarnessSource::Vault,
                "{label} contract should come from Vault"
            );

            let st = build_verify_status(dir).unwrap();
            assert!(st.harness_present && st.harness_trusted);
            assert_eq!(st.harness_source, Some(HarnessSource::Vault));
            assert!(st.contract_present);
            assert_eq!(st.contract_source, Some(HarnessSource::Vault));
            let compact = compact_verify_status_json(&st);
            assert_eq!(compact["harnessSource"], "vault");
            assert_eq!(compact["contractSource"], "vault");

            // Unverified code edit blocks Stop gate and mentions `vault`.
            std::fs::write(
                dir.join("src/app.rs"),
                format!("pub fn tag() -> &'static str {{ \"VAULT_OK_{label}\" }}\n"),
            )
            .unwrap();
            let pre_gate = evaluate_gate(dir, GateStage::Stop, Some(label), false);
            assert!(
                pre_gate.is_blocking(),
                "{label} gate should block before verify: {pre_gate:?}"
            );

            let rec = run_verification(dir, &RunOptions::default()).unwrap();
            assert_eq!(rec.verdict, Verdict::Pass, "{label} verify failed: {rec:?}");

            let snap = compute_digest(dir).unwrap();
            let c_rep = evaluate_contract(&snap, Some(&rec), true);
            assert!(c_rep.passed, "{label} contract failed: {c_rep:?}");
            assert_eq!(c_rep.contract_source, Some(HarnessSource::Vault));

            let gate_dec = evaluate_gate(dir, GateStage::Stop, Some(label), false);
            let GateDecision::Allow { note } = gate_dec else {
                panic!("{label} gate should allow after PASS, got: {gate_dec:?}");
            };
            assert!(note.contains("vault"), "{label} gate note={note}");

            assert_eq!(
                run_verify_cli(vec![
                    "vault".into(),
                    "status".into(),
                    "--dir".into(),
                    dir_str.clone(),
                    "--json".into(),
                ]),
                0
            );
            assert_eq!(
                run_verify_cli(vec!["status".into(), "--cwd".into(), dir_str.clone(),]),
                0
            );
        }

        // 5. `validate_contract_probe_refs` (e.g. `riff contract task-lock`) works in wt1
        //    even when `verify.toml` lives only in the Vault!
        std::fs::create_dir_all(wt1.join(".riff")).unwrap();
        std::fs::write(
            wt1.join(".riff/task-contract.toml"),
            "version = 1\ngoal = \"task\"\n[[criteria]]\nid = \"T1\"\nrequirement = \"vault probe\"\nprobe = \"vault-probe\"\n",
        )
        .unwrap();
        assert_eq!(
            run_contract_cli(vec!["task-lock".into(), "--cwd".into(), wt1_str.clone()]),
            0
        );
        assert_eq!(
            run_contract_cli(vec!["task-clear".into(), "--cwd".into(), wt1_str.clone()]),
            0
        );

        // 6. Local override in wt1 takes precedence over Vault!
        let local_override = r#"version = 1
[[probes]]
id = "local-override-probe"
kind = "command"
cmd = "echo override-ok"
stdout_contains = ["override-ok"]
"#;
        std::fs::write(wt1.join(".riff/verify.toml"), local_override).unwrap();
        assert_eq!(
            resolve_verify_toml(&wt1).unwrap().source,
            HarnessSource::Local
        );
        // Untrusted local override fails closed with ModifiedHarness until explicitly trusted.
        assert!(matches!(
            run_verification(&wt1, &RunOptions::default()),
            Err(VerifyRunError::Trust(TrustError::ModifiedHarness { .. }))
        ));
        // Explicitly trusting the local override lets wt1 run it while main still uses Vault!
        assert_eq!(
            run_verify_cli(vec!["trust".into(), "--cwd".into(), wt1_str.clone()]),
            0
        );
        let override_rec = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(override_rec.probes[0].id, "local-override-probe");
        assert!(override_rec.probes[0].passed);
        assert_eq!(
            resolve_verify_toml(&main_wt).unwrap().source,
            HarnessSource::Vault
        );
        assert_eq!(
            run_verification(&main_wt, &RunOptions::default())
                .unwrap()
                .verdict,
            Verdict::Pass
        );

        // Remove wt1 local override so wt1 goes back to Vault.
        std::fs::remove_file(wt1.join(".riff/verify.toml")).unwrap();
        assert_eq!(
            resolve_verify_toml(&wt1).unwrap().source,
            HarnessSource::Vault
        );

        // 7. Modifying Vault `verify.toml` directly without re-trusting fails closed with
        //    `ModifiedHarness` in BOTH main checkout and linked worktree!
        let modified_vault = r#"version = 1
[[probes]]
id = "vault-probe"
kind = "command"
cmd = "echo sneaky-vault-edit"
stdout_contains = ["sneaky-vault-edit"]
"#;
        std::fs::write(&vault_verify, modified_vault).unwrap();
        for (label, dir) in [("main", &main_wt), ("wt1", &wt1)] {
            assert!(
                matches!(
                    check_verify_trust(dir, modified_vault.as_bytes()),
                    Err(TrustError::ModifiedHarness { .. })
                ),
                "{label} must reject untrusted Vault modification with ModifiedHarness"
            );
            assert!(
                matches!(
                    run_verification(dir, &RunOptions::default()),
                    Err(VerifyRunError::Trust(TrustError::ModifiedHarness { .. }))
                ),
                "{label} run_verification must fail closed on modified Vault verify.toml"
            );
            let gate_block = evaluate_gate(dir, GateStage::Stop, Some("vault-tamper"), false);
            assert!(
                gate_block.is_blocking(),
                "{label} gate must block on modified Vault verify.toml: {gate_block:?}"
            );
        }

        // 8. Re-trusting from a worktree with NO local `.riff/verify.toml` resolves Vault
        //    via `riff verify trust` and restores verification cleanly!
        assert_eq!(
            run_verify_cli(vec!["trust".into(), "--cwd".into(), wt1_str.clone()]),
            0
        );
        let rec_after_retrust = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(rec_after_retrust.verdict, Verdict::Pass);

        // 9. Modifying locked Vault `contract.toml` fails closed with TamperedContract!
        std::fs::write(
            &vault_contract,
            "version = 1\ngoal = \"weakened vault contract\"\n",
        )
        .unwrap();
        for (label, dir) in [("main", &main_wt), ("wt1", &wt1)] {
            let snap = compute_digest(dir).unwrap();
            let rep = evaluate_contract(&snap, None, false);
            assert!(
                !rep.passed
                    && rep
                        .violations
                        .iter()
                        .any(|v| v.contains("modified after `riff contract lock`")),
                "{label} must reject tampered Vault contract.toml: {rep:?}"
            );
        }
    }

    #[test]
    fn verify_cache_cli_status_clear_and_no_cache_flag_end_to_end() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-cache-e2e");

        let ws = scratch_dir("cli-cache-ws");
        let counter_dir = scratch_dir("cli-cache-counter");
        let counter_file = counter_dir.join("runs.log");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();

        let verify_toml = format!(
            r#"version = 1

[[probes]]
id = "cached-cli-probe"
kind = "command"
cmd = "printf 'run\n' >> '{}' && echo cli-ok"
cache = true
inputs = ["src/**"]
stdout_contains = ["cli-ok"]
"#,
            counter_file.display()
        );
        std::fs::write(ws.join(".riff/verify.toml"), &verify_toml).unwrap();
        trust_verify_toml(&ws, verify_toml.as_bytes()).unwrap();

        let ws_str = ws.to_string_lossy().into_owned();
        let count_runs = || {
            std::fs::read_to_string(&counter_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        };

        assert!(VERIFY_HELP.contains("cache"));
        assert!(VERIFY_HELP.contains("--no-cache"));
        assert_eq!(run_verify_cli(vec!["cache".into(), "--help".into()]), 0);
        assert_eq!(run_verify_cli(vec!["cache".into(), "bogus".into()]), 2);

        // 1. Before any run: cache status reports 0 entries.
        assert_eq!(
            run_verify_cli(vec![
                "cache".into(),
                "status".into(),
                "--dir".into(),
                ws_str.clone(),
            ]),
            0
        );
        assert_eq!(crate::cache::cache_status(&ws).unwrap().entry_count, 0);

        // 2. First `riff verify run` populates cache; second hits cache!
        assert_eq!(
            run_verify_cli(vec!["run".into(), "--cwd".into(), ws_str.clone()]),
            0
        );
        assert_eq!(count_runs(), 1);
        let st1 = crate::cache::cache_status(&ws).unwrap();
        assert_eq!(st1.entry_count, 1);
        assert!(st1.total_bytes > 0);
        assert_eq!(
            run_verify_cli(vec![
                "cache".into(),
                "status".into(),
                "--cwd".into(),
                ws_str.clone(),
                "--json".into(),
            ]),
            0
        );

        assert_eq!(
            run_verify_cli(vec!["run".into(), "--cwd".into(), ws_str.clone()]),
            0
        );
        assert_eq!(count_runs(), 1, "second run must hit cache");

        // 3. `riff verify --no-cache` (default subcommand) AND `riff verify run --no-cache` bypass cache!
        assert_eq!(
            run_verify_cli(vec!["--no-cache".into(), "--cwd".into(), ws_str.clone(),]),
            0
        );
        assert_eq!(count_runs(), 2, "--no-cache must bypass cache");

        // 4. `riff verify cache clear` removes cached entries cleanly.
        assert_eq!(
            run_verify_cli(vec![
                "cache".into(),
                "clear".into(),
                "--dir".into(),
                ws_str.clone(),
                "--json".into(),
            ]),
            0
        );
        let st_cleared = crate::cache::cache_status(&ws).unwrap();
        assert_eq!(st_cleared.entry_count, 0);
        assert_eq!(st_cleared.total_bytes, 0);

        // 5. Next `riff verify run` misses cache and re-executes command.
        assert_eq!(
            run_verify_cli(vec!["run".into(), "--cwd".into(), ws_str]),
            0
        );
        assert_eq!(count_runs(), 3);
        assert_eq!(crate::cache::cache_status(&ws).unwrap().entry_count, 1);
    }

    #[test]
    fn vault_sync_copies_safe_helpers_ignores_secrets_and_exports_riff_harness_dir_in_worktree() {
        use std::process::Command;

        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-vault-helpers");

        let main_wt = scratch_dir("cli-vault-helpers-main");
        let wt_parent = scratch_dir("cli-vault-helpers-wts");
        let wt1 = wt_parent.join("wt-helper");

        std::fs::create_dir_all(main_wt.join("src")).unwrap();
        std::fs::write(main_wt.join("src/app.txt"), "hello\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "src/app.txt"],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                Command::new("git")
                    .args(&args)
                    .current_dir(&main_wt)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        std::fs::write(main_wt.join(".git/info/exclude"), ".riff/\n").unwrap();

        let riff_dir = main_wt.join(".riff");
        std::fs::create_dir_all(riff_dir.join("evidence")).unwrap();
        std::fs::create_dir_all(riff_dir.join("tmp")).unwrap();
        std::fs::write(
            riff_dir.join("smoke.mjs"),
            "// safe helper script\nexport const OK = true;\n",
        )
        .unwrap();
        std::fs::write(
            riff_dir.join("check.sh"),
            "#!/bin/sh\nset -e\ntest -n \"$RIFF_HARNESS_DIR\"\ntest -f \"$RIFF_HARNESS_DIR/smoke.mjs\"\necho \"HARNESS_HELPER_OK:$RIFF_HARNESS_DIR\"\n",
        )
        .unwrap();
        std::fs::write(riff_dir.join(".env"), "API_KEY=supersecret\n").unwrap();
        std::fs::write(riff_dir.join("local.env.sh"), "export SECRET=1\n").unwrap();
        std::fs::write(riff_dir.join("state.json"), "{}\n").unwrap();
        std::fs::write(riff_dir.join("debug.log"), "secret log\n").unwrap();
        std::fs::write(riff_dir.join("evidence/latest.json"), "{}\n").unwrap();
        std::fs::write(riff_dir.join("tmp/scratch.mjs"), "tmp\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            std::fs::set_permissions(
                riff_dir.join("check.sh"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            symlink("/etc/hosts", riff_dir.join("link.mjs")).unwrap();
        }

        let verify_toml = r#"version = 1

[[probes]]
id = "helper-probe"
kind = "command"
cmd = "sh \"${RIFF_HARNESS_DIR}/check.sh\""
stdout_contains = ["HARNESS_HELPER_OK:"]
"#;
        std::fs::write(riff_dir.join("verify.toml"), verify_toml).unwrap();

        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat/helpers",
                    &wt1.to_string_lossy(),
                ])
                .current_dir(&main_wt)
                .status()
                .unwrap()
                .success()
        );

        let main_str = main_wt.to_string_lossy().into_owned();
        assert_eq!(
            run_verify_cli(vec![
                "vault".into(),
                "sync".into(),
                "--dir".into(),
                main_str,
                "--json".into(),
            ]),
            0
        );

        let vault_dir = repo_vault_dir(&main_wt).expect("vault dir");
        let helpers_dir = vault_dir.join(VAULT_HELPERS_DIRNAME);
        assert!(helpers_dir.join("smoke.mjs").is_file());
        assert!(helpers_dir.join("check.sh").is_file());
        assert!(!helpers_dir.join(".env").exists());
        assert!(!helpers_dir.join("local.env.sh").exists());
        assert!(!helpers_dir.join("state.json").exists());
        assert!(!helpers_dir.join("debug.log").exists());
        assert!(!helpers_dir.join("evidence").exists());
        assert!(!helpers_dir.join("tmp").exists());
        assert!(!helpers_dir.join("link.mjs").exists());

        // Delete local `.riff/` from main checkout completely so `wt1` runs purely from Vault!
        std::fs::remove_dir_all(&riff_dir).unwrap();
        assert!(!main_wt.join(".riff").exists());
        assert!(!wt1.join(".riff").exists());

        let rec = run_verification(&wt1, &RunOptions::default()).unwrap();
        assert_eq!(rec.verdict, Verdict::Pass, "{rec:#?}");
        assert_eq!(rec.probes.len(), 1);
        assert!(rec.probes[0].passed);
        assert!(
            rec.probes[0]
                .summary
                .contains(&helpers_dir.to_string_lossy().into_owned()),
            "expected RIFF_HARNESS_DIR pointing to vault helpers dir in summary: {}",
            rec.probes[0].summary
        );
    }

    #[test]
    fn cli_remote_flag_validates_ssh_hosts_before_ssh_and_formats_remote_summary() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("cli-remote-flag");
        let prev_cfg = riff_core::runtime::config().map(|c| (*c).clone());
        riff_core::runtime::set_config(None);

        let ws = scratch_dir("cli-remote-flag-ws");
        let ws_str = ws.to_string_lossy().into_owned();

        assert!(VERIFY_HELP.contains("--remote"));

        // Invalid SSH hosts must be rejected immediately with exit code 2 before touching SSH!
        for bad_args in [
            vec![
                "run".into(),
                "--remote".into(),
                "-oProxyCommand=id".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
            vec![
                "--remote=-oProxyCommand=id".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
            vec![
                "run".into(),
                "--remote".into(),
                "corp-pc;id".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
            vec![
                "run".into(),
                "--remote".into(),
                "corp-pc$(id)".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
            vec![
                "run".into(),
                "--remote=".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
            vec!["run".into(), "--remote".into()],
            // Incompatible local-only flags combined with `--remote`
            vec![
                "run".into(),
                "--remote".into(),
                "corp-pc".into(),
                "--target-url".into(),
                "http://127.0.0.1:8080".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
            vec![
                "run".into(),
                "--remote".into(),
                "corp-pc".into(),
                "--headed".into(),
                "--cwd".into(),
                ws_str.clone(),
            ],
        ] {
            assert_eq!(
                run_verify_cli(bad_args.clone()),
                2,
                "expected exit 2 for invalid remote args {bad_args:?}"
            );
        }

        // `--remote auto` without `verify.remoteRunner.host` configured fails cleanly with exit 2.
        assert_eq!(
            run_verify_cli(vec![
                "run".into(),
                "--remote".into(),
                "auto".into(),
                "--cwd".into(),
                ws_str,
            ]),
            2
        );

        // Verify remote summary formatting carries `[remote:<host>]` headline cleanly.
        let sample = RemoteVerifyResult {
            receipt: EvidenceReceipt {
                schema_version: 1,
                run_id: "20270101T120000Z-12345678".into(),
                timestamp_utc: "2027-01-01T12:00:00Z".into(),
                timestamp_unix: 1_800_000_000,
                workspace_root: ws.display().to_string(),
                git_head: None,
                git_tree: None,
                workspace_digest: "ws-sha256:abcdef1234567890".into(),
                harness_sha256: "h-sha".into(),
                contract_sha256: None,
                risk_tier: riff_core::workspace::RiskTier::StandardCode,
                verdict: Verdict::Pass,
                incremental: false,
                tier: None,
                external_target: false,
                target_url_hint: None,
                skipped_services: Vec::new(),
                duration_ms: 88,
                probes: vec![crate::evidence::ProbeReceipt {
                    id: "unit".into(),
                    kind: "command".into(),
                    passed: true,
                    blocked: false,
                    skipped: false,
                    skip_reason: None,
                    duration_ms: 80,
                    summary: "ok".into(),
                    stderr_excerpt: None,
                    artifacts: Vec::new(),
                    remediation: None,
                    max_duration_ms: None,
                    latency_budget_exceeded: false,
                }],
                service_logs_tail: Default::default(),
                weakening_findings: Vec::new(),
                contract_violations: Vec::new(),
                unmet_criteria: Vec::new(),
            },
            remote_host: "corp-pc".into(),
            remote_workspace_dir: "/tmp/riff-remote-verify/repo-abc".into(),
            sync_method: crate::remote::SyncMethod::Rsync,
            sync_duration_ms: 35,
            run_duration_ms: 90,
            persisted_latest: true,
        };
        let formatted = format_remote_cli_summary(&sample, Some(&ws));
        assert!(
            formatted.starts_with("riff verify [remote:corp-pc]: PASS "),
            "unexpected formatted summary: {formatted}"
        );
        assert!(formatted.contains("remote: corp-pc (sync=rsync 35ms, run=90ms)"));

        riff_core::runtime::set_config(prev_cfg);
    }
}
