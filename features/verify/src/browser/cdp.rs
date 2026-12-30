//! Pure-Rust RFC 6455 WebSocket transport for Chrome DevTools Protocol (CDP)
//! over `127.0.0.1` loopback, with strict handshake/frame/message bounds,
//! deadline-enforced RPC & event draining, and zero-dependency Base64 decoding.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const MAX_HANDSHAKE_HEADER_BYTES: usize = 64 * 1024;
const MAX_CDP_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(15);

pub trait CdpEventSink {
    fn on_event(&mut self, method: &str, params: &Value);

    /// Optional immediate outbound CDP commands (such as `Fetch.continueRequest`
    /// or `Fetch.failRequest`) that must be flushed inline while waiting on an
    /// active RPC like `Page.navigate` so request interception never deadlocks.
    fn take_immediate_commands(&mut self) -> Vec<(&'static str, Value)> {
        Vec::new()
    }
}

pub struct NullEventSink;

impl CdpEventSink for NullEventSink {
    fn on_event(&mut self, _method: &str, _params: &Value) {}
}

pub struct CdpConn {
    stream: TcpStream,
    read_buf: Vec<u8>,
    pending_fragment: Vec<u8>,
    next_id: u64,
}

impl CdpConn {
    pub async fn connect_with_timeout(
        port: u16,
        path: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        Self::connect_host_with_timeout("127.0.0.1", port, path, timeout).await
    }

    pub async fn connect_host_with_timeout(
        host: &str,
        port: u16,
        path: &str,
        timeout: Duration,
    ) -> Result<Self, String> {
        let clean_host = host
            .trim()
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(host.trim());
        let host_hdr = if clean_host.contains(':') {
            format!("[{clean_host}]:{port}")
        } else {
            format!("{clean_host}:{port}")
        };
        tokio::time::timeout(
            timeout,
            Self::connect_inner(clean_host, port, &host_hdr, path),
        )
        .await
        .map_err(|_| {
            format!(
                "CDP WebSocket connect/handshake to {host_hdr}{path} timed out after {}ms",
                timeout.as_millis()
            )
        })?
    }

    async fn connect_inner(
        connect_host: &str,
        port: u16,
        host_hdr: &str,
        path: &str,
    ) -> Result<Self, String> {
        let mut stream = if connect_host.eq_ignore_ascii_case("localhost") {
            match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(s) => s,
                Err(_) => TcpStream::connect(("::1", port))
                    .await
                    .map_err(|e| format!("CDP WebSocket connect failed: {e}"))?,
            }
        } else {
            TcpStream::connect((connect_host, port))
                .await
                .map_err(|e| format!("CDP WebSocket connect failed: {e}"))?
        };
        let _ = stream.set_nodelay(true);

