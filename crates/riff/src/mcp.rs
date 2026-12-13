//! Pure-Rust dual-revision stdio MCP (Model Context Protocol) JSON-RPC 2.0 server (`riff mcp`).
//!
//! Supports both stateful MCP (`2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25`
//! via `initialize`) and stateless MCP (`2026-07-28` via `server/discover` with
//! `"resultType": "complete"`). Speaks standard MCP stdio NDJSON (one compact JSON-RPC
//! 2.0 message per `\n`) AND auto-detects `Content-Length: <N>\r\n\r\n` framing.
//! Never writes stray output to `stdout`: all tool calls execute via in-process
//! capture APIs (`riff_web::cli::web::run_capture`, `riff_verify::cli::mcp_*`).

use std::io::{BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};

pub const HELP: &str = "\
Usage: riff mcp

Starts the riff Model Context Protocol (MCP) JSON-RPC 2.0 server over stdio.
Supports both legacy (`initialize`, 2024-11-05..2025-11-25) and stateless (`server/discover`, 2026-07-28) MCP handshakes.
Exposes seven tools to any MCP-compatible coding agent:
  - web_search       Multi-provider web search merged and ranked by riff
  - web_fetch        Verbatim segmented web page reader with SSRF protection
  - verify_run       Execute `.riff/verify.toml` services & probes and write evidence receipt
  - verify_status    Inspect workspace digest vs latest verification receipt
  - contract_check   Validate `.riff/contract.toml` boundaries, anti-weakening, and criteria
  - doctor           Inspect riff config, verification toolchains, and host conflict diagnostics
  - insights         Aggregate local verification & delivery-gate telemetry
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Framing {
    Ndjson,
    ContentLength,
}

#[derive(Clone, Copy, Debug, Default)]
struct SessionProtocol {
    stateless_2026: bool,
}

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return 0;
    }
    if let Some(extra) = args.first() {
        eprintln!("riff mcp: unexpected argument `{extra}`\n\n{HELP}");
        return 2;
    }

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    match serve_stream(&mut reader, &mut writer) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("riff mcp: {err}");
            1
        }
    }
}

pub fn serve_stream(reader: &mut dyn BufRead, writer: &mut dyn Write) -> std::io::Result<()> {
    let mut proto = SessionProtocol::default();
    while let Some((framing, payload)) = read_next_message(reader)? {
        let parsed: Value = match serde_json::from_str(&payload) {
            Ok(v) => v,
            Err(err) => {
                let resp = error_response(Value::Null, -32700, &format!("Parse error: {err}"));
                write_message(writer, framing, &resp)?;
                continue;
            }
        };

        if let Some(batch) = parsed.as_array() {
            let mut responses = Vec::new();
            for item in batch {
                if let Some(r) = handle_rpc_object(item, &mut proto) {
                    responses.push(r);
                }
            }
            if !responses.is_empty() {
                write_message(writer, framing, &Value::Array(responses))?;
            }
        } else if let Some(resp) = handle_rpc_object(&parsed, &mut proto) {
            write_message(writer, framing, &resp)?;
        }
    }
    Ok(())
}

fn read_next_message(reader: &mut dyn BufRead) -> std::io::Result<Option<(Framing, String)>> {
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Auto-detect Content-Length header framing vs standard MCP NDJSON.
        if trimmed
            .get(..15)
            .is_some_and(|p| p.eq_ignore_ascii_case("content-length:"))
        {
            let len_str = trimmed[15..].trim();
            let content_len: usize = len_str.parse().map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid Content-Length `{len_str}`: {e}"),
                )
            })?;
            // Drain remaining headers until blank line.
            loop {
                let mut hdr = String::new();
                let hn = reader.read_line(&mut hdr)?;
                if hn == 0 || hdr == "\r\n" || hdr == "\n" {
                    break;
                }
            }
            let mut buf = vec![0u8; content_len];
            reader.read_exact(&mut buf)?;
            let body = String::from_utf8(buf)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
            return Ok(Some((Framing::ContentLength, body)));
        }

        return Ok(Some((Framing::Ndjson, trimmed.to_string())));
    }
}

fn write_message(writer: &mut dyn Write, framing: Framing, message: &Value) -> std::io::Result<()> {
    let serialized = serde_json::to_string(message)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    match framing {
        Framing::Ndjson => {
            writer.write_all(serialized.as_bytes())?;
            writer.write_all(b"\n")?;
        }
        Framing::ContentLength => {
            write!(
                writer,
                "Content-Length: {}\r\n\r\n{}",
                serialized.len(),
                serialized
            )?;
        }
    }
    writer.flush()
}

