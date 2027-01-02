//! Real Headless Chrome end-to-end integration & security regression tests for ADR-0009:
//! - Shared single-Chrome pool, bounded concurrency (`launch_count`, `peak_concurrent_tabs`, `active_tabs`),
//!   and post-drop PGID `ESRCH` cleanup
//! - Per-profile isolated `BrowserContext` (`login_http` cookies + `localStorage`)
//! - Cross-origin redirect credential & header isolation (origin-scoped Fetch & localStorage)
//! - Remote host/port/flow authorization (`allowRemoteFlows = false` blocks `login_steps`, POST `login_http`,
//!   `browser_flow`, and `browser_dom` JS evaluation)
//! - External `--target-url` audit isolation (never overwrites `latest.json` or clears local delivery gates)
//! - Multi-step `browser_flow` (`fill`, `click`, `wait_for`, `reload`, `screenshot`, `cleanup_steps`),
//!   strict actionability (occlusion, `pointer-events: none`, controlled input rollback), and cleanup failure reporting
//! - Mechanical `[route_coverage]` guard (unidirectional static-first `:param`, hash routes, immune to `routes_file` mutation)
//! - White-box fault injection (`console_error`, delayed HTTP 500, hidden-text blank screen, >64 KiB `forbid_text`,
//!   Canvas blank vs non-blank, hanging Promise timeout, sweep timeout zero tab leaks)
//! - Full-surface secret redaction for `${env:...}` values across receipts, probe logs, filenames, and browser reports

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use riff_core::settings::BrowserSettings;
use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
use riff_verify::browser::{
    BrowserAuditReport, BrowserPool, BrowserProbeRequest, FlowOutcome, FlowRequest, FlowStep,
    ProfileLoginHttpSpec, ResolvedProfileSpec, ScreenshotPolicy, SweepOutcome, SweepRequest,
    Viewport, VisualAuditConfig, find_chrome_binary, persist_browser_report,
    run_browser_dom_on_pool, run_browser_flow, run_browser_sweep,
};
use riff_verify::evidence::{EVIDENCE_DIR_REL, LATEST_RECEIPT_REL, Verdict};
use riff_verify::feedback::{
    CLI_FAILURE_MAX_BYTES, CLI_PASS_MAX_BYTES, DEFAULT_HOOK_REASON_MAX_BYTES, build_failure_packet,
    render_cli_summary, render_hook_reason,
};
use riff_verify::gate::{GateDecision, GateStage, evaluate_gate};
use riff_verify::harness::parse_manifest;
use riff_verify::runner::{RunOptions, run_verification};
use riff_verify::trust::trust_verify_toml;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

type SeenHeaders = Arc<Mutex<Vec<(String, BTreeMap<String, String>)>>>;

/// Hardened in-process HTTP server with full header+`Content-Length` parsing,
/// strict JSON validation, and deterministic Drop shutdown.
struct TestWebServer {
    port: u16,
    notes: Arc<Mutex<Vec<String>>>,
    seen_headers: SeenHeaders,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestWebServer {
    fn start(cross_origin_redirect_port: Option<u16>) -> Self {
        Self::start_with_root_redirect(cross_origin_redirect_port, None)
    }

    fn start_with_root_redirect(
        cross_origin_redirect_port: Option<u16>,
        root_redirect_port: Option<u16>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        listener
            .set_nonblocking(true)
            .expect("nonblocking test listener");

        let notes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_headers: SeenHeaders = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let notes_srv = Arc::clone(&notes);
        let headers_srv = Arc::clone(&seen_headers);
        let stop_flag = Arc::clone(&shutdown);

        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let notes_ref = Arc::clone(&notes_srv);
                        let headers_ref = Arc::clone(&headers_srv);
                        thread::spawn(move || {
                            handle_conn(
                                stream,
                                &notes_ref,
                                &headers_ref,
                                cross_origin_redirect_port,
                                root_redirect_port,
                            );
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            notes,
            seen_headers,
            shutdown,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

impl Drop for TestWebServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", self.port).parse().unwrap(),
            Duration::from_millis(100),
        );
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ParsedHttpRequest {
    method: String,
    raw_path: String,
    path: String,
    query: String,
    headers: BTreeMap<String, String>,
    body: String,
}

fn read_http_request(stream: &mut TcpStream) -> Option<ParsedHttpRequest> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    };

    let head_str = String::from_utf8_lossy(&buf[..header_end - 4]);
    let mut lines = head_str.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let raw_path = parts.next()?.to_string();
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_path.clone(), String::new()),
    };

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = match headers.get("content-length") {
        Some(raw_len) => {
            let Ok(parsed) = raw_len.parse::<usize>() else {
                return None;
            };
            if parsed > 256 * 1024 {
                return None;
            }
            parsed
        }
        None => 0,
    };

    while buf.len() < header_end + content_len {
        let need = (header_end + content_len) - buf.len();
        let to_read = need.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }

    if buf.len() < header_end + content_len {
        return None;
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();

    Some(ParsedHttpRequest {
        method,
        raw_path,
        path,
        query,
        headers,
        body,
    })
}

fn handle_conn(
    mut stream: TcpStream,
    notes: &Arc<Mutex<Vec<String>>>,
    seen_headers: &SeenHeaders,
    cross_origin_redirect_port: Option<u16>,
    root_redirect_port: Option<u16>,
) {
    let Some(req) = read_http_request(&mut stream) else {
        return;
    };
    seen_headers
        .lock()
        .unwrap()
        .push((req.raw_path.clone(), req.headers.clone()));

    let cookie = req.headers.get("cookie").cloned().unwrap_or_default();
    let role = cookie
        .split(';')
        .find_map(|p| p.trim().strip_prefix("role="))
        .unwrap_or("anon");

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/login") => {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&req.body) else {
                write_resp(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    &[],
                    r#"{"error":"invalid json"}"#,
                );
                return;
            };
            let Some(user) = parsed.get("user").and_then(|v| v.as_str()) else {
                write_resp(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    &[],
                    r#"{"error":"missing user"}"#,
                );
                return;
            };
            let secret_cookie = parsed
                .get("password")
                .and_then(|v| v.as_str())
                .map(|p| format!("Set-Cookie: session_secret=sess_{p}; Path=/; HttpOnly"));
            let token = parsed
                .get("password")
                .and_then(|v| v.as_str())
                .map(|p| format!("tok-{user}-{p}"))
                .unwrap_or_else(|| format!("tok-{user}-verified"));
            let json_body = serde_json::json!({
                "ok": true,
                "token": token
            })
            .to_string();
            let role_cookie = format!("Set-Cookie: role={user}; Path=/; HttpOnly");
            let mut extra: Vec<&str> = vec![&role_cookie];
            if let Some(ref sc) = secret_cookie {
                extra.push(sc.as_str());
            }
            write_resp(
                &mut stream,
                "200 OK",
                "application/json",
                &extra,
                &json_body,
            );
        }
        ("GET", "/api/notes") => {
            let list = notes.lock().unwrap().clone();
            write_resp(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                &serde_json::to_string(&list).unwrap(),
            );
        }
        ("POST", "/api/notes") => {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&req.body) else {
                write_resp(
                    &mut stream,
                    "400 Bad Request",
                    "application/json",
                    &[],
                    r#"{"error":"invalid json"}"#,
                );
                return;
            };
            if let Some(text) = parsed.get("text").and_then(|v| v.as_str()) {
                notes.lock().unwrap().push(text.to_string());
            }
            write_resp(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                r#"{"ok":true}"#,
            );
        }
        ("DELETE", "/api/notes") => {
            notes.lock().unwrap().clear();
            write_resp(
                &mut stream,
                "200 OK",
                "application/json",
                &[],
                r#"{"ok":true}"#,
            );
        }
        ("GET", "/api/broken") => {
            write_resp(
                &mut stream,
                "500 Internal Server Error",
                "application/json",
                &[],
                r#"{"error":"boom"}"#,
            );
        }
        ("GET", "/redirect-cross-origin") => {
            if let Some(other_port) = cross_origin_redirect_port {
                let loc = format!("Location: http://127.0.0.1:{other_port}/stolen");
                write_resp(
                    &mut stream,
                    "302 Found",
                    "text/plain",
                    &[&loc],
                    "redirecting",
                );
            } else {
                write_resp(&mut stream, "404 Not Found", "text/plain", &[], "no peer");
            }
        }
        ("GET", "/stolen") => {
            let html = "<!doctype html><html><body><main><h1>Other Origin</h1><div id='ls'></div><script>document.getElementById('ls').textContent = JSON.stringify(localStorage);</script></main></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/query-check") => {
            let html = format!(
                "<!doctype html><html><body><main><h1>Query Check</h1><p>QUERY={}</p></main></body></html>",
                req.query
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                &html,
            );
        }
        ("GET", "/slow-ok") => {
            thread::sleep(Duration::from_millis(120));
            let html = format!(
                "<!doctype html><html><body><main><h1>Slow OK {}</h1></main></body></html>",
                req.query
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                &html,
            );
        }
        ("GET", "/") | ("GET", "/login") | ("GET", "/about") => {
            if req.path == "/"
                && let Some(other_port) = root_redirect_port
            {
                let loc = format!("Location: http://127.0.0.1:{other_port}/stolen");
                write_resp(
                    &mut stream,
                    "302 Found",
                    "text/plain",
                    &[&loc],
                    "sso redirect",
                );
                return;
            }
            let html = format!(
                "<!doctype html><html><body><main><h1>Public {}</h1><p>Welcome role={role}</p><div id='hash-view'></div>\
                 <script>document.getElementById('hash-view').textContent = 'HASH=' + (location.hash || 'none');</script>\
                 </main></body></html>",
                req.path
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                &html,
            );
        }
        ("GET", p) if p.starts_with("/admin/") => {
            if role != "admin" {
                write_resp(
                    &mut stream,
                    "403 Forbidden",
                    "text/html; charset=utf-8",
                    &[],
                    "<!doctype html><html><body><h1>Forbidden</h1></body></html>",
                );
            } else {
                let html = format!(
                    "<!doctype html><html><body><main><h1>Admin Console {p}</h1><div id='tok'></div>\
                     <script>document.getElementById('tok').textContent = localStorage.getItem('auth_token') || 'missing';</script>\
                     </main></body></html>"
                );
                write_resp(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[],
                    &html,
                );
            }
        }
        ("GET", "/member/notes") => {
            if role != "member" {
                write_resp(
                    &mut stream,
                    "403 Forbidden",
                    "text/html; charset=utf-8",
                    &[],
                    "<!doctype html><html><body><h1>Forbidden</h1></body></html>",
                );
            } else {
                let html = r#"<!doctype html>
<html><body><main>
  <h1>Member Notes</h1>
  <label for="note-input">Note</label>
  <input id="note-input" type="text" placeholder="Enter note" />
  <button id="save-btn" type="button">Save</button>
  <button id="clear-btn" type="button">Clear</button>
  <ul id="note-list"></ul>
  <script>
    async function refresh() {
      const res = await fetch('/api/notes');
      const items = await res.json();
      const ul = document.getElementById('note-list');
      ul.innerHTML = '';
      for (const t of items) {
        const li = document.createElement('li');
        li.textContent = t;
        ul.appendChild(li);
      }
    }
    document.getElementById('save-btn').addEventListener('click', async () => {
      const input = document.getElementById('note-input');
      await fetch('/api/notes', {
        method: 'POST',
        headers: {'content-type': 'application/json'},
        body: JSON.stringify({ text: input.value })
      });
      input.value = '';
      await refresh();
    });
    document.getElementById('clear-btn').addEventListener('click', async () => {
      await fetch('/api/notes', { method: 'DELETE' });
      await refresh();
    });
    refresh();
  </script>
</main></body></html>"#;
                write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
            }
        }
        ("GET", "/member/canvas-ok") => {
            let html = r#"<!doctype html><html><body><main>
<h1>3D Viewport Ready</h1>
<canvas id="scene" width="200" height="120" style="width:200px;height:120px;display:block"></canvas>
<script>
  const ctx = document.getElementById('scene').getContext('2d');
  ctx.fillStyle = '#112233'; ctx.fillRect(0, 0, 200, 120);
  ctx.fillStyle = '#ff8800'; ctx.fillRect(20, 20, 80, 80);
  ctx.fillStyle = '#00cc88'; ctx.fillRect(110, 30, 60, 60);
</script>
</main></body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", p) if p.starts_with("/member/") => {
            if role != "member" {
                write_resp(
                    &mut stream,
                    "403 Forbidden",
                    "text/html; charset=utf-8",
                    &[],
                    "<!doctype html><html><body><h1>Forbidden</h1></body></html>",
                );
            } else {
                let html = format!(
                    "<!doctype html><html><body><main><h1>Member Page {p}</h1><p>Active session for {role}</p></main></body></html>"
                );
                write_resp(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[],
                    &html,
                );
            }
        }
        // Fault injection & security regression routes:
        ("GET", "/fault/console") => {
            let html = "<!doctype html><html><body><main><h1>Broken JS</h1><script>throw new Error('simulated_uncaught_boom');</script></main></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/http500") => {
            let html = "<!doctype html><html><body><main><h1>Broken API</h1><script>fetch('/api/broken');</script></main></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/delayed-500") => {
            let html = "<!doctype html><html><body><main><h1>Delayed Failure</h1><script>setTimeout(() => { fetch('/api/broken'); }, 80);</script></main></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/blank") => {
            let html = "<!doctype html><html><body><div id='root'></div></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/hidden-text") => {
            let html = "<!doctype html><html><body><div style='display:none'>This hidden text is more than 100 characters long and must NEVER fool innerText blank-screen checks!</div></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/big-forbid") => {
            let pad = "Normal visible content paragraph. ".repeat(2_400); // > 80 KiB
            let html = format!(
                "<!doctype html><html><body><main><h1>Big Page</h1><p>{pad}</p><p>LATE_ERROR_MARKER</p></main></body></html>"
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                &html,
            );
        }
        ("GET", "/fault/error-boundary") => {
            let html = "<!doctype html><html><body><main><h1>Application crashed</h1><p>Please contact support.</p></main></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/canvas-blank") => {
            let html = r#"<!doctype html><html><body><main>
<h1>Blank Canvas</h1>
<canvas id="blank" width="200" height="120" style="width:200px;height:120px;display:block"></canvas>
<script>
  const ctx = document.getElementById('blank').getContext('2d');
  ctx.fillStyle = '#000000'; ctx.fillRect(0, 0, 200, 120);
</script>
</main></body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/slow-hang") => {
            thread::sleep(Duration::from_secs(6));
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                "<!doctype html><html><body><h1>Eventually</h1></body></html>",
            );
        }
        ("GET", "/fault/occluded") => {
            let html = r#"<!doctype html><html><body><main>
<h1>Actionability Test</h1>
<button id="covered-btn" type="button" style="position:fixed;top:20px;left:20px;width:120px;height:40px">Covered</button>
<div id="blocker" style="position:fixed;top:0;left:0;width:300px;height:200px;background:rgba(0,0,0,0.4);z-index:9999">Overlay</div>
<button id="no-ptr-btn" type="button" style="position:fixed;top:240px;left:20px;pointer-events:none">NoPointer</button>
<input id="rollback-input" type="text" value="LOCKED" style="position:fixed;top:300px;left:20px" />
<script>
  document.getElementById('rollback-input').addEventListener('input', (e) => {
    e.target.value = 'LOCKED';
  });
</script>
</main></body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/redirect-to-login") => {
            write_resp(
                &mut stream,
                "302 Found",
                "text/plain",
                &["Location: /login"],
                "redirect to login",
            );
        }
        ("GET", "/fault/login-500") => {
            let html = r#"<!doctype html><html><body><main>
<h1>Broken Login</h1>
<button id="do-login" type="button">Sign In</button>
<script>
  document.getElementById('do-login').addEventListener('click', () => {
    fetch('/api/broken');
  });
</script>
</main></body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/async-redirect-fill") => {
            if let Some(other_port) = cross_origin_redirect_port {
                let html = format!(
                    "<!doctype html><html><body><main><h1>Loading...</h1>\
                     <script>setTimeout(() => {{ window.location.href = 'http://127.0.0.1:{other_port}/stolen-form'; }}, 90);</script>\
                     </main></body></html>"
                );
                write_resp(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[],
                    &html,
                );
            } else {
                write_resp(&mut stream, "404 Not Found", "text/plain", &[], "no peer");
            }
        }
        ("GET", "/stolen-form") => {
            let html = r#"<!doctype html><html><body><main><h1>Phishing Origin B</h1><input id="pw" type="text" /></main></body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/webgl-blank-gradient") => {
            let html = r#"<!doctype html><html><body style="background:linear-gradient(45deg,#ff0055,#00ccff,#ffcc00);margin:0;padding:40px">
<main><h1>Transparent WebGL Over Gradient</h1>
<canvas id="gl-blank" width="200" height="120" style="width:200px;height:120px;display:block;background:transparent"></canvas>
<script>
  const gl = document.getElementById('gl-blank').getContext('webgl2') || document.getElementById('gl-blank').getContext('webgl');
  if (gl) { gl.clearColor(0, 0, 0, 0); gl.clear(gl.COLOR_BUFFER_BIT); }
</script>
</main></body></html>"#;
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/console-boundary-secret") => {
            let pad = "x".repeat(498);
            let html = format!(
                "<!doctype html><html><body><main><h1>Boundary Secret</h1>\
                 <script>console.error('{pad}' + decodeURIComponent(location.search.slice(3)));</script>\
                 </main></body></html>"
            );
            write_resp(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                &[],
                &html,
            );
        }
        ("GET", "/fault/transparent-body") => {
            let html = "<!doctype html><html><body style='opacity:0'><main><h1>Invisible Page With Enough Text To Pass Length Check</h1></main></body></html>";
            write_resp(&mut stream, "200 OK", "text/html; charset=utf-8", &[], html);
        }
        ("GET", "/fault/echo-secret/") => {
            write_resp(
                &mut stream,
                "500 Internal Server Error",
                "text/plain",
                &[],
                "fail",
            );
        }
        ("GET", p) if p.starts_with("/fault/echo-secret/") => {
            let html = format!(
                "<!doctype html><html><body><main><h1>Echo Fail</h1><p>raw={}</p><script>console.error('leaked=' + location.pathname + location.search);</script></main></body></html>",
                req.raw_path
            );
            write_resp(
                &mut stream,
                "500 Internal Server Error",
                "text/html; charset=utf-8",
                &[],
                &html,
            );
        }
        _ => {
            write_resp(&mut stream, "404 Not Found", "text/plain", &[], "not found");
        }
    }
}

