//! Pure-Rust Headless Chrome DevTools Protocol (CDP) verifier for `browser_dom`
//! probes. Requires zero external Node/Playwright packages: speaks RFC 6455
//! WebSocket directly over `127.0.0.1`, locks Chrome DNS resolution to loopback,
//! drives real DOM interactions + page reloads, captures uncaught JS exceptions,
//! and reaps Chrome's entire process group on drop.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use url::Url;

use crate::harness::validate_loopback_url;
use crate::process::{allocate_ephemeral_port, build_loopback_http_client, reap_process_group};

#[derive(Clone, Debug)]
pub enum BrowserOutcome {
    Executed {
        html: String,
        eval_result: Option<String>,
        post_reload_result: Option<String>,
        console_errors: Vec<String>,
    },
    Blocked {
        reason: String,
    },
}

pub struct BrowserProbeRequest<'a> {
    pub url: &'a str,
    pub wait_ms: u64,
    pub eval_js: Option<&'a str>,
    pub reload_after_eval: bool,
    pub post_reload_js: Option<&'a str>,
    pub timeout: Duration,
    pub scratch_dir: &'a Path,
}

pub fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("RIFF_CHROME_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ];
    for cand in candidates {
        let path = Path::new(cand);
        if path.is_absolute() {
            if path.is_file() {
                return Some(path.to_path_buf());
            }
        } else if let Some(found) = which_in_path(cand) {
            return Some(found);
        }
    }
    None
}

fn which_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

fn should_use_no_sandbox() -> bool {
    if riff_core::runtime::config()
        .and_then(|c| c.verify.as_ref().map(|v| v.chrome_no_sandbox()))
        .unwrap_or(false)
    {
        return true;
    }
    #[cfg(unix)]
    {
        // Chromium refuses to launch as UID 0 on Linux without `--no-sandbox` (crbug.com/638180).
        if unsafe { libc::geteuid() } == 0 {
            return true;
        }
    }
    false
}

struct ChromeGuard {
    pgid: Option<i32>,
    child: Option<Child>,
    profile_dir: PathBuf,
}

impl Drop for ChromeGuard {
    fn drop(&mut self) {
        reap_process_group(self.pgid.take(), self.child.take());
        let _ = std::fs::remove_dir_all(&self.profile_dir);
    }
}

