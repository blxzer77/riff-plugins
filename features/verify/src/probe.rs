//! Deterministic probe executor for all 8 probe kinds: `command`, `http`
//! (with hop-by-hop loopback redirect checking & named session cookie jars),
//! `tcp`, `file`, `sqlite`, `restart_service`, `browser_dom`, and `tla`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use riff_core::workspace::ensure_confined_path;

use crate::browser::{BrowserOutcome, BrowserProbeRequest, run_browser_dom_probe};
use crate::evidence::ProbeReceipt;
use crate::harness::{ProbeSpec, interpolate, validate_loopback_url};
use crate::process::{
    ManagedService, build_loopback_http_client, resolve_env_map, run_argv_bounded,
    run_command_bounded, sanitize_filename_token, tcp_connect_loopback,
};

pub struct ProbeContext<'a> {
    pub workspace_root: &'a Path,
    pub scratch_dir: &'a Path,
    pub vars: &'a BTreeMap<String, String>,
    pub services: &'a mut BTreeMap<String, ManagedService>,
    pub cookie_jars: &'a mut BTreeMap<String, BTreeMap<String, String>>,
    pub default_timeout: Duration,
}

pub fn execute_probe(spec: &ProbeSpec, ctx: &mut ProbeContext<'_>) -> ProbeReceipt {
    let start = Instant::now();
    let id = spec.id().to_string();
    let kind = spec.kind_name().to_string();

    let result = match spec {
        ProbeSpec::Command {
            cmd,
            cwd,
            env,
            expect_exit,
            stdout_contains,
            stdout_not_contains,
            stderr_not_contains,
            timeout_ms,
            ..
        } => exec_command(
            ctx,
            cmd,
            cwd.as_deref(),
            env,
            expect_exit.unwrap_or(0),
            stdout_contains,
            stdout_not_contains,
            stderr_not_contains,
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(ctx.default_timeout),
            &id,
        ),
        ProbeSpec::Http {
            url,
            method,
            headers,
            body,
            form,
            cookie_jar,
            follow_redirects,
            expect_status,
            body_contains,
            body_not_contains,
            json_pointer_equals,
            timeout_ms,
            ..
        } => exec_http(
            ctx,
            url,
            method.as_deref().unwrap_or("GET"),
            headers,
            body.as_deref(),
            form,
            cookie_jar.as_deref(),
            follow_redirects.unwrap_or(true),
            expect_status.unwrap_or(200),
            body_contains,
            body_not_contains,
            json_pointer_equals,
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(15)),
        ),
        ProbeSpec::Tcp {
            addr,
            send,
            expect_contains,
            timeout_ms,
            ..
        } => exec_tcp(
            ctx,
            addr,
            send.as_deref(),
            expect_contains.as_deref(),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(5)),
        ),
        ProbeSpec::File {
            path,
            exists,
            non_empty,
            contains,
            not_contains,
            json_pointer_equals,
            ..
        } => exec_file(
            ctx,
            path,
            exists.unwrap_or(true),
            non_empty.unwrap_or(false),
            contains,
            not_contains,
            json_pointer_equals,
        ),
        ProbeSpec::Sqlite {
            id,
            db_path,
            sql,
            expect_contains,
            expect_equals,
            ..
        } => exec_sqlite(
            ctx,
            id,
            db_path,
            sql,
            expect_contains,
            expect_equals.as_deref(),
        ),
        ProbeSpec::RestartService { service, .. } => exec_restart_service(ctx, service),
        ProbeSpec::BrowserDom {
            url,
            wait_ms,
            eval_js,
            reload_after_eval,
            post_reload_js,
            expect_contains,
            expect_not_contains,
            forbid_console_errors,
            timeout_ms,
            ..
        } => exec_browser_dom(
            ctx,
            url,
            wait_ms.unwrap_or(150),
            eval_js.as_deref(),
            reload_after_eval.unwrap_or(false),
            post_reload_js.as_deref(),
            expect_contains,
            expect_not_contains,
            forbid_console_errors.unwrap_or(true),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(20)),
        ),
        ProbeSpec::Tla {
            id,
            spec,
            config,
            workers,
            timeout_ms,
            ..
        } => exec_tla(
            ctx,
            id,
            spec,
            config,
            workers.unwrap_or(1),
            timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(60)),
        ),
    };

    let duration_ms = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    match result {
        ProbeOutcome::Pass { summary } => ProbeReceipt {
            id,
            kind,
            passed: true,
            blocked: false,
            skipped: false,
            skip_reason: None,
            duration_ms,
            summary,
            stderr_excerpt: None,
        },
        ProbeOutcome::Fail { summary, stderr } => ProbeReceipt {
            id,
            kind,
            passed: false,
            blocked: false,
            skipped: false,
            skip_reason: None,
            duration_ms,
            summary,
            stderr_excerpt: stderr.filter(|s| !s.trim().is_empty()),
        },
        ProbeOutcome::Blocked { reason } => ProbeReceipt {
            id,
            kind,
            passed: false,
            blocked: true,
            skipped: false,
            skip_reason: None,
            duration_ms,
            summary: reason,
            stderr_excerpt: None,
        },
    }
}

