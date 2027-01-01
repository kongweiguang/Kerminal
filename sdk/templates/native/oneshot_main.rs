//! Oneshot plugin template entry: receives one JSON-RPC request per call and exits immediately
//! after the receipt.
//! @author kongweiguang

use std::io::{self, BufRead, Read, Write};

use serde_json::{Value, json};

const MAX_FRAME: usize = 4 * 1024 * 1024;

/// Read a single bounded NDJSON request, dispatch it, write the sole receipt frame, and exit.
fn main() {
    if let Err(error) = run() {
        eprintln!("__PLUGIN_ID__: {error}");
        std::process::exit(1);
    }
}

/// The Oneshot runtime does not perform a persistent `initialize` handshake; each call completes
/// within a single process round trip and exits.
fn run() -> Result<(), String> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut line = Vec::new();
    let size = (&mut input)
        .take((MAX_FRAME + 2) as u64)
        .read_until(b'\n', &mut line)
        .map_err(|error| error.to_string())?;
    if size == 0 {
        return Ok(());
    }
    if line.last() != Some(&b'\n') || size > MAX_FRAME + 1 {
        return Err("invalid or oversized frame".into());
    }
    let frame: Value = serde_json::from_slice(&line).map_err(|error| error.to_string())?;
    let Some(id) = frame.get("id").and_then(Value::as_str) else {
        return Err("request id required".into());
    };
    let method = frame
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
    let response = match dispatch(method, &params) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
        }
    };
    let mut bytes = serde_json::to_vec(&response).map_err(|error| error.to_string())?;
    if bytes.len() + 1 > MAX_FRAME {
        return Err("response frame too large".into());
    }
    bytes.push(b'\n');
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&bytes)
        .and_then(|_| stdout.flush())
        .map_err(|error| error.to_string())
}

/// Dispatch a single request; supports the basic view methods and the `mcp.call` declared by
/// `contributes.mcp_tools`.
fn dispatch(method: &str, params: &Value) -> Result<Value, (i32, String)> {
    match method {
        "$/ping" => Ok(json!({})),
        "view.open" => Ok(json!({"data": {}})),
        "view.snapshot" | "view.close" => Ok(json!({"state_version": 1, "state": {}})),
        "mcp.call" => {
            let tool = params
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if tool != "ping" {
                return Err((-32601, format!("unknown mcp tool: {tool}")));
            }
            let message = params
                .pointer("/arguments/message")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or("pong");
            Ok(json!({
                "content": [{"type": "text", "text": message}],
                "structured_content": {"ok": true, "message": message},
                "is_error": false
            }))
        }
        _ => Err((-32601, "method not found".into())),
    }
}
