//! Unified platform diagnostics (`riff doctor [--json]`).
//!
//! Checks `$RIFF_HOME/config.json`, web search/fetch capability, verification
//! probe runtimes (`git`, `sqlite3`/Python `sqlite3`, Headless Chrome, TLA+/TLC),
//! and detected coding-agent hosts (`claude`, `codex`, `pi`, `agy`) without
//! mutating any file or making external API requests.

use std::path::PathBuf;
use std::process::Command;

use serde::Serialize;

use riff_core::state::unix_now;
use riff_core::telemetry::{EventKind, TelemetryEvent, record_event};

pub const HELP: &str = "\
Usage: riff doctor [--json]

Inspects riff configuration, web search/fetch readiness, verification probe
toolchains (Git, SQLite, Headless Chrome CDP, TLA+/TLC), and detected host
agents (Claude Code, Codex, pi, Antigravity). Read-only: modifies nothing.
";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorCheck {
    pub category: &'static str,
    pub name: String,
    pub ok: bool,
    pub required: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub version: &'static str,
    pub riff_home: String,
    pub healthy: bool,
    pub checks: Vec<DoctorCheck>,
}

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return 0;
    }
    let mut as_json = false;
    for a in args {
        if a == "--json" {
            as_json = true;
        } else {
            eprintln!("riff doctor: unexpected argument `{a}`\n\n{HELP}");
            return 2;
        }
    }

    let report = collect_report();
    record_event(TelemetryEvent {
        timestamp_unix: unix_now(),
        kind: EventKind::DoctorRun,
        workspace_hash: "global".into(),
        workspace_digest: None,
        session_id: None,
        verdict: if report.healthy { "PASS" } else { "WARN" }.into(),
        failed_items: Vec::new(),
        tags: Vec::new(),
        duration_ms: None,
        note: None,
    });

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report).unwrap());
    } else {
        println!("riff {} ({})", report.version, report.riff_home);
        for c in &report.checks {
            let mark = if c.ok {
                "ok  "
            } else if c.required {
                "FAIL"
            } else {
                "opt "
            };
            println!("  [{mark}] {:<10} {:<18} {}", c.category, c.name, c.detail);
        }
    }

    if report.healthy { 0 } else { 3 }
}

pub fn collect_report() -> DoctorReport {
    let mut checks = Vec::new();
    let home = riff_core::home::riff_home();
    let cfg_path = riff_core::home::config_path();

    // 1. Core config & web providers
    match riff_core::home::load_config(None) {
        Ok(cfg) => {
            checks.push(DoctorCheck {
                category: "core",
                name: "config".into(),
                ok: true,
                required: false,
                detail: cfg_path.display().to_string(),
            });
            let web = cfg.web.unwrap_or_default();
            let usable = riff_web::web::usable_search_providers(&web);
            checks.push(DoctorCheck {
                category: "web",
                name: "search_providers".into(),
                ok: !usable.is_empty(),
                required: false,
                detail: if usable.is_empty() {
                    format!("0 configured (add keys under {}/keys/)", home.display())
                } else {
                    format!("{} active ({})", usable.len(), usable.join(", "))
                },
            });
        }
        Err(err) => {
            checks.push(DoctorCheck {
                category: "core",
                name: "config".into(),
                ok: false,
                required: false,
                detail: format!("{err} (run `riff init` to create a starter config)"),
            });
        }
    }

    // 2. Verification probe toolchains
    let git_bin = which("git");
    checks.push(DoctorCheck {
        category: "verify",
        name: "git".into(),
        ok: git_bin.is_some(),
        required: true,
        detail: git_bin
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "missing (`git` required for workspace digest)".into()),
    });

    let sqlite_detail = if let Some(p) = which("sqlite3") {
        Some(format!("sqlite3 CLI ({})", p.display()))
    } else if python_has_sqlite3() {
        Some("python3 stdlib sqlite3 fallback".into())
    } else {
        None
    };
    checks.push(DoctorCheck {
        category: "verify",
        name: "sqlite_probe".into(),
        ok: sqlite_detail.is_some(),
        required: false,
        detail: sqlite_detail.unwrap_or_else(|| "unavailable".into()),
    });

    let chrome = riff_verify::browser::find_chrome_binary();
    checks.push(DoctorCheck {
        category: "verify",
        name: "browser_cdp".into(),
        ok: chrome.is_some(),
        required: false,
        detail: chrome
            .map(|p| format!("Headless CDP ready ({})", p.display()))
            .unwrap_or_else(|| {
                "Chrome/Chromium not found (`browser_dom` probes will report BLOCKED)".into()
            }),
    });

    let tla_jar = std::env::var("TLA2TOOLS")
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = PathBuf::from("/usr/local/share/java/tla2tools.jar");
            p.is_file().then_some(p)
        });
    let tla_ok = (which("java").is_some() && tla_jar.is_some()) || which("tlc").is_some();
    checks.push(DoctorCheck {
        category: "verify",
        name: "tla_tlc".into(),
        ok: tla_ok,
        required: false,
        detail: if let Some(jar) = tla_jar {
            format!("TLC ready ({})", jar.display())
        } else if let Some(tlc) = which("tlc") {
            format!("tlc ready ({})", tlc.display())
        } else {
            "tla2tools.jar / tlc not found (`tla` probes will report BLOCKED)".into()
        },
    });

    // 3. Coding agent hosts on PATH
    for (host_label, bin) in [
        ("claude-code", "claude"),
        ("codex", "codex"),
        ("pi", "pi"),
        ("antigravity", "agy"),
    ] {
        let found = which(bin);
        checks.push(DoctorCheck {
            category: "host",
            name: host_label.into(),
            ok: found.is_some(),
            required: false,
            detail: found
                .map(|p| format!("detected at {}", p.display()))
                .unwrap_or_else(|| format!("`{bin}` not on PATH")),
        });
    }

    let healthy = checks.iter().all(|c| !c.required || c.ok);
    DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        riff_home: home.display().to_string(),
        healthy,
        checks,
    }
}

fn which(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn python_has_sqlite3() -> bool {
    Command::new("python3")
        .args(["-c", "import sqlite3"])
        .output()
        .is_ok_and(|o| o.status.success())
}