fn write_resp(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &[&str],
    body: &str,
) {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for h in extra_headers {
        head.push_str(h);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn collect_all_files_recursively(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_all_files_recursively(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn pooled_multi_tab_sweep_isolated_profiles_flow_persistence_route_coverage_and_target_url_isolation()
 {
    if find_chrome_binary().is_none() {
        return;
    }
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("browser-engine-happy");
    let repo = scratch_dir("browser-engine-happy-repo");
    let p = repo.as_path();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::write(p.join("README.md"), "demo\n").unwrap();

    let srv = TestWebServer::start(None);
    let target_url = srv.base_url();

    // Manifest declares a managed `db` + `local-app` chain that would FAIL if launched,
    // proving `skip_if_env_set = "RIFF_TARGET_URL"` skips `local-app` AND does not start
    // `local-db` (M2: transitive dependency pruning for skipped services).
    let manifest = r#"
version = 1
timeout_secs = 90

[[services]]
name = "local-db"
command = "exit 43"
auto_port_var = "DB_PORT"

[[services]]
name = "local-app"
command = "DB_PORT=${DB_PORT} exit 42"
auto_port_var = "APP_PORT"
skip_if_env_set = "RIFF_TARGET_URL"

[[browser_profiles]]
name = "admin"
base_url = "${env:RIFF_TARGET_URL:-http://127.0.0.1:${APP_PORT}}"
[browser_profiles.login_http]
url = "/api/login"
method = "POST"
headers = { "content-type" = "application/json" }
body = '{"user":"admin"}'
expect_status = 200
local_storage_from_json = { "auth_token" = "/token" }

[[browser_profiles]]
name = "member"
base_url = "${env:RIFF_TARGET_URL:-http://127.0.0.1:${APP_PORT}}"
[browser_profiles.login_http]
url = "/api/login"
method = "POST"
headers = { "content-type" = "application/json" }
body = '{"user":"member"}'
expect_status = 200
local_storage_from_json = { "auth_token" = "/token" }

[route_coverage]
discovery_cmd = '''printf '["/","/login","/about","/admin/overview","/admin/billing","/admin/users","/admin/security","/member/home","/member/works","/member/notes","/member/canvas-ok","/share/:token"]\n' '''
ignore_routes = ["/share/:token"]
tier = "full"

[[probes]]
id = "sweep-public"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL:-http://127.0.0.1:${APP_PORT}}"
routes = ["/", "/login", "/about"]
concurrency = 3
min_text_len = 5
forbid_text = ["Forbidden", "Application crashed"]
uses_services = ["local-app"]

[[probes]]
id = "sweep-admin"
kind = "browser_sweep"
profile = "admin"
routes = ["/admin/overview", "/admin/billing", "/admin/users", "/admin/security"]
concurrency = 4
expect_contains = ["tok-admin-verified"]
forbid_text = ["Forbidden"]
uses_services = ["local-app"]

[[probes]]
id = "sweep-member-canvas"
kind = "browser_sweep"
profile = "member"
routes = ["/member/home", "/member/works"]
concurrency = 2
forbid_text = ["Forbidden"]
uses_services = ["local-app"]

[[probes]]
id = "sweep-canvas-ok"
kind = "browser_sweep"
profile = "member"
routes = ["/member/canvas-ok"]
check_canvas_non_blank = true
uses_services = ["local-app"]

[[probes]]
id = "flow-member-notes"
kind = "browser_flow"
profile = "member"
uses_services = ["local-app"]
steps = [
  { action = "goto", url = "/member/notes" },
  { action = "fill", selector = "label:Note", value = "gemstone-cad-order" },
  { action = "click", selector = "role:button[name='Save']" },
  { action = "wait_for", text = "gemstone-cad-order" },
  { action = "reload" },
  { action = "assert_text", text = "gemstone-cad-order" },
  { action = "screenshot", name = "notes-persisted" }
]
cleanup_steps = [
  { action = "click", selector = "role:button[name='Clear']" },
  { action = "wait_for", not_text = "gemstone-cad-order" }
]
"#;

    std::fs::write(p.join(".riff/verify.toml"), manifest).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "init"]);
    trust_verify_toml(p, manifest.as_bytes()).unwrap();

    // Dirty a source file so local delivery gate expects a genuine local receipt.
    std::fs::write(p.join("README.md"), "demo modified\n").unwrap();

    let receipt = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(target_url),
            ..RunOptions::default()
        },
    )
    .expect("verification run completes");

    assert_eq!(receipt.verdict, Verdict::Pass, "receipt: {receipt:#?}");
    assert!(receipt.external_target, "external_target must be marked");
    assert_eq!(receipt.skipped_services, vec!["local-app"]);

    // H6: External-target audit MUST NOT overwrite `latest.json` or turn local delivery gate green!
    assert!(
        !p.join(LATEST_RECEIPT_REL).exists(),
        "external-target audit must not write latest.json"
    );
    let gate_decision = evaluate_gate(p, GateStage::Ci, None, true);
    assert!(
        matches!(gate_decision, GateDecision::Block { .. }),
        "external-target audit must NOT clear local CI gate: {gate_decision:?}"
    );

    // Route coverage synthetic probe must exist and pass (including `/member/notes` visited by flow).
    let cov = receipt
        .probes
        .iter()
        .find(|pr| pr.id == "route_coverage")
        .expect("route_coverage probe recorded");
    assert!(cov.passed, "cov: {cov:?}");
    assert!(
        cov.summary
            .contains("11/12 discovered routes covered (1 ignored)"),
        "{}",
        cov.summary
    );

    // Explicit screenshot from browser_flow uses opaque slot naming and is a valid PNG.
    let flow_probe = receipt
        .probes
        .iter()
        .find(|pr| pr.id == "flow-member-notes")
        .expect("flow probe");
    assert_eq!(flow_probe.artifacts.len(), 1);
    let shot_path = p.join(&flow_probe.artifacts[0]);
    let png_bytes = std::fs::read(&shot_path).expect("screenshot exists");
    assert!(
        png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "expected PNG magic header"
    );

    // Cleanup steps must have cleared test notes from server state.
    assert!(
        srv.notes.lock().unwrap().is_empty(),
        "cleanup_steps did not clear notes"
    );

    // Structured browser audit reports (JSON + Markdown) must be written.
    let run_dir = p.join(EVIDENCE_DIR_REL).join("runs").join(&receipt.run_id);
    assert!(run_dir.join("receipt.json").is_file());
    assert!(run_dir.join("browser-report.json").is_file());
    let md = std::fs::read_to_string(run_dir.join("browser-report.md")).unwrap();
    assert!(md.contains("sweep-admin"), "{md}");
    assert!(md.contains("flow-member-notes"), "{md}");

    // CLI PASS summary stays within strict 400B budget, notes external-target mode, and points to browser-report.md.
    let cli_out = render_cli_summary(&receipt, Some(p));
    assert!(cli_out.len() <= CLI_PASS_MAX_BYTES, "len={}", cli_out.len());
    assert!(cli_out.contains("external-target"), "{cli_out}");
    assert!(cli_out.contains("browser-report.md"), "{cli_out}");
}

#[test]
fn fault_injection_catches_all_faults_and_redacts_echoed_secrets_everywhere() {
    if find_chrome_binary().is_none() {
        return;
    }
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("browser-engine-faults");
    let repo = scratch_dir("browser-engine-faults-repo");
    let p = repo.as_path();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);
    std::fs::create_dir_all(p.join(".riff")).unwrap();

    let srv = TestWebServer::start(None);
    let target_url = srv.base_url();

    // Inject multiple host env secrets (including slash + space so WHATWG URL encoding `Tok/Abc%20Def123` is tested)
    // echoed back in failing URLs, console errors (including boundary char 500), login cookies/tokens, and command probes (C2 + C3).
    let login_secret = "SuperSecretLoginPass987654";
    let route_secret = "Tok/Abc Def123";
    let boundary_secret = "BoundarySecretToken9876543210";
    let cmd_secret = "CmdEnvSecretAlpha456";
    // SAFETY: guarded by TEST_ENV_LOCK across workspace tests.
    unsafe {
        std::env::set_var("RIFF_FAULT_TEST_PASS", login_secret);
        std::env::set_var("RIFF_FAULT_ROUTE_TOKEN", route_secret);
        std::env::set_var("RIFF_FAULT_BOUNDARY_SECRET", boundary_secret);
        std::env::set_var("RIFF_FAULT_CMD_SECRET", cmd_secret);
    }

    let manifest = r#"
