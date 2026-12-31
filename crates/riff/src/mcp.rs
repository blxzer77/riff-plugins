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
Exposes nine tools to any MCP-compatible coding agent:
  - web_search       Multi-provider web search merged and ranked by riff
  - web_fetch        Verbatim segmented web page reader with SSRF protection
  - verify_run       Execute `.riff/verify.toml` services & probes and write evidence receipt
  - verify_status    Inspect workspace digest vs latest verification receipt
  - verify_review    Run deterministic high-risk diff checklist & optional external reviewer
  - contract_check   Validate `.riff/contract.toml` boundaries, anti-weakening, and criteria
  - contract_task    Manage ephemeral `.riff/task-contract.toml` (`lock`, `clear`, `status`)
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
            let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
            let target_url = match args.get("target_url") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => Some(s),
                    None => return tool_error("`target_url` must be a string URL"),
                },
            };
            let browser_mode = match args.get("browser_mode") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let Some(raw) = v.as_str() else {
                        return tool_error(
                            "`browser_mode` must be `\"auto\"`, `\"headed\"`, or `\"headless\"`",
                        );
                    };
                    match riff_core::settings::BrowserMode::parse_str(raw) {
                        Ok(m) => Some(m),
                        Err(e) => return tool_error(&e),
                    }
                }
            };
            match riff_verify::cli::mcp_verify_run_with_target_url(
                &cwd,
                probe,
                full,
                browser_mode,
                target_url,
            ) {
                Ok(receipt_val) => {
                    let is_err = receipt_val
                        .get("verdict")
                        .and_then(Value::as_str)
                        .is_some_and(|v| v != "PASS");
                    let root = riff_core::workspace::resolve_workspace_root(&cwd);
                    let text = serde_json::from_value::<riff_verify::evidence::EvidenceReceipt>(
                        receipt_val.clone(),
                    )
                    .map(|r| riff_verify::feedback::render_cli_summary(&r, Some(&root)))
                    .unwrap_or_else(|_| summarize_verify_run_pass(&receipt_val));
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
            let verbose = args
                .get("verbose")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match riff_verify::cli::mcp_verify_status(&cwd) {
                Ok(val) => {
                    let text = summarize_verify_status(&val, verbose);
                    let structured = if verbose {
                        val
                    } else {
                        compact_verify_status(&val)
                    };
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": structured,
                        "isError": false,
                    })
                }
                Err(err) => tool_error(&err),
            }
        }
        "verify_review" => {
            let cwd = arg_cwd(args);
            let findings_json = match args.get("findings_json") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_str() {
                    Some(s) => Some(s),
                    None => return tool_error("`findings_json` must be a file path string"),
                },
            };
            if findings_json.is_some_and(|s| s.trim() == "-") {
                return tool_error(
                    "findings_json must be a file path; stdin is reserved for MCP transport",
                );
            }
            match riff_verify::cli::mcp_verify_review(&cwd, findings_json) {
                Ok(val) => {
                    let is_err = val
                        .get("verdict")
                        .and_then(Value::as_str)
                        .is_some_and(|v| v == "FAIL");
                    let text = summarize_verify_review(&val);
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": val,
                        "isError": is_err,
                    })
                }
                Err(err) => tool_error(&err),
            }
        }
        "contract_check" => {
            let cwd = arg_cwd(args);
            match riff_verify::cli::mcp_contract_check(&cwd) {
                Ok(val) => {
                    let passed = val.get("passed").and_then(Value::as_bool).unwrap_or(true);
                    let text = summarize_contract_check(&val);
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": val,
                        "isError": !passed,
                    })
                }
                Err(err) => tool_error(&err),
            }
        }
        "contract_task" => {
            let cwd = arg_cwd(args);
            let Some(action) = args.get("action").and_then(Value::as_str) else {
                return tool_error(
                    "`contract_task` requires `action` (`\"lock\"`, `\"clear\"`, or `\"status\"`)",
                );
            };
            match riff_verify::cli::mcp_contract_task(&cwd, action) {
                Ok(val) => {
                    let text = summarize_contract_task(&val);
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": val,
                        "isError": false,
                    })
                }
                Err(err) => tool_error(&err),
            }
        }
        "doctor" => {
            let report = crate::doctor::collect_report();
            let text = summarize_doctor(&report);
            match serde_json::to_value(&report) {
                Ok(val) => json!({
                    "content": [{ "type": "text", "text": text }],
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
            let days = match args.get("days") {
                None | Some(Value::Null) => None,
                Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
                    Some(n) if n >= 1 => Some(n),
                    _ => return tool_error("`days` must be a positive integer (>= 1)"),
                },
            };
            let cwd_buf = arg_cwd(args);
            let filter = workspace_only.then_some(cwd_buf.as_path());
            match riff_verify::cli::mcp_insights(filter, days) {
                Ok(val) => {
                    let text = summarize_insights(&val);
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": val,
                        "isError": false,
                    })
                }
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
    if let Some(v) = args.get("freshness")
        && !v.is_null()
    {
        let Some(f) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return tool_error(
                "`freshness` must be `\"day\"`, `\"week\"`, `\"month\"`, or `\"year\"`",
            );
        };
        cli_args.push("--freshness".into());
        cli_args.push(f.to_string());
    }
    if let Some(s) = args.get("session").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        cli_args.push("--session".into());
        cli_args.push(s.trim().to_string());
    }
    cli_args.push("--".into());
    cli_args.push(query.to_string());

    match riff_web::cli::web::run_capture_with_structured(&cli_args) {
        Ok((text, Some(structured))) => json!({
            "content": [{ "type": "text", "text": text }],
            "structuredContent": structured,
            "isError": false,
        }),
        Ok((text, None)) => json!({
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
    if let Some(s) = args.get("session").and_then(Value::as_str)
        && !s.trim().is_empty()
    {
        cli_args.push("--session".into());
        cli_args.push(s.trim().to_string());
    }
    cli_args.push("--".into());
    cli_args.push(url.to_string());

    match riff_web::cli::web::run_capture_with_structured(&cli_args) {
        Ok((text, Some(structured))) => json!({
            "content": [{ "type": "text", "text": text }],
            "structuredContent": structured,
            "isError": false,
        }),
        Ok((text, None)) => json!({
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

#[derive(Default)]
struct ProbeCounts {
    passed: usize,
    failed: usize,
    skipped: usize,
    failed_ids: Vec<String>,
}

fn count_probes(receipt: Option<&Value>) -> ProbeCounts {
    let mut counts = ProbeCounts::default();
    let Some(probes) = receipt
        .and_then(|r| r.get("probes"))
        .and_then(Value::as_array)
    else {
        return counts;
    };
    for p in probes {
        let skipped = p.get("skipped").and_then(Value::as_bool).unwrap_or(false);
        let blocked = p.get("blocked").and_then(Value::as_bool).unwrap_or(false);
        let passed = p.get("passed").and_then(Value::as_bool).unwrap_or(false);
        if skipped {
            counts.skipped += 1;
        } else if passed && !blocked {
            counts.passed += 1;
        } else {
            counts.failed += 1;
            if counts.failed_ids.len() < 10
                && let Some(id) = p.get("id").and_then(Value::as_str)
            {
                counts.failed_ids.push(id.to_string());
            }
        }
    }
    counts
}

fn short_digest(digest: &str) -> &str {
    let hex = digest
        .strip_prefix("ws-sha256:")
        .or_else(|| digest.strip_prefix("sha256:"))
        .unwrap_or(digest);
    let end = hex
        .char_indices()
        .nth(12)
        .map(|(i, _)| i)
        .unwrap_or(hex.len());
    &hex[..end]
}

fn compact_verify_status(val: &Value) -> Value {
    let latest = val.get("latestReceipt").filter(|v| !v.is_null());
    let counts = count_probes(latest);
    let changed_path_count = val
        .get("changedPaths")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);

    let mut out = serde_json::Map::new();
    for key in [
        "workspaceRoot",
        "workspaceDigest",
        "harnessPresent",
        "harnessTrusted",
        "harnessTrustError",
        "contractPresent",
        "receiptFresh",
        "receiptError",
    ] {
        if let Some(v) = val.get(key)
            && !v.is_null()
        {
            out.insert(key.into(), v.clone());
        }
    }
    out.insert("changedPathCount".into(), json!(changed_path_count));
    if let Some(rec) = latest {
        if let Some(verdict) = rec.get("verdict") {
            out.insert("verdict".into(), verdict.clone());
        }
        if let Some(run_id) = rec.get("runId") {
            out.insert("runId".into(), run_id.clone());
        }
        if let Some(duration_ms) = rec.get("durationMs") {
            out.insert("durationMs".into(), duration_ms.clone());
        }
        if rec.get("incremental").and_then(Value::as_bool) == Some(true) {
            out.insert("incremental".into(), json!(true));
        }
    } else {
        out.insert("verdict".into(), Value::Null);
    }
    out.insert("passedProbes".into(), json!(counts.passed));
    out.insert("failedProbes".into(), json!(counts.failed));
    out.insert("skippedProbes".into(), json!(counts.skipped));
    out.insert("failedProbeIds".into(), json!(counts.failed_ids));
    Value::Object(out)
}

fn summarize_verify_status(val: &Value, verbose: bool) -> String {
    let digest = val
        .get("workspaceDigest")
        .and_then(Value::as_str)
        .map(short_digest)
        .unwrap_or("unknown");
    let harness_present = val
        .get("harnessPresent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let harness_trusted = val
        .get("harnessTrusted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let contract_present = val
        .get("contractPresent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let fresh = val
        .get("receiptFresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let changed = val
        .get("changedPaths")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let latest = val.get("latestReceipt").filter(|v| !v.is_null());
    let harness_state = if !harness_present {
        "no harness"
    } else if harness_trusted {
        "harness trusted"
    } else {
        "harness UNTRUSTED"
    };

    let summary = if let Some(rec) = latest {
        let verdict = rec
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN");
        let dur = rec.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
        let incremental = rec
            .get("incremental")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let counts = count_probes(Some(rec));
        let mut s = format!(
            "verify_status: {verdict} ({}{}, {} passed, {} failed, {} skipped, {dur}ms, digest {digest}, {changed} changed, {harness_state}{}).",
            if fresh { "fresh" } else { "stale" },
            if incremental { ", incremental" } else { "" },
            counts.passed,
            counts.failed,
            counts.skipped,
            if contract_present { ", contract" } else { "" }
        );
        if !counts.failed_ids.is_empty() {
            s.push_str(&format!(" Failed: {}.", counts.failed_ids.join(", ")));
        }
        if !verbose {
            s.push_str(" Use verbose:true for full probes.");
        }
        s
    } else if let Some(err) = val.get("receiptError").and_then(Value::as_str) {
        format!(
            "verify_status: receipt error ({err}); digest {digest}, {changed} changed, {harness_state}."
        )
    } else {
        format!(
            "verify_status: no receipt (digest {digest}, {changed} changed, {harness_state}{}).",
            if contract_present { ", contract" } else { "" }
        )
    };
    truncate_chars(&summary, 400)
}

fn summarize_verify_run_pass(receipt_val: &Value) -> String {
    let verdict = receipt_val
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("PASS");
    let dur = receipt_val
        .get("durationMs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let digest = receipt_val
        .get("workspaceDigest")
        .and_then(Value::as_str)
        .map(short_digest)
        .unwrap_or("unknown");
    let risk = receipt_val
        .get("riskTier")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let counts = count_probes(Some(receipt_val));
    truncate_chars(
        &format!(
            "verify_run: {verdict} ({} passed, {} skipped, {} failed, {dur}ms, digest {digest}, risk {risk}).",
            counts.passed, counts.skipped, counts.failed
        ),
        400,
    )
}

fn summarize_contract_check(val: &Value) -> String {
    let present = val.get("present").and_then(Value::as_bool).unwrap_or(false);
    if !present {
        return "contract_check: none (.riff/contract.toml not present).".into();
    }
    let passed = val.get("passed").and_then(Value::as_bool).unwrap_or(false);
    let locked = val.get("lockedSha256").is_some_and(|v| !v.is_null());
    let warnings = val
        .get("warnings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if passed {
        return if warnings > 0 {
            format!(
                "contract_check: PASS (locked={}, 0 violations, {warnings} warning(s)).",
                if locked { "yes" } else { "no" }
            )
        } else {
            format!(
                "contract_check: PASS (locked={}, 0 violations).",
                if locked { "yes" } else { "no" }
            )
        };
    }
    let violations: Vec<&str> = val
        .get("violations")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let unmet_criteria: Vec<&str> = val
        .get("unmetCriteria")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let weakening = val
        .get("weakeningFindings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut parts = vec![format!("{} violation(s)", violations.len())];
    if !unmet_criteria.is_empty() {
        parts.push(format!("{} unmet criteria", unmet_criteria.len()));
    }
    parts.push(format!("{weakening} weakening"));
    let counts = parts.join(", ");
    let sample = violations
        .iter()
        .chain(unmet_criteria.iter())
        .take(2)
        .copied()
        .collect::<Vec<_>>()
        .join("; ");
    let summary = if sample.is_empty() {
        format!("contract_check: FAIL ({counts}).")
    } else {
        format!("contract_check: FAIL ({counts}): {sample}")
    };
    truncate_chars(&summary, 400)
}

fn summarize_verify_review(val: &Value) -> String {
    let verdict = val
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    let risk = val
        .get("riskTier")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let det = val
        .get("deterministicFindings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let ext = val
        .get("externalFindings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let ledger = val
        .get("findings")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let dur = val.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
    let mut s =
        format!("verify_review: {verdict} (risk={risk}, {det} det / {ext} ext findings, {dur}ms).");
    if ledger > 0 {
        s.push_str(&format!(" Ledger: {ledger} item(s)."));
    }
    if let Some(ext_sum) = val.get("externalSummary").and_then(Value::as_str) {
        s.push_str(&format!(" External: {ext_sum}"));
    }
    truncate_chars(&s, 400)
}

fn summarize_contract_task(val: &Value) -> String {
    let action = val
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("status");
    let summary = match action {
        "lock" => {
            let sha = val
                .get("sha256")
                .and_then(Value::as_str)
                .map(short_digest)
                .unwrap_or("unknown");
            let count = val
                .get("criteriaCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            format!(
                "contract_task lock: locked .riff/task-contract.toml (sha256={sha}, {count} criteria)."
            )
        }
        "clear" => {
            let removed = val.get("removed").and_then(Value::as_bool).unwrap_or(false);
            if removed {
                "contract_task clear: removed .riff/task-contract.toml and cleared lock.".into()
            } else {
                "contract_task clear: no .riff/task-contract.toml present; lock cleared.".into()
            }
        }
        _ => {
            let present = val.get("present").and_then(Value::as_bool).unwrap_or(false);
            let locked = val.get("locked").and_then(Value::as_bool).unwrap_or(false);
            if let Some(err) = val.get("lockError").and_then(Value::as_str) {
                format!("contract_task status: lock error ({err}).")
            } else if !present {
                "contract_task status: absent (no .riff/task-contract.toml).".into()
            } else {
                let count = val
                    .get("criteriaCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                format!(
                    "contract_task status: present (locked={}, {count} criteria).",
                    if locked { "yes" } else { "no" }
                )
            }
        }
    };
    truncate_chars(&summary, 400)
}

fn summarize_doctor(report: &crate::doctor::DoctorReport) -> String {
    let total = report.checks.len();
    let ok_count = report.checks.iter().filter(|c| c.ok).count();
    let status = if report.healthy {
        "healthy"
    } else {
        "UNHEALTHY"
    };
    let req_fails: Vec<String> = report
        .checks
        .iter()
        .filter(|c| !c.ok && c.required)
        .map(|c| format!("{}: {}", c.name, truncate_chars(&c.detail, 80)))
        .collect();
    let opt_notes: Vec<String> = report
        .checks
        .iter()
        .filter(|c| !c.ok && !c.required)
        .take(3)
        .map(|c| format!("{}: {}", c.name, truncate_chars(&c.detail, 140)))
        .collect();

    let mut s = format!(
        "riff doctor {} ({}): {status} ({ok_count}/{total} checks ok).",
        report.version, report.riff_home
    );
    if !req_fails.is_empty() {
        s.push_str(&format!(" Required failures: {}", req_fails.join("; ")));
        if !s.ends_with('.') {
            s.push('.');
        }
    }
    if !opt_notes.is_empty() {
        s.push_str(&format!(" Optional: {}", opt_notes.join("; ")));
        if !s.ends_with('.') {
            s.push('.');
        }
    }
    truncate_chars(&s, 400)
}

fn summarize_insights(val: &Value) -> String {
    let total = val.get("totalEvents").and_then(Value::as_u64).unwrap_or(0);
    let days_filter = val.get("daysFilter").and_then(Value::as_u64);
    if total == 0 {
        return match days_filter {
            Some(d) => format!("riff insights: 0 events in last {d}d (run `riff verify`)."),
            None => "riff insights: 0 events recorded yet (run `riff verify`).".into(),
        };
    }
    let runs = val.get("verifyRuns").and_then(Value::as_u64).unwrap_or(0);
    let passed = val.get("verifyPassed").and_then(Value::as_u64).unwrap_or(0);
    let failed = val.get("verifyFailed").and_then(Value::as_u64).unwrap_or(0);
    let blocked = val
        .get("verifyBlocked")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let avg_ms = val
        .get("avgVerifyDurationMs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let gate_checks = val.get("gateChecks").and_then(Value::as_u64).unwrap_or(0);
    let gate_allow = val.get("gateAllowed").and_then(Value::as_u64).unwrap_or(0);
    let gate_block = val.get("gateBlocked").and_then(Value::as_u64).unwrap_or(0);
    let cb = val
        .get("gateCircuitBreaks")
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let scope = match days_filter {
        Some(d) => format!("last {d}d, {total} events"),
        None => format!("{total} events"),
    };
    let mut s = format!(
        "riff insights ({scope}): {runs} verify ({passed} PASS, {failed} FAIL, {blocked} BLOCKED, avg {avg_ms}ms); {gate_checks} gate ({gate_allow} ALLOW, {gate_block} BLOCK, {cb} circuit-breaks)."
    );
    if let Some(th) = val.get("turnHealth")
        && let Some(turns) = th.get("trackedTurns").and_then(Value::as_u64)
        && turns > 0
    {
        let rework = th
            .get("highReworkTurns")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let avg_sk = th
            .get("avgSkillsPerTurn")
            .and_then(Value::as_f64)
            .map(|v| format!(", avg {v:.1} skills/turn"))
            .unwrap_or_default();
        s.push_str(&format!(" Turns: {turns} (rework {rework}{avg_sk})."));
    }
    if let Some(projects) = val.get("byProject").and_then(Value::as_array)
        && !projects.is_empty()
    {
        let items: Vec<String> = projects
            .iter()
            .take(3)
            .filter_map(|p| {
                Some(format!(
                    "{}({})",
                    p.get("project")?.as_str()?,
                    p.get("totalEvents")?.as_u64()?
                ))
            })
            .collect();
        if !items.is_empty() {
            let more = if projects.len() > 3 {
                format!(" +{}", projects.len() - 3)
            } else {
                String::new()
            };
            s.push_str(&format!(" Projects: {}{more}.", items.join(", ")));
        }
    }
    if let Some(rev) = val.get("review")
        && let Some(rev_runs) = rev.get("reviewRuns").and_then(Value::as_u64)
        && rev_runs > 0
    {
        if let Some(res) = rev.get("resolutionRate").and_then(Value::as_f64) {
            s.push_str(&format!(
                " Reviews: {rev_runs} (resolution {:.0}%).",
                res * 100.0
            ));
        } else if let Some(pr) = rev.get("passRate").and_then(Value::as_f64) {
            s.push_str(&format!(" Reviews: {rev_runs} (pass {:.0}%).", pr * 100.0));
        }
    }
    if let Some(top_probes) = val.get("topFailedProbes").and_then(Value::as_array)
        && !top_probes.is_empty()
    {
        let items: Vec<String> = top_probes
            .iter()
            .take(2)
            .filter_map(|p| {
                let arr = p.as_array()?;
                Some(format!(
                    "{}({})",
                    arr.first()?.as_str()?,
                    arr.get(1)?.as_u64()?
                ))
            })
            .collect();
        if !items.is_empty() {
            s.push_str(&format!(" Top failing probes: {}.", items.join(", ")));
        }
    }
    truncate_chars(&s, 400)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = s.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "web_search",
            "description": "Search web providers; fetch before citing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "allowed_domains": { "type": "array", "items": { "type": "string" } },
                    "blocked_domains": { "type": "array", "items": { "type": "string" } },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 20, "default": 8 },
                    "freshness": { "type": "string", "enum": ["day", "week", "month", "year"] },
                    "session": { "type": "string" }
                },
                "required": ["query"]
            }
        },
        {
            "name": "web_fetch",
            "description": "Fetch web page verbatim in segments.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "query": { "type": "string" },
                    "range": { "type": "string", "description": "chars:START-END or #heading" },
                    "session": { "type": "string" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "verify_run",
            "description": "Run .riff/verify.toml probes; write receipt.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "probe": { "type": "string", "description": "Single probe ID" },
                    "full": { "type": "boolean", "default": false },
                    "target_url": { "type": "string", "description": "Running app URL (RIFF_TARGET_URL)" },
                    "browser_mode": { "type": "string", "enum": ["auto", "headed", "headless"] }
                }
            }
        },
        {
            "name": "verify_status",
            "description": "Check workspace digest vs latest receipt and trust.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "verbose": { "type": "boolean", "default": false, "description": "Include full receipt" }
                }
            }
        },
        {
            "name": "verify_review",
            "description": "Run diff hazard review and external reviewer.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "findings_json": { "type": "string", "description": "Findings ledger JSON path" }
                }
            }
        },
        {
            "name": "contract_check",
            "description": "Check .riff/contract.toml scope and criteria.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" }
                }
            }
        },
        {
            "name": "contract_task",
            "description": "Manage .riff/task-contract.toml (lock/clear/status).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["lock", "clear", "status"] },
                    "cwd": { "type": "string" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "doctor",
            "description": "Inspect riff config, toolchains, and hosts.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "insights",
            "description": "Aggregate local verify and gate telemetry.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace_only": { "type": "boolean", "default": false },
                    "cwd": { "type": "string" },
                    "days": { "type": "integer", "minimum": 1 }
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
        assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 9);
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
        assert_eq!(parsed["result"]["structuredContent"]["passedProbes"], 1);
        assert_eq!(parsed["result"]["structuredContent"]["failedProbes"], 0);
        assert_eq!(parsed["result"]["structuredContent"]["skippedProbes"], 0);
        assert_eq!(parsed["result"]["structuredContent"]["verdict"], "PASS");
        assert!(
            parsed["result"]["structuredContent"]
                .get("latestReceipt")
                .is_none(),
            "compact verify_status must omit latestReceipt by default"
        );
    }

    #[test]
    fn mcp_tool_definitions_stay_compact_and_preserve_all_parameters() {
        let tools = tool_definitions();
        let compact_json = serde_json::to_string(&tools).unwrap();
        assert!(
            compact_json.len() <= 2_450,
            "tools/list definitions exceeded 2,450B budget: {}B",
            compact_json.len()
        );
        let arr = tools.as_array().unwrap();
        assert_eq!(
            arr.len(),
            9,
            "slim MCP surface must expose strictly 9 tools"
        );
        let by_name: std::collections::BTreeMap<&str, &Value> = arr
            .iter()
            .map(|t| (t["name"].as_str().unwrap(), t))
            .collect();
        for (tool, expected_props) in [
            (
                "web_search",
                &[
                    "query",
                    "allowed_domains",
                    "blocked_domains",
                    "max_results",
                    "freshness",
                    "session",
                ][..],
            ),
            ("web_fetch", &["url", "query", "range", "session"][..]),
            (
                "verify_run",
                &["cwd", "probe", "full", "target_url", "browser_mode"][..],
            ),
            ("verify_status", &["cwd", "verbose"][..]),
            ("verify_review", &["cwd", "findings_json"][..]),
            ("contract_check", &["cwd"][..]),
            ("contract_task", &["action", "cwd"][..]),
            ("doctor", &[][..]),
            ("insights", &["workspace_only", "cwd", "days"][..]),
        ] {
            let props = by_name[tool]["inputSchema"]["properties"]
                .as_object()
                .unwrap();
            for p in expected_props {
                assert!(props.contains_key(*p), "{tool} missing parameter `{p}`");
            }
        }
        assert_eq!(
            by_name["contract_task"]["inputSchema"]["required"],
            json!(["action"])
        );
        assert_eq!(
            by_name["contract_task"]["inputSchema"]["properties"]["action"]["enum"],
            json!(["lock", "clear", "status"])
        );
    }

    #[test]
    fn mcp_responses_use_concise_text_summary_and_verify_status_verbose_toggle() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("mcp-compact-test");
        let ws = scratch_dir("mcp-compact-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let mut manifest = String::from("version = 1\n");
        for i in 1..=6 {
            manifest.push_str(&format!(
                "[[probes]]\nid = \"p{i}\"\nkind = \"command\"\ncmd = \"printf ok-{i}\"\nstdout_contains = [\"ok-{i}\"]\n"
            ));
        }
        std::fs::write(ws.join(".riff/verify.toml"), &manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        let reqs = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_run","arguments":{"cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verify_status","arguments":{"cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"verify_status","arguments":{"cwd": ws,"verbose":true}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"contract_check","arguments":{"cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"doctor","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"insights","arguments":{}}}),
        );
        let mut reader = Cursor::new(reqs.into_bytes());
        let mut out = Vec::new();
        serve_stream(&mut reader, &mut out).unwrap();
        let resps: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(resps.len(), 6);

        for (idx, resp) in resps.iter().enumerate() {
            let text = resp["result"]["content"][0]["text"].as_str().unwrap();
            assert!(
                text.chars().count() <= 400,
                "response #{idx} text exceeded 400 chars ({}): {text}",
                text.chars().count()
            );
            assert!(
                !text.trim_start().starts_with('{'),
                "response #{idx} must not dump raw JSON into content[0].text: {text}"
            );
            assert!(
                resp["result"]["structuredContent"].is_object(),
                "response #{idx} missing structuredContent"
            );
        }

        let compact_rpc = serde_json::to_string(&resps[1]).unwrap();
        let verbose_rpc = serde_json::to_string(&resps[2]).unwrap();
        assert!(
            compact_rpc.len() < 1_024,
            "compact verify_status must be < 1KB, got {}B: {compact_rpc}",
            compact_rpc.len()
        );
        assert!(
            compact_rpc.len() < verbose_rpc.len(),
            "compact ({}B) should be strictly smaller than verbose ({}B)",
            compact_rpc.len(),
            verbose_rpc.len()
        );
        let compact_sc = &resps[1]["result"]["structuredContent"];
        assert_eq!(compact_sc["passedProbes"], 6);
        assert_eq!(compact_sc["failedProbes"], 0);
        assert_eq!(compact_sc["skippedProbes"], 0);
        assert_eq!(compact_sc["failedProbeIds"], json!([]));
        assert_eq!(compact_sc["verdict"], "PASS");
        assert_eq!(compact_sc["receiptFresh"], true);
        assert!(compact_sc["workspaceDigest"].as_str().is_some());
        assert!(compact_sc.get("latestReceipt").is_none());

        let verbose_sc = &resps[2]["result"]["structuredContent"];
        assert_eq!(
            verbose_sc["latestReceipt"]["probes"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
    }

    #[test]
    fn compact_verify_status_handles_failed_and_skipped_probes_and_large_changed_paths() {
        let mut big_paths = Vec::new();
        for i in 0..120 {
            big_paths.push(format!("crates/pkg/src/module_{i:03}/implementation.rs"));
        }
        let raw = json!({
            "workspaceRoot": "/repo",
            "workspaceDigest": "ws-sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "changedPaths": big_paths,
            "harnessPresent": true,
            "harnessTrusted": true,
            "contractPresent": true,
            "receiptFresh": false,
            "latestReceipt": {
                "runId": "r-1",
                "verdict": "FAIL",
                "durationMs": 4200,
                "probes": [
                    {"id": "lint", "passed": true, "blocked": false, "durationMs": 100, "summary": "ok"},
                    {"id": "docs", "passed": true, "blocked": false, "skipped": true, "durationMs": 0, "summary": "skipped"},
                    {"id": "api", "passed": false, "blocked": false, "durationMs": 3000, "summary": "500 error", "stderrExcerpt": "E".repeat(1500)},
                    {"id": "chrome", "passed": false, "blocked": true, "durationMs": 100, "summary": "blocked"}
                ]
            }
        });
        let compact = compact_verify_status(&raw);
        let text = summarize_verify_status(&raw, false);
        let envelope = json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": compact,
            "isError": false
        });
        let serialized = serde_json::to_string(&envelope).unwrap();
        assert!(
            serialized.len() < 1_024,
            "compact verify_status with 120 changed paths must stay < 1KB, got {}B",
            serialized.len()
        );
        assert_eq!(compact["passedProbes"], 1);
        assert_eq!(compact["skippedProbes"], 1);
        assert_eq!(compact["failedProbes"], 2);
        assert_eq!(compact["failedProbeIds"], json!(["api", "chrome"]));
        assert_eq!(compact["changedPathCount"], 120);
        assert!(text.contains("digest 0123456789ab"), "{text}");
        assert!(text.contains("api, chrome"), "{text}");
        assert_eq!(short_digest("sha256:fedcba9876543210"), "fedcba987654");
    }

    #[test]
    fn compact_verify_status_forwards_incremental_flag_and_summary_marker() {
        let base = |incremental: bool| {
            json!({
                "workspaceRoot": "/repo",
                "workspaceDigest": "ws-sha256:0123456789abcdef0123456789abcdef",
                "changedPaths": ["src/a.rs"],
                "harnessPresent": true,
                "harnessTrusted": true,
                "contractPresent": false,
                "receiptFresh": true,
                "latestReceipt": {
                    "runId": "r-inc",
                    "verdict": "PASS",
                    "incremental": incremental,
                    "durationMs": 120,
                    "probes": [
                        {"id": "fast", "passed": true, "blocked": false, "skipped": false},
                        {"id": "slow", "passed": true, "blocked": false, "skipped": true}
                    ]
                }
            })
        };

        let inc_raw = base(true);
        let inc_compact = compact_verify_status(&inc_raw);
        let inc_text = summarize_verify_status(&inc_raw, false);
        assert_eq!(inc_compact["incremental"], true);
        assert!(
            inc_text.contains("incremental"),
            "summarize_verify_status must indicate incremental receipts: {inc_text}"
        );

        let full_raw = base(false);
        let full_compact = compact_verify_status(&full_raw);
        let full_text = summarize_verify_status(&full_raw, false);
        assert!(
            full_compact.get("incremental").is_none(),
            "non-incremental receipt must omit `incremental` key: {full_compact}"
        );
        assert!(
            !full_text.contains("incremental"),
            "non-incremental summary must not mention incremental: {full_text}"
        );
    }

    #[test]
    fn mcp_verify_run_supports_full_flag_and_surfaces_failure_repro_tail_and_log_path() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("mcp-full-fail");
        let ws = scratch_dir("mcp-full-fail-ws");

        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&ws)
                .output()
                .expect("git");
            assert!(out.status.success());
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);

        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::write(ws.join("src/a.txt"), "v1\n").unwrap();

        let manifest = r#"