enum ProbeOutcome {
    Pass {
        summary: String,
    },
    Fail {
        summary: String,
        stderr: Option<String>,
    },
    Blocked {
        reason: String,
    },
}

#[allow(clippy::too_many_arguments)]
fn exec_command(
    ctx: &ProbeContext<'_>,
    cmd: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    expect_exit: i32,
    stdout_contains: &[String],
    stdout_not_contains: &[String],
    stderr_not_contains: &[String],
    timeout: Duration,
    label: &str,
) -> ProbeOutcome {
    let merged_env = resolve_env_map(ctx.vars, env);
    let expanded_cmd = interpolate(cmd, &merged_env);
    let run_cwd = match cwd {
        Some(rel) => {
            let expanded_rel = interpolate(rel, &merged_env);
            match ensure_confined_path(ctx.workspace_root, Path::new(&expanded_rel)) {
                Ok(p) => p,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: e,
                        stderr: None,
                    };
                }
            }
        }
        None => ctx.workspace_root.to_path_buf(),
    };

    let outcome = match run_command_bounded(
        &expanded_cmd,
        &run_cwd,
        &merged_env,
        ctx.scratch_dir,
        label,
        timeout,
    ) {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    if outcome.timed_out {
        return ProbeOutcome::Fail {
            summary: format!(
                "command timed out after {}ms: `{expanded_cmd}`",
                timeout.as_millis()
            ),
            stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
        };
    }

    let actual_exit = outcome.exit_code.unwrap_or(-1);
    if actual_exit != expect_exit {
        return ProbeOutcome::Fail {
            summary: format!(
                "exit code {actual_exit} != expected {expect_exit} for `{expanded_cmd}`"
            ),
            stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
        };
    }

    for needle in stdout_contains {
        let exp = interpolate(needle, &merged_env);
        if !outcome.stdout.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("stdout missing expected substring `{exp}`"),
                stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
            };
        }
    }
    for needle in stdout_not_contains {
        let exp = interpolate(needle, &merged_env);
        if outcome.stdout.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("stdout contained forbidden substring `{exp}`"),
                stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
            };
        }
    }
    for needle in stderr_not_contains {
        let exp = interpolate(needle, &merged_env);
        if outcome.stderr.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("stderr contained forbidden substring `{exp}`"),
                stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
            };
        }
    }

    ProbeOutcome::Pass {
        summary: format!("exit {actual_exit} (`{expanded_cmd}`)"),
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_http(
    ctx: &mut ProbeContext<'_>,
    raw_url: &str,
    method_str: &str,
    headers: &BTreeMap<String, String>,
    body: Option<&str>,
    form: &BTreeMap<String, String>,
    cookie_jar: Option<&str>,
    follow_redirects: bool,
    expect_status: u16,
    body_contains: &[String],
    body_not_contains: &[String],
    json_pointer_equals: &BTreeMap<String, Value>,
    timeout: Duration,
) -> ProbeOutcome {
    let expanded_url = interpolate(raw_url, ctx.vars);
    let mut current_url = match validate_loopback_url(&expanded_url) {
        Ok(u) => u,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: format!("HTTP client error: {e}"),
                stderr: None,
            };
        }
    };

    let mut current_method = method_str.to_ascii_uppercase();
    let initial_body = if !form.is_empty() {
        let mut serializer = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in form {
            serializer.append_pair(k, &interpolate(v, ctx.vars));
        }
        Some((
            serializer.finish(),
            Some("application/x-www-form-urlencoded".to_string()),
        ))
    } else {
        body.map(|b| (interpolate(b, ctx.vars), None))
    };

    let mut include_payload = true;
    let mut hops = 0usize;

    let (status_code, resp_text) = loop {
        let method = match reqwest::Method::from_bytes(current_method.as_bytes()) {
            Ok(m) => m,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("invalid HTTP method `{current_method}`: {e}"),
                    stderr: None,
                };
            }
        };

        let mut req = client.request(method, current_url.clone());
        for (k, v) in headers {
            if !include_payload
                && (k.eq_ignore_ascii_case("content-type")
                    || k.eq_ignore_ascii_case("content-length"))
            {
                continue;
            }
            req = req.header(k.as_str(), interpolate(v, ctx.vars));
        }
        if let Some(jar_name) = cookie_jar
            && let Some(jar) = ctx.cookie_jars.get(jar_name)
            && !jar.is_empty()
        {
            let cookie_hdr = jar
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            req = req.header("cookie", cookie_hdr);
        }
        if include_payload && let Some((ref payload, ref ct)) = initial_body {
            if let Some(content_type) = ct
                && !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("content-type"))
            {
                req = req.header("content-type", content_type.as_str());
            }
            req = req.body(payload.clone());
        }

        let resp = match riff_core::runtime::block_on(async move { req.send().await }) {
            Ok(r) => r,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("HTTP {current_method} `{current_url}` failed: {e}"),
                    stderr: None,
                };
            }
        };

        if let Some(jar_name) = cookie_jar {
            let jar = ctx.cookie_jars.entry(jar_name.to_string()).or_default();
            for val in resp.headers().get_all("set-cookie") {
                if let Ok(raw_cookie) = val.to_str() {
                    let mut parts = raw_cookie.split(';');
                    if let Some(first_pair) = parts.next()
                        && let Some((ck, cv)) = first_pair.split_once('=')
                    {
                        let key = ck.trim().to_string();
                        let val = cv.trim().to_string();
                        let unquoted = val.trim_matches('"');
                        let expired_by_attr = parts.any(|attr| {
                            let a = attr.trim();
                            if let Some((ak, av)) = a.split_once('=') {
                                if ak.trim().eq_ignore_ascii_case("max-age") {
                                    return av.trim().parse::<i64>().is_ok_and(|n| n <= 0);
                                }
                                if ak.trim().eq_ignore_ascii_case("expires") {
                                    return av.contains("1970");
                                }
                            }
                            false
                        });
                        if unquoted.is_empty() || expired_by_attr {
                            jar.remove(&key);
                        } else {
                            jar.insert(key, val);
                        }
                    }
                }
            }
        }

        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);

        if follow_redirects
            && matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = location
        {
            hops += 1;
            if hops > 5 {
                return ProbeOutcome::Fail {
                    summary: format!("HTTP `{expanded_url}` exceeded 5 redirects"),
                    stderr: None,
                };
            }
            let next = match current_url.join(&loc) {
                Ok(u) => u,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: format!("invalid redirect Location `{loc}`: {e}"),
                        stderr: None,
                    };
                }
            };
            current_url = match validate_loopback_url(next.as_str()) {
                Ok(u) => u,
                Err(e) => {
                    return ProbeOutcome::Fail {
                        summary: format!("redirect blocked: {e}"),
                        stderr: None,
                    };
                }
            };
            if matches!(status, 301..=303) {
                if current_method != "HEAD" {
                    current_method = "GET".into();
                }
                include_payload = false;
            }
            continue;
        }

        let text = match riff_core::runtime::block_on(async move { resp.text().await }) {
            Ok(t) => t,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!(
                        "HTTP body read failed ({current_method} `{current_url}`): {e}"
                    ),
                    stderr: None,
                };
            }
        };
        break (status, text);
    };

    // Reuse build_loopback_http_client import cleanly (used by readiness checks)
    let _ = build_loopback_http_client;

    if status_code != expect_status {
        return ProbeOutcome::Fail {
            summary: format!(
                "HTTP status {status_code} != expected {expect_status} ({method_str} `{expanded_url}`)"
            ),
            stderr: Some(truncate_str(&resp_text, 1024)),
        };
    }

    for needle in body_contains {
        let exp = interpolate(needle, ctx.vars);
        if !resp_text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("HTTP body missing `{exp}` ({method_str} `{expanded_url}`)"),
                stderr: Some(truncate_str(&resp_text, 1024)),
            };
        }
    }
    for needle in body_not_contains {
        let exp = interpolate(needle, ctx.vars);
        if resp_text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!(
                    "HTTP body contained forbidden `{exp}` ({method_str} `{expanded_url}`)"
                ),
                stderr: Some(truncate_str(&resp_text, 1024)),
            };
        }
    }

    if !json_pointer_equals.is_empty() {
        let parsed: Value = match serde_json::from_str(&resp_text) {
            Ok(v) => v,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("HTTP body is not valid JSON: {e}"),
                    stderr: Some(truncate_str(&resp_text, 1024)),
                };
            }
        };
        for (ptr, expected_val) in json_pointer_equals {
            let actual = parsed.pointer(ptr);
            if actual != Some(expected_val) {
                return ProbeOutcome::Fail {
                    summary: format!(
                        "JSON pointer `{ptr}` = {:?}, expected {expected_val}",
                        actual
                    ),
                    stderr: Some(truncate_str(&resp_text, 1024)),
                };
            }
        }
    }

    ProbeOutcome::Pass {
        summary: format!("HTTP {status_code} ({method_str} `{expanded_url}`)"),
    }
}