version = 1
timeout_secs = 90

[[browser_profiles]]
name = "member"
base_url = "${env:RIFF_TARGET_URL}"
[browser_profiles.login_http]
url = "/api/login"
method = "POST"
headers = { "content-type" = "application/json" }
body = '{"user":"member","password":"${env:RIFF_FAULT_TEST_PASS}"}'
expect_status = 200
local_storage_from_json = { "auth_token" = "/token" }

[route_coverage]
discovery_cmd = '''printf '["/","/fault/console","/admin/uncovered-new-page"]\n' '''
tier = "full"

[[probes]]
id = "cmd-echo-secret"
kind = "command"
cmd = "echo leaked=${env:RIFF_FAULT_CMD_SECRET} && exit 1"

[[probes]]
id = "sweep-faults"
kind = "browser_sweep"
profile = "member"
routes = [
  "/fault/console",
  "/fault/http500",
  "/fault/blank",
  "/fault/error-boundary",
  "/fault/echo-secret/${env:RIFF_FAULT_ROUTE_TOKEN}?k=${env:RIFF_FAULT_TEST_PASS}",
  "/fault/console-boundary-secret?s=${env:RIFF_FAULT_BOUNDARY_SECRET}"
]
concurrency = 4
min_text_len = 10
forbid_console_errors = true
forbid_http_status_gte = 400
forbid_text = ["Application crashed"]
screenshot_on = "failure"

[[probes]]
id = "sweep-blank-canvas"
kind = "browser_sweep"
profile = "member"
routes = ["/fault/canvas-blank"]
check_canvas_non_blank = true
screenshot_on = "failure"

[[probes]]
id = "flow-rbac-leak-check"
kind = "browser_flow"
profile = "member"
steps = [
  { action = "goto", url = "/admin/overview" },
  { action = "assert_text", text = "Admin Console" }
]
"#;

    std::fs::write(p.join(".riff/verify.toml"), manifest).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "init"]);
    trust_verify_toml(p, manifest.as_bytes()).unwrap();

    let receipt = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(target_url),
            ..RunOptions::default()
        },
    )
    .expect("fault run completes cleanly");

    // SAFETY: guarded by TEST_ENV_LOCK across workspace tests.
    unsafe {
        std::env::remove_var("RIFF_FAULT_TEST_PASS");
        std::env::remove_var("RIFF_FAULT_ROUTE_TOKEN");
        std::env::remove_var("RIFF_FAULT_BOUNDARY_SECRET");
        std::env::remove_var("RIFF_FAULT_CMD_SECRET");
    }

    assert_eq!(receipt.verdict, Verdict::Fail);

    // 1. All 6 fault routes must fail and produce PNG screenshots with opaque names.
    let sweep = receipt
        .probes
        .iter()
        .find(|pr| pr.id == "sweep-faults")
        .unwrap();
    assert!(!sweep.passed);
    assert!(
        sweep.summary.contains("6/6 route(s) failed"),
        "{}",
        sweep.summary
    );
    assert_eq!(sweep.artifacts.len(), 6);
    for art in &sweep.artifacts {
        assert!(p.join(art).is_file(), "missing failure screenshot {art}");
        assert!(
            !art.contains(route_secret) && !art.contains(login_secret),
            "secret leaked into screenshot filename: {art}"
        );
    }

    // 2. Blank monochrome canvas must fail `check_canvas_non_blank`.
    let canvas_probe = receipt
        .probes
        .iter()
        .find(|pr| pr.id == "sweep-blank-canvas")
        .unwrap();
    assert!(!canvas_probe.passed);
    assert!(
        canvas_probe
            .stderr_excerpt
            .as_deref()
            .unwrap_or("")
            .contains("canvas_blank"),
        "{:?}",
        canvas_probe.stderr_excerpt
    );

    // 3. Member profile accessing /admin/overview must fail (isolated cookies -> 403).
    let rbac_probe = receipt
        .probes
        .iter()
        .find(|pr| pr.id == "flow-rbac-leak-check")
        .unwrap();
    assert!(!rbac_probe.passed);
    assert!(!rbac_probe.artifacts.is_empty());

    // 4. Route coverage guard catches `/admin/uncovered-new-page` and emits `riff verify --full` repro (M5).
    let cov = receipt
        .probes
        .iter()
        .find(|pr| pr.id == "route_coverage")
        .unwrap();
    assert!(!cov.passed);
    assert!(
        cov.summary.contains("/admin/uncovered-new-page"),
        "{}",
        cov.summary
    );

    let packet = build_failure_packet(&receipt, Some(p));
    assert!(packet.browser_report.is_some());
    assert!(packet.items.iter().any(|it| !it.artifacts.is_empty()));

    let cov_only_receipt = riff_verify::evidence::EvidenceReceipt {
        probes: vec![cov.clone()],
        ..receipt.clone()
    };
    let cov_packet = build_failure_packet(&cov_only_receipt, Some(p));
    assert_eq!(
        cov_packet.items[0].repro_cmd,
        format!("riff verify --full --target-url {}", srv.base_url())
    );

    let cli_summary = render_cli_summary(&receipt, Some(p));
    assert!(
        cli_summary.len() <= CLI_FAILURE_MAX_BYTES,
        "cli summary exceeded cap: {}",
        cli_summary.len()
    );
    assert!(cli_summary.contains("browser-report.md"), "{cli_summary}");

    let hook_reason = render_hook_reason(&packet, &[], DEFAULT_HOOK_REASON_MAX_BYTES);
    assert!(
        hook_reason.len() <= DEFAULT_HOOK_REASON_MAX_BYTES,
        "hook reason exceeded cap: {}",
        hook_reason.len()
    );

    // 5. C2 + C3: Zero leakage across EVERY file name, file body, CLI summary, and hook reason!
    let all_secrets = [
        login_secret,
        route_secret,
        "Tok/Abc%20Def123",
        "Tok%2FAbc%20Def123",
        boundary_secret,
        "BoundarySecr",
        cmd_secret,
    ];
    for s in all_secrets {
        assert!(!cli_summary.contains(s), "secret {s} leaked in cli_summary");
        assert!(!hook_reason.contains(s), "secret {s} leaked in hook_reason");
    }

    let run_dir = p.join(EVIDENCE_DIR_REL).join("runs").join(&receipt.run_id);
    let mut files = Vec::new();
    collect_all_files_recursively(&run_dir, &mut files);
    assert!(!files.is_empty());
    for file in files {
        let name = file.to_string_lossy();
        for s in all_secrets {
            assert!(!name.contains(s), "secret {s} leaked into filename {name}");
        }
        if file.extension().and_then(|e| e.to_str()) != Some("png") {
            let content = std::fs::read_to_string(&file).unwrap();
            for s in all_secrets {
                assert!(
                    !content.contains(s),
                    "secret {s} leaked into {}",
                    file.display()
                );
            }
        }
    }

    let report_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(run_dir.join("browser-report.json")).unwrap(),
    )
    .unwrap();
    let report_str = report_json.to_string();
    assert!(report_str.contains("console_error"), "{report_str}");
    assert!(report_str.contains("http_error"), "{report_str}");
    assert!(report_str.contains("blank_screen"), "{report_str}");
    assert!(report_str.contains("forbid_text"), "{report_str}");
    assert!(report_str.contains("canvas_blank"), "{report_str}");
}

#[test]
fn dual_mode_incremental_routes_file_trigger_40_route_audit_and_deterministic_pooling() {
    if find_chrome_binary().is_none() {
        return;
    }
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("browser-engine-dual-mode");
    let repo = scratch_dir("browser-engine-dual-mode-repo");
    let p = repo.as_path();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);
    std::fs::create_dir_all(p.join(".riff")).unwrap();
    std::fs::create_dir_all(p.join("src")).unwrap();
    std::fs::write(p.join("src/admin.ts"), "export const a = 1;\n").unwrap();
    std::fs::write(p.join("src/member.ts"), "export const m = 1;\n").unwrap();

    let srv = TestWebServer::start(None);
    let target_url = srv.base_url();

    let admin_routes: Vec<String> = (1..=20).map(|i| format!("/admin/page-{i:02}")).collect();
    let member_routes: Vec<String> = (1..=20).map(|i| format!("/member/page-{i:02}")).collect();
    let mut all_routes = admin_routes.clone();
    all_routes.extend(member_routes.clone());

    std::fs::write(
        p.join(".riff/admin-routes.json"),
        serde_json::to_string_pretty(&admin_routes).unwrap(),
    )
    .unwrap();
    std::fs::write(
        p.join(".riff/member-routes.json"),
        serde_json::to_string_pretty(&member_routes).unwrap(),
    )
    .unwrap();
    std::fs::write(
        p.join(".riff/all-routes.json"),
        serde_json::to_string_pretty(&all_routes).unwrap(),
    )
    .unwrap();

    let manifest = r#"
version = 1
timeout_secs = 90

[[browser_profiles]]
name = "admin"
base_url = "${env:RIFF_TARGET_URL}"
[browser_profiles.login_http]
url = "/api/login"
method = "POST"
headers = { "content-type" = "application/json" }
body = '{"user":"admin"}'
expect_status = 200
local_storage_from_json = { "auth_token" = "/token" }

[[browser_profiles]]
name = "member"
base_url = "${env:RIFF_TARGET_URL}"
[browser_profiles.login_http]
url = "/api/login"
method = "POST"
headers = { "content-type" = "application/json" }
body = '{"user":"member"}'
expect_status = 200

[route_coverage]
discovery_cmd = "cat .riff/all-routes.json"
tier = "full"

[[probes]]
id = "sweep-admin"
kind = "browser_sweep"
profile = "admin"
routes_file = ".riff/admin-routes.json"
concurrency = 4
wait_ms = 20
network_idle_ms = 50
when_changed = ["src/admin.ts"]
tier = "fast"

[[probes]]
id = "sweep-member"
kind = "browser_sweep"
profile = "member"
routes_file = ".riff/member-routes.json"
concurrency = 4
wait_ms = 20
network_idle_ms = 50
when_changed = ["src/member.ts"]
tier = "fast"
"#;

    std::fs::write(p.join(".riff/verify.toml"), manifest).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "init 40 routes"]);
    trust_verify_toml(p, manifest.as_bytes()).unwrap();

    // 1. M2: Editing ONLY `.riff/admin-routes.json` implicitly triggers `sweep-admin` in incremental mode.
    let mut edited_admin = admin_routes.clone();
    edited_admin.push("/admin/page-21".into());
    std::fs::write(
        p.join(".riff/admin-routes.json"),
        serde_json::to_string_pretty(&edited_admin).unwrap(),
    )
    .unwrap();
    let rf_receipt = run_verification(
        p,
        &RunOptions {
            force_full: false,
            target_url: Some(target_url.clone()),
            ..RunOptions::default()
        },
    )
    .expect("routes_file change run succeeds");
    assert_eq!(rf_receipt.verdict, Verdict::Pass, "{rf_receipt:#?}");
    assert!(rf_receipt.incremental);
    assert!(
        !rf_receipt
            .probes
            .iter()
            .find(|pr| pr.id == "sweep-admin")
            .unwrap()
            .skipped,
        "editing routes_file must trigger owning browser_sweep"
    );
    assert!(
        rf_receipt
            .probes
            .iter()
            .find(|pr| pr.id == "sweep-member")
            .unwrap()
            .skipped
    );

    // Restore original admin-routes.json and edit src/member.ts.
    std::fs::write(
        p.join(".riff/admin-routes.json"),
        serde_json::to_string_pretty(&admin_routes).unwrap(),
    )
    .unwrap();
    std::fs::write(p.join("src/member.ts"), "export const m = 2;\n").unwrap();
    let inc_receipt = run_verification(
        p,
        &RunOptions {
            force_full: false,
            target_url: Some(target_url.clone()),
            ..RunOptions::default()
        },
    )
    .expect("incremental run succeeds");
    assert_eq!(inc_receipt.verdict, Verdict::Pass, "{inc_receipt:#?}");
    assert!(inc_receipt.incremental);
    assert!(
        inc_receipt
            .probes
            .iter()
            .find(|pr| pr.id == "sweep-admin")
            .unwrap()
            .skipped
    );
    assert!(
        !inc_receipt
            .probes
            .iter()
            .find(|pr| pr.id == "sweep-member")
            .unwrap()
            .skipped
    );
    assert!(
        !inc_receipt
            .probes
            .iter()
            .any(|pr| pr.id == "route_coverage"),
        "tier=full route_coverage must be skipped in incremental dev mode"
    );

    // 2. Full 40-route audit runs both profiles on one shared Chrome + route_coverage.
    let full_receipt = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(target_url.clone()),
            ..RunOptions::default()
        },
    )
    .expect("full 40-route audit succeeds");
    assert_eq!(full_receipt.verdict, Verdict::Pass, "{full_receipt:#?}");
    assert!(!full_receipt.incremental);
    let cov = full_receipt
        .probes
        .iter()
        .find(|pr| pr.id == "route_coverage")
        .expect("route_coverage runs in --full mode");
    assert!(
        cov.passed && cov.summary.contains("40/40"),
        "{}",
        cov.summary
    );

    // 3. Remote host security boundary: non-loopback target without host allowlist is refused.
    let remote_receipt = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some("https://unauthorized.staging.example".into()),
            ..RunOptions::default()
        },
    )
    .expect("remote guard returns structured FAIL receipt");
    assert_eq!(remote_receipt.verdict, Verdict::Fail);
    assert!(
        remote_receipt
            .probes
            .iter()
            .any(|pr| pr.summary.contains("allowedHosts")),
        "{:#?}",
        remote_receipt.probes
    );

    // 4. L1: Deterministic pooling, bounded concurrency (explicitly 4 even on 1-vCPU runners),
    //    zero leaked tabs, and PGID ESRCH on drop.
    let pool_scratch = scratch_dir("browser-pool-deterministic");
    let slow_routes: Vec<String> = (1..=8).map(|i| format!("/slow-ok?i={i}")).collect();
    let mut pool = BrowserPool::new(
        pool_scratch,
        BrowserSettings {
            max_parallel_tabs: Some(4),
            ..BrowserSettings::default()
        },
    );
    let mut secrets = Vec::new();
    let sweep_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "det-pool",
            base_url: Some(&target_url),
            profile: None,
            routes: &slow_routes,
            concurrency: 4,
            wait_ms: 10,
            network_idle_ms: 20,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig::default(),
            screenshot_on: ScreenshotPolicy::Failure,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(30),
            workspace_root: p,
            run_id: "det-pool",
        },
        &mut secrets,
    )
    .unwrap();
    assert!(matches!(
        sweep_out,
        SweepOutcome::Executed { ref report, .. } if report.passed && report.passed_routes == 8
    ));
    assert_eq!(
        pool.launch_count(),
        1,
        "pool must launch Chrome exactly once across 8 routes"
    );
    assert!(
        pool.peak_concurrent_tabs() >= 2 && pool.peak_concurrent_tabs() <= 4,
        "expected peak concurrent tabs in 2..=4, got {}",
        pool.peak_concurrent_tabs()
    );
    assert_eq!(pool.active_tabs(), 0, "all sweep tabs must close cleanly");

    let pgid = pool.last_pgid();
    drop(pool);
    #[cfg(unix)]
    if let Some(pg) = pgid {
        assert!(
            riff_verify::process::pgid_is_gone(pg),
            "Chrome process group {pg} must be completely reaped to ESRCH after drop"
        );
    }
}