        // RFC 6455 §1.3 standard handshake key/accept vector over loopback.
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host_hdr}\r\n\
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
            if buf.len() > MAX_HANDSHAKE_HEADER_BYTES {
                return Err(format!(
                    "CDP handshake headers exceeded {MAX_HANDSHAKE_HEADER_BYTES} bytes"
                ));
            }
        };

        let headers = String::from_utf8_lossy(&buf[..header_end]);
        if !headers.starts_with("HTTP/1.1 101")
            || !headers
                .to_ascii_lowercase()
                .contains("s3pplmbitxaq9kygzzhzrbk+xoo=")
        {
            return Err(format!(
                "unexpected CDP WebSocket handshake reply: {}",
                headers.chars().take(256).collect::<String>()
            ));
        }
        let leftover = buf[header_end..].to_vec();

        Ok(Self {
            stream,
            read_buf: leftover,
            pending_fragment: Vec::new(),
            next_id: 1,
        })
    }

    pub async fn call<S: CdpEventSink>(
        &mut self,
        method: &str,
        params: Value,
        sink: &mut S,
    ) -> Result<Value, String> {
        self.call_with_timeout(method, params, DEFAULT_RPC_TIMEOUT, sink)
            .await
    }

    pub async fn call_with_timeout<S: CdpEventSink>(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        sink: &mut S,
    ) -> Result<Value, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;

        let rem_write = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem_write.is_zero() {
            return Err(format!(
                "CDP `{method}` timed out after {}ms",
                timeout.as_millis()
            ));
        }
        tokio::time::timeout(rem_write, self.write_text_frame(payload.as_bytes()))
            .await
            .map_err(|_| {
                format!(
                    "CDP `{method}` write timed out after {}ms",
                    timeout.as_millis()
                )
            })??;

        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "CDP `{method}` timed out after {}ms",
                    timeout.as_millis()
                ));
            }
            let Some(msg) = self.try_read_json_message(remaining).await? else {
                return Err(format!(
                    "CDP `{method}` timed out after {}ms",
                    timeout.as_millis()
                ));
            };
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = msg.get("error") {
                    return Err(format!("CDP `{method}` error: {err}"));
                }
                return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
            }
            dispatch_event(&msg, sink);
            self.flush_sink_commands(sink, remaining).await?;
        }
    }

    async fn flush_sink_commands<S: CdpEventSink>(
        &mut self,
        sink: &mut S,
        budget: Duration,
    ) -> Result<(), String> {
        let cmds = sink.take_immediate_commands();
        if cmds.is_empty() {
            return Ok(());
        }
        let step_timeout = budget.clamp(Duration::from_millis(250), Duration::from_secs(3));
        for (method, params) in cmds {
            self.send_fire_and_forget(method, params, step_timeout)
                .await?;
        }
        Ok(())
    }

    /// Sends a one-way CDP command without waiting for a response (used by
    /// request-interception handlers while inside an active event drain).
    pub async fn send_fire_and_forget(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(), String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        tokio::time::timeout(timeout, self.write_text_frame(payload.as_bytes()))
            .await
            .map_err(|_| format!("CDP `{method}` write timed out"))?
    }

    pub async fn evaluate_js_with_timeout<S: CdpEventSink>(
        &mut self,
        expression: &str,
        timeout: Duration,
        sink: &mut S,
    ) -> Result<Value, String> {
        let res = self
            .call_with_timeout(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
                timeout,
                sink,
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

        Ok(res.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }

    pub async fn evaluate_js<S: CdpEventSink>(
        &mut self,
        expression: &str,
        sink: &mut S,
    ) -> Result<Value, String> {
        self.evaluate_js_with_timeout(expression, DEFAULT_RPC_TIMEOUT, sink)
            .await
    }

    pub async fn evaluate_js_string_with_timeout<S: CdpEventSink>(
        &mut self,
        expression: &str,
        timeout: Duration,
        sink: &mut S,
    ) -> Result<String, String> {
        let val = self
            .evaluate_js_with_timeout(expression, timeout, sink)
            .await?;
        Ok(match val {
            Value::Null => String::new(),
            Value::String(s) => s,
            other => other.to_string(),
        })
    }

    /// Drains pending events until either `quiet_step` passes with no event OR
    /// `max_total` elapses (preventing infinite loops under noisy log streams).
    pub async fn drain_events_bounded<S: CdpEventSink>(
        &mut self,
        quiet_step: Duration,
        max_total: Duration,
        sink: &mut S,
    ) -> Result<(), String> {
        self.flush_sink_commands(sink, max_total).await?;
        let deadline = tokio::time::Instant::now() + max_total;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice = quiet_step.min(remaining);
            match self.try_read_json_message(slice).await? {
                Some(msg) => {
                    dispatch_event(&msg, sink);
                    self.flush_sink_commands(sink, remaining).await?;
                }
                None => break,
            }
        }
        Ok(())
    }

    /// Reads CDP events until `predicate(sink)` returns `true` or `timeout` expires.
    pub async fn wait_until<S, F>(
        &mut self,
        timeout: Duration,
        poll_slice: Duration,
        sink: &mut S,
        mut predicate: F,
    ) -> Result<bool, String>
    where
        S: CdpEventSink,
        F: FnMut(&S) -> bool,
    {
        self.flush_sink_commands(sink, timeout).await?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if predicate(sink) {
                return Ok(true);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            let wait = remaining.min(poll_slice);
            if let Some(msg) = self.try_read_json_message(wait).await? {
                dispatch_event(&msg, sink);
                self.flush_sink_commands(sink, remaining).await?;
            }
        }
    }

    /// Cancel-safe bounded read: timeout only interrupts waiting for new TCP bytes
    /// (which are appended directly to `self.read_buf` without draining partial frames)
    /// and multi-frame payloads persist in `self.pending_fragment` across timeouts.
    pub async fn try_read_json_message(&mut self, wait: Duration) -> Result<Option<Value>, String> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some((fin, opcode, payload)) = self.try_decode_frame()? {
                match opcode {
                    0x0..=0x2 => {
                        if self.pending_fragment.len().saturating_add(payload.len())
                            > MAX_CDP_MESSAGE_BYTES
                        {
                            self.pending_fragment.clear();
                            return Err(format!(
                                "CDP message exceeded {MAX_CDP_MESSAGE_BYTES} bytes limit"
                            ));
                        }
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
                Ok(Ok(0)) => return Err("CDP socket EOF while reading events".into()),
                Ok(Ok(n)) => {
                    if self.read_buf.len().saturating_add(n) > MAX_CDP_MESSAGE_BYTES + 64 * 1024 {
                        self.read_buf.clear();
                        return Err(format!(
                            "CDP read buffer exceeded {MAX_CDP_MESSAGE_BYTES} bytes limit"
                        ));
                    }
                    self.read_buf.extend_from_slice(&chunk[..n]);
                }
                Ok(Err(e)) => return Err(format!("CDP socket read error: {e}")),
                Err(_) => return Ok(None),
            }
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

        if len > MAX_CDP_MESSAGE_BYTES {
            return Err(format!(
                "CDP WebSocket frame length {len} exceeds {MAX_CDP_MESSAGE_BYTES} bytes limit"
            ));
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
}

fn dispatch_event<S: CdpEventSink>(msg: &Value, sink: &mut S) {
    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        let params = msg.get("params").unwrap_or(&Value::Null);
        sink.on_event(method, params);
    }
}

/// Zero-dependency RFC 4648 standard Base64 decoder (ignores ASCII whitespace).
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut quartet = [0u8; 4];
    let mut qlen = 0usize;
    let mut pad = 0usize;

    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            if qlen < 2 {
                return Err("invalid base64 padding".into());
            }
            quartet[qlen] = 0;
            qlen += 1;
            pad += 1;
        } else {
            if pad > 0 {
                return Err("unexpected data after base64 padding".into());
            }
            let v = match b {
                b'A'..=b'Z' => b - b'A',
                b'a'..=b'z' => b - b'a' + 26,
                b'0'..=b'9' => b - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return Err(format!("invalid base64 byte: 0x{b:02x}")),
            };
            quartet[qlen] = v;
            qlen += 1;
        }

        if qlen == 4 {
            let n = ((quartet[0] as u32) << 18)
                | ((quartet[1] as u32) << 12)
                | ((quartet[2] as u32) << 6)
                | (quartet[3] as u32);
            out.push(((n >> 16) & 0xff) as u8);
            if pad < 2 {
                out.push(((n >> 8) & 0xff) as u8);
            }
            if pad == 0 {
                out.push((n & 0xff) as u8);
            }
            qlen = 0;
            pad = 0;
        }
    }

    if qlen != 0 {
        return Err("truncated base64 payload".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::decode_base64;

    #[test]
    fn decode_base64_handles_standard_vectors_and_whitespace() {
        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("Zm9v\nYmFy").unwrap(), b"foobar");
        assert!(decode_base64("!!!").is_err());
        assert!(decode_base64("Zm9").is_err());
    }
}
