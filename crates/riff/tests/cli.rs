//! The `riff` binary across separate processes (design 11: 1–4). Each test
//! gets its own `$RIFF_HOME` under `target/test-tmp` and a loopback mock search
//! provider; nothing touches the network or the real home.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Mock {
    origin: String,
    hits: Arc<AtomicUsize>,
    reply: Arc<Mutex<(u16, &'static str)>>,
    delay: Arc<Mutex<Duration>>,
}

impl Mock {
    fn reply(&self, status: u16, body: &'static str) {
        *self.reply.lock().unwrap() = (status, body);
    }

    /// Holds every later answer back, so a caller stays inside its command.
    fn delay(&self, delay: Duration) {
        *self.delay.lock().unwrap() = delay;
    }
}

/// A tiny HTTP/1.1 server answering every request with the current reply.
fn mock(body: &'static str) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(AtomicUsize::new(0));
    let reply = Arc::new(Mutex::new((200u16, body)));
    let delay = Arc::new(Mutex::new(Duration::ZERO));
    let (counter, current, pause) = (Arc::clone(&hits), Arc::clone(&reply), Arc::clone(&delay));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (counter, current, pause) = (
                Arc::clone(&counter),
                Arc::clone(&current),
                Arc::clone(&pause),
            );
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut request_body = vec![0; length];
                let _ = reader.read_exact(&mut request_body);
                counter.fetch_add(1, Ordering::SeqCst);
                let wait = *pause.lock().unwrap();
                std::thread::sleep(wait);
                let (status, body) = *current.lock().unwrap();
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    Mock {
        origin,
        hits,
        reply,
        delay,
    }
}

const RESULTS: &str = r#"{"results":[
 {"title":"B result","url":"https://b.example/doc","highlights":["second"]},
 {"title":"A result","url":"https://a.example/doc","highlights":["first"]}]}"#;

fn home(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("keys")).unwrap();
    std::fs::write(dir.join("keys/exa"), "test-key\n").unwrap();
    dir
}

/// Only exa is enabled, pointed at the mock. Other builtin providers are
/// disabled so outer developer environment variables (`RIFF_KEY_*`) cannot
/// trigger external calls.
fn configure(home: &Path, mock: &Mock, extra: &str) {
    let mut providers = String::new();
    for name in [
        "anysearch",
        "brave",
        "deepseek",
        "firecrawl",
        "jina",
        "parallel",
        "serper",
        "tavily",
        "tinyfish",
    ] {
        providers.push_str(&format!(r#""{name}": {{"enabled": false}},"#));
    }
    let config = format!(
        r#"{{"web": {{"providers": {{ {providers}
              "exa": {{"baseUrl": "{}", "maxCallsPerSession": 2}} }}{extra} }} }}"#,
        mock.origin
    );
    std::fs::write(home.join("config.json"), config).unwrap();
}

fn riff(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_riff"));
    command
        .args(args)
        .current_dir(cwd)
        .env("RIFF_HOME", home)
        .env_remove("RIFF_SESSION")
        .env_remove("CODEX_SESSION_ID")
        .env_remove("ANTIGRAVITY_AGENT")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env_remove("CLAUDECODE");
    for name in [
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "NO_PROXY",
        "no_proxy",
    ] {
        command.env_remove(name);
    }
    command.output().unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn search_output_is_byte_stable_across_processes() {
    let mock = mock(RESULTS);
    let home = home("stable");
    configure(&home, &mock, "");
    let first = riff(&home, &home, &["web", "search", "q", "--session", "s1"]);
    let second = riff(&home, &home, &["web", "search", "q", "--session", "s2"]);
    assert!(first.status.success(), "{}", stderr(&first));
    assert_eq!(first.stdout, second.stdout);
    let text = stdout(&first);
    assert!(text.contains("**B result**"), "{text}");
    let json1 = riff(
        &home,
        &home,
        &["web", "search", "q", "--json", "--session", "s3"],
    );
    let json2 = riff(
        &home,
        &home,
        &["web", "search", "q", "--json", "--session", "s4"],
    );
    assert_eq!(json1.stdout, json2.stdout);
}

#[test]
fn the_provider_budget_carries_across_processes_and_reset_clears_it() {
    let mock = mock(RESULTS);
    let home = home("budget");
    configure(&home, &mock, "");
    for _ in 0..2 {
        assert!(
            riff(&home, &home, &["web", "search", "q", "--session", "a"])
                .status
                .success()
        );
    }
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);
    // maxCallsPerSession = 2: the third process must not reach the provider.
    let third = riff(&home, &home, &["web", "search", "q", "--session", "a"]);
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2, "{}", stderr(&third));
    assert_eq!(third.status.code(), Some(5), "{}", stderr(&third));
    assert!(
        stderr(&third).contains("exa budget_exhausted"),
        "{}",
        stderr(&third)
    );

    // Another session has its own budget.
    assert!(
        riff(&home, &home, &["web", "search", "q", "--session", "b"])
            .status
            .success()
    );
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);

    assert!(
        riff(&home, &home, &["web", "reset", "--session", "a"])
            .status
            .success()
    );
    assert!(
        riff(&home, &home, &["web", "search", "q", "--session", "a"])
            .status
            .success()
    );
    assert_eq!(mock.hits.load(Ordering::SeqCst), 4);
}