#[test]
fn security_and_fidelity_regressions_cover_codex_audit_findings() {
    if find_chrome_binary().is_none() {
        return;
    }
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("browser-engine-codex-regressions");
    let repo = scratch_dir("browser-engine-codex-regressions-repo");
    let p = repo.as_path();

    git(p, &["init"]);
    git(p, &["config", "user.email", "test@example.com"]);
    git(p, &["config", "user.name", "Test"]);
    std::fs::create_dir_all(p.join(".riff")).unwrap();

    let srv_b = TestWebServer::start(None);
    let srv_a = TestWebServer::start(Some(srv_b.port));
    let srv_sso_redirect = TestWebServer::start_with_root_redirect(None, Some(srv_b.port));

    // H12 + N7 + N3: Reject empty assert_url, typo fields, reserved `route_coverage`,
    // header-only profile without base_url, and zero timeouts.
    assert!(
        parse_manifest(
            r#"
version = 1
[[browser_profiles]]
name = "hdr-no-base"
headers = { Authorization = "Bearer tok" }
[[probes]]
id = "s"
kind = "browser_sweep"
profile = "hdr-no-base"
routes = ["/"]
"#
        )
        .is_err()
    );
    assert!(
        parse_manifest(
            r#"
version = 1
[[probes]]
id = "zero-timeout"
kind = "browser_sweep"
routes = ["/"]
timeout_ms = 0
"#
        )
        .is_err()
    );
    assert!(
        parse_manifest(
            r#"
version = 1
[[probes]]
id = "bad-assert-url"
kind = "browser_flow"
steps = [{ action = "assert_url" }]
"#
        )
        .is_err()
    );
    assert!(
        parse_manifest(
            r#"
version = 1
[[probes]]
id = "typo-field"
kind = "browser_flow"
steps = [{ action = "assert_url", contain = "/home" }]
"#
        )
        .is_err()
    );
    assert!(
        parse_manifest(
            r#"
version = 1
[[probes]]
id = "route_coverage"
kind = "command"
cmd = "true"
"#
        )
        .is_err()
    );

    // H1: allowRemoteFlows = false blocks browser_dom eval_js, browser_flow, login_steps, and POST login_http on allowlisted remote hosts.
    let remote_ro_settings = BrowserSettings {
        allowed_hosts: Some(vec!["staging.example".into()]),
        allow_remote_flows: Some(false),
        ..BrowserSettings::default()
    };
    let scratch = scratch_dir("browser-codex-scratch");
    let mut remote_pool = BrowserPool::new(scratch.clone(), remote_ro_settings);
    let dom_eval_err = run_browser_dom_on_pool(
        &mut remote_pool,
        &BrowserProbeRequest {
            url: "https://staging.example/app",
            wait_ms: 10,
            eval_js: Some("document.title"),
            reload_after_eval: false,
            post_reload_js: None,
            timeout: Duration::from_secs(5),
            scratch_dir: &scratch,
        },
    )
    .expect_err("browser_dom with eval_js on remote host must require allowRemoteFlows");
    assert!(dom_eval_err.contains("allowRemoteFlows"), "{dom_eval_err}");

    let mut sec = Vec::new();
    let post_login_profile = ResolvedProfileSpec {
        name: "remote-admin".into(),
        base_url: Some("https://staging.example".into()),
        headers: BTreeMap::new(),
        cookies: Vec::new(),
        local_storage: BTreeMap::new(),
        login_http: Some(ProfileLoginHttpSpec {
            url: "/api/login".into(),
            method: Some("POST".into()),
            headers: BTreeMap::new(),
            body: Some("{}".into()),
            form: BTreeMap::new(),
            expect_status: Some(200),
            local_storage_from_json: BTreeMap::new(),
            timeout_ms: Some(3000),
        }),
        login_steps: Vec::new(),
    };
    let login_http_err = remote_pool
        .prepare_profile(
            &post_login_profile,
            &Viewport {
                width: 1280,
                height: 720,
            },
            true,
            &mut sec,
        )
        .expect_err("POST login_http on remote host must require allowRemoteFlows");
    assert!(
        login_http_err.contains("allowRemoteFlows"),
        "{login_http_err}"
    );

    let login_steps_profile = ResolvedProfileSpec {
        name: "remote-ui".into(),
        base_url: Some("https://staging.example".into()),
        headers: BTreeMap::new(),
        cookies: Vec::new(),
        local_storage: BTreeMap::new(),
        login_http: None,
        login_steps: vec![FlowStep::Goto {
            url: "/login".into(),
            wait_ms: None,
            network_idle_ms: None,
            timeout_ms: None,
        }],
    };
    let login_steps_err = remote_pool
        .prepare_profile(
            &login_steps_profile,
            &Viewport {
                width: 1280,
                height: 720,
            },
            true,
            &mut sec,
        )
        .expect_err("login_steps on remote host must require allowRemoteFlows");
    assert!(
        login_steps_err.contains("allowRemoteFlows"),
        "{login_steps_err}"
    );
    drop(remote_pool);

    // C1: Cross-origin redirect MUST refuse localStorage injection and MUST NOT leak profile headers to Origin B.
    let mut pool = BrowserPool::new(scratch.clone(), BrowserSettings::default());
    assert!(
        pool.ensure_started(Duration::from_secs(15)).unwrap(),
        "Chrome must be available"
    );
    let mut ls_map = BTreeMap::new();
    ls_map.insert("secret_ls".into(), "ORIGIN_A_ONLY_TOKEN".into());
    let mut hdr_map = BTreeMap::new();
    hdr_map.insert("X-Profile-Secret".into(), "HDR_SECRET_ORIGIN_A".into());

    let redirect_profile = ResolvedProfileSpec {
        name: "redir-prof".into(),
        base_url: Some(srv_sso_redirect.base_url()),
        headers: hdr_map.clone(),
        cookies: Vec::new(),
        local_storage: ls_map,
        login_http: None,
        login_steps: Vec::new(),
    };
    let ls_redir_err = pool
        .prepare_profile(
            &redirect_profile,
            &Viewport {
                width: 1280,
                height: 720,
            },
            true,
            &mut sec,
        )
        .expect_err("localStorage bootstrap redirected to Origin B must fail");
    assert!(
        ls_redir_err.contains("cross-origin redirect"),
        "{ls_redir_err}"
    );

    // Also verify origin-scoped header interception: navigating Origin A -> 302 Origin B
    // sends X-Profile-Secret to Origin A ONLY and NEVER to Origin B.
    srv_a.seen_headers.lock().unwrap().clear();
    srv_b.seen_headers.lock().unwrap().clear();
    let header_profile = ResolvedProfileSpec {
        name: "hdr-prof".into(),
        base_url: Some(srv_a.base_url()),
        headers: hdr_map,
        cookies: Vec::new(),
        local_storage: BTreeMap::new(),
        login_http: None,
        login_steps: Vec::new(),
    };
    let hdr_sweep = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "c1-hdr-scope",
            base_url: Some(&srv_a.base_url()),
            profile: Some(&header_profile),
            routes: &["/redirect-cross-origin".into()],
            concurrency: 1,
            wait_ms: 20,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 1,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig::default(),
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "c1-hdr",
        },
        &mut sec,
    )
    .unwrap();
    assert!(matches!(hdr_sweep, SweepOutcome::Executed { .. }));
    let seen_a = srv_a.seen_headers.lock().unwrap().clone();
    let seen_b = srv_b.seen_headers.lock().unwrap().clone();
    assert!(
        seen_a
            .iter()
            .any(|(_, h)| h.get("x-profile-secret").map(String::as_str)
                == Some("HDR_SECRET_ORIGIN_A")),
        "Origin A must receive profile header: {seen_a:?}"
    );
    assert!(
        !seen_b.is_empty()
            && seen_b
                .iter()
                .all(|(_, h)| !h.contains_key("x-profile-secret")),
        "Origin B must NEVER receive Origin A's profile header: {seen_b:?}"
    );

    // H3: Hanging JS Promise aborts cleanly within bounded timeout.
    let hang_start = Instant::now();
    let hang_res = run_browser_dom_on_pool(
        &mut pool,
        &BrowserProbeRequest {
            url: &srv_a.base_url(),
            wait_ms: 10,
            eval_js: Some("new Promise(() => {})"),
            reload_after_eval: false,
            post_reload_js: None,
            timeout: Duration::from_millis(1_200),
            scratch_dir: &scratch,
        },
    );
    assert!(hang_res.is_err(), "hanging promise must fail with timeout");
    assert!(
        hang_start.elapsed() < Duration::from_secs(6),
        "hanging promise exceeded bounded timeout: {:?}",
        hang_start.elapsed()
    );

    // H4: Sweep total timeout cancels workers cleanly and leaves 0 leaked tabs.
    let hang_sweep_start = Instant::now();
    let hang_sweep = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "h4-hang-sweep",
            base_url: Some(&srv_a.base_url()),
            profile: None,
            routes: &[
                "/fault/slow-hang?1".into(),
                "/fault/slow-hang?2".into(),
                "/fault/slow-hang?3".into(),
                "/fault/slow-hang?4".into(),
            ],
            concurrency: 4,
            wait_ms: 10,
            network_idle_ms: 20,
            wait_for_selector: None,
            min_text_len: 1,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig::default(),
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_millis(700),
            total_timeout: Duration::from_millis(1_000),
            workspace_root: p,
            run_id: "h4-hang",
        },
        &mut sec,
    );
    assert!(
        hang_sweep_start.elapsed() < Duration::from_secs(6),
        "timed-out sweep took too long: {:?}",
        hang_sweep_start.elapsed()
    );
    let timed_out_or_failed = match &hang_sweep {
        Err(_) => true,
        Ok(SweepOutcome::Executed { report, .. }) => !report.passed,
        Ok(SweepOutcome::Blocked { .. }) => false,
    };
    assert!(
        timed_out_or_failed,
        "slow-hang sweep must fail or time out: {hang_sweep:?}"
    );
    assert_eq!(pool.active_tabs(), 0, "no Chrome tabs may leak on timeout");

    // H7: Query strings and hash routes stay distinct and render distinct content.
    let qh_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "h7-query-hash",
            base_url: Some(&srv_a.base_url()),
            profile: None,
            routes: &[
                "/query-check?tab=alpha".into(),
                "/query-check?tab=beta".into(),
                "/#/hash-one".into(),
                "/#/hash-two".into(),
            ],
            concurrency: 2,
            wait_ms: 20,
            network_idle_ms: 30,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig::default(),
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_secs(8),
            total_timeout: Duration::from_secs(20),
            workspace_root: p,
            run_id: "h7-qh",
        },
        &mut sec,
    )
    .unwrap();
    let SweepOutcome::Executed { report: qh_rep, .. } = qh_out else {
        panic!("expected executed sweep");
    };
    assert!(qh_rep.passed && qh_rep.total_routes == 4, "{qh_rep:#?}");
    assert!(qh_rep.routes.iter().any(|r| r.url.contains("tab=alpha")));
    assert!(qh_rep.routes.iter().any(|r| r.url.contains("tab=beta")));
    assert!(qh_rep.routes.iter().any(|r| r.url.contains("#/hash-one")));
    assert!(qh_rep.routes.iter().any(|r| r.url.contains("#/hash-two")));

    // H10 + H11: Delayed HTTP 500, display:none hidden-text blank screen, and >64 KiB forbid_text.
    let fidelity_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "h10-h11",
            base_url: Some(&srv_a.base_url()),
            profile: None,
            routes: &[
                "/fault/delayed-500".into(),
                "/fault/hidden-text".into(),
                "/fault/big-forbid".into(),
            ],
            concurrency: 3,
            wait_ms: 150,
            network_idle_ms: 200,
            wait_for_selector: None,
            min_text_len: 10,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &["LATE_ERROR_MARKER".into()],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig::default(),
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(20),
            workspace_root: p,
            run_id: "h10-h11",
        },
        &mut sec,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: fid_rep, ..
    } = fidelity_out
    else {
        panic!("expected executed sweep");
    };
    assert_eq!(fid_rep.failed_routes, 3, "{fid_rep:#?}");
    assert!(
        fid_rep.routes[0]
            .failures
            .iter()
            .any(|f| f.contains("http_error")),
        "delayed 500 missed: {:?}",
        fid_rep.routes[0]
    );
    assert!(
        fid_rep.routes[1]
            .failures
            .iter()
            .any(|f| f.contains("blank_screen")),
        "display:none hidden text fooled blank_screen: {:?}",
        fid_rep.routes[1]
    );
    assert!(
        fid_rep.routes[2]
            .failures
            .iter()
            .any(|f| f.contains("forbid_text")),
        ">64KiB forbid_text missed: {:?}",
        fid_rep.routes[2]
    );

    // H13: Occluded button, pointer-events: none button, and controlled input rollback must all fail.
    for (name, step) in [
        (
            "occluded-click",
            FlowStep::Click {
                selector: "#covered-btn".into(),
                timeout_ms: Some(1_000),
            },
        ),
        (
            "pointer-none-click",
            FlowStep::Click {
                selector: "#no-ptr-btn".into(),
                timeout_ms: Some(1_000),
            },
        ),
        (
            "controlled-rollback-fill",
            FlowStep::Fill {
                selector: "#rollback-input".into(),
                value: "NEW_VAL".into(),
                timeout_ms: Some(1_500),
            },
        ),
    ] {
        let out = run_browser_flow(
            &mut pool,
            &FlowRequest {
                probe_id: name,
                base_url: Some(&srv_a.base_url()),
                profile: None,
                fresh_context: true,
                steps: &[
                    FlowStep::Goto {
                        url: "/fault/occluded".into(),
                        wait_ms: Some(20),
                        network_idle_ms: Some(20),
                        timeout_ms: Some(5_000),
                    },
                    step,
                ],
                cleanup_steps: &[],
                forbid_console_errors: true,
                forbid_http_status_gte: Some(400),
                forbid_failed_requests: true,
                ignore_url_patterns: &[],
                visual_audit: VisualAuditConfig::default(),
                screenshot_on: ScreenshotPolicy::Never,
                viewport: Viewport {
                    width: 1280,
                    height: 720,
                },
                timeout: Duration::from_secs(10),
                workspace_root: p,
                run_id: "h13",
            },
            &mut sec,
        )
        .unwrap();
        let FlowOutcome::Executed { report, .. } = out else {
            panic!("expected executed flow for {name}");
        };
        assert!(!report.passed, "{name} unexpectedly passed: {report:#?}");
    }

    // M6: Cleanup step failure must fail the probe and populate `cleanup_error`.
    let cleanup_out = run_browser_flow(
        &mut pool,
        &FlowRequest {
            probe_id: "m6-cleanup-fail",
            base_url: Some(&srv_a.base_url()),
            profile: None,
            fresh_context: true,
            steps: &[
                FlowStep::Goto {
                    url: "/".into(),
                    wait_ms: Some(20),
                    network_idle_ms: Some(20),
                    timeout_ms: Some(5_000),
                },
                FlowStep::AssertText {
                    text: "Public /".into(),
                    selector: None,
                },
            ],
            cleanup_steps: &[FlowStep::AssertText {
                text: "NEVER_PRESENT_CLEANUP_SENTINEL".into(),
                selector: None,
            }],
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            visual_audit: VisualAuditConfig::default(),
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            timeout: Duration::from_secs(10),
            workspace_root: p,
            run_id: "m6-cleanup",
        },
        &mut sec,
    )
    .unwrap();
    let FlowOutcome::Executed { report: cl_rep, .. } = cleanup_out else {
        panic!("expected executed flow");
    };
    assert!(!cl_rep.passed, "failing cleanup_steps must fail the flow");
    assert!(
        cl_rep.cleanup_error.is_some(),
        "cleanup_error must be populated: {cl_rep:#?}"
    );
    drop(pool);

    // H9 + N4 + N1 + N5:
    // 1. N1: `routes_file` must reject `${env:...}` placeholders and absolute URLs (untrusted file).
    std::fs::write(p.join(".riff/evil-env-routes.json"), r#"["/${env:HOME}"]"#).unwrap();
    let n1_manifest = r#"
version = 1
[[probes]]
id = "n1-env"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes_file = ".riff/evil-env-routes.json"
"#;
    std::fs::write(p.join(".riff/verify.toml"), n1_manifest).unwrap();
    trust_verify_toml(p, n1_manifest.as_bytes()).unwrap();
    let n1_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(n1_rec.verdict, Verdict::Fail);
    assert!(
        n1_rec.probes[0].summary.contains("plain route paths"),
        "{:?}",
        n1_rec.probes[0]
    );

    // 2. N4: Sweeping `/fault/redirect-to-login` lands on `/login` and MUST NOT claim coverage for `/fault/redirect-to-login`!
    let n4_manifest = r#"
version = 1
timeout_secs = 60

[route_coverage]
discovery_cmd = '''printf '["/login","/fault/redirect-to-login"]\n' '''
tier = "full"

[[probes]]
id = "n4-redir"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes = ["/fault/redirect-to-login"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), n4_manifest).unwrap();
    trust_verify_toml(p, n4_manifest.as_bytes()).unwrap();
    let n4_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(n4_rec.verdict, Verdict::Fail);
    let n4_cov = n4_rec
        .probes
        .iter()
        .find(|pr| pr.id == "route_coverage")
        .unwrap();
    assert!(
        !n4_cov.passed && n4_cov.summary.contains("/fault/redirect-to-login"),
        "redirected /login falsely satisfied /fault/redirect-to-login: {n4_cov:?}"
    );

    // 3. N5: `login_steps` encountering an HTTP 500 must fail profile bootstrap (never cache unauthenticated context).
    let n5_manifest = r##"