fn exec_tcp(
    ctx: &ProbeContext<'_>,
    addr: &str,
    send: Option<&str>,
    expect_contains: Option<&str>,
    timeout: Duration,
) -> ProbeOutcome {
    let expanded_addr = interpolate(addr, ctx.vars);
    let mut stream = match tcp_connect_loopback(&expanded_addr, timeout) {
        Ok(s) => s,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: format!("TCP connect `{expanded_addr}` failed: {e}"),
                stderr: None,
            };
        }
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    if let Some(payload) = send {
        let data = interpolate(payload, ctx.vars);
        if let Err(e) = stream.write_all(data.as_bytes()) {
            return ProbeOutcome::Fail {
                summary: format!("TCP write to `{expanded_addr}` failed: {e}"),
                stderr: None,
            };
        }
    }

    if let Some(needle) = expect_contains {
        let exp = interpolate(needle, ctx.vars);
        let deadline = Instant::now() + timeout;
        let mut collected = Vec::new();
        let mut chunk = [0u8; 4096];
        let mut read_err: Option<String> = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                read_err = Some(format!("timed out after {}ms", timeout.as_millis()));
                break;
            }
            let _ = stream.set_read_timeout(Some(remaining.min(Duration::from_millis(200))));
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    collected.extend_from_slice(&chunk[..n]);
                    if String::from_utf8_lossy(&collected).contains(&exp) {
                        break;
                    }
                    if collected.len() >= 64 * 1024 {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if Instant::now() >= deadline {
                        read_err = Some(e.to_string());
                        break;
                    }
                    continue;
                }
                Err(e) => {
                    read_err = Some(e.to_string());
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&collected);
        if !text.contains(&exp) || (exp.is_empty() && read_err.is_some()) {
            let detail = match read_err {
                Some(err) if text.is_empty() => err,
                Some(err) => format!("{err}; received: {}", truncate_str(&text, 512)),
                None => truncate_str(&text, 512),
            };
            return ProbeOutcome::Fail {
                summary: format!("TCP response from `{expanded_addr}` missing `{exp}`"),
                stderr: Some(detail),
            };
        }
    }

    ProbeOutcome::Pass {
        summary: format!("TCP connected (`{expanded_addr}`)"),
    }
}