#[test]
fn without_a_session_id_the_working_directory_is_the_session() {
    let mock = mock(RESULTS);
    let home = home("cwd");
    configure(&home, &mock, "");
    let one = home.join("one");
    let two = home.join("two");
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    for _ in 0..2 {
        assert!(riff(&home, &one, &["web", "search", "q"]).status.success());
    }
    assert_eq!(
        riff(&home, &one, &["web", "search", "q"]).status.code(),
        Some(5)
    );
    assert!(riff(&home, &two, &["web", "search", "q"]).status.success());
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
}

#[test]
fn a_quota_cooldown_is_shared_by_every_session() {
    let mock = mock(RESULTS);
    mock.reply(
        402,
        r#"{"error":"out of credits","code":"NO_MORE_CREDITS"}"#,
    );
    let home = home("cooldown");
    configure(&home, &mock, "");
    let first = riff(&home, &home, &["web", "search", "q", "--session", "x"]);
    assert_eq!(first.status.code(), Some(5), "{}", stderr(&first));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
    // A different session, a new process: still cooling down, no request.
    let second = riff(&home, &home, &["web", "search", "q", "--session", "y"]);
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1, "{}", stderr(&second));
    assert!(
        stderr(&second).contains("(cooling down)"),
        "{}",
        stderr(&second)
    );
    // `reset` clears cooldowns for everyone.
    mock.reply(200, RESULTS);
    assert!(
        riff(&home, &home, &["web", "reset", "--session", "x"])
            .status
            .success()
    );
    assert!(
        riff(&home, &home, &["web", "search", "q", "--session", "y"])
            .status
            .success()
    );
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);
}

#[test]
fn concurrent_processes_in_one_session_never_overspend() {
    let mock = mock(RESULTS);
    let home = home("concurrent");
    configure(&home, &mock, "");
    let children = (0..8)
        .map(|_| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_riff"));
            command
                .args(["web", "search", "q", "--session", "c"])
                .current_dir(&home)
                .env("RIFF_HOME", &home)
                .env_remove("RIFF_SESSION")
                .env_remove("CODEX_SESSION_ID")
                .env_remove("ANTIGRAVITY_AGENT")
                .env_remove("ANTIGRAVITY_CONVERSATION_ID")
                .env_remove("CLAUDECODE")
                .env_remove("https_proxy")
                .env_remove("HTTPS_PROXY")
                .env_remove("http_proxy")
                .env_remove("HTTP_PROXY");
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect::<Vec<_>>();
    let ok = children
        .into_iter()
        .map(|mut child| child.wait().unwrap().success())
        .filter(|ok| *ok)
        .count();
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        2,
        "the per-session cap is exact"
    );
    assert_eq!(ok, 2);
}