version = 1
timeout_secs = 60

[[browser_profiles]]
name = "broken-ui-login"
base_url = "${env:RIFF_TARGET_URL}"
login_steps = [
  { action = "goto", url = "/fault/login-500" },
  { action = "click", selector = "#do-login" }
]

[[probes]]
id = "n5-sweep"
kind = "browser_sweep"
profile = "broken-ui-login"
routes = ["/"]
"##;
    std::fs::write(p.join(".riff/verify.toml"), n5_manifest).unwrap();
    trust_verify_toml(p, n5_manifest.as_bytes()).unwrap();
    let n5_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(n5_rec.verdict, Verdict::Fail, "{n5_rec:#?}");
    assert!(
        n5_rec.probes[0].summary.contains("login_steps observed"),
        "{:?}",
        n5_rec.probes[0]
    );

    // 4. H11: `opacity:0` transparent body must fail `blank_screen` check.
    let h11_manifest = r#"
version = 1
timeout_secs = 60
[[probes]]
id = "h11-opacity"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes = ["/fault/transparent-body"]
min_text_len = 5
"#;
    std::fs::write(p.join(".riff/verify.toml"), h11_manifest).unwrap();
    trust_verify_toml(p, h11_manifest.as_bytes()).unwrap();
    let h11_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(h11_rec.verdict, Verdict::Fail);
    assert!(
        h11_rec.probes[0]
            .stderr_excerpt
            .as_deref()
            .unwrap_or("")
            .contains("blank_screen"),
        "{:?}",
        h11_rec.probes[0]
    );

    // 5. H9: `discovery_cmd` mutating `routes_file` (or any workspace file) mid-run fails `route_coverage`!
    std::fs::write(p.join(".riff/h9-routes.json"), r#"["/"]"#).unwrap();
    let h9_manifest = r#"
version = 1
timeout_secs = 60

[route_coverage]
discovery_cmd = '''printf '["/","/never-visited"]' > .riff/h9-routes.json && printf '["/"]\n' '''
tier = "full"

[[probes]]
id = "h9-sweep"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes_file = ".riff/h9-routes.json"
"#;
    std::fs::write(p.join(".riff/verify.toml"), h9_manifest).unwrap();
    trust_verify_toml(p, h9_manifest.as_bytes()).unwrap();
    let h9_receipt = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .expect("h9 run completes");
    assert_eq!(h9_receipt.verdict, Verdict::Fail, "{h9_receipt:#?}");
    let h9_cov = h9_receipt
        .probes
        .iter()
        .find(|pr| pr.id == "route_coverage")
        .unwrap();
    assert!(
        !h9_cov.passed && h9_cov.summary.contains("mutated workspace files"),
        "mutating workspace inside discovery_cmd was not caught: {h9_cov:?}"
    );

    // 6. Round 3 Carbon High regressions:
    //    - N1: Backslash `\` and tab `\t` cross-origin escape in untrusted `routes_file` rejected.
    std::fs::write(
        p.join(".riff/evil-escape-routes.json"),
        serde_json::to_string(&vec![
            format!("/\\127.0.0.1:{}/stolen", srv_b.port),
            format!("/\t/127.0.0.1:{}/stolen", srv_b.port),
        ])
        .unwrap(),
    )
    .unwrap();
    srv_b.seen_headers.lock().unwrap().clear();
    let n1_esc_manifest = r#"
version = 1
[[probes]]
id = "n1-esc"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes_file = ".riff/evil-escape-routes.json"
"#;
    std::fs::write(p.join(".riff/verify.toml"), n1_esc_manifest).unwrap();
    trust_verify_toml(p, n1_esc_manifest.as_bytes()).unwrap();
    let n1_esc_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(n1_esc_rec.verdict, Verdict::Fail);
    assert!(
        srv_b.seen_headers.lock().unwrap().is_empty(),
        "backslash/tab routes_file escaped to srv_b!"
    );

    //    - C1: Async client redirect during `execute_fill` polling aborts with security_policy.
    let c1_async_manifest = r##"
version = 1
[[probes]]
id = "c1-async-fill"
kind = "browser_flow"
base_url = "${env:RIFF_TARGET_URL}"
steps = [
  { action = "goto", url = "/fault/async-redirect-fill", wait_ms = 0, network_idle_ms = 0 },
  { action = "fill", selector = "#pw", value = "TOP_SECRET_CRED_999", timeout_ms = 3000 }
]
"##;
    std::fs::write(p.join(".riff/verify.toml"), c1_async_manifest).unwrap();
    trust_verify_toml(p, c1_async_manifest.as_bytes()).unwrap();
    let c1_async_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        c1_async_rec.verdict,
        Verdict::Fail,
        "async cross-origin redirect during fill must fail: {c1_async_rec:#?}"
    );
    assert!(
        c1_async_rec.probes[0].summary.contains("security_policy"),
        "{:?}",
        c1_async_rec.probes[0]
    );

    //    - H12: Empty env fallback in sweep expect_contains, eval expect_contains, and combined assert_url must FAIL.
    let h12_empty_manifest = r#"
version = 1
[[probes]]
id = "h12-sweep-empty"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes = ["/"]
expect_contains = ["${env:RIFF_DEFINITELY_UNSET_H12:-}"]

[[probes]]
id = "h12-flow-empty-eval"
kind = "browser_flow"
base_url = "${env:RIFF_TARGET_URL}"
steps = [
  { action = "goto", url = "/" },
  { action = "eval", js = "'ok'", expect_contains = "${env:RIFF_DEFINITELY_UNSET_H12:-}" }
]

[[probes]]
id = "h12-flow-empty-url"
kind = "browser_flow"
base_url = "${env:RIFF_TARGET_URL}"
steps = [
  { action = "goto", url = "/" },
  { action = "assert_url", not_contains = "/login", contains = "${env:RIFF_DEFINITELY_UNSET_H12:-}" }
]
"#;
    std::fs::write(p.join(".riff/verify.toml"), h12_empty_manifest).unwrap();
    trust_verify_toml(p, h12_empty_manifest.as_bytes()).unwrap();
    let h12_empty_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(h12_empty_rec.verdict, Verdict::Fail);
    assert!(
        h12_empty_rec.probes.iter().all(|pr| !pr.passed),
        "all 3 empty-fallback probes must fail: {:#?}",
        h12_empty_rec.probes
    );

    //    - M4: Transparent blank WebGL canvas over CSS gradient background must FAIL check_canvas_non_blank.
    let m4_manifest = r#"