pub fn run_browser_dom_probe(req: &BrowserProbeRequest<'_>) -> Result<BrowserOutcome, String> {
    let valid_url = validate_loopback_url(req.url)?;
    let Some(chrome_bin) = find_chrome_binary() else {
        return Ok(BrowserOutcome::Blocked {
            reason: "Headless Chrome/Chromium not found (install google-chrome/chromium or set RIFF_CHROME_BIN)".into(),
        });
    };

    let debug_port =
        allocate_ephemeral_port().map_err(|e| format!("cannot allocate CDP port: {e}"))?;
    let profile_dir = req
        .scratch_dir
        .join(format!("chrome-profile-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("cannot create chrome profile dir: {e}"))?;

    let mut cmd = Command::new(&chrome_bin);
    cmd.args([
        "--headless=new",
        "--disable-gpu",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-background-networking",
        "--disable-extensions",
        "--disable-sync",
        "--disable-dev-shm-usage",
        "--proxy-server=direct://",
        "--host-resolver-rules=MAP * ^NOTFOUND , EXCLUDE 127.0.0.1 , EXCLUDE localhost , EXCLUDE ::1",
    ]);
    if should_use_no_sandbox() {
        cmd.arg("--no-sandbox");
    }
    cmd.arg(format!("--remote-debugging-port={debug_port}"));
    cmd.arg(format!("--user-data-dir={}", profile_dir.display()));
    cmd.arg("about:blank");
    let stderr_log = profile_dir.join("chrome-stderr.log");
    let stderr_stdio = std::fs::File::create(&stderr_log)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", chrome_bin.display()))?;
    #[cfg(unix)]
    let pgid = i32::try_from(child.id()).ok();
    #[cfg(not(unix))]
    let pgid = None;

    let mut guard = ChromeGuard {
        pgid,
        child: Some(child),
        profile_dir,
    };

    let startup_timeout = req
        .timeout
        .clamp(Duration::from_secs(15), Duration::from_secs(30));
    let ws_url = wait_for_page_ws_url(
        debug_port,
        startup_timeout,
        guard.child.as_mut(),
        &stderr_log,
    )?;
    let parsed_ws =
        Url::parse(&ws_url).map_err(|e| format!("invalid CDP ws url `{ws_url}`: {e}"))?;
    let ws_path = match parsed_ws.query() {
        Some(q) => format!("{}?{q}", parsed_ws.path()),
        None => parsed_ws.path().to_string(),
    };

    let target_url = valid_url.to_string();
    let wait_ms = req.wait_ms;
    let eval_js = req.eval_js.map(str::to_string);
    let reload_after_eval = req.reload_after_eval;
    let post_reload_js = req.post_reload_js.map(str::to_string);
    let timeout = req.timeout;

    riff_core::runtime::block_on(async move {
        tokio::time::timeout(timeout, async move {
            let mut cdp = CdpSession::connect(debug_port, &ws_path).await?;
            cdp.call("Page.enable", json!({})).await?;
            cdp.call("Runtime.enable", json!({})).await?;
            cdp.call("Log.enable", json!({})).await?;

            cdp.reset_load_flag();
            let nav_res = cdp
                .call("Page.navigate", json!({ "url": target_url }))
                .await?;
            if let Some(err_text) = nav_res.get("errorText").and_then(Value::as_str)
                && !err_text.is_empty()
            {
                return Err(format!(
                    "browser navigation to `{target_url}` failed: {err_text}"
                ));
            }
            cdp.wait_for_load(Duration::from_secs(10)).await?;
            if wait_ms > 0 {
                tokio::time::sleep(Duration::from_millis(wait_ms)).await;
            }
            cdp.drain_pending_events().await?;

            let eval_result = match eval_js {
                Some(script) => Some(cdp.evaluate_js(&script).await?),
                None => None,
            };

            if reload_after_eval {
                cdp.reset_load_flag();
                cdp.call("Page.reload", json!({ "ignoreCache": false }))
                    .await?;
                cdp.wait_for_load(Duration::from_secs(10)).await?;
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
                cdp.drain_pending_events().await?;
            }

            let post_reload_result = match post_reload_js {
                Some(script) => Some(cdp.evaluate_js(&script).await?),
                None => None,
            };

            let html = cdp
                .evaluate_js("document.documentElement ? document.documentElement.outerHTML : ''")
                .await?;
            cdp.drain_pending_events().await?;

            Ok(BrowserOutcome::Executed {
                html,
                eval_result,
                post_reload_result,
                console_errors: cdp.console_errors,
            })
        })
        .await
        .map_err(|_| {
            format!(
                "browser_dom probe timed out after {}ms",
                timeout.as_millis()
            )
        })?
    })
}

fn read_chrome_stderr_tail(path: &Path) -> String {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(500)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("; chrome stderr: {tail}")
}

fn wait_for_page_ws_url(
    port: u16,
    timeout: Duration,
    mut child: Option<&mut Child>,
    stderr_log: &Path,
) -> Result<String, String> {
    let client = build_loopback_http_client(Duration::from_millis(800))?;
    let list_url = format!("http://127.0.0.1:{port}/json/list");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ch) = child.as_deref_mut()
            && let Ok(Some(status)) = ch.try_wait()
        {
            return Err(format!(
                "Headless Chrome exited early with {status} before exposing CDP on 127.0.0.1:{port}{}",
                read_chrome_stderr_tail(stderr_log)
            ));
        }
        let client_cl = client.clone();
        let url_cl = list_url.clone();
        if let Ok(resp) =
            riff_core::runtime::block_on(async move { client_cl.get(&url_cl).send().await })
            && let Ok(targets) =
                riff_core::runtime::block_on(async move { resp.json::<Value>().await })
            && let Some(arr) = targets.as_array()
        {
            for item in arr {
                if item.get("type").and_then(Value::as_str) == Some("page")
                    && let Some(ws) = item.get("webSocketDebuggerUrl").and_then(Value::as_str)
                {
                    return Ok(ws.to_string());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "Headless Chrome CDP on 127.0.0.1:{port} did not expose a page target within {}ms{}",
        timeout.as_millis(),
        read_chrome_stderr_tail(stderr_log)
    ))
}

struct CdpSession {
    stream: TcpStream,
    read_buf: Vec<u8>,
    pending_fragment: Vec<u8>,
    next_id: u64,
    load_fired: bool,
    console_errors: Vec<String>,
}

impl CdpSession {
    async fn connect(port: u16, path: &str) -> Result<Self, String> {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("CDP WebSocket connect failed: {e}"))?;

        // RFC 6455 §1.3 standard handshake key/accept vector over 127.0.0.1 loopback.
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream
            .write_all(req.as_bytes())
            .await
            .map_err(|e| format!("CDP handshake write failed: {e}"))?;

        let mut buf = Vec::with_capacity(4096);
        let header_end = loop {
            let mut chunk = [0u8; 1024];
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| format!("CDP handshake read failed: {e}"))?;
            if n == 0 {
                return Err("CDP closed socket during WebSocket handshake".into());
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let headers = String::from_utf8_lossy(&buf[..header_end]);
        if !headers.starts_with("HTTP/1.1 101")
            || !headers
                .to_ascii_lowercase()
                .contains("s3pplmbitxaq9kygzzhzrbk+xoo=")
        {
            return Err(format!(
                "unexpected CDP WebSocket handshake reply: {headers}"
            ));
        }
        let leftover = buf[header_end..].to_vec();

        Ok(Self {
            stream,
            read_buf: leftover,
            pending_fragment: Vec::new(),
            next_id: 1,
            load_fired: false,
            console_errors: Vec::new(),
        })
    }

    fn reset_load_flag(&mut self) {
        self.load_fired = false;
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        self.write_text_frame(payload.as_bytes()).await?;

        loop {
            let msg = self.read_json_message().await?;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    return Err(format!("CDP `{method}` error: {err}"));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            self.handle_event(&msg);
        }
    }

    async fn wait_for_load(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + timeout;
        while !self.load_fired {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for Page.loadEventFired".into());
            }
            let msg = tokio::time::timeout(remaining, self.read_json_message())
                .await
                .map_err(|_| "timed out waiting for Page.loadEventFired".to_string())??;
            self.handle_event(&msg);
        }
        Ok(())
    }

    async fn drain_pending_events(&mut self) -> Result<(), String> {
        while let Some(msg) = self
            .try_read_json_message(Duration::from_millis(30))
            .await?
        {
            self.handle_event(&msg);
        }
        Ok(())
    }

    /// Cancel-safe bounded read: timeout only interrupts waiting for new TCP bytes
    /// (which are appended directly to `self.read_buf` without draining partial frames)
    /// and multi-frame payloads persist in `self.pending_fragment` across timeouts.
    async fn try_read_json_message(&mut self, wait: Duration) -> Result<Option<Value>, String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some((fin, opcode, payload)) = self.try_decode_frame()? {
                match opcode {
                    0x0..=0x2 => {
                        self.pending_fragment.extend_from_slice(&payload);
                        if fin {
                            let complete = std::mem::take(&mut self.pending_fragment);
                            let val = serde_json::from_slice(&complete)
                                .map_err(|e| format!("invalid CDP JSON frame: {e}"))?;
                            return Ok(Some(val));
                        }
                    }
                    0x8 => return Err("CDP WebSocket closed by browser".into()),
                    0x9 => {
                        self.write_masked_frame(0xA, &payload).await?;
                    }
                    0xA => {}
                    _ => {}
                }
                continue;
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            let mut chunk = [0u8; 8192];
            match tokio::time::timeout(remaining, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => return Err("CDP socket EOF while draining events".into()),
                Ok(Ok(n)) => self.read_buf.extend_from_slice(&chunk[..n]),
                Ok(Err(e)) => return Err(format!("CDP socket read error: {e}")),
                Err(_) => return Ok(None),
            }
        }
    }

    async fn evaluate_js(&mut self, expression: &str) -> Result<String, String> {
        let res = self
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let desc = exc
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| exc.get("text").and_then(Value::as_str))
                .unwrap_or("JavaScript exception");
            return Err(format!("JS evaluation threw exception: {desc}"));
        }

        let val = res.pointer("/result/value").cloned().unwrap_or(Value::Null);
        Ok(match val {
            Value::Null => String::new(),
            Value::String(s) => s,
            other => other.to_string(),
        })
    }

    fn handle_event(&mut self, msg: &Value) {
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return;
        };
        match method {
            "Page.loadEventFired" => {
                self.load_fired = true;
            }
            "Runtime.exceptionThrown" => {
                let text = msg
                    .pointer("/params/exceptionDetails/exception/description")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        msg.pointer("/params/exceptionDetails/text")
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("uncaught exception");
                self.console_errors.push(format!("uncaught: {text}"));
            }
            "Runtime.consoleAPICalled" => {
                if msg.pointer("/params/type").and_then(Value::as_str) == Some("error") {
                    let text = msg
                        .pointer("/params/args")
                        .and_then(Value::as_array)
                        .map(|args| {
                            args.iter()
                                .filter_map(|a| {
                                    a.get("value")
                                        .and_then(Value::as_str)
                                        .or_else(|| a.get("description").and_then(Value::as_str))
                                })
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_else(|| "console.error".into());
                    self.console_errors.push(format!("console.error: {text}"));
                }
            }
            "Log.entryAdded"
                if msg.pointer("/params/entry/level").and_then(Value::as_str) == Some("error") =>
            {
                let source = msg
                    .pointer("/params/entry/source")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                // Ignore missing favicon.ico 404 noise, but keep real subresource/API network errors.
                let url = msg
                    .pointer("/params/entry/url")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !(source == "network" && url.ends_with("/favicon.ico")) {
                    let text = msg
                        .pointer("/params/entry/text")
                        .and_then(Value::as_str)
                        .unwrap_or("log error");
                    self.console_errors.push(format!("log.error: {text}"));
                }
            }
            _ => {}
        }
    }

    async fn write_text_frame(&mut self, payload: &[u8]) -> Result<(), String> {
        self.write_masked_frame(0x1, payload).await
    }

    async fn write_masked_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mask: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        if payload.len() < 126 {
            frame.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        self.stream
            .write_all(&frame)
            .await
            .map_err(|e| format!("CDP frame write failed: {e}"))
    }

    async fn read_json_message(&mut self) -> Result<Value, String> {
        loop {
            let (fin, opcode, payload) = self.read_raw_frame().await?;
            match opcode {
                0x0..=0x2 => {
                    self.pending_fragment.extend_from_slice(&payload);
                    if fin {
                        let complete = std::mem::take(&mut self.pending_fragment);
                        return serde_json::from_slice(&complete)
                            .map_err(|e| format!("invalid CDP JSON frame: {e}"));
                    }
                }
                0x8 => return Err("CDP WebSocket closed by browser".into()),
                0x9 => {
                    self.write_masked_frame(0xA, &payload).await?;
                }
                0xA => {}
                _ => {}
            }
        }
    }

    fn try_decode_frame(&mut self) -> Result<Option<(bool, u8, Vec<u8>)>, String> {
        if self.read_buf.len() < 2 {
            return Ok(None);
        }
        let b0 = self.read_buf[0];
        let b1 = self.read_buf[1];
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0f;
        let masked = (b1 & 0x80) != 0;
        let mut len = (b1 & 0x7f) as usize;
        let mut cursor = 2usize;

        if len == 126 {
            if self.read_buf.len() < cursor + 2 {
                return Ok(None);
            }
            len = u16::from_be_bytes([self.read_buf[cursor], self.read_buf[cursor + 1]]) as usize;
            cursor += 2;
        } else if len == 127 {
            if self.read_buf.len() < cursor + 8 {
                return Ok(None);
            }
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&self.read_buf[cursor..cursor + 8]);
            len = usize::try_from(u64::from_be_bytes(arr))
                .map_err(|_| "oversized CDP WebSocket frame")?;
            cursor += 8;
        }

        let mask_key = if masked {
            if self.read_buf.len() < cursor + 4 {
                return Ok(None);
            }
            let k = [
                self.read_buf[cursor],
                self.read_buf[cursor + 1],
                self.read_buf[cursor + 2],
                self.read_buf[cursor + 3],
            ];
            cursor += 4;
            Some(k)
        } else {
            None
        };

        if self.read_buf.len() < cursor + len {
            return Ok(None);
        }
        let mut payload = self.read_buf[cursor..cursor + len].to_vec();
        self.read_buf.drain(..cursor + len);

        if let Some(k) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= k[i & 3];
            }
        }
        Ok(Some((fin, opcode, payload)))
    }

    async fn read_raw_frame(&mut self) -> Result<(bool, u8, Vec<u8>), String> {
        self.ensure_bytes(2).await?;
        let b0 = self.read_buf[0];
        let b1 = self.read_buf[1];
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0f;
        let masked = (b1 & 0x80) != 0;
        let mut len = (b1 & 0x7f) as usize;
        let mut cursor = 2usize;

        if len == 126 {
            self.ensure_bytes(cursor + 2).await?;
            len = u16::from_be_bytes([self.read_buf[cursor], self.read_buf[cursor + 1]]) as usize;
            cursor += 2;
        } else if len == 127 {
            self.ensure_bytes(cursor + 8).await?;
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&self.read_buf[cursor..cursor + 8]);
            len = usize::try_from(u64::from_be_bytes(arr))
                .map_err(|_| "oversized CDP WebSocket frame")?;
            cursor += 8;
        }

        let mask_key = if masked {
            self.ensure_bytes(cursor + 4).await?;
            let k = [
                self.read_buf[cursor],
                self.read_buf[cursor + 1],
                self.read_buf[cursor + 2],
                self.read_buf[cursor + 3],
            ];
            cursor += 4;
            Some(k)
        } else {
            None
        };

        self.ensure_bytes(cursor + len).await?;
        let mut payload = self.read_buf[cursor..cursor + len].to_vec();
        self.read_buf.drain(..cursor + len);

        if let Some(k) = mask_key {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= k[i & 3];
            }
        }
        Ok((fin, opcode, payload))
    }

    async fn ensure_bytes(&mut self, needed: usize) -> Result<(), String> {
        while self.read_buf.len() < needed {
            let mut chunk = [0u8; 8192];
            let n = self
                .stream
                .read(&mut chunk)
                .await
                .map_err(|e| format!("CDP socket read error: {e}"))?;
            if n == 0 {
                return Err("CDP socket EOF while reading frame".into());
            }
            self.read_buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::scratch_dir;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn real_headless_chrome_executes_dom_interactions_persists_local_storage_across_reload_and_catches_errors()
     {
        if find_chrome_binary().is_none() {
            return;
        }
        let html = r#"<!doctype html>
<html>
<body>
  <div id="status">empty</div>
  <script>
    const saved = localStorage.getItem("todo");
    if (saved) { document.getElementById("status").textContent = "saved:" + saved; }
  </script>
</body>
</html>"#;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut req_buf = [0u8; 1024];
                let _ = s.read(&mut req_buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html.len(),
                    html
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let scratch = scratch_dir("cdp-test");
        let outcome = run_browser_dom_probe(&BrowserProbeRequest {
            url: &format!("http://127.0.0.1:{port}/"),
            wait_ms: 50,
            eval_js: Some("localStorage.setItem('todo', 'buy-milk'); 'stored'"),
            reload_after_eval: true,
            post_reload_js: Some("document.getElementById('status').textContent"),
            timeout: Duration::from_secs(15),
            scratch_dir: &scratch,
        })
        .unwrap();

        match outcome {
            BrowserOutcome::Executed {
                html,
                eval_result,
                post_reload_result,
                console_errors,
            } => {
                assert_eq!(eval_result.as_deref(), Some("stored"));
                assert_eq!(post_reload_result.as_deref(), Some("saved:buy-milk"));
                assert!(html.contains("saved:buy-milk"), "{html}");
                assert!(console_errors.is_empty(), "{console_errors:?}");
            }
            BrowserOutcome::Blocked { reason } => panic!("unexpected blocked: {reason}"),
        }
    }
}
