//! Unified platform diagnostics (`riff doctor [--json]`).
//!
//! Checks `$RIFF_HOME/config.json`, web search/fetch capability, verification
//! probe runtimes (`git`, `sqlite3`/Python `sqlite3`, Headless Chrome, TLA+/TLC),
//! global prompt shadowing, duplicate-skill double-loading, and detected coding-agent
//! hosts (`claude`, `codex`, `pi`, `agy`) strictly read-only without mutating disk.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use riff_core::home::ConfigError;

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
            let is_corrupt = !matches!(err, ConfigError::Missing(_));
            checks.push(DoctorCheck {
                category: "core",
                name: "config".into(),
                ok: false,
                required: is_corrupt,
                detail: if is_corrupt {
                    format!("{err} (fix invalid JSON/schema in {})", cfg_path.display())
                } else {
                    format!("{err} (run `riff init` to create a starter config)")
                },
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
    let java_ok = which("java").is_some();
    let tlc_bin = which("tlc");
    let tla_ok = (java_ok && tla_jar.is_some()) || tlc_bin.is_some();
    checks.push(DoctorCheck {
        category: "verify",
        name: "tla_tlc".into(),
        ok: tla_ok,
        required: false,
        detail: if let Some(jar) = tla_jar {
            if java_ok {
                format!("TLC ready ({})", jar.display())
            } else {
                format!(
                    "found {} but `java` is missing from PATH (`tla` probes will report BLOCKED)",
                    jar.display()
                )
            }
        } else if let Some(tlc) = tlc_bin {
            format!("tlc ready ({})", tlc.display())
        } else {
            "tla2tools.jar / tlc not found (`tla` probes will report BLOCKED)".into()
        },
    });

    // 3. Global prompt shadowing, duplicate-skill, and global delivery-gate diagnostics
    let user_home = user_home_dir();
    if let Some(ref uhome) = user_home {
        let shadows = detect_prompt_shadowing(uhome);
        checks.push(DoctorCheck {
            category: "hosts",
            name: "prompt_shadowing".into(),
            ok: shadows.is_empty(),
            required: false,
            detail: if shadows.is_empty() {
                "no stray Antigravity/Codex prompt shadowing files detected".into()
            } else {
                format!(
                    "shadowing prompt file(s) may cause duplicate rules: {}",
                    shadows.join(", ")
                )
            },
        });

        let dupes = detect_duplicate_skills(uhome);
        checks.push(DoctorCheck {
            category: "hosts",
            name: "skill_duplicates".into(),
            ok: dupes.is_empty(),
            required: false,
            detail: if dupes.is_empty() {
                "no duplicate skills across `.agents/skills` and plugin caches".into()
            } else {
                format!(
                    "{} double-loaded skill(s): {}",
                    dupes.len(),
                    dupes
                        .iter()
                        .take(5)
                        .map(|(name, srcs)| format!("{name} ({})", srcs.join(" & ")))
                        .collect::<Vec<_>>()
                        .join("; ")
                )
            },
        });
    }

    // 4. Coding agent hosts on PATH + global delivery gate / MCP readiness
    let mut detected_bins = BTreeSet::new();
    for (host_label, bin) in [
        ("claude-code", "claude"),
        ("codex", "codex"),
        ("pi", "pi"),
        ("antigravity", "agy"),
    ] {
        let found = which(bin);
        if found.is_some() {
            detected_bins.insert(host_label);
        }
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

    let host_env = crate::setup::HostEnv::from_process();
    checks.extend(collect_global_wiring_checks(&host_env, &detected_bins));

    let healthy = checks.iter().all(|c| !c.required || c.ok);
    DoctorReport {
        version: env!("CARGO_PKG_VERSION"),
        riff_home: home.display().to_string(),
        healthy,
        checks,
    }
}

fn collect_global_wiring_checks(
    env: &crate::setup::HostEnv,
    detected_bins: &BTreeSet<&str>,
) -> Vec<DoctorCheck> {
    let status = crate::setup::inspect_global_hosts(env);
    let mut wired = Vec::new();
    let mut missing = Vec::new();
    let mut dup_hooks = Vec::new();

    if status.claude.dir_exists || detected_bins.contains("claude-code") {
        if status.claude.stop_active() && status.claude.mcp_active() {
            let src = match (
                status.claude.verify_plugin_enabled,
                status.claude.user_stop_hook,
            ) {
                (true, true) => "plugin+user",
                (true, false) => "plugin",
                (false, true) => "user",
                (false, false) => "active",
            };
            wired.push(format!("claude-code ({src})"));
        } else {
            missing.push("claude-code");
        }
        if status.claude.has_duplicate_stop() {
            dup_hooks.push(
                "claude-code (plugin `riff-verify@riff-plugins` & user `settings.json`)"
                    .to_string(),
            );
        }
    }

    if status.codex.dir_exists || detected_bins.contains("codex") {
        if status.codex.stop_active() && status.codex.user_mcp_configured {
            wired.push("codex (user)".to_string());
        } else {
            missing.push("codex");
        }
        if status.codex.has_duplicate_hooks_source() {
            dup_hooks.push(
                "codex (`$CODEX_HOME/hooks.json` & inline `[hooks]` in `config.toml`)".into(),
            );
        }
    }

    if status.antigravity.dir_exists || detected_bins.contains("antigravity") {
        if status.antigravity.stop_active() && status.antigravity.mcp_active() {
            let src = match (
                !status.antigravity.plugin_stop_sources.is_empty(),
                status.antigravity.user_stop_hook,
            ) {
                (true, true) => "plugin+user",
                (true, false) => "plugin",
                (false, true) => "user",
                (false, false) => "active",
            };
            wired.push(format!("antigravity ({src})"));
        } else {
            missing.push("antigravity");
        }
        if status.antigravity.has_duplicate_stop() {
            dup_hooks.push(
                "antigravity (plugin `hooks.json` & user `~/.gemini/config/hooks.json`)"
                    .to_string(),
            );
        }
    }

    if status.pi.dir_exists || detected_bins.contains("pi") {
        if status.pi.verify_extension_path.is_some() {
            wired.push("pi (package)".to_string());
        } else {
            missing.push("pi");
        }
    }

    let missing_hint = if missing.is_empty() {
        ""
    } else if missing.as_slice() == ["pi"] {
        "run `pi install git:github.com/blxzer77/riff-plugins`"
    } else if missing.contains(&"pi") {
        "run `riff setup --global` and `pi install git:github.com/blxzer77/riff-plugins`"
    } else {
        "run `riff setup --global`"
    };
    let gate_ok = missing.is_empty();
    let gate_detail = if wired.is_empty() && missing.is_empty() {
        "no coding-agent host directories detected".into()
    } else if missing.is_empty() {
        format!("active globally: {}", wired.join(", "))
    } else if wired.is_empty() {
        format!(
            "not wired globally for {} ({missing_hint})",
            missing.join(", ")
        )
    } else {
        format!(
            "active: {}; missing: {} ({missing_hint})",
            wired.join(", "),
            missing.join(", ")
        )
    };

    vec![
        DoctorCheck {
            category: "hosts",
            name: "global_delivery_gate".into(),
            ok: gate_ok,
            required: false,
            detail: gate_detail,
        },
        DoctorCheck {
            category: "hosts",
            name: "hook_duplicates".into(),
            ok: dup_hooks.is_empty(),
            required: false,
            detail: if dup_hooks.is_empty() {
                "no duplicate global Stop hooks across plugins and user configs".into()
            } else {
                format!(
                    "duplicate global Stop hook(s) may double-fire: {}",
                    dup_hooks.join("; ")
                )
            },
        },
    ]
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn detect_prompt_shadowing(user_home: &Path) -> Vec<String> {
    let mut shadows = Vec::new();
    let gemini_dir = user_home.join(".gemini");
    for candidate in [
        gemini_dir.join("GEMINI.md"),
        gemini_dir.join("config/AGENTS.md"),
        gemini_dir.join("config/GEMINI.md"),
    ] {
        if std::fs::symlink_metadata(&candidate).is_ok() {
            shadows.push(candidate.display().to_string());
        }
    }
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".codex"));
    let codex_override = codex_home.join("AGENTS.override.md");
    if std::fs::symlink_metadata(&codex_override).is_ok() {
        shadows.push(codex_override.display().to_string());
    }
    shadows
}

fn detect_duplicate_skills(user_home: &Path) -> Vec<(String, Vec<String>)> {
    let mut skill_sources: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    // 1. Generic `.agents/skills` (user-level and current working directory)
    record_skills_under(
        &user_home.join(".agents/skills"),
        "~/.agents/skills",
        &mut skill_sources,
    );
    if let Ok(cwd) = std::env::current_dir() {
        record_skills_under(
            &cwd.join(".agents/skills"),
            ".agents/skills",
            &mut skill_sources,
        );
    }

    // 2. Antigravity plugins (`~/.gemini/config/plugins/<plugin>/skills`)
    let ag_plugins = user_home.join(".gemini/config/plugins");
    if let Ok(entries) = std::fs::read_dir(&ag_plugins) {
        for entry in entries.flatten() {
            let skills_dir = entry.path().join("skills");
            let label = format!("antigravity:{}", entry.file_name().to_string_lossy());
            record_skills_under(&skills_dir, &label, &mut skill_sources);
        }
    }

    // 3. Claude Code plugin cache (`~/.claude/plugins/cache/<mkt>/<plugin>/<ver>/skills`)
    let claude_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".claude"));
    let cache_root = claude_dir.join("plugins/cache");
    if let Ok(mkts) = std::fs::read_dir(&cache_root) {
        for mkt in mkts.flatten() {
            if let Ok(plugs) = std::fs::read_dir(mkt.path()) {
                for plug in plugs.flatten() {
                    if let Ok(vers) = std::fs::read_dir(plug.path()) {
                        for ver in vers.flatten() {
                            let label = format!(
                                "claude-plugin:{}/{}",
                                mkt.file_name().to_string_lossy(),
                                plug.file_name().to_string_lossy()
                            );
                            record_skills_under(
                                &ver.path().join("skills"),
                                &label,
                                &mut skill_sources,
                            );
                        }
                    }
                }
            }
        }
    }

    skill_sources
        .into_iter()
        .filter(|(_, srcs)| srcs.len() > 1)
        .map(|(name, srcs)| (name, srcs.into_iter().collect()))
        .collect()
}