fn handle_rpc_object(req: &Value, proto: &mut SessionProtocol) -> Option<Value> {
    let Some(obj) = req.as_object() else {
        return Some(error_response(
            Value::Null,
            -32600,
            "Invalid Request: expected JSON object",
        ));
    };

    let id = obj.get("id").cloned();
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return id
            .map(|id_val| error_response(id_val, -32600, "Invalid Request: missing `method`"));
    };

    // Notifications carry no `id` and MUST NOT receive a response per JSON-RPC 2.0.
    let id_val = id?;

    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    if params
        .get("_meta")
        .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
        .and_then(Value::as_str)
        == Some("2026-07-28")
    {
        proto.stateless_2026 = true;
    }

    match method {
        "server/discover" => {
            proto.stateless_2026 = true;
            Some(ok_response(
                id_val,
                json!({
                    "resultType": "complete",
                    "supportedVersions": [
                        "2026-07-28",
                        "2025-11-25",
                        "2025-06-18",
                        "2025-03-26",
                        "2024-11-05"
                    ],
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "ttlMs": 3_600_000u64,
                    "cacheScope": "public",
                    "_meta": {
                        "io.modelcontextprotocol/serverInfo": {
                            "name": "riff",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                }),
            ))
        }
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-03-26");
            let negotiated = match requested {
                "2026-07-28" | "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05" => {
                    requested
                }
                _ => "2025-03-26",
            };
            proto.stateless_2026 = negotiated == "2026-07-28";
            let mut result = json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "riff",
                    "version": env!("CARGO_PKG_VERSION")
                }
            });
            attach_result_type(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        "ping" => {
            let mut result = json!({});
            attach_result_type(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        "tools/list" => {
            let mut result = json!({
                "tools": tool_definitions()
            });
            attach_cacheable_2026_fields(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error_response(
                    id_val,
                    -32602,
                    "Invalid params: `tools/call` requires `name`",
                ));
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut result = dispatch_tool_call(name, &args);
            attach_result_type(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        "resources/list" => {
            let mut result = json!({ "resources": [] });
            attach_cacheable_2026_fields(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        "resources/templates/list" => {
            let mut result = json!({ "resourceTemplates": [] });
            attach_cacheable_2026_fields(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        "prompts/list" => {
            let mut result = json!({ "prompts": [] });
            attach_cacheable_2026_fields(&mut result, proto.stateless_2026);
            Some(ok_response(id_val, result))
        }
        _ => Some(error_response(
            id_val,
            -32601,
            &format!("Method not found: `{method}`"),
        )),
    }
}

fn attach_result_type(result: &mut Value, stateless_2026: bool) {
    if stateless_2026 && let Some(obj) = result.as_object_mut() {
        obj.insert("resultType".into(), Value::String("complete".into()));
    }
}

fn attach_cacheable_2026_fields(result: &mut Value, stateless_2026: bool) {
    if stateless_2026 && let Some(obj) = result.as_object_mut() {
        obj.insert("resultType".into(), Value::String("complete".into()));
        obj.insert("ttlMs".into(), Value::from(300_000u64));
        obj.insert("cacheScope".into(), Value::String("private".into()));
    }
}

fn dispatch_tool_call(name: &str, args: &Value) -> Value {
    match name {
        "web_search" => call_web_search(args),
        "web_fetch" => call_web_fetch(args),
        "verify_run" => {
            let cwd = arg_cwd(args);
            let probe = args.get("probe").and_then(Value::as_str);
            match riff_verify::cli::mcp_verify_run(&cwd, probe) {
                Ok(receipt_val) => {
                    let is_err = receipt_val
                        .get("verdict")
                        .and_then(Value::as_str)
                        .is_some_and(|v| v != "PASS");
                    let text = serde_json::from_value(receipt_val.clone())
                        .map(|r| riff_verify::cli::render_receipt_markdown(&r))
                        .unwrap_or_else(|_| receipt_val.to_string());
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": receipt_val,
                        "isError": is_err,
                    })
                }
                Err(err) => tool_error(&err),
            }
        }
        "verify_status" => {
            let cwd = arg_cwd(args);
            match riff_verify::cli::mcp_verify_status(&cwd) {
                Ok(val) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                    }],
                    "structuredContent": val,
                    "isError": false,
                }),
                Err(err) => tool_error(&err),
            }
        }
        "contract_check" => {
            let cwd = arg_cwd(args);
            match riff_verify::cli::mcp_contract_check(&cwd) {
                Ok(val) => {
                    let passed = val.get("passed").and_then(Value::as_bool).unwrap_or(true);
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                        }],
                        "structuredContent": val,
                        "isError": !passed,
                    })
                }
                Err(err) => tool_error(&err),
            }
        }
        "doctor" => {
            let report = crate::doctor::collect_report();
            match serde_json::to_value(&report) {
                Ok(val) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                    }],
                    "structuredContent": val,
                    "isError": !report.healthy,
                }),
                Err(err) => tool_error(&err.to_string()),
            }
        }
        "insights" => {
            let workspace_only = args
                .get("workspace_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cwd_buf = arg_cwd(args);
            let filter = workspace_only.then_some(cwd_buf.as_path());
            match riff_verify::cli::mcp_insights(filter) {
                Ok(val) => json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&val).unwrap_or_default()
                    }],
                    "structuredContent": val,
                    "isError": false,
                }),
                Err(err) => tool_error(&err),
            }
        }
        other => tool_error(&format!("unknown riff MCP tool `{other}`")),
    }
}