fn exec_file(
    ctx: &ProbeContext<'_>,
    rel_path: &str,
    expect_exists: bool,
    non_empty: bool,
    contains: &[String],
    not_contains: &[String],
    json_pointer_equals: &BTreeMap<String, Value>,
) -> ProbeOutcome {
    let expanded = interpolate(rel_path, ctx.vars);
    let full = match ensure_confined_path(ctx.workspace_root, Path::new(&expanded)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    let exists = full.exists();
    if exists != expect_exists {
        return ProbeOutcome::Fail {
            summary: format!("file `{expanded}` exists={exists}, expected exists={expect_exists}"),
            stderr: None,
        };
    }
    if !expect_exists {
        return ProbeOutcome::Pass {
            summary: format!("file `{expanded}` absent as expected"),
        };
    }

    let bytes = match std::fs::read(&full) {
        Ok(b) => b,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: format!("cannot read `{expanded}`: {e}"),
                stderr: None,
            };
        }
    };
    if non_empty && bytes.is_empty() {
        return ProbeOutcome::Fail {
            summary: format!("file `{expanded}` is empty"),
            stderr: None,
        };
    }

    let text = String::from_utf8_lossy(&bytes);
    for needle in contains {
        let exp = interpolate(needle, ctx.vars);
        if !text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("file `{expanded}` missing `{exp}`"),
                stderr: None,
            };
        }
    }
    for needle in not_contains {
        let exp = interpolate(needle, ctx.vars);
        if text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("file `{expanded}` contains forbidden `{exp}`"),
                stderr: None,
            };
        }
    }
    if !json_pointer_equals.is_empty() {
        let parsed: Value = match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                return ProbeOutcome::Fail {
                    summary: format!("file `{expanded}` is not valid JSON: {e}"),
                    stderr: None,
                };
            }
        };
        for (ptr, expected_val) in json_pointer_equals {
            let actual = parsed.pointer(ptr);
            if actual != Some(expected_val) {
                return ProbeOutcome::Fail {
                    summary: format!(
                        "file `{expanded}` JSON pointer `{ptr}` = {:?}, expected {expected_val}",
                        actual
                    ),
                    stderr: None,
                };
            }
        }
    }

    ProbeOutcome::Pass {
        summary: format!("file `{expanded}` verified ({} bytes)", bytes.len()),
    }
}