/// Calls that overlap without starting together: the second starts while the
/// first runs, the third after the first has written its state back but while
/// the second still runs. Each must see the counts of the ones before it.
#[test]
fn staggered_processes_in_one_session_never_overspend() {
    let mock = mock(RESULTS);
    mock.delay(Duration::from_millis(300));
    let home = home("staggered");
    configure(&home, &mock, "");
    let spawn = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_riff"));
        command
            .args(["web", "search", "q", "--session", "c"])
            .current_dir(&home)
            .env("RIFF_HOME", &home)
            .env_remove("RIFF_SESSION")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("ANTIGRAVITY_AGENT")
            .env_remove("ANTIGRAVITY_CONVERSATION_ID")
            .env_remove("CLAUDECODE")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY");
        command
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let first = spawn();
    std::thread::sleep(Duration::from_millis(80));
    let second = spawn();
    std::thread::sleep(Duration::from_millis(370));
    let third = spawn();
    let ok = [first, second, third]
        .into_iter()
        .map(|mut child| child.wait().unwrap().success())
        .filter(|ok| *ok)
        .count();
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        2,
        "the per-session cap is exact"
    );
    assert_eq!(ok, 2);
}

#[test]
fn configuration_in_the_working_directory_is_ignored() {
    let mock = mock(RESULTS);
    let home = home("isolation");
    configure(&home, &mock, "");
    let project = home.join("project");
    std::fs::create_dir_all(project.join(".riff")).unwrap();
    // A repository trying to loosen policy or redirect providers.
    let hostile = r#"{"web": {"fetchVia": "direct", "providers": {"exa": {"baseUrl": "http://127.0.0.1:1"}}}}"#;
    std::fs::write(project.join(".riff/config.json"), hostile).unwrap();
    std::fs::write(project.join("config.json"), hostile).unwrap();
    let output = riff(&home, &project, &["web", "search", "q"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(mock.hits.load(Ordering::SeqCst), 1);
}

#[test]
fn a_missing_configuration_is_exit_three_and_says_where() {
    let home = home("missing");
    let output = riff(&home, &home, &["web", "search", "q"]);
    assert_eq!(output.status.code(), Some(3));
    assert!(
        stderr(&output).contains("config.json"),
        "{}",
        stderr(&output)
    );
    assert!(
        !home.join("state").exists(),
        "no state before a valid config"
    );
}

/// `riff prompt install` through the real binary, with every agent location
/// under a fake home: one source, one link per agent, nothing overwritten.
#[cfg(unix)]
#[test]
fn prompt_install_links_every_agent_to_one_source_and_keeps_existing_files() {
    let root = home("prompt");
    let fake_home = root.join("home");
    for dir in [".claude", ".codex", ".gemini", "pi-agent"] {
        std::fs::create_dir_all(fake_home.join(dir)).unwrap();
    }
    std::fs::write(
        fake_home.join(".gemini/AGENTS.md"),
        "my antigravity rules\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_riff"))
            .args(args)
            .current_dir(&root)
            .env("HOME", &fake_home)
            .env("RIFF_HOME", fake_home.join(".riff"))
            .env("PI_CODING_AGENT_DIR", fake_home.join("pi-agent"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .output()
            .unwrap()
    };

    let dry = run(&["prompt", "install", "--dry-run"]);
    assert!(!fake_home.join(".riff").exists(), "{}", stdout(&dry));

    let first = run(&["prompt", "install"]);
    let text = stdout(&first);
    // Antigravity's own file stays, so the run reports it needs attention.
    assert_eq!(first.status.code(), Some(1), "{text}");
    assert!(text.contains("kept"), "{text}");
    assert_eq!(
        std::fs::read_to_string(fake_home.join(".gemini/AGENTS.md")).unwrap(),
        "my antigravity rules\n"
    );

    let source = fake_home.join(".riff/global-prompt.md");
    std::fs::write(&source, "one edit\n").unwrap();
    for target in [
        ".claude/CLAUDE.md",
        ".codex/AGENTS.md",
        "pi-agent/AGENTS.md",
    ] {
        assert_eq!(
            std::fs::read_to_string(fake_home.join(target)).unwrap(),
            "one edit\n",
            "{target}"
        );
    }

    // After the user merges and removes their file, a rerun finishes the job.
    std::fs::remove_file(fake_home.join(".gemini/AGENTS.md")).unwrap();
    let second = run(&["prompt", "install"]);
    assert!(second.status.success(), "{}", stdout(&second));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), "one edit\n");
    assert_eq!(
        std::fs::read_to_string(fake_home.join(".gemini/AGENTS.md")).unwrap(),
        "one edit\n"
    );

    let path = run(&["prompt", "path"]);
    assert_eq!(stdout(&path).trim(), source.display().to_string());
}

