//! Mock MCP server for tests (gh#109, gh#195): implements `initialize`,
//! `tools/list`, and `tools/call` (echo) over stdio.
//!
//! Scenarios are selected by argv\[1\] (default `echo`):
//! - `echo`: one `echo` tool; `tools/call` with name `fail` returns `isError: true`.
//! - `notifications`: like `echo`, but every response is preceded by a plain-text
//!   log line and a JSON-RPC notification the client must skip.
//! - `paginate`: `tools/list` returns two pages linked by `nextCursor`.
//! - `strict <protocolVersion> <clientVersion>`: `tools/list`/`tools/call` fail
//!   until `notifications/initialized` arrives, and `initialize` fails unless the
//!   offered versions match argv.

use std::io::{BufRead, Write};

fn respond(stdout: &mut impl Write, id: &serde_json::Value, result: serde_json::Value) {
    let resp = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
    writeln!(stdout, "{resp}").ok();
    stdout.flush().ok();
}

fn respond_error(stdout: &mut impl Write, id: &serde_json::Value, code: i64, message: &str) {
    let resp = serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
    writeln!(stdout, "{resp}").ok();
    stdout.flush().ok();
}

fn notify(stdout: &mut impl Write, method: &str) {
    let n = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": {"progressToken": "tok", "progress": 0.0, "total": 1.0}
    });
    writeln!(stdout, "{n}").ok();
    stdout.flush().ok();
}

fn echo_tool() -> serde_json::Value {
    serde_json::json!({
        "name": "echo",
        "description": "Echoes its arguments",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        }
    })
}

fn main() {
    let scenario = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "echo".to_string());
    let expect_proto = std::env::args().nth(2);
    let expect_client = std::env::args().nth(3);

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut initialized = false;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(req) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let method = req
            .get("method")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        let has_id = req.get("id").is_some_and(|v| !v.is_null());
        // Notifications (no id) are never answered. `notifications/initialized`
        // arms the strict scenario.
        if !has_id {
            if method == "notifications/initialized" {
                initialized = true;
            }
            continue;
        }
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let params = req
            .get("params")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if scenario == "notifications" {
            writeln!(stdout, "mock-server: noisy stdout line").ok();
            notify(&mut stdout, "notifications/progress");
        }
        let result = match method.as_str() {
            "initialize" => {
                if scenario == "strict" {
                    let proto = params
                        .get("protocolVersion")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if expect_proto.as_deref() != Some(proto) {
                        respond_error(&mut stdout, &id, -32602, "bad protocolVersion");
                        continue;
                    }
                    let ver = params
                        .get("clientInfo")
                        .and_then(|c| c.get("version"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if expect_client.as_deref() != Some(ver) {
                        respond_error(&mut stdout, &id, -32602, "bad clientInfo.version");
                        continue;
                    }
                }
                serde_json::json!({
                    "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(serde_json::json!("2024-11-05")),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "mcp-mock-server", "version": "0.14.0"}
                })
            }
            "tools/list" => {
                if scenario == "strict" && !initialized {
                    respond_error(&mut stdout, &id, -32002, "server not initialized");
                    continue;
                }
                if scenario == "paginate" {
                    match params.get("cursor").and_then(|v| v.as_str()) {
                        Some("2") => serde_json::json!({"tools": [
                            {"name": "second-page-tool", "description": "Page two",
                             "inputSchema": {"type": "object"}}
                        ]}),
                        _ => serde_json::json!({
                            "tools": [
                                {"name": "first-page-tool", "description": "Page one",
                                 "inputSchema": {"type": "object"}}
                            ],
                            "nextCursor": "2"
                        }),
                    }
                } else {
                    serde_json::json!({"tools": [echo_tool()]})
                }
            }
            "tools/call" => {
                if scenario == "strict" && !initialized {
                    respond_error(&mut stdout, &id, -32002, "server not initialized");
                    continue;
                }
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name == "fail" {
                    serde_json::json!({
                        "content": [{"type": "text", "text": "mock tool blew up"}],
                        "isError": true
                    })
                } else {
                    let args = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    serde_json::json!({
                        "content": [{"type": "text", "text": args.to_string()}]
                    })
                }
            }
            _ => serde_json::json!({}),
        };
        respond(&mut stdout, &id, result);
    }
}