version = 1

[[probes]]
id = "fast-pass"
kind = "command"
cmd = "printf fast-ok"
when_changed = ["src/**"]
stdout_contains = ["fast-ok"]

[[probes]]
id = "full-fail"
kind = "command"
tier = "full"
cmd = "printf 'AssertionError: full suite boom\n' >&2; exit 1"
"#;
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "init"]);
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        // Edit `src/a.txt`: incremental `verify_run` (`full: false`) skips `full-fail` and passes (<= 400B)!
        // Then `verify_run` (`full: true`) executes `full-fail`, persists raw log, and surfaces
        // `riff verify --probe full-fail`, tail excerpt, and `.log` path within <= 3,500B!
        std::fs::write(ws.join("src/a.txt"), "v2\n").unwrap();
        let reqs = format!(
            "{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_run","arguments":{"cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verify_run","arguments":{"cwd": ws,"full":true}}}),
        );
        let mut reader = Cursor::new(reqs.into_bytes());
        let mut out = Vec::new();
        serve_stream(&mut reader, &mut out).unwrap();
        let resps: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(resps.len(), 2);

        // 1. Incremental PASS <= 400B
        assert_eq!(resps[0]["result"]["isError"], false);
        assert_eq!(resps[0]["result"]["structuredContent"]["incremental"], true);
        let pass_text = resps[0]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            pass_text.len() <= 400,
            "MCP PASS text exceeded 400B ({}B): {pass_text}",
            pass_text.len()
        );
        assert!(pass_text.contains("1 skipped"), "{pass_text}");

        // 2. Full run executes `full-fail` and returns actionable failure packet <= 3,500B
        assert_eq!(resps[1]["result"]["isError"], true);
        assert!(
            resps[1]["result"]["structuredContent"]
                .get("incremental")
                .is_none(),
            "full run must not set incremental=true"
        );
        let run_id = resps[1]["result"]["structuredContent"]["runId"]
            .as_str()
            .unwrap();
        let expected_log = format!(".riff/evidence/runs/{run_id}/probes/full-fail.log");
        assert!(ws.join(&expected_log).is_file());

        let fail_text = resps[1]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            fail_text.len() <= 3_500,
            "MCP FAIL text exceeded 3,500B ({}B): {fail_text}",
            fail_text.len()
        );
        assert!(
            fail_text.contains("riff verify --probe full-fail"),
            "missing repro cmd: {fail_text}"
        );
        assert!(
            fail_text.contains("AssertionError: full suite boom"),
            "missing tail excerpt: {fail_text}"
        );
        assert!(
            fail_text.contains(&expected_log),
            "missing persisted log path: {fail_text}"
        );
    }

    #[test]
    fn mcp_insights_supports_days_window_validation_and_project_breakdown() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("mcp-insights-days");
        let ws = scratch_dir("mcp-insights-ws").join("billing-api");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        let manifest = "version = 1\n[[probes]]\nid = \"ok\"\nkind = \"command\"\ncmd = \"printf ok\"\nstdout_contains = [\"ok\"]\n";
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        let reqs = format!(
            "{}\n{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_run","arguments":{"cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"insights","arguments":{"days": 1}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"insights","arguments":{"days": 0}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"insights","arguments":{"days": -2}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"insights","arguments":{"days": "7"}}}),
        );
        let mut reader = Cursor::new(reqs.into_bytes());
        let mut out = Vec::new();
        serve_stream(&mut reader, &mut out).unwrap();
        let resps: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(resps.len(), 5);

        assert_eq!(resps[0]["result"]["isError"], false);

        assert_eq!(resps[1]["result"]["isError"], false);
        let text = resps[1]["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.chars().count() <= 400, "{text}");
        assert!(text.contains("last 1d"), "{text}");
        assert!(text.contains("billing-api(1)"), "{text}");
        let sc = &resps[1]["result"]["structuredContent"];
        assert_eq!(sc["daysFilter"], 1);
        assert_eq!(sc["byProject"][0]["project"], "billing-api");
        assert_eq!(sc["byProject"][0]["totalEvents"], 1);

        for (offset, resp) in resps[2..=4].iter().enumerate() {
            assert_eq!(
                resp["result"]["isError"],
                true,
                "invalid days request #{} must return isError=true: {}",
                offset + 2,
                resp
            );
        }
    }

    #[test]
    fn summarize_contract_check_surfaces_unmet_criteria_and_violations_within_400_chars() {
        // 1. Unmet-criteria-only FAIL surfaces count + sample clearly.
        let unmet_only = json!({
            "present": true,
            "lockedSha256": "abc123",
            "passed": false,
            "violations": [],
            "unmetCriteria": [
                "criterion `C1` (Unit tests pass) requires passing probe `unit-tests`"
            ],
            "weakeningFindings": []
        });
        let s1 = summarize_contract_check(&unmet_only);
        assert!(s1.chars().count() <= 400, "{s1}");
        assert!(
            s1.contains("FAIL (0 violation(s), 1 unmet criteria, 0 weakening)"),
            "{s1}"
        );
        assert!(s1.contains("requires passing probe `unit-tests`"), "{s1}");

        // 2. Violations-only FAIL omits `unmet criteria` count when empty.
        let violations_only = json!({
            "present": true,
            "lockedSha256": null,
            "passed": false,
            "violations": ["changed path `secrets/key` matches forbidden_globs"],
            "weakeningFindings": []
        });
        let s2 = summarize_contract_check(&violations_only);
        assert!(s2.chars().count() <= 400, "{s2}");
        assert!(s2.contains("FAIL (1 violation(s), 0 weakening)"), "{s2}");
        assert!(!s2.contains("unmet criteria"), "{s2}");
        assert!(s2.contains("secrets/key"), "{s2}");

        // 3. Both violations and unmetCriteria appear together and clamp at 400 chars.
        let long_msg = format!(
            "criterion `C2` ({}) requires passing probe `e2e`",
            "x".repeat(420)
        );
        let both = json!({
            "present": true,
            "lockedSha256": "abc123",
            "passed": false,
            "violations": ["changed path `prod.env` is outside allowed_globs"],
            "unmetCriteria": [long_msg],
            "weakeningFindings": [{"kind": "added_test_skip", "file": "tests/a.rs", "detail": "skip"}]
        });
        let s3 = summarize_contract_check(&both);
        assert!(
            s3.chars().count() <= 400,
            "len={}: {s3}",
            s3.chars().count()
        );
        assert!(
            s3.contains("FAIL (1 violation(s), 1 unmet criteria, 1 weakening)"),
            "{s3}"
        );
        assert!(s3.contains("prod.env"), "{s3}");
    }

    #[test]
    fn mcp_verify_review_contract_task_and_verify_run_target_url_work_end_to_end() {
        let _g = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = TempHome::new("mcp-p1-tools");
        let ws = scratch_dir("mcp-p1-ws");
        std::fs::create_dir_all(ws.join(".riff")).unwrap();
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/app.py"), "def ok(): return 1\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "."],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(&args)
                    .current_dir(&ws)
                    .status()
                    .unwrap()
                    .success()
            );
        }

        // Write a standalone `.riff/task-contract.toml` with inline `cmd` (no verify.toml yet!).
        let task_toml = r#"