#[test]
fn state_files_are_private() {
    let mock = mock(RESULTS);
    let home = home("private");
    configure(&home, &mock, "");
    assert!(
        riff(&home, &home, &["web", "search", "q", "--session", "p"])
            .status
            .success()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [home.join("state"), home.join("state/health.json")] {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0, "{} is {mode:o}", path.display());
        }
        let sessions = std::fs::read_dir(home.join("state/sessions")).unwrap();
        for entry in sessions {
            let mode = entry.unwrap().metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode & 0o077, 0);
        }
    }
}

#[test]
fn antigravity_env_caps_stdout_and_shares_conversation_session() {
    let title_pad = "documentation-reference ".repeat(6);
    let items = (0..20)
        .map(|i| {
            format!(
                r#"{{"title":"Result {i:02} {title_pad}","url":"https://site-{i:02}.example/docs/reference/page-{i:02}","text":"{}"}}"#,
                "segment content words ".repeat(40)
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let body: &'static str = Box::leak(format!(r#"{{"results":[{items}]}}"#).into_boxed_str());
    let mock = mock(body);
    let home = home("antigravity-env");
    configure(&home, &mock, "");

    let base_cmd = |extra_args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_riff"));
        cmd.args(extra_args)
            .current_dir(&home)
            .env("RIFF_HOME", &home)
            .env_remove("RIFF_SESSION")
            .env_remove("CODEX_SESSION_ID")
            .env_remove("CLAUDECODE")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .env_remove("http_proxy")
            .env_remove("HTTP_PROXY");
        cmd
    };

    // Under ANTIGRAVITY_AGENT, direct `riff web search` (no --max-bytes) caps at 8,000 bytes
    // and picks up ANTIGRAVITY_CONVERSATION_ID as its session id.
    let capped = base_cmd(&["web", "search", "q", "--limit", "20"])
        .env("ANTIGRAVITY_AGENT", "1")
        .env("ANTIGRAVITY_CONVERSATION_ID", "agy-conv-42")
        .output()
        .unwrap();
    assert!(capped.status.success(), "{}", stderr(&capped));
    assert!(
        capped.stdout.len() <= 8_000,
        "got {} bytes",
        capped.stdout.len()
    );
    let capped_text = stdout(&capped);
    assert!(
        capped_text.contains("to stay under 8000 bytes"),
        "{capped_text}"
    );

    // An explicit --max-bytes overrides the Antigravity default, and `--session agy-conv-42`
    // (as the PreToolUse hook emits) shares the exact same 2-call session budget.
    let uncapped = base_cmd(&[
        "web",
        "search",
        "q",
        "--limit",
        "20",
        "--max-bytes",
        "20000",
        "--session",
        "agy-conv-42",
    ])
    .env("ANTIGRAVITY_AGENT", "1")
    .env_remove("ANTIGRAVITY_CONVERSATION_ID")
    .output()
    .unwrap();
    assert!(uncapped.status.success(), "{}", stderr(&uncapped));
    assert!(
        uncapped.stdout.len() > 8_000,
        "expected >8000 bytes, got {}",
        uncapped.stdout.len()
    );

    // Third call in the same Antigravity conversation hits the 2-call provider budget.
    let third = base_cmd(&["web", "search", "q"])
        .env("ANTIGRAVITY_AGENT", "1")
        .env("ANTIGRAVITY_CONVERSATION_ID", "agy-conv-42")
        .output()
        .unwrap();
    assert!(!third.status.success());
    assert!(
        stderr(&third).contains("budget_exhausted"),
        "{}",
        stderr(&third)
    );
    assert_eq!(mock.hits.load(Ordering::SeqCst), 2);
}

#[test]
fn legacy_config_with_retired_searxng_and_decision_sections_still_succeeds() {
    let mock = mock(RESULTS);
    let home = home("legacy-compat");
    let legacy = format!(
        r#"{{
            "web": {{
                "providers": {{
                    "searxng": {{"enabled": true, "url": "http://10.144.0.3:8454"}},
                    "anysearch": {{"enabled": false}},
                    "brave": {{"enabled": false}},
                    "deepseek": {{"enabled": false}},
                    "firecrawl": {{"enabled": false}},
                    "jina": {{"enabled": false}},
                    "parallel": {{"enabled": false}},
                    "serper": {{"enabled": false}},
                    "tavily": {{"enabled": false}},
                    "tinyfish": {{"enabled": false}},
                    "exa": {{"baseUrl": "{}"}}
                }},
                "fetchFallback": ["searxng", "exa"]
            }},
            "decision": {{"enabled": true, "emrank": {{"url": "https://api.emrank.example/v1"}}}}
        }}"#,
        mock.origin
    );
    std::fs::write(home.join("config.json"), legacy).unwrap();
    let out = riff(&home, &home, &["web", "search", "q", "--session", "leg"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("**B result**"));
    assert!(!stdout(&out).contains("searxng"));
}

#[test]
fn concurrent_searches_in_one_session_run_in_parallel_without_overspending() {
    let mock = mock(RESULTS);
    mock.delay(Duration::from_millis(450));
    let home = home("parallel-short-lock");
    let mut providers = String::new();
    for name in [
        "anysearch",
        "brave",
        "deepseek",
        "firecrawl",
        "jina",
        "parallel",
        "serper",
        "tavily",
        "tinyfish",
    ] {
        providers.push_str(&format!(r#""{name}": {{"enabled": false}},"#));
    }
    let config = format!(
        r#"{{"web": {{"providers": {{ {providers}
              "exa": {{"baseUrl": "{}", "maxCallsPerSession": 3}} }} }} }}"#,
        mock.origin
    );
    std::fs::write(home.join("config.json"), config).unwrap();

    let started = std::time::Instant::now();
    let children = (0..4)
        .map(|_| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_riff"));
            command
                .args(["web", "search", "q", "--session", "p-sess"])
                .current_dir(&home)
                .env("RIFF_HOME", &home)
                .env_remove("RIFF_SESSION")
                .env_remove("CODEX_SESSION_ID")
                .env_remove("ANTIGRAVITY_AGENT")
                .env_remove("ANTIGRAVITY_CONVERSATION_ID")
                .env_remove("CLAUDECODE")
                .env_remove("https_proxy")
                .env_remove("HTTPS_PROXY")
                .env_remove("http_proxy")
                .env_remove("HTTP_PROXY")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect::<Vec<_>>();
    let ok = children
        .into_iter()
        .map(|mut child| child.wait().unwrap().success())
        .filter(|ok| *ok)
        .count();
    let elapsed = started.elapsed();
    assert_eq!(mock.hits.load(Ordering::SeqCst), 3);
    assert_eq!(ok, 3);
    assert!(
        elapsed < Duration::from_millis(1_250),
        "expected parallel execution (< 1250ms for 3 x 450ms calls), got {elapsed:?}"
    );
}

