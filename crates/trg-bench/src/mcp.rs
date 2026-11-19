use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::diagnose::{inspect_flight_file, run_diagnose};
use crate::history::RunStore;
use crate::manifest::BenchManifest;
use crate::runner::{run_baseline, run_check, run_doctor};
use crate::scaffold::init_project;
use crate::worker::{WorkerJobRequest, submit_remote_with_token};

/// Run a zero-dependency JSON-RPC 2.0 MCP server over `reader`/`writer` for coding agents.
pub fn run_mcp_io(mut reader: impl BufRead, writer: impl Write + Send) -> Result<(), String> {
    let shared_out = Mutex::new(writer);
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel::<Value>();
        let out_ref = &shared_out;
        scope.spawn(move || {
            for req in rx {
                if let Some(resp) = handle_rpc(&req) {
                    let _ = write_shared_json_line(out_ref, &resp);
                }
            }
        });

        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("MCP read error: {e}"))?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let req: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {"code": -32700, "message": format!("parse error: {e}")}
                    });
                    write_shared_json_line(&shared_out, &err)?;
                    continue;
                }
            };
            let is_tool_call = req.get("method").and_then(Value::as_str) == Some("tools/call");
            if is_tool_call {
                let _ = tx.send(req);
            } else if let Some(resp) = handle_rpc(&req) {
                write_shared_json_line(&shared_out, &resp)?;
            }
        }
        drop(tx);
        Ok(())
    })
}

/// Handle a single JSON-RPC 2.0 request (returns `None` for notifications with no `id`).
pub fn handle_rpc(req: &Value) -> Option<Value> {
    if !req.is_object() {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32600, "message": "Invalid Request: expected JSON object" }
        }));
    }
    let id = req.get("id").cloned();
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id.unwrap_or(Value::Null),
            "error": { "code": -32600, "message": "Invalid Request: missing string method" }
        }));
    };
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    let id = id?;

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "trg", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => dispatch_tool(&params),
        _ => Err((-32601, format!("unknown method `{method}`"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }),
    })
}

fn dispatch_tool(params: &Value) -> Result<Value, (i32, String)> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "missing tool name".to_string()))?;
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let outcome: Result<Value, String> = match name {
        "bench_doctor" => {
            let fast = args.get("fast").and_then(Value::as_bool).unwrap_or(true);
            serde_json::to_value(run_doctor(fast)).map_err(|e| e.to_string())
        }
        "bench_init" => {
            let dir = args.get("dir").and_then(Value::as_str).unwrap_or(".");
            let project = args.get("project").and_then(Value::as_str);
            init_project(dir, project)
                .and_then(|rep| serde_json::to_value(rep).map_err(|e| e.to_string()))
        }
        "bench_baseline" => {
            let manifest_path = args
                .get("manifest")
                .and_then(Value::as_str)
                .unwrap_or("bench.json");
            let suite = args
                .get("suite")
                .and_then(Value::as_str)
                .unwrap_or("confirm");
            let fast = args.get("fast").and_then(Value::as_bool).unwrap_or(true);
            let token = args.get("token").and_then(Value::as_str);
            BenchManifest::load(manifest_path)
                .and_then(|manifest| {
                    execute_maybe_remote(
                        &manifest,
                        suite,
                        "baseline",
                        fast,
                        args.get("remote").and_then(Value::as_str),
                        token,
                    )
                })
                .and_then(|resp| serde_json::to_value(resp).map_err(|e| e.to_string()))
        }
        "bench_screen" | "bench_confirm" | "bench_resilience" => {
            let default_suite = match name {
                "bench_screen" => "screen",
                "bench_confirm" => "confirm",
                _ => "resilience",
            };
            let manifest_path = args
                .get("manifest")
                .and_then(Value::as_str)
                .unwrap_or("bench.json");
            let suite = args
                .get("suite")
                .and_then(Value::as_str)
                .unwrap_or(default_suite);
            let fast = args.get("fast").and_then(Value::as_bool).unwrap_or(true);
            let token = args.get("token").and_then(Value::as_str);
            BenchManifest::load(manifest_path)
                .and_then(|manifest| {
                    execute_maybe_remote(
                        &manifest,
                        suite,
                        "check",
                        fast,
                        args.get("remote").and_then(Value::as_str),
                        token,
                    )
                })
                .and_then(|resp| serde_json::to_value(resp).map_err(|e| e.to_string()))
        }
        "bench_diagnose" => {
            let manifest_path = args
                .get("manifest")
                .and_then(Value::as_str)
                .unwrap_or("bench.json");
            let suite = args
                .get("suite")
                .and_then(Value::as_str)
                .unwrap_or("screen");
            let fast = args.get("fast").and_then(Value::as_bool).unwrap_or(true);
            let flight = args.get("flight").and_then(Value::as_str).map(Path::new);
            BenchManifest::load(manifest_path).and_then(|manifest| {
                serde_json::to_value(run_diagnose(&manifest, suite, fast, flight))
                    .map_err(|e| e.to_string())
            })
        }
        "bench_inspect_flight" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or((-32602, "missing `path` to .trgl file".to_string()))?;
            inspect_flight_file(path)
                .and_then(|rep| serde_json::to_value(rep).map_err(|e| e.to_string()))
        }
        "bench_history" => {
            let state_dir = args
                .get("state_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".trg"));
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let entries = RunStore::new(state_dir).recent(limit);
            serde_json::to_value(entries).map_err(|e| e.to_string())
        }
        _ => return Err((-32602, format!("unknown tool `{name}`"))),
    };

    match outcome {
        Ok(payload) => {
            let text = serde_json::to_string_pretty(&payload).map_err(internal_err)?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }],
                "structuredContent": payload,
                "isError": false
            }))
        }
        Err(err_msg) => Ok(json!({
            "content": [{ "type": "text", "text": err_msg }],
            "isError": true
        })),
    }
}

