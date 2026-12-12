use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

fn append_log(tag: &str, name: &str, args: &Value) {
    if let Ok(path) = std::env::var("MOCK_LOG_FILE") {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{tag}|{name}|{args}");
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if !args.iter().any(|a| a == "--serve") {
        return;
    }

    let tag = std::env::var("MOCK_TAG").unwrap_or_else(|_| "mock".to_string());
    let fail_play_start = std::env::var("MOCK_FAIL_PLAY_START").ok().as_deref() == Some("1");
    let edit_delay_ms: u64 = std::env::var("MOCK_EDIT_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let state_file = std::env::var("MOCK_STATE_FILE").ok();
    let console_output = std::env::var("MOCK_CONSOLE_OUTPUT").unwrap_or_else(|_| {
        "Info: Booted\nWarn: Minor warning\nError: Attempt to index nil\nError: Attempt to index nil\n"
            .to_string()
    });

    let mut in_play: HashMap<String, bool> = HashMap::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line_res in stdin.lock().lines() {
        let Ok(line) = line_res else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "serverInfo": { "name": "mock-studio", "version": "0.1.0" },
                    "capabilities": { "tools": {} }
                }
            }),
            "ping" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [
                        { "name": "start_stop_play", "inputSchema": { "type": "object" } },
                        { "name": "execute_luau", "inputSchema": { "type": "object" } },
                        { "name": "screen_capture", "inputSchema": { "type": "object" } },
                        { "name": "get_console_output", "inputSchema": { "type": "object" } },
                        { "name": "get_studio_state", "inputSchema": { "type": "object" } },
                        { "name": "multi_edit", "inputSchema": { "type": "object" } },
                        { "name": "script_read", "inputSchema": { "type": "object" } },
                        { "name": "get_best_practices", "inputSchema": { "type": "object" } },
                        { "name": "list_roblox_studios", "inputSchema": { "type": "object" } }
                    ]
                }
            }),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let tool_args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let studio_id = tool_args
                    .get("studio_id")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
                    .to_string();

                append_log(&tag, name, &tool_args);

                let result = match name {
                    "start_stop_play" => {
                        let is_start = tool_args
                            .get("is_start")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        if is_start && fail_play_start {
                            json!({
                                "content": [{ "type": "text", "text": "Studio failed to start play mode" }],
                                "isError": true
                            })
                        } else {
                            in_play.insert(studio_id.clone(), is_start);
                            json!({
                                "content": [{ "type": "text", "text": if is_start { "Play started" } else { "Play stopped" } }],
                                "isError": false
                            })
                        }
                    }
                    "execute_luau" => {
                        let code = tool_args.get("code").and_then(Value::as_str).unwrap_or("");
                        if code.contains("FAIL_LUAU") {
                            json!({
                                "content": [{ "type": "text", "text": "Luau runtime error: FAIL_LUAU" }],
                                "isError": true
                            })
                        } else {
                            json!({
                                "content": [{ "type": "text", "text": format!("ok: {code}") }],
                                "isError": false
                            })
                        }
                    }
                    "screen_capture" => json!({
                        "content": [
                            { "type": "text", "text": "Captured screenshot" },
                            { "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }
                        ],
                        "isError": false
                    }),
                    "get_console_output" => json!({
                        "content": [{ "type": "text", "text": console_output }],
                        "isError": false
                    }),
                    "get_studio_state" => {
                        let text = if let Some(path) = state_file.as_ref() {
                            fs::read_to_string(path).unwrap_or_else(|_| {
                                "- Current Studio Mode: Play\n- Available DataModels: Client, Server"
                                    .to_string()
                            })
                        } else if *in_play.get(&studio_id).unwrap_or(&false) {
                            "- Current Studio Mode: Play\n- Available DataModels: Client, Server"
                                .to_string()
                        } else {
                            "- Current Studio Mode: Edit".to_string()
                        };
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        })
                    }
                    "multi_edit" => {
                        if edit_delay_ms > 0 {
                            thread::sleep(Duration::from_millis(edit_delay_ms));
                        }
                        json!({
                            "content": [{ "type": "text", "text": "Edit applied" }],
                            "isError": false
                        })
                    }
                    _ => json!({
                        "content": [{ "type": "text", "text": format!("ok:{name}") }],
                        "isError": false
                    }),
                };

                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                })
            }
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            }),
        };

        let _ = writeln!(stdout, "{response}");
        let _ = stdout.flush();
    }
}