fn exec_sqlite(
    ctx: &ProbeContext<'_>,
    id: &str,
    db_path: &str,
    sql: &str,
    expect_contains: &[String],
    expect_equals: Option<&str>,
) -> ProbeOutcome {
    let expanded_db = interpolate(db_path, ctx.vars);
    let full_db = match ensure_confined_path(ctx.workspace_root, Path::new(&expanded_db)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };
    if !full_db.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("SQLite database `{expanded_db}` does not exist"),
            stderr: None,
        };
    }
    let expanded_sql = interpolate(sql, ctx.vars);
    if expanded_sql.trim_start().starts_with('.') {
        return ProbeOutcome::Fail {
            summary: format!(
                "SQLite dot-commands are forbidden in `sqlite` probes (`{}`)",
                truncate_str(expanded_sql.trim(), 60)
            ),
            stderr: None,
        };
    }

    // Prefer `sqlite3 -readonly -safe` when present; fall back to read-only Python 3
    // stdlib `sqlite3` URI mode (`?mode=ro` + `PRAGMA query_only = ON`) inside a
    // timeout-bounded process group.
    let outcome = if which_binary("sqlite3").is_some() {
        let args = vec![
            "-readonly".to_string(),
            "-safe".to_string(),
            "-cmd".to_string(),
            ".timeout 5000".to_string(),
            full_db.to_string_lossy().into_owned(),
            expanded_sql.clone(),
        ];
        run_argv_bounded(
            "sqlite3",
            &args,
            ctx.workspace_root,
            ctx.vars,
            ctx.scratch_dir,
            id,
            ctx.default_timeout,
        )
    } else if which_binary("python3").is_some() {
        let py = r#"
import sqlite3, sys
from urllib.parse import quote
db_uri = "file:" + quote(sys.argv[1], safe="/:") + "?mode=ro"
conn = sqlite3.connect(db_uri, uri=True, timeout=5.0)
conn.execute("PRAGMA query_only = ON")
sql = sys.argv[2]
parts = [p.strip() for p in sql.split(";") if p.strip()]
rows = []
for part in parts:
    cur = conn.execute(part)
    if cur.description is not None:
        rows = cur.fetchall()
for row in rows:
    print("|".join("" if v is None else str(v) for v in row))
"#;
        let args = vec![
            "-c".to_string(),
            py.to_string(),
            full_db.to_string_lossy().into_owned(),
            expanded_sql.clone(),
        ];
        run_argv_bounded(
            "python3",
            &args,
            ctx.workspace_root,
            ctx.vars,
            ctx.scratch_dir,
            id,
            ctx.default_timeout,
        )
    } else {
        return ProbeOutcome::Blocked {
            reason: "neither `sqlite3` nor `python3` available to query SQLite".into(),
        };
    };

    let out = match outcome {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    if out.timed_out {
        return ProbeOutcome::Fail {
            summary: format!(
                "SQLite query timed out after {}ms on `{expanded_db}`",
                ctx.default_timeout.as_millis()
            ),
            stderr: Some(excerpt(&out.stderr, &out.stdout)),
        };
    }

    if out.exit_code != Some(0) {
        return ProbeOutcome::Fail {
            summary: format!("SQLite query failed on `{expanded_db}`"),
            stderr: Some(excerpt(&out.stderr, &out.stdout)),
        };
    }

    let stdout = out.stdout.trim().to_string();
    if let Some(eq) = expect_equals {
        let exp = interpolate(eq, ctx.vars);
        if stdout != exp {
            return ProbeOutcome::Fail {
                summary: format!("SQLite result `{stdout}` != expected `{exp}`"),
                stderr: None,
            };
        }
    }
    for needle in expect_contains {
        let exp = interpolate(needle, ctx.vars);
        if !stdout.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("SQLite result `{stdout}` missing `{exp}`"),
                stderr: None,
            };
        }
    }

    ProbeOutcome::Pass {
        summary: format!("SQLite `{expanded_db}` -> `{}`", truncate_str(&stdout, 120)),
    }
}