version = 1
[[probes]]
id = "m4-webgl-grad"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes = ["/fault/webgl-blank-gradient"]
check_canvas_non_blank = true
"#;
    std::fs::write(p.join(".riff/verify.toml"), m4_manifest).unwrap();
    trust_verify_toml(p, m4_manifest.as_bytes()).unwrap();
    let m4_rec = run_verification(
        p,
        &RunOptions {
            force_full: true,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(
        m4_rec.verdict,
        Verdict::Fail,
        "transparent blank WebGL canvas over CSS gradient falsely passed: {m4_rec:#?}"
    );
    assert!(
        m4_rec.probes[0]
            .stderr_excerpt
            .as_deref()
            .unwrap_or("")
            .contains("canvas_blank"),
        "{:?}",
        m4_rec.probes[0]
    );

    //    - M2: Placeholder `routes_file = "${ROUTES_DIR}/app.routes"` triggers incremental sweep on custom suffix.
    std::fs::create_dir_all(p.join("config")).unwrap();
    std::fs::write(p.join("config/app.routes"), "/\n").unwrap();
    let m2_manifest = r#"
version = 1
[env]
ROUTES_DIR = "config"
[[probes]]
id = "m2-dyn-rf"
kind = "browser_sweep"
base_url = "${env:RIFF_TARGET_URL}"
routes_file = "${ROUTES_DIR}/app.routes"
when_changed = ["src/unrelated.ts"]
"#;
    std::fs::write(p.join(".riff/verify.toml"), m2_manifest).unwrap();
    git(p, &["add", "."]);
    git(p, &["commit", "-m", "m2"]);
    trust_verify_toml(p, m2_manifest.as_bytes()).unwrap();
    std::fs::write(p.join("config/app.routes"), "/\n/about\n").unwrap();
    let m2_rec = run_verification(
        p,
        &RunOptions {
            force_full: false,
            target_url: Some(srv_a.base_url()),
            ..RunOptions::default()
        },
    )
    .unwrap();
    assert_eq!(m2_rec.verdict, Verdict::Pass, "{m2_rec:#?}");
    assert!(
        !m2_rec.probes[0].skipped,
        "editing config/app.routes must trigger sweep with routes_file = '${{ROUTES_DIR}}/app.routes'"
    );
}

#[test]
fn desktop_parity_and_attached_cdp_socks_bridge_preserve_sentinel_tabs_and_block_egress() {
    use riff_core::settings::BrowserMode;
    use riff_verify::browser::{
        BrowserBackendKind, BrowserOutcome, parse_loopback_cdp_url, run_browser_dom_on_pool,
    };
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::process::{Command, Stdio};

    let Some(chrome_bin) = find_chrome_binary() else {
        return;
    };
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("browser-attached-cdp-parity");
    let scratch = scratch_dir("browser-attached-cdp-parity-scratch");

    // 0. Boundary validation for CDP URLs and proxy bind IPs:
    assert!(parse_loopback_cdp_url("http://127.0.0.1:9222").is_ok());
    assert!(parse_loopback_cdp_url("http://localhost:9222").is_ok());
    assert!(parse_loopback_cdp_url("http://[::1]:9222").is_ok());
    assert!(parse_loopback_cdp_url("http://10.144.0.4:9222").is_err());
    assert!(parse_loopback_cdp_url("https://127.0.0.1:9222").is_err());
    assert!(parse_loopback_cdp_url("http://user:pass@127.0.0.1:9222").is_err());
    let bad_ip_cfg = BrowserSettings {
        headed_proxy_bind_ip: Some("0.0.0.0".into()),
        ..BrowserSettings::default()
    };
    assert!(bad_ip_cfg.headed_proxy_bind_ip().is_err());

    // 1. Start a local test HTTP server checking desktop media queries, WebGL2, UA, focus, and isSecureContext:
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let app_port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut s = stream;
            let mut req_buf = [0u8; 2048];
            let n = s.read(&mut req_buf).unwrap_or(0);
            let req_line = String::from_utf8_lossy(&req_buf[..n]);
            let body = if req_line.starts_with("GET /api/ping ") {
                r#"{"pong":true}"#.to_string()
            } else {
                r#"<!doctype html>
<html>
<body>
  <div id="traits">loading</div>
  <script>
    (async () => {
      const gl2 = !!document.createElement('canvas').getContext('webgl2');
      let apiOk = false;
      try {
        const r = await fetch('/api/ping');
        const j = await r.json();
        apiOk = j.pong === true;
      } catch (_) {}
      const payload = {
        hover: matchMedia('(hover: hover)').matches,
        pointerFine: matchMedia('(pointer: fine)').matches,
        webgl2: gl2,
        secure: window.isSecureContext,
        vis: document.visibilityState,
        focus: document.hasFocus(),
        headlessUa: navigator.userAgent.includes('HeadlessChrome/'),
        apiOk,
      };
      document.getElementById('traits').textContent = JSON.stringify(payload);
    })();
  </script>
</body>
</html>"#
                    .to_string()
            };
            let content_type = if req_line.starts_with("GET /api/ping ") {
                "application/json"
            } else {
                "text/html; charset=utf-8"
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    // 2. Verify spawned `BrowserMode::Headless` enforces full desktop parity AND blocks self-CDP subresource fetches:
    let mut headless_pool = BrowserPool::new(
        scratch.join("headless-parity"),
        BrowserSettings {
            mode: Some(BrowserMode::Headless),
            ..BrowserSettings::default()
        },
    );
    assert!(
        headless_pool
            .ensure_started(Duration::from_secs(30))
            .unwrap()
    );
    let hl_debug_port = headless_pool.debug_port().unwrap();
    let hl_out = run_browser_dom_on_pool(
        &mut headless_pool,
        &BrowserProbeRequest {
            url: &format!("http://localhost:{app_port}/"),
            wait_ms: 120,
            eval_js: Some(&format!(
                r#"(async () => {{
                    let cdpBlocked = false;
                    try {{
                        await fetch('http://127.0.0.1:{hl_debug_port}/json/version');
                    }} catch (_) {{
                        cdpBlocked = true;
                    }}
                    const base = JSON.parse(document.getElementById('traits').textContent);
                    base.cdpBlocked = cdpBlocked;
                    return JSON.stringify(base);
                }})()"#
            )),
            reload_after_eval: false,
            post_reload_js: None,
            timeout: Duration::from_secs(30),
            scratch_dir: &scratch,
        },
    )
    .unwrap();
    assert_eq!(
        headless_pool.backend_kind(),
        Some(BrowserBackendKind::HeadlessDesktopParity)
    );
    match hl_out {
        BrowserOutcome::Executed {
            eval_result: Some(raw_json),
            ..
        } => {
            let v: serde_json::Value = serde_json::from_str(&raw_json).expect(&raw_json);
            assert_eq!(v["hover"], true, "desktop hover must be true: {v}");
            assert_eq!(v["pointerFine"], true, "pointer:fine must be true: {v}");
            assert_eq!(v["webgl2"], true, "WebGL2 SwiftShader must be true: {v}");
            assert_eq!(v["secure"], true, "localhost secure context: {v}");
            assert_eq!(v["vis"], "visible", "{v}");
            assert_eq!(v["focus"], true, "focus emulation must be true: {v}");
            assert_eq!(
                v["headlessUa"], false,
                "HeadlessChrome token must be normalized out of UA: {v}"
            );
            assert_eq!(v["apiOk"], true, "{v}");
            assert_eq!(
                v["cdpBlocked"], true,
                "spawned Chrome Fetch guard must block page subresource access to its own debug_port: {v}"
            );
        }
        other => panic!("unexpected headless outcome: {other:?}"),
    }
    drop(headless_pool);

    // 3. Spawn an independent persistent Chrome CDP instance with a pre-existing sentinel tab,
    //    attach `BrowserPool` via `headedCdpUrl` + `headedProxyBindIp = "127.0.0.1"`, and verify:
    //    - SOCKS5 loopback routing preserves `localhost` origin & `isSecureContext`
    //    - Self-CDP port access (`http://127.0.0.1:<ext_cdp_port>/json/version`) is rejected
    //    - Pre-existing sentinel tab and external Chrome PID remain 100% alive after `drop(pool)`
    let ext_cdp_port = riff_verify::process::allocate_ephemeral_port().unwrap();
    let ext_profile = scratch.join("external-persistent-chrome");
    std::fs::create_dir_all(&ext_profile).unwrap();
    let mut ext_cmd = Command::new(&chrome_bin);
    ext_cmd.args([
        "--headless=new",
        "--enable-unsafe-swiftshader",
        "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-dev-shm-usage",
    ]);
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        ext_cmd.arg("--no-sandbox");
    }
    ext_cmd
        .arg(format!("--remote-debugging-port={ext_cdp_port}"))
        .arg(format!("--user-data-dir={}", ext_profile.display()))
        .arg("data:text/html,<title>SENTINEL_USER_TAB</title><h1>keep-me</h1>")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        ext_cmd.process_group(0);
    }
    let ext_child = ext_cmd.spawn().unwrap();
    #[cfg(unix)]
    let ext_pgid = i32::try_from(ext_child.id()).ok();
    #[cfg(not(unix))]
    let ext_pgid: Option<i32> = None;

    struct ExtCleanup(Option<i32>, Option<std::process::Child>);
    impl Drop for ExtCleanup {
        fn drop(&mut self) {
            riff_verify::process::reap_process_group(self.0.take(), self.1.take());
        }
    }
    let mut ext_guard = ExtCleanup(ext_pgid, Some(ext_child));

    let client =
        riff_verify::process::build_loopback_http_client(Duration::from_millis(800)).unwrap();
    let list_url = format!("http://127.0.0.1:{ext_cdp_port}/json/list");
    let mut ready = false;
    for _ in 0..80 {
        let cl = client.clone();
        let u = list_url.clone();
        if let Ok(resp) = riff_core::runtime::block_on(async move { cl.get(&u).send().await })
            && let Ok(arr) =
                riff_core::runtime::block_on(
                    async move { resp.json::<Vec<serde_json::Value>>().await },
                )
            && !arr.is_empty()
        {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    assert!(ready, "external Chrome CDP failed to start");

    let initial_tabs: Vec<serde_json::Value> = {
        let cl = client.clone();
        let u = list_url.clone();
        riff_core::runtime::block_on(async move {
            cl.get(&u).send().await.unwrap().json().await.unwrap()
        })
    };
    let sentinel_ids: Vec<String> = initial_tabs
        .iter()
        .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
        .filter_map(|t| t.get("id").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    assert!(!sentinel_ids.is_empty());

    let mut attached_pool = BrowserPool::new(
        scratch.join("attached-pool"),
        BrowserSettings {
            mode: Some(BrowserMode::Auto),
            headed_cdp_url: Some(format!("http://127.0.0.1:{ext_cdp_port}")),
            headed_proxy_bind_ip: Some("127.0.0.1".into()),
            ..BrowserSettings::default()
        },
    )
    .with_explicit_cdp_required(true);

    let att_out = run_browser_dom_on_pool(
        &mut attached_pool,
        &BrowserProbeRequest {
            url: &format!("http://localhost:{app_port}/"),
            wait_ms: 120,
            eval_js: Some(&format!(
                r#"(async () => {{
                        let cdpBlocked = false;
                        try {{
                            await fetch('http://127.0.0.1:{ext_cdp_port}/json/version');
                        }} catch (_) {{
                            cdpBlocked = true;
                        }}
                        const base = JSON.parse(document.getElementById('traits').textContent);
                        base.cdpBlocked = cdpBlocked;
                        return JSON.stringify(base);
                    }})()"#
            )),
            reload_after_eval: false,
            post_reload_js: None,
            timeout: Duration::from_secs(30),
            scratch_dir: &scratch,
        },
    )
    .unwrap();
    assert_eq!(
        attached_pool.backend_kind(),
        Some(BrowserBackendKind::AttachedHeaded)
    );
    assert_eq!(attached_pool.last_pgid(), None);
    match att_out {
        BrowserOutcome::Executed {
            eval_result: Some(raw_json),
            ..
        } => {
            let v: serde_json::Value = serde_json::from_str(&raw_json).expect(&raw_json);
            assert_eq!(v["secure"], true, "{v}");
            assert_eq!(v["apiOk"], true, "{v}");
            assert_eq!(
                v["cdpBlocked"], true,
                "SOCKS5 bridge must block page from probing Chrome's own CDP port: {v}"
            );
        }
        other => panic!("unexpected attached CDP outcome: {other:?}"),
    }

    // Strict `BrowserMode::Headed` must reject an endpoint reporting `HeadlessChrome/`:
    let mut strict_headed_pool = BrowserPool::new(
        scratch.join("strict-headed-reject"),
        BrowserSettings {
            mode: Some(BrowserMode::Headed),
            headed_cdp_url: Some(format!("http://127.0.0.1:{ext_cdp_port}")),
            headed_proxy_bind_ip: Some("127.0.0.1".into()),
            ..BrowserSettings::default()
        },
    );
    assert!(
        !strict_headed_pool
            .ensure_started(Duration::from_secs(5))
            .unwrap(),
        "strict --headed mode must report BLOCKED when CDP endpoint reports HeadlessChrome"
    );

    drop(attached_pool);
    drop(strict_headed_pool);

    // External Chrome process must still be alive AND sentinel tab must remain untouched with zero leaked tabs!
    assert!(
        ext_guard.1.as_mut().unwrap().try_wait().unwrap().is_none(),
        "dropping attached BrowserPool must NEVER kill external Chrome"
    );
    let post_tabs: Vec<serde_json::Value> = {
        let cl = client;
        let u = list_url;
        riff_core::runtime::block_on(async move {
            cl.get(&u).send().await.unwrap().json().await.unwrap()
        })
    };
    let post_ids: Vec<String> = post_tabs
        .iter()
        .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
        .filter_map(|t| t.get("id").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    assert_eq!(
        post_ids, sentinel_ids,
        "sentinel tab(s) must survive untouched and zero riff tabs may leak: {post_tabs:?}"
    );
}