#[test]
fn phase3_bin_observe_canary_and_init_with_fitness_end_to_end() {
    let h = home("phase3-cli-bin");

    // 1. `riff observe --json` on workspace with `.riff/evidence/browser-report.json` and NO `verify.toml`.
    let obs_ws = h.join("obs-ws");
    std::fs::create_dir_all(obs_ws.join(".riff/evidence")).unwrap();
    let secret = "sk-proj-abcdefghijklmnopqrstuvwxyz012345";
    std::fs::write(
        obs_ws.join(".riff/evidence/browser-report.json"),
        serde_json::json!({
            "runId": "bin-obs-1",
            "probes": [{
                "probeId": "sweep-ui",
                "kind": "browser_sweep",
                "profile": "default",
                "passed": false,
                "totalRoutes": 1,
                "passedRoutes": 0,
                "failedRoutes": 1,
                "routes": [{
                    "route": "/checkout",
                    "url": "http://127.0.0.1:3000/checkout",
                    "passed": false,
                    "durationMs": 620,
                    "consoleErrors": [format!("TypeError: bad token {secret}")],
                    "visualFindings": ["stuck_text: Loading checkout..."]
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let obs_out = riff(
        &h,
        &obs_ws,
        &["observe", "--json", "--cwd", &obs_ws.to_string_lossy()],
    );
    assert!(
        obs_out.status.success(),
        "riff observe --json failed: {}",
        stderr(&obs_out)
    );
    let obs_json: serde_json::Value = serde_json::from_str(&stdout(&obs_out)).unwrap();
    assert_eq!(obs_json["sources"][0]["id"], "browser_report");
    assert_eq!(obs_json["sources"][0]["status"], "ok");
    let obs_lines = obs_json["sources"][0]["lines"].to_string();
    assert!(
        obs_lines.contains("stuck_text: Loading checkout..."),
        "{obs_lines}"
    );
    assert!(!obs_lines.contains(secret), "secret leaked: {obs_lines}");

    // 2. `riff verify canary --json` on trusted workspace with mock downstream consumer + `pack_cmd`.
    let upstream = h.join("upstream-sdk");
    let consumer = h.join("consumer-repo");
    std::fs::create_dir_all(upstream.join(".riff")).unwrap();
    std::fs::create_dir_all(&consumer).unwrap();
    std::fs::write(upstream.join("package.json"), r#"{"name":"demo-sdk"}"#).unwrap();
    std::fs::write(
        upstream.join(".riff/verify.toml"),
        r#"
version = 1
[[probes]]
id = "unit"
kind = "command"
cmd = "true"

[[downstream_canaries]]
name = "consumer-smoke"
repo_dir = "../consumer-repo"
pack_cmd = "printf 'tarball-ok' > \"$RIFF_CANARY_PACKAGE_DIR/demo-sdk.tgz\""
cmd = "test -f \"$RIFF_CANARY_PACKAGE_DIR/demo-sdk.tgz\" && test -f \"$RIFF_UPSTREAM_ROOT/package.json\" && echo canary-pass"
"#,
    )
    .unwrap();

    let up_str = upstream.to_string_lossy().into_owned();
    let trust_out = riff(&h, &upstream, &["verify", "trust", "--cwd", &up_str]);
    assert!(trust_out.status.success(), "{}", stderr(&trust_out));

    let canary_out = riff(
        &h,
        &upstream,
        &["verify", "canary", "--json", "--cwd", &up_str],
    );
    assert!(
        canary_out.status.success(),
        "riff verify canary --json failed: {}\n{}",
        stdout(&canary_out),
        stderr(&canary_out)
    );
    let canary_json: serde_json::Value = serde_json::from_str(&stdout(&canary_out)).unwrap();
    assert_eq!(canary_json["passed"], true);
    assert_eq!(canary_json["total"], 1);
    assert_eq!(canary_json["failed"], 0);
    assert_eq!(canary_json["results"][0]["name"], "consumer-smoke");
    assert!(canary_json["results"][0]["packDurationMs"].is_u64());
    assert!(upstream.join(".riff/evidence/canary.json").is_file());

    // 3. `riff verify init --with-fitness` scaffolds architecture-fitness probes.
    let fit_ws = h.join("fitness-ws");
    std::fs::create_dir_all(&fit_ws).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&fit_ws)
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(
        fit_ws.join("package.json"),
        r#"{"name":"web-app","scripts":{"test":"echo ok","fitness":"echo arch-ok"}}"#,
    )
    .unwrap();
    let fit_str = fit_ws.to_string_lossy().into_owned();
    let init_out = riff(
        &h,
        &fit_ws,
        &["verify", "init", "--with-fitness", "--cwd", &fit_str],
    );
    assert!(
        init_out.status.success(),
        "riff verify init --with-fitness failed: {}",
        stderr(&init_out)
    );
    let generated = std::fs::read_to_string(fit_ws.join(".riff/verify.toml")).unwrap();
    assert!(generated.contains("arch-node-fitness"), "{generated}");
    assert!(generated.contains("npm run fitness"), "{generated}");
}