fn call_web_search(args: &Value) -> Value {
    let Some(query) = args.get("query").and_then(Value::as_str).map(str::trim) else {
        return tool_error("`web_search` requires a non-empty `query` string");
    };
    if query.is_empty() {
        return tool_error("`web_search` requires a non-empty `query` string");
    }
    let mut cli_args = vec![
        "search".to_string(),
        "--agent".to_string(),
        "mcp".to_string(),
    ];
    if let Some(arr) = args.get("allowed_domains").and_then(Value::as_array) {
        for d in arr.iter().filter_map(Value::as_str) {
            cli_args.push("--allow-domain".into());
            cli_args.push(d.to_string());
        }
    }
    if let Some(arr) = args.get("blocked_domains").and_then(Value::as_array) {
        for d in arr.iter().filter_map(Value::as_str) {
            cli_args.push("--block-domain".into());
            cli_args.push(d.to_string());
        }
    }
    if let Some(n) = args.get("max_results").and_then(Value::as_u64) {
        cli_args.push("--limit".into());
        cli_args.push(n.to_string());
    }
    cli_args.push("--".into());
    cli_args.push(query.to_string());

    match riff_web::cli::web::run_capture(&cli_args) {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        }),
        Err((_code, msg)) => tool_error(&format!("riff web search: {msg}")),
    }
}

fn call_web_fetch(args: &Value) -> Value {
    let Some(url) = args.get("url").and_then(Value::as_str).map(str::trim) else {
        return tool_error("`web_fetch` requires a `url` string");
    };
    if url.is_empty() {
        return tool_error("`web_fetch` requires a non-empty `url` string");
    }
    let mut cli_args = vec![
        "fetch".to_string(),
        "--agent".to_string(),
        "mcp".to_string(),
    ];
    if let Some(r) = args.get("range").and_then(Value::as_str)
        && !r.trim().is_empty()
    {
        cli_args.push("--range".into());
        cli_args.push(r.to_string());
    }
    if let Some(q) = args.get("query").and_then(Value::as_str)
        && !q.trim().is_empty()
    {
        cli_args.push("--query".into());
        cli_args.push(q.to_string());
    }
    cli_args.push("--".into());
    cli_args.push(url.to_string());

    match riff_web::cli::web::run_capture(&cli_args) {
        Ok(text) => json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        }),
        Err((_code, msg)) => tool_error(&format!("riff web fetch: {msg}")),
    }
}