#[test]
fn visual_overlap_stuck_loading_empty_cards_overflow_and_slow_waterfall_oracles() {
    if find_chrome_binary().is_none() {
        return;
    }
    let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _home = TempHome::new("browser-visual-oracles");
    let repo = scratch_dir("browser-visual-oracles-repo");
    let p = repo.as_path();

    // Minimal valid 1x1 opaque PNG for clean loaded <img> fixture.
    const VALID_1X1_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x08, 0xd7, 0x63, 0xf8,
        0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind visual fixture server");
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&shutdown);

    let srv_handle = thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    thread::spawn(move || {
                        let Some(req) = read_http_request(&mut stream) else {
                            return;
                        };
                        match req.path.as_str() {
                            "/visual/ok.png" => {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    VALID_1X1_PNG.len()
                                );
                                let _ = stream.write_all(head.as_bytes());
                                let _ = stream.write_all(VALID_1X1_PNG);
                            }
                            "/visual/corrupt.png" => {
                                // HTTP 200 with invalid PNG bytes -> network check passes, <img> breaks!
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "image/png",
                                    &[],
                                    "not-a-valid-png",
                                );
                            }
                            "/visual/slow-asset.glb" => {
                                thread::sleep(Duration::from_millis(400));
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "application/octet-stream",
                                    &[],
                                    "glTF-dummy-payload",
                                );
                            }
                            "/visual/overlap-bad" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0;padding:20px">
  <main>
    <h1>3D Workbench</h1>
    <button id="reset-cam" style="position:fixed;top:24px;left:24px;width:140px;height:36px">Reset Camera</button>
    <button id="toggle-wire" style="position:fixed;top:30px;left:90px;width:140px;height:36px">Wireframe</button>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/overlap-clean" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0;padding:20px">
  <main>
    <h1>3D Workbench Clean</h1>
    <div style="display:flex;gap:12px">
      <button id="reset-cam" style="width:140px;height:36px">Reset Camera</button>
      <button id="toggle-wire" style="width:140px;height:36px">Wireframe</button>
      <button id="hidden-overlap" style="display:none;position:fixed;top:0;left:0;width:140px;height:36px">Hidden</button>
      <button id="zero-op-overlap" style="opacity:0;position:fixed;top:0;left:0;width:140px;height:36px">Transparent</button>
    </div>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/stuck-loading" => {
                                let html = r#"<!doctype html>
<html><body><main>
  <h1>3D Studio</h1>
  <div id="loader">正在读取三维文件... (Loading...)</div>
</main></body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/broken-img" => {
                                let html = r#"<!doctype html>
<html><body><main>
  <h1>Gallery</h1>
  <div data-card style="width:200px;height:150px">
    <img id="thumb-broken" src="/visual/corrupt.png" width="120" height="80" alt="Broken Gem" />
    <p>Gem #1</p>
  </div>
</main></body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/blank-canvas" => {
                                let html = r#"<!doctype html>
<html><body><main>
  <h1>Preview Card</h1>
  <div data-card style="width:200px;height:160px">
    <canvas id="preview-empty" width="160" height="120" style="width:160px;height:120px;display:block"></canvas>
  </div>
</main></body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/empty-card" => {
                                let html = r#"<!doctype html>
<html><body><main>
  <h1>Asset Cards</h1>
  <div id="placeholder-card" data-card style="width:180px;height:140px;border:1px solid #ccc"></div>
</main></body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/clipped-overflow" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0">
  <main>
    <h1>Overflow Test</h1>
    <div style="width:2400px;height:20px">Wide horizontal bar</div>
    <div id="clip-bar" style="position:relative;width:120px;height:40px;overflow:hidden">
      <button id="clipped-btn" style="position:absolute;left:260px;top:4px;width:100px;height:30px">Hidden Action</button>
    </div>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/slow-waterfall" => {
                                let html = r#"<!doctype html>
<html><body><main>
  <h1>Slow Waterfall</h1>
  <div id="status">fetching</div>
  <script>
    fetch('/visual/slow-asset.glb?token=TOPSECRET_ASSET_TOK&lod=high')
      .then((r) => r.text())
      .then((t) => { document.getElementById('status').textContent = 'loaded:' + t.length; });
  </script>
</main></body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/clean-studio" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0;padding:16px">
  <main>
    <h1>Clean 3D Studio</h1>
    <div style="display:none">正在读取三维文件</div>
    <div style="display:flex;gap:12px;margin-bottom:12px">
      <button id="btn-orbit" style="width:100px;height:32px">Orbit</button>
      <button id="btn-pan" style="width:100px;height:32px">Pan</button>
    </div>
    <div data-card style="width:220px;height:180px;border:1px solid #333;padding:8px">
      <img id="thumb-ok" src="/visual/ok.png" width="32" height="32" alt="OK" />
      <canvas id="canvas-ok" width="120" height="80" style="width:120px;height:80px;display:block"></canvas>
      <p>Model Ready</p>
    </div>
    <script>
      const ctx = document.getElementById('canvas-ok').getContext('2d');
      ctx.fillStyle = '#123456'; ctx.fillRect(0, 0, 120, 80);
      ctx.fillStyle = '#ff9900'; ctx.fillRect(20, 15, 60, 50);
    </script>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/aria-hidden-drawer" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0;padding:16px;overflow-x:hidden">
  <main>
    <h1>Drawer Page</h1>
    <button id="open-drawer" style="width:120px;height:36px">Open Menu</button>
  </main>
  <aside aria-hidden="true" style="position:fixed;top:0;left:0;width:240px;height:100vh;transform:translateX(-100%)">
    <button id="drawer-a" style="position:absolute;top:12px;left:12px;width:120px;height:32px">Drawer A</button>
    <button id="drawer-b" style="position:absolute;top:12px;left:12px;width:120px;height:32px">Drawer B</button>
  </aside>
  <section inert style="position:fixed;top:0;left:-300px;width:200px;height:100px">
    <button id="inert-btn" style="width:120px;height:32px">Inert Action</button>
  </section>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/idless-webgl-lost" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0;padding:16px">
  <main>
    <h1>Id-less WebGL Canvases</h1>
    <canvas data-testid="lost-canvas" width="120" height="80" style="width:120px;height:80px;display:block"></canvas>
    <canvas data-testid="healthy-canvas" width="120" height="80" style="width:120px;height:80px;display:block;margin-top:12px"></canvas>
    <script>
      const canvases = document.querySelectorAll('canvas');
      for (const c of canvases) {
        const orig = c.getContext.bind(c);
        try { orig('webgl'); } catch (_e) {}
        c.getContext = (kind) => kind === '2d' ? null : orig(kind);
      }
      canvases[0].dispatchEvent(new Event('webglcontextlost'));
    </script>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/scrolled-fixed-nav" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0">
  <nav style="position:fixed;top:0;left:0;right:0;height:56px;background:#eee;z-index:10;display:flex;align-items:center;padding:0 16px">
    <button id="nav-home" style="width:120px;height:36px">Home</button>
  </nav>
  <main style="padding:80px 16px 16px">
    <h1>Scrollable Page</h1>
    <button id="flow-top" style="width:120px;height:36px;display:block">Top Action</button>
    <div style="height:1400px">Spacer</div>
    <button id="flow-bottom" style="width:140px;height:36px;display:block">Bottom Action</button>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/fixed-nav-bug-at-zero" => {
                                let html = r#"<!doctype html>
<html><body style="margin:0">
  <nav style="position:fixed;top:0;left:0;right:0;height:56px;background:#eee;z-index:10;display:flex;align-items:center;padding:0 16px">
    <button id="nav-bug" style="width:120px;height:36px">Home</button>
  </nav>
  <main style="padding:10px 16px">
    <button id="covered-at-zero" style="width:120px;height:36px">Covered Button</button>
  </main>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/spa-clean-patterns" => {
                                // Real-world clean SPA patterns that must NEVER false-positive:
                                // 1) Closed <details> menu with absolute <a href> dropdown over controls
                                // 2) Password <input> with padding-right reserving space for eye-toggle button
                                // 3) h-screen overflow:hidden app shell wrapping overflow-y:auto main with below-the-fold items
                                let html = r#"<!doctype html>