version = 1
goal = "Standalone task contract via MCP"
[[criteria]]
id = "T1"
requirement = "app.py exists"
cmd = "test -f src/app.py"
"#;
        std::fs::write(ws.join(".riff/task-contract.toml"), task_toml).unwrap();

        // Add a high-risk diff line to exercise `verify_review`.
        std::fs::write(
            ws.join("src/app.py"),
            "import os\ndef ok():\n    os.chmod('/tmp/x', 0o777)\n    return 1\n",
        )
        .unwrap();

        // Create `.riff/verify.toml` using `${RIFF_TARGET_URL}` to verify `verify_run.target_url`.
        let manifest = r#"
version = 1
[[probes]]
id = "check-url"
kind = "command"
cmd = "printf '%s' \"${RIFF_TARGET_URL}\""
stdout_contains = ["http://127.0.0.1:4321"]
"#;
        std::fs::write(ws.join(".riff/verify.toml"), manifest).unwrap();
        trust_verify_toml(&ws, manifest.as_bytes()).unwrap();

        let reqs = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"contract_task","arguments":{"action":"status","cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"contract_task","arguments":{"action":"lock","cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"verify_review","arguments":{"cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"verify_run","arguments":{"cwd": ws,"target_url":"http://127.0.0.1:4321"}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"contract_task","arguments":{"action":"clear","cwd": ws}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"contract_task","arguments":{"action":"bogus","cwd": ws}}}),
        );
        let mut reader = Cursor::new(reqs.into_bytes());
        let mut out = Vec::new();
        serve_stream(&mut reader, &mut out).unwrap();
        let resps: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(resps.len(), 6);

        // 1. status (unlocked)
        assert_eq!(resps[0]["result"]["isError"], false, "{}", resps[0]);
        assert_eq!(resps[0]["result"]["structuredContent"]["present"], true);
        assert_eq!(resps[0]["result"]["structuredContent"]["locked"], false);

        // 2. lock
        assert_eq!(resps[1]["result"]["isError"], false, "{}", resps[1]);
        assert_eq!(resps[1]["result"]["structuredContent"]["locked"], true);
        assert!(resps[1]["result"]["structuredContent"]["sha256"].is_string());

        // 3. verify_review catches 0o777 -> WARN (non-error)
        assert_eq!(resps[2]["result"]["isError"], false, "{}", resps[2]);
        assert_eq!(resps[2]["result"]["structuredContent"]["verdict"], "WARN");
        assert_eq!(
            resps[2]["result"]["structuredContent"]["deterministicFindings"][0]["category"],
            "insecure_permissions"
        );

        // 4. verify_run with target_url passes and marks externalTarget=true
        assert_eq!(resps[3]["result"]["isError"], false, "{}", resps[3]);
        assert_eq!(resps[3]["result"]["structuredContent"]["verdict"], "PASS");
        assert_eq!(
            resps[3]["result"]["structuredContent"]["externalTarget"],
            true
        );

        // 5. clear removes task contract
        assert_eq!(resps[4]["result"]["isError"], false);
        assert_eq!(resps[4]["result"]["structuredContent"]["removed"], true);
        assert!(!ws.join(".riff/task-contract.toml").exists());

        // 6. invalid action returns tool error
        assert_eq!(resps[5]["result"]["isError"], true);
    }

    #[test]
    fn mcp_verify_review_rejects_stdin_dash_without_touching_transport() {
        let reqs = format!(
            "{}\n{}\n{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify_review","arguments":{"findings_json":"-"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verify_review","arguments":{"findings_json":" - "}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"ping"}),
        );
        let mut reader = Cursor::new(reqs.into_bytes());
        let mut out = Vec::new();
        serve_stream(&mut reader, &mut out).unwrap();
        let resps: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(resps.len(), 3, "{resps:?}");

        for idx in [0, 1] {
            assert_eq!(resps[idx]["result"]["isError"], true, "{}", resps[idx]);
            let text = resps[idx]["result"]["content"][0]["text"].as_str().unwrap();
            assert_eq!(
                text,
                "findings_json must be a file path; stdin is reserved for MCP transport"
            );
        }
        // Subsequent request on the same MCP stream still succeeds cleanly.
        assert_eq!(resps[2]["id"], 3);
        assert_eq!(resps[2]["result"], json!({}));
    }
}