fn exec_restart_service(ctx: &mut ProbeContext<'_>, service_name: &str) -> ProbeOutcome {
    let Some(svc) = ctx.services.get_mut(service_name) else {
        return ProbeOutcome::Fail {
            summary: format!("unknown service `{service_name}`"),
            stderr: None,
        };
    };
    match svc.restart() {
        Ok(()) => ProbeOutcome::Pass {
            summary: format!("service `{service_name}` stopped, respawned, and passed readiness"),
        },
        Err(e) => ProbeOutcome::Fail {
            summary: format!("service `{service_name}` failed to restart: {e}"),
            stderr: None,
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn exec_browser_dom(
    ctx: &ProbeContext<'_>,
    raw_url: &str,
    wait_ms: u64,
    eval_js: Option<&str>,
    reload_after_eval: bool,
    post_reload_js: Option<&str>,
    expect_contains: &[String],
    expect_not_contains: &[String],
    forbid_console_errors: bool,
    timeout: Duration,
) -> ProbeOutcome {
    let expanded_url = interpolate(raw_url, ctx.vars);
    let expanded_eval = eval_js.map(|s| interpolate(s, ctx.vars));
    let expanded_post = post_reload_js.map(|s| interpolate(s, ctx.vars));

    let outcome = match run_browser_dom_probe(&BrowserProbeRequest {
        url: &expanded_url,
        wait_ms,
        eval_js: expanded_eval.as_deref(),
        reload_after_eval,
        post_reload_js: expanded_post.as_deref(),
        timeout,
        scratch_dir: ctx.scratch_dir,
    }) {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };

    match outcome {
        BrowserOutcome::Blocked { reason } => ProbeOutcome::Blocked { reason },
        BrowserOutcome::Executed {
            html,
            eval_result,
            post_reload_result,
            console_errors,
        } => {
            if forbid_console_errors && !console_errors.is_empty() {
                return ProbeOutcome::Fail {
                    summary: format!(
                        "browser console/runtime reported {} error(s) on `{expanded_url}`",
                        console_errors.len()
                    ),
                    stderr: Some(console_errors.join("\n")),
                };
            }

            // When `reload_after_eval` is enabled, judge `expect_contains` /
            // `expect_not_contains` strictly on post-reload output & DOM so
            // pre-reload `eval_result` cannot mask lost client persistence.
            let combined_surface = if reload_after_eval {
                format!("{}\n{}", post_reload_result.as_deref().unwrap_or(""), html)
            } else {
                format!(
                    "{}\n{}\n{}",
                    eval_result.as_deref().unwrap_or(""),
                    post_reload_result.as_deref().unwrap_or(""),
                    html
                )
            };

            for needle in expect_contains {
                let exp = interpolate(needle, ctx.vars);
                if !combined_surface.contains(&exp) {
                    return ProbeOutcome::Fail {
                        summary: format!(
                            "rendered DOM/JS output on `{expanded_url}` missing `{exp}`"
                        ),
                        stderr: Some(truncate_str(&combined_surface, 1024)),
                    };
                }
            }
            for needle in expect_not_contains {
                let exp = interpolate(needle, ctx.vars);
                if combined_surface.contains(&exp) {
                    return ProbeOutcome::Fail {
                        summary: format!(
                            "rendered DOM/JS output on `{expanded_url}` contained forbidden `{exp}`"
                        ),
                        stderr: Some(truncate_str(&combined_surface, 1024)),
                    };
                }
            }

            ProbeOutcome::Pass {
                summary: format!(
                    "browser_dom `{expanded_url}` passed{}",
                    if reload_after_eval {
                        " (including reload persistence)"
                    } else {
                        ""
                    }
                ),
            }
        }
    }
}

fn exec_tla(
    ctx: &ProbeContext<'_>,
    id: &str,
    spec: &str,
    config: &str,
    workers: u32,
    timeout: Duration,
) -> ProbeOutcome {
    let spec_rel = interpolate(spec, ctx.vars);
    let cfg_rel = interpolate(config, ctx.vars);
    let spec_path = match ensure_confined_path(ctx.workspace_root, Path::new(&spec_rel)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };
    let cfg_path = match ensure_confined_path(ctx.workspace_root, Path::new(&cfg_rel)) {
        Ok(p) => p,
        Err(e) => {
            return ProbeOutcome::Fail {
                summary: e,
                stderr: None,
            };
        }
    };
    if !spec_path.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("TLA+ spec `{spec_rel}` does not exist"),
            stderr: None,
        };
    }
    if !cfg_path.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("TLA+ config `{cfg_rel}` does not exist"),
            stderr: None,
        };
    }

    let jar = std::env::var("TLA2TOOLS")
        .ok()
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            let p = std::path::PathBuf::from("/usr/local/share/java/tla2tools.jar");
            p.is_file().then_some(p)
        });

    let safe_id = sanitize_filename_token(id);
    let metadir = ctx.scratch_dir.join(format!("tlc-{safe_id}"));
    let (program, argv): (&str, Vec<String>) = if let Some(jar_path) =
        jar.filter(|_| which_binary("java").is_some())
    {
        (
            "java",
            vec![
                "-XX:+UseParallelGC".into(),
                "-cp".into(),
                jar_path.to_string_lossy().into_owned(),
                "tlc2.TLC".into(),
                "-workers".into(),
                workers.max(1).to_string(),
                "-cleanup".into(),
                "-metadir".into(),
                metadir.to_string_lossy().into_owned(),
                "-config".into(),
                cfg_path.to_string_lossy().into_owned(),
                spec_path.to_string_lossy().into_owned(),
            ],
        )
    } else if which_binary("tlc").is_some() {
        (
            "tlc",
            vec![
                "-workers".into(),
                workers.max(1).to_string(),
                "-cleanup".into(),
                "-metadir".into(),
                metadir.to_string_lossy().into_owned(),
                "-config".into(),
                cfg_path.to_string_lossy().into_owned(),
                spec_path.to_string_lossy().into_owned(),
            ],
        )
    } else {
        return ProbeOutcome::Blocked {
            reason: "TLA+ model checker (`java` + `tla2tools.jar`, or `tlc`) not installed".into(),
        };
    };

    let spec_dir = spec_path.parent().unwrap_or(ctx.workspace_root);
    match run_argv_bounded(
        program,
        &argv,
        spec_dir,
        ctx.vars,
        ctx.scratch_dir,
        id,
        timeout,
    ) {
        Err(e) => ProbeOutcome::Fail {
            summary: e,
            stderr: None,
        },
        Ok(out) => {
            if out.timed_out {
                return ProbeOutcome::Fail {
                    summary: format!("TLC timed out after {} ms", timeout.as_millis()),
                    stderr: Some(excerpt(&out.stderr, &out.stdout)),
                };
            }
            let combined = format!("{}\n{}", out.stdout, out.stderr);
            if out.exit_code == Some(0)
                && combined.contains("Model checking completed. No error has been found.")
            {
                ProbeOutcome::Pass {
                    summary: format!("TLC verified `{spec_rel}` with zero errors"),
                }
            } else {
                ProbeOutcome::Fail {
                    summary: format!("TLC failed on `{spec_rel}` (exit {:?})", out.exit_code),
                    stderr: Some(excerpt(&out.stderr, &out.stdout)),
                }
            }
        }
    }
}

fn which_binary(name: &str) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let win_cand = dir.join(format!("{name}.{ext}"));
                if win_cand.is_file() {
                    return Some(win_cand);
                }
            }
        }
    }
    None
}

fn excerpt(stderr: &str, stdout: &str) -> String {
    let src = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    truncate_str(src, 1500)
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push_str("...[truncated]");
        out
    }
}