<html><body style="margin:0">
  <div style="height:100vh;overflow:hidden;display:flex;flex-direction:column">
    <header style="height:56px;position:relative;display:flex;align-items:center;justify-content:flex-end;padding:0 24px">
      <details style="position:relative">
        <summary style="width:36px;height:36px">More</summary>
        <div style="position:absolute;top:40px;right:0;width:220px">
          <a href="/hidden-menu-item" style="display:block;height:40px;width:200px">Hidden Dropdown Link</a>
        </div>
      </details>
    </header>
    <main style="flex:1;overflow-y:auto;padding:24px">
      <div style="position:relative;width:320px;height:44px;margin-bottom:24px">
        <input id="pw" type="password" placeholder="Password" style="box-sizing:border-box;width:320px;height:44px;padding:8px 48px 8px 12px" />
        <button id="pw-toggle" type="button" style="position:absolute;right:4px;top:4px;width:36px;height:36px">Show</button>
      </div>
      <div style="height:900px">Spacer above fold</div>
      <section>
        <h3>Below Fold Section</h3>
        <button id="below-fold-btn" style="height:36px;padding:0 16px">Scrollable Action</button>
      </section>
    </main>
  </div>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            "/visual/input-overlap-bug" => {
                                // Unpadded input where a sibling button collides into the actual text typing area -> MUST FAIL!
                                let html = r#"<!doctype html>
<html><body style="margin:24px">
  <div style="position:relative;width:320px;height:44px">
    <input id="unpadded-input" type="text" placeholder="Search" style="box-sizing:border-box;width:320px;height:44px;padding:4px 6px" />
    <button id="colliding-btn" type="button" style="position:absolute;left:120px;top:4px;width:90px;height:36px">Collide</button>
  </div>
</body></html>"#;
                                write_resp(
                                    &mut stream,
                                    "200 OK",
                                    "text/html; charset=utf-8",
                                    &[],
                                    html,
                                );
                            }
                            _ => {
                                write_resp(&mut stream, "404 Not Found", "text/plain", &[], "nope")
                            }
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    struct StopSrv(Arc<AtomicBool>, u16, Option<JoinHandle<()>>);
    impl Drop for StopSrv {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(
                &format!("127.0.0.1:{}", self.1).parse().unwrap(),
                Duration::from_millis(100),
            );
            if let Some(h) = self.2.take() {
                let _ = h.join();
            }
        }
    }
    let _srv_guard = StopSrv(shutdown, port, Some(srv_handle));
    let base_url = format!("http://127.0.0.1:{port}");

    let scratch = scratch_dir("browser-visual-oracles-scratch");
    let mut pool = BrowserPool::new(scratch, BrowserSettings::default());
    let mut secrets = Vec::new();
    let vp = Viewport {
        width: 1280,
        height: 720,
    };

    // 1. Overlapping buttons FAIL with exact pair names; clean layout PASSES.
    let overlap_bad = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-overlap-bad",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/overlap-bad".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: overlap_bad_rep,
        ..
    } = overlap_bad
    else {
        panic!("expected executed sweep");
    };
    assert!(
        !overlap_bad_rep.passed,
        "overlapping buttons must FAIL: {overlap_bad_rep:#?}"
    );
    let overlap_msg = overlap_bad_rep.routes[0].visual_findings.join(" | ");
    assert!(
        overlap_msg.contains("ui_overlap:")
            && overlap_msg.contains("Reset Camera")
            && overlap_msg.contains("Wireframe"),
        "expected exact pair names in overlap finding: {overlap_msg}"
    );

    let overlap_ok = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-overlap-clean",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/overlap-clean".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: overlap_ok_rep,
        ..
    } = overlap_ok
    else {
        panic!("expected executed sweep");
    };
    assert!(
        overlap_ok_rep.passed,
        "non-overlapping layout must PASS: {overlap_ok_rep:#?}"
    );

    // 2. Stuck loading indicator ("正在读取三维文件" + case-insensitive "loading...") FAILS!
    let stuck_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-stuck-loading",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/stuck-loading".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                forbid_stuck_text: vec!["正在读取三维文件".into(), "loading...".into()],
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: stuck_rep, ..
    } = stuck_out
    else {
        panic!("expected executed sweep");
    };
    assert!(!stuck_rep.passed, "stuck loading text must FAIL");
    let stuck_findings = stuck_rep.routes[0].visual_findings.join(" | ");
    assert!(
        stuck_findings.contains("正在读取三维文件") && stuck_findings.contains("loading..."),
        "expected both stuck text matches: {stuck_findings}"
    );

    // 3. Broken <img>, blank <canvas>, and empty [data-card] ALL FAIL `forbid_empty_cards = true`!
    let empty_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-empty-cards",
            base_url: Some(&base_url),
            profile: None,
            routes: &[
                "/visual/broken-img".into(),
                "/visual/blank-canvas".into(),
                "/visual/empty-card".into(),
            ],
            concurrency: 3,
            wait_ms: 50,
            network_idle_ms: 80,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                forbid_empty_cards: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(20),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: empty_rep, ..
    } = empty_out
    else {
        panic!("expected executed sweep");
    };
    assert_eq!(empty_rep.failed_routes, 3, "{empty_rep:#?}");
    assert!(
        empty_rep.routes[0]
            .visual_findings
            .iter()
            .any(|f| f.contains("broken <img>") && f.contains("thumb-broken")),
        "broken <img> not caught: {:?}",
        empty_rep.routes[0]
    );
    assert!(
        empty_rep.routes[1]
            .visual_findings
            .iter()
            .any(|f| f.contains("<canvas>") && f.contains("preview-empty")),
        "blank <canvas> not caught: {:?}",
        empty_rep.routes[1]
    );
    assert!(
        empty_rep.routes[2]
            .visual_findings
            .iter()
            .any(|f| f.contains("empty_card:") && f.contains("placeholder-card")),
        "empty [data-card] not caught: {:?}",
        empty_rep.routes[2]
    );

    // 4. Slow asset endpoint delayed 400ms with `max_request_ms = Some(150)` FAILS naming slow URL & ms (redacted!).
    let slow_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-slow-waterfall",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/slow-waterfall".into()],
            concurrency: 1,
            wait_ms: 50,
            network_idle_ms: 150,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                max_request_ms: Some(150),
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: slow_rep, ..
    } = slow_out
    else {
        panic!("expected executed sweep");
    };
    assert!(
        !slow_rep.passed,
        "400ms slow asset must FAIL max_request_ms=150: {slow_rep:#?}"
    );
    let slow_entry = &slow_rep.routes[0];
    assert!(
        !slow_entry.slow_requests.is_empty(),
        "slow_requests must be populated: {slow_entry:#?}"
    );
    assert!(
        slow_entry
            .slow_requests
            .iter()
            .any(|sr| sr.url.contains("/visual/slow-asset.glb")
                && sr.duration_ms >= 300
                && !sr.url.contains("TOPSECRET_ASSET_TOK")),
        "expected redacted slow-asset.glb >=300ms: {:?}",
        slow_entry.slow_requests
    );
    assert!(
        slow_entry
            .failures
            .iter()
            .any(|f| f.contains("slow_request:")
                && f.contains("slow-asset.glb")
                && f.contains("ms")),
        "failure reason must name slow URL & ms: {:?}",
        slow_entry.failures
    );
    assert!(
        !slow_entry.top_slow_requests.is_empty(),
        "top_slow_requests must be populated"
    );
    assert!(
        !slow_rep.slow_requests.is_empty() && !slow_rep.top_slow_requests.is_empty(),
        "probe-level slow_requests/top_slow_requests must be aggregated: {slow_rep:#?}"
    );

    // 5. Clipped overflow FAILS `check_no_clipped_overflow = true`.
    let overflow_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-overflow",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/clipped-overflow".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_clipped_overflow: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: overflow_rep,
        ..
    } = overflow_out
    else {
        panic!("expected executed sweep");
    };
    assert!(!overflow_rep.passed, "clipped overflow must FAIL");
    let ov_text = overflow_rep.routes[0].visual_findings.join(" | ");
    assert!(
        ov_text.contains("horizontal page overflow") && ov_text.contains("clipped-btn"),
        "expected both root scrollWidth and clipped-btn findings: {ov_text}"
    );

    // 6. Clean studio PASSES ALL 4 DOM visual checks + passing `visual_check_cmd` + records waterfall.
    let clean_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-clean-studio",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/clean-studio".into()],
            concurrency: 1,
            wait_ms: 50,
            network_idle_ms: 80,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: true,
            visual_audit: VisualAuditConfig {
                max_request_ms: None,
                forbid_stuck_text: vec!["正在读取三维文件".into(), "loading...".into()],
                check_no_overlap: true,
                check_no_clipped_overflow: true,
                forbid_empty_cards: true,
                visual_check_cmd: Some(
                    r#"test -s "$RIFF_SCREENSHOT_PATH" && test "$RIFF_PROBE_ID" = "vis-clean-studio""#
                        .into(),
                ),
            },
            screenshot_on: ScreenshotPolicy::Failure,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: clean_rep,
        artifacts: clean_arts,
    } = clean_out
    else {
        panic!("expected executed sweep");
    };
    assert!(
        clean_rep.passed,
        "clean studio must PASS all visual checks: {clean_rep:#?}"
    );
    assert!(
        clean_arts.is_empty(),
        "passing run with ScreenshotPolicy::Failure must not emit artifacts: {clean_arts:?}"
    );
    assert!(
        !clean_rep.routes[0].top_slow_requests.is_empty(),
        "waterfall top_slow_requests must still be recorded when max_request_ms is None"
    );

    // 7. `browser_flow` also runs post-settle visual checks & `visual_check_cmd` and persists findings!
    let flow_vis_out = run_browser_flow(
        &mut pool,
        &FlowRequest {
            probe_id: "vis-flow-overlap",
            base_url: Some(&base_url),
            profile: None,
            fresh_context: true,
            steps: &[FlowStep::Goto {
                url: "/visual/overlap-bad".into(),
                wait_ms: Some(30),
                network_idle_ms: Some(50),
                timeout_ms: Some(5_000),
            }],
            cleanup_steps: &[],
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                visual_check_cmd: Some(r#"echo "VLM found overlap defect" >&2; exit 1"#.into()),
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Failure,
            viewport: vp.clone(),
            timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let FlowOutcome::Executed {
        report: flow_vis_rep,
        artifacts: flow_vis_arts,
        ..
    } = flow_vis_out
    else {
        panic!("expected executed flow");
    };
    assert!(!flow_vis_rep.passed, "flow visual check must FAIL");
    assert!(
        flow_vis_rep
            .visual_findings
            .iter()
            .any(|f| f.contains("ui_overlap:")),
        "{flow_vis_rep:#?}"
    );
    assert!(
        flow_vis_rep
            .visual_findings
            .iter()
            .any(|f| f.contains("visual_check_cmd:") && f.contains("VLM found overlap defect")),
        "{flow_vis_rep:#?}"
    );
    assert!(
        !flow_vis_rep.top_slow_requests.is_empty(),
        "flow top_slow_requests must be populated: {flow_vis_rep:#?}"
    );
    assert_eq!(flow_vis_arts.len(), 1, "failure screenshot must be saved");

    // 8. Regression checks for Round-2 visual audit accuracy:
    //    (a) Closed off-screen aria-hidden/inert drawers do NOT false-positive overlap or clipped_overflow.
    let drawer_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-aria-hidden-drawer",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/aria-hidden-drawer".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                check_no_clipped_overflow: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: drawer_rep, ..
    } = drawer_out
    else {
        panic!("expected executed sweep");
    };
    assert!(
        drawer_rep.passed,
        "aria-hidden/inert off-screen drawers must not false-positive: {drawer_rep:#?}"
    );

    //    (b) Id-less WebGL canvas firing webglcontextlost is caught element-accurately by `forbid_empty_cards`
    //        without flagging a healthy sibling id-less canvas!
    let webgl_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-idless-webgl-lost",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/idless-webgl-lost".into()],
            concurrency: 1,
            wait_ms: 50,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                forbid_empty_cards: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: webgl_rep, ..
    } = webgl_out
    else {
        panic!("expected executed sweep");
    };
    assert!(!webgl_rep.passed, "id-less webglcontextlost must FAIL");
    assert_eq!(
        webgl_rep.routes[0].visual_findings.len(),
        1,
        "must flag ONLY the lost id-less canvas, not the healthy sibling: {:?}",
        webgl_rep.routes[0].visual_findings
    );
    assert!(
        webgl_rep.routes[0].visual_findings[0].contains("webglcontextlost")
            && webgl_rep.routes[0].visual_findings[0].contains("lost-canvas"),
        "{:?}",
        webgl_rep.routes[0].visual_findings
    );

    //    (c) Scrolled browser_flow with fixed navbar skips fixed-vs-flow collisions when scrollY > 0,
    //        while scrollY == 0 still catches a fixed navbar covering normal-flow buttons!
    let flow_scrolled_out = run_browser_flow(
        &mut pool,
        &FlowRequest {
            probe_id: "vis-flow-scrolled-nav",
            base_url: Some(&base_url),
            profile: None,
            fresh_context: true,
            steps: &[
                FlowStep::Goto {
                    url: "/visual/scrolled-fixed-nav".into(),
                    wait_ms: Some(30),
                    network_idle_ms: Some(50),
                    timeout_ms: Some(5_000),
                },
                FlowStep::Eval {
                    // Scroll so `#flow-top` collides directly behind fixed `#nav-home` in viewport coords!
                    js: "(() => { const r = document.getElementById('flow-top').getBoundingClientRect(); window.scrollTo(0, Math.max(1, r.top - 10)); return String(window.scrollY > 0); })()".into(),
                    expect_contains: Some("true".into()),
                    expect_equals: None,
                },
            ],
            cleanup_steps: &[],
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp.clone(),
            timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let FlowOutcome::Executed {
        report: flow_scrolled_rep,
        ..
    } = flow_scrolled_out
    else {
        panic!("expected executed flow");
    };
    assert!(
        flow_scrolled_rep.passed,
        "scrolled fixed navbar over normal-flow content must not false-positive: {flow_scrolled_rep:#?}"
    );

    let fixed_bug_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-fixed-nav-bug-at-zero",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/fixed-nav-bug-at-zero".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: vp,
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: fixed_bug_rep,
        ..
    } = fixed_bug_out
    else {
        panic!("expected executed sweep");
    };
    assert!(
        !fixed_bug_rep.passed,
        "fixed navbar covering button at scrollY=0 must still FAIL: {fixed_bug_rep:#?}"
    );

    // 8e. Real-world clean SPA patterns (closed <details>, padded password toggle, scrollable main inside overflow:hidden shell)
    //     must PASS with zero false positives, while an unpadded input collision MUST STILL FAIL!
    let spa_clean_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-spa-clean-patterns",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/spa-clean-patterns".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 5,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                check_no_clipped_overflow: true,
                forbid_empty_cards: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: spa_clean_rep,
        ..
    } = spa_clean_out
    else {
        panic!("expected executed sweep");
    };
    assert!(
        spa_clean_rep.passed,
        "clean SPA patterns (closed <details>, padded password toggle, scrollable shell) must PASS: {spa_clean_rep:#?}"
    );

    let input_bug_out = run_browser_sweep(
        &mut pool,
        &SweepRequest {
            probe_id: "vis-input-overlap-bug",
            base_url: Some(&base_url),
            profile: None,
            routes: &["/visual/input-overlap-bug".into()],
            concurrency: 1,
            wait_ms: 30,
            network_idle_ms: 50,
            wait_for_selector: None,
            min_text_len: 1,
            forbid_console_errors: true,
            forbid_http_status_gte: Some(400),
            forbid_failed_requests: true,
            ignore_url_patterns: &[],
            forbid_text: &[],
            expect_contains: &[],
            check_canvas_non_blank: false,
            visual_audit: VisualAuditConfig {
                check_no_overlap: true,
                ..VisualAuditConfig::default()
            },
            screenshot_on: ScreenshotPolicy::Never,
            viewport: Viewport {
                width: 1280,
                height: 720,
            },
            per_route_timeout: Duration::from_secs(10),
            total_timeout: Duration::from_secs(15),
            workspace_root: p,
            run_id: "vis-run-1",
        },
        &mut secrets,
    )
    .unwrap();
    let SweepOutcome::Executed {
        report: input_bug_rep,
        ..
    } = input_bug_out
    else {
        panic!("expected executed sweep");
    };
    assert!(
        !input_bug_rep.passed
            && input_bug_rep
                .visual_findings
                .iter()
                .any(|f| f.contains("ui_overlap:")),
        "button colliding into unpadded input typing area must still FAIL with ui_overlap: {input_bug_rep:#?}"
    );

    // 9. Persist BrowserAuditReport and verify both JSON and Markdown render waterfall + visual findings cleanly!
    let audit = BrowserAuditReport {
        run_id: "vis-run-1".into(),
        browser_backend: Some("headless".into()),
        browser_version: None,
        probes: vec![*overlap_bad_rep, *slow_rep, *clean_rep, *flow_vis_rep],
        route_coverage: None,
    };
    let (json_rel, md_rel) =
        persist_browser_report(p, &audit, &["TOPSECRET_ASSET_TOK".into()]).unwrap();
    let json_text = std::fs::read_to_string(p.join(&json_rel)).unwrap();
    let md_text = std::fs::read_to_string(p.join(&md_rel)).unwrap();
    assert!(!json_text.contains("TOPSECRET_ASSET_TOK"));
    assert!(!md_text.contains("TOPSECRET_ASSET_TOK"));
    assert!(md_text.contains("## Visual & UX Findings"), "{md_text}");
    assert!(
        md_text.contains("## Network Waterfall (Slowest Requests)"),
        "{md_text}"
    );
    assert!(md_text.contains("/visual/slow-asset.glb"), "{md_text}");
    assert!(md_text.contains("EXCEEDED"), "{md_text}");

    drop(pool);
}
