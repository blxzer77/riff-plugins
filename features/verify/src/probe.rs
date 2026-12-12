//! Deterministic probe executor for all 7 probe kinds: `command`, `http`
//! (with hop-by-hop loopback redirect checking & named session cookie jars),
//! `tcp`, `file`, `sqlite`, `restart_service`, and `browser_dom`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::browser::{BrowserOutcome, BrowserProbeRequest, run_browser_dom_probe};
use crate::evidence::ProbeReceipt;
use crate::harness::{ProbeSpec, interpolate, validate_loopback_url};
use crate::process::{
    ManagedService, build_loopback_http_client, run_command_bounded, tcp_connect_loopback,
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
            db_path,
            sql,
            expect_contains,
            expect_equals,
            ..
        } => exec_sqlite(ctx, db_path, sql, expect_contains, expect_equals.as_deref()),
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
            duration_ms,
            summary,
            stderr_excerpt: None,
        },
        ProbeOutcome::Fail { summary, stderr } => ProbeReceipt {
            id,
            kind,
            passed: false,
            blocked: false,
            duration_ms,
            summary,
            stderr_excerpt: stderr.filter(|s| !s.trim().is_empty()),
        },
        ProbeOutcome::Blocked { reason } => ProbeReceipt {
            id,
            kind,
            passed: false,
            blocked: true,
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
    let expanded_cmd = interpolate(cmd, ctx.vars);
    let run_cwd = match cwd {
        Some(rel) => ctx.workspace_root.join(interpolate(rel, ctx.vars)),
        None => ctx.workspace_root.to_path_buf(),
    };
    let mut merged_env = ctx.vars.clone();
    for (k, v) in env {
        merged_env.insert(k.clone(), interpolate(v, ctx.vars));
    }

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
        let exp = interpolate(needle, ctx.vars);
        if !outcome.stdout.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("stdout missing expected substring `{exp}`"),
                stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
            };
        }
    }
    for needle in stdout_not_contains {
        let exp = interpolate(needle, ctx.vars);
        if outcome.stdout.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("stdout contained forbidden substring `{exp}`"),
                stderr: Some(excerpt(&outcome.stderr, &outcome.stdout)),
            };
        }
    }
    for needle in stderr_not_contains {
        let exp = interpolate(needle, ctx.vars);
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
                if let Ok(raw_cookie) = val.to_str()
                    && let Some(first_pair) = raw_cookie.split(';').next()
                    && let Some((ck, cv)) = first_pair.split_once('=')
                {
                    let key = ck.trim().to_string();
                    let val = cv.trim().to_string();
                    if val.is_empty() {
                        jar.remove(&key);
                    } else {
                        jar.insert(key, val);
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

        if follow_redirects && matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = location {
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
                if matches!(status, 301 | 302 | 303) {
                    current_method = "GET".into();
                    include_payload = false;
                }
                continue;
            }
        }

        let text =
            riff_core::runtime::block_on(async move { resp.text().await }).unwrap_or_default();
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
        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).unwrap_or(0);
        let text = String::from_utf8_lossy(&buf[..n]);
        if !text.contains(&exp) {
            return ProbeOutcome::Fail {
                summary: format!("TCP response from `{expanded_addr}` missing `{exp}`"),
                stderr: Some(truncate_str(&text, 512)),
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
    let full = if Path::new(&expanded).is_absolute() {
        Path::new(&expanded).to_path_buf()
    } else {
        ctx.workspace_root.join(&expanded)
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
    db_path: &str,
    sql: &str,
    expect_contains: &[String],
    expect_equals: Option<&str>,
) -> ProbeOutcome {
    let expanded_db = interpolate(db_path, ctx.vars);
    let full_db = if Path::new(&expanded_db).is_absolute() {
        Path::new(&expanded_db).to_path_buf()
    } else {
        ctx.workspace_root.join(&expanded_db)
    };
    if !full_db.is_file() {
        return ProbeOutcome::Fail {
            summary: format!("SQLite database `{expanded_db}` does not exist"),
            stderr: None,
        };
    }
    let expanded_sql = interpolate(sql, ctx.vars);

    // Prefer `sqlite3` CLI when present; fall back to Python 3 stdlib `sqlite3`
    // so hosts without the standalone `sqlite3` apt package still run natively.
    let output = Command::new("sqlite3")
        .arg(&full_db)
        .arg(&expanded_sql)
        .output()
        .or_else(|_| {
            let py = r#"
import sqlite3, sys
conn = sqlite3.connect(sys.argv[1])
cur = conn.execute(sys.argv[2])
for row in cur.fetchall():
    print("|".join("" if v is None else str(v) for v in row))
"#;
            Command::new("python3")
                .arg("-c")
                .arg(py)
                .arg(&full_db)
                .arg(&expanded_sql)
                .output()
        });

    let out = match output {
        Ok(o) => o,
        Err(e) => {
            return ProbeOutcome::Blocked {
                reason: format!("neither `sqlite3` nor `python3` available to query SQLite: {e}"),
            };
        }
    };

    if !out.status.success() {
        return ProbeOutcome::Fail {
            summary: format!("SQLite query failed on `{expanded_db}`"),
            stderr: Some(String::from_utf8_lossy(&out.stderr).into_owned()),
        };
    }

    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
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

            let combined_surface = format!(
                "{}\n{}\n{}",
                eval_result.as_deref().unwrap_or(""),
                post_reload_result.as_deref().unwrap_or(""),
                html
            );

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
    let spec_path = ctx.workspace_root.join(&spec_rel);
    let cfg_path = ctx.workspace_root.join(&cfg_rel);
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

    let metadir = ctx.scratch_dir.join(format!("tlc-{id}"));
    let cmd_str = if let Some(jar_path) = jar {
        format!(
            "java -XX:+UseParallelGC -cp '{}' tlc2.TLC -workers {} -cleanup -metadir '{}' -config '{}' '{}'",
            jar_path.display(),
            workers.max(1),
            metadir.display(),
            cfg_path.display(),
            spec_path.display()
        )
    } else if Command::new("tlc").arg("-h").output().is_ok() {
        format!(
            "tlc -workers {} -cleanup -metadir '{}' -config '{}' '{}'",
            workers.max(1),
            metadir.display(),
            cfg_path.display(),
            spec_path.display()
        )
    } else {
        return ProbeOutcome::Blocked {
            reason: "TLA+ model checker (`tla2tools.jar` / `tlc`) not installed".into(),
        };
    };

    let spec_dir = spec_path.parent().unwrap_or(ctx.workspace_root);
    match run_command_bounded(&cmd_str, spec_dir, ctx.vars, ctx.scratch_dir, id, timeout) {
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