fn record_skills_under(
    dir: &Path,
    source_label: &str,
    out: &mut BTreeMap<String, BTreeSet<String>>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.join("SKILL.md").is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            out.entry(name)
                .or_default()
                .insert(source_label.to_string());
        }
    }
}

fn which(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let win_cand = dir.join(format!("{binary}.{ext}"));
                if win_cand.is_file() {
                    return Some(win_cand);
                }
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, scratch_dir};

    #[test]
    fn doctor_detects_prompt_shadowing_and_duplicate_skills_without_mutating_disk() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let fake_home = scratch_dir("doctor-conflicts");
        let _cleanup = Cleanup(fake_home.clone());
        std::fs::create_dir_all(fake_home.join(".gemini")).unwrap();
        std::fs::write(fake_home.join(".gemini/GEMINI.md"), "# shadow\n").unwrap();

        std::fs::create_dir_all(fake_home.join(".agents/skills/verifying-changes")).unwrap();
        std::fs::write(
            fake_home.join(".agents/skills/verifying-changes/SKILL.md"),
            "---\nname: verifying-changes\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(
            fake_home.join(".gemini/config/plugins/riff-web/skills/verifying-changes"),
        )
        .unwrap();
        std::fs::write(
            fake_home.join(".gemini/config/plugins/riff-web/skills/verifying-changes/SKILL.md"),
            "---\nname: verifying-changes\n---\n",
        )
        .unwrap();

        let shadows = detect_prompt_shadowing(&fake_home);
        assert!(
            shadows.iter().any(|s| s.ends_with(".gemini/GEMINI.md")),
            "{shadows:?}"
        );

        let dupes = detect_duplicate_skills(&fake_home);
        assert!(
            dupes
                .iter()
                .any(|(name, srcs)| name == "verifying-changes" && srcs.len() >= 2),
            "{dupes:?}"
        );
    }

    #[test]
    fn doctor_reports_global_delivery_gate_readiness_and_duplicate_hooks() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let fake_home = scratch_dir("doctor-global-gate");
        let _cleanup = Cleanup(fake_home.clone());
        std::fs::create_dir_all(fake_home.join(".claude")).unwrap();
        std::fs::create_dir_all(fake_home.join(".codex")).unwrap();
        std::fs::create_dir_all(fake_home.join(".gemini/config/plugins/riff-web")).unwrap();

        // Initially missing across all 3 hosts.
        let env = crate::setup::HostEnv {
            home: Some(fake_home.clone()),
            claude_config_dir: None,
            codex_home: None,
            pi_agent_dir: None,
        };
        let empty_bins = BTreeSet::new();
        let before = collect_global_wiring_checks(&env, &empty_bins);
        assert!(!before[0].ok, "{before:?}");
        assert!(before[0].detail.contains("codex"), "{before:?}");
        assert!(before[1].ok, "{before:?}");

        // Wire via `setup_global`: all 3 hosts become ready with zero duplicates.
        let mut actions = Vec::new();
        crate::setup::setup_global(&env, "all", false, false, false, &mut actions).unwrap();
        let wired = collect_global_wiring_checks(&env, &empty_bins);
        assert!(wired[0].ok, "{wired:?}");
        assert!(wired[0].detail.contains("claude-code (user)"), "{wired:?}");
        assert!(wired[0].detail.contains("codex (user)"), "{wired:?}");
        assert!(wired[0].detail.contains("antigravity (user)"), "{wired:?}");
        assert!(wired[1].ok, "{wired:?}");

        // Now enable Antigravity plugin Stop hook alongside user `~/.gemini/config/hooks.json`
        // -> doctor MUST catch the duplicate Stop hook!
        std::fs::write(
            fake_home.join(".gemini/config/plugins/riff-web/hooks.json"),
            r#"{"riff-verify":{"Stop":[{"type":"command","command":"riff hook stop --agent antigravity","timeout":15}]}}"#,
        )
        .unwrap();
        let dup = collect_global_wiring_checks(&env, &empty_bins);
        assert!(
            !dup[1].ok,
            "must detect duplicate Antigravity Stop hook: {dup:?}"
        );
        assert!(dup[1].detail.contains("antigravity"), "{dup:?}");
    }
}