fn arg_cwd(args: &Value) -> PathBuf {
    args.get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn tool_error(msg: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true,
    })
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn error_response(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "web_search",
            "description": "Search the web across all enabled riff providers and merge/rerank results. Results are leads; fetch a page before citing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query" },
                    "allowed_domains": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Restrict results to these domains"
                    },
                    "blocked_domains": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Exclude results from these domains"
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 20,
                        "description": "Maximum results (default 8)"
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "web_fetch",
            "description": "Read a web page verbatim one segment at a time with DNS-pinned SSRF protection.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "Target HTTP/HTTPS URL" },
                    "query": { "type": "string", "description": "Optional topic or question" },
                    "range": { "type": "string", "description": "Optional continuation range (chars:START-END or #heading)" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "verify_run",
            "description": "Run deterministic end-to-end verification (`.riff/verify.toml` services, HTTP/SQLite/file/browser/TLA+ probes, and contract check) and record a diff-bound evidence receipt.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Workspace directory (defaults to server cwd)" },
                    "probe": { "type": "string", "description": "Optional single probe ID for inner-loop debugging" }
                }
            }
        },
        {
            "name": "verify_status",
            "description": "Check current workspace digest against the latest verification receipt and trust status.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Workspace directory (defaults to server cwd)" }
                }
            }
        },
        {
            "name": "contract_check",
            "description": "Verify `.riff/contract.toml` file-scope boundaries, anti-test-weakening rules, and criteria probe coverage.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Workspace directory (defaults to server cwd)" }
                }
            }
        },
        {
            "name": "doctor",
            "description": "Inspect riff configuration, verification toolchains, global prompt shadowing, and duplicate-skill conflict diagnostics (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "insights",
            "description": "Aggregate privacy-safe local verification & delivery-gate telemetry into failure patterns and recommendations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace_only": { "type": "boolean", "description": "Limit insights to the target workspace (default false)" },
                    "cwd": { "type": "string", "description": "Workspace directory (used when workspace_only is true)" }
                }
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use riff_core::test_env::{TEST_ENV_LOCK, TempHome, scratch_dir};
    use riff_verify::trust::trust_verify_toml;
    use std::io::Cursor;

    #[test]
    fn mcp_server_handles_ndjson_and_content_length_and_executes_verify_tools() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("mcp-test");
        let ws = scratch_dir("mcp-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = "version = 1\n[[probes]]\nid = \"echo\"\nkind = \"command\"\ncmd = \"printf ok\"\nstdout_contains = [\"ok\"]\n";
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        // 1. Test NDJSON stream: initialize -> notifications/initialized -> tools/list -> tools/call(verify_run)
        let ndjson_in = format!(
            "{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"verify_run","arguments":{"cwd": ws}}}),
        );
        let mut reader = Cursor::new(ndjson_in.into_bytes());
        let mut out = Vec::new();
        serve_stream(&mut reader, &mut out).unwrap();
        let out_str = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Notification produces no response -> exactly 3 responses!
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "riff");
        assert!(lines[0]["result"].get("resultType").is_none());
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 7);
        assert_eq!(lines[2]["result"]["isError"], false);
        assert_eq!(lines[2]["result"]["structuredContent"]["verdict"], "PASS");

        // 2. Test MCP 2026-07-28 stateless handshake (`server/discover` + `resultType: "complete"`).
        let stateless_in = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":10,"method":"server/discover","params":{}}),
            json!({"jsonrpc":"2.0","id":11,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"insights","arguments":{}}}),
        );
        let mut s_reader = Cursor::new(stateless_in.into_bytes());
        let mut s_out = Vec::new();
        serve_stream(&mut s_reader, &mut s_out).unwrap();
        let s_lines: Vec<Value> = String::from_utf8(s_out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(s_lines.len(), 3);
        assert_eq!(s_lines[0]["result"]["resultType"], "complete");
        assert_eq!(s_lines[0]["result"]["ttlMs"], 3_600_000);
        assert_eq!(s_lines[0]["result"]["cacheScope"], "public");
        assert!(
            s_lines[0]["result"]["supportedVersions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "2026-07-28")
        );
        assert_eq!(s_lines[1]["result"]["resultType"], "complete");
        assert_eq!(s_lines[1]["result"]["ttlMs"], 300_000);
        assert_eq!(s_lines[1]["result"]["cacheScope"], "private");
        assert_eq!(s_lines[2]["result"]["resultType"], "complete");
        assert_eq!(s_lines[2]["result"]["isError"], false);

        // 3. Test MCP 2025-11-25 negotiation preserves 2025-11-25.
        let init25 = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":20,"method":"initialize","params":{"protocolVersion":"2025-11-25"}})
        );
        let mut i_reader = Cursor::new(init25.into_bytes());
        let mut i_out = Vec::new();
        serve_stream(&mut i_reader, &mut i_out).unwrap();
        let i_val: Value = serde_json::from_str(String::from_utf8(i_out).unwrap().trim()).unwrap();
        assert_eq!(i_val["result"]["protocolVersion"], "2025-11-25");

        // 4. Test Content-Length framing on verify_status!
        let body = json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": { "name": "verify_status", "arguments": { "cwd": ws } }
        })
        .to_string();
        let framed = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
        let mut cl_reader = Cursor::new(framed.into_bytes());
        let mut cl_out = Vec::new();
        serve_stream(&mut cl_reader, &mut cl_out).unwrap();
        let cl_str = String::from_utf8(cl_out).unwrap();
        assert!(cl_str.starts_with("Content-Length: "));
        let (_, json_part) = cl_str.split_once("\r\n\r\n").unwrap();
        let parsed: Value = serde_json::from_str(json_part).unwrap();
        assert_eq!(parsed["id"], 99);
        assert_eq!(parsed["result"]["structuredContent"]["receiptFresh"], true);
    }
}