fn execute_maybe_remote(
    manifest: &BenchManifest,
    suite: &str,
    mode: &str,
    fast: bool,
    remote_override: Option<&str>,
    token_override: Option<&str>,
) -> Result<crate::agent::AgentResponse, String> {
    let target = remote_override.or(manifest.remote_worker.as_deref());
    if let Some(url) = target {
        let env_tok = std::env::var("TRG_WORKER_TOKEN")
            .ok()
            .filter(|t| !t.trim().is_empty());
        let token = token_override
            .filter(|t| !t.trim().is_empty())
            .or(env_tok.as_deref());
        submit_remote_with_token(
            url,
            &WorkerJobRequest {
                manifest: manifest.clone(),
                suite: suite.to_owned(),
                mode: mode.to_owned(),
                fast_probe: fast,
            },
            token,
        )
    } else if mode == "baseline" {
        Ok(run_baseline(manifest, suite, fast))
    } else {
        Ok(run_check(manifest, suite, fast))
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "bench_doctor",
            "description": "Inspect host hardware topology, OS sensors, power state, and git cleanliness.",
            "inputSchema": {
                "type": "object",
                "properties": { "fast": { "type": "boolean" } }
            }
        },
        {
            "name": "bench_init",
            "description": "Auto-detect stack (Rust/Bun/Go/Python) and scaffold bench.json + starter driver.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "dir": { "type": "string" },
                    "project": { "type": "string" }
                }
            }
        },
        {
            "name": "bench_baseline",
            "description": "Record a verified per-project baseline with hardware identity and correctness digests.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string" },
                    "suite": { "type": "string" },
                    "remote": { "type": "string" },
                    "token": { "type": "string" },
                    "fast": { "type": "boolean" }
                }
            }
        },
        {
            "name": "bench_screen",
            "description": "Fast paired A/B screening run returning a structured verdict, sensor deltas, and next_action.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string" },
                    "suite": { "type": "string" },
                    "remote": { "type": "string" },
                    "token": { "type": "string" },
                    "fast": { "type": "boolean" }
                }
            }
        },
        {
            "name": "bench_confirm",
            "description": "High-confidence paired confirmation run (locally or on a bare-metal worker).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string" },
                    "suite": { "type": "string" },
                    "remote": { "type": "string" },
                    "token": { "type": "string" },
                    "fast": { "type": "boolean" }
                }
            }
        },
        {
            "name": "bench_resilience",
            "description": "Contention stress test running real CPU/memory/IO interference load actors and degradation gates.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string" },
                    "suite": { "type": "string" },
                    "remote": { "type": "string" },
                    "token": { "type": "string" },
                    "fast": { "type": "boolean" }
                }
            }
        },
        {
            "name": "bench_diagnose",
            "description": "Correlate latest run metrics, thermal drift, page faults, RSS/energy deltas, and .trgl flight traces into root-cause findings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "manifest": { "type": "string" },
                    "suite": { "type": "string" },
                    "flight": { "type": "string" },
                    "fast": { "type": "boolean" }
                }
            }
        },
        {
            "name": "bench_inspect_flight",
            "description": "Decode and replay a compact binary .trgl governor flight-recorder trace into structured incidents, causes, and timeline.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": { "path": { "type": "string" } }
            }
        },
        {
            "name": "bench_history",
            "description": "List recent recorded benchmark runs and verdicts from .trg.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "state_dir": { "type": "string" },
                    "limit": { "type": "integer" }
                }
            }
        }
    ])
}

fn write_shared_json_line(writer: &Mutex<impl Write>, val: &Value) -> Result<(), String> {
    let mut text = serde_json::to_string(val).map_err(|e| format!("JSON encode error: {e}"))?;
    text.push('\n');
    let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .write_all(text.as_bytes())
        .and_then(|_| guard.flush())
        .map_err(|e| format!("MCP write error: {e}"))
}

fn internal_err(e: serde_json::Error) -> (i32, String) {
    (-32603, format!("serialization error: {e}"))
}
