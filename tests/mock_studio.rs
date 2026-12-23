use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Default, Serialize, Deserialize)]
struct SharedStudioState {
    #[serde(default)]
    in_play: HashMap<String, bool>,
    /// (studio_id, tag, target, exclusive)
    #[serde(default)]
    active_edits: Vec<(String, String, String, bool)>,
    /// (studio_id, tag, tool)
    #[serde(default)]
    active_ops: Vec<(String, String, String)>,
    #[serde(default)]
    violations: Vec<String>,
}

fn normalize_target(target: &str) -> String {
    let normalized = target
        .trim()
        .replace(['\\', '/'], ".")
        .split('.')
        .filter(|seg| !seg.is_empty())
        .collect::<Vec<_>>()
        .join(".")
        .to_ascii_lowercase();
    normalized
        .strip_prefix("game.")
        .unwrap_or(&normalized)
        .to_string()
}

fn with_shared_state<F, R>(path: &Path, f: F) -> R
where
    F: FnOnce(&mut SharedStudioState) -> R,
{
    let lock_path = path.with_extension("lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open shared mock lock");
    lock_file.lock().expect("lock shared mock state");

    let mut state: SharedStudioState = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let res = f(&mut state);
    let bytes = serde_json::to_vec_pretty(&state).expect("serialize shared mock state");
    let _ = fs::write(path, bytes);
    drop(lock_file);
    res
}

fn append_log(tag: &str, name: &str, args: &Value) {
    if let Ok(path) = std::env::var("MOCK_LOG_FILE") {
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{tag}|{name}|{args}");
        }
    }
}

fn should_fail_play_stop(env_flag: bool, flag_file: Option<&PathBuf>) -> bool {
    env_flag || flag_file.is_some_and(|p| p.exists())
}

fn format_studio_state(in_play: bool, format: &str) -> String {
    match format {
        "json" => {
            if in_play {
                json!({
                    "current_studio_mode": "Play",
                    "available_datamodels": ["Client", "Server"]
                })
                .to_string()
            } else {
                json!({
                    "current_studio_mode": "Edit",
                    "available_datamodels": ["Edit"]
                })
                .to_string()
            }
        }
        "lowercase" => {
            if in_play {
                "studio mode: play\navailable datamodels: client, server".to_string()
            } else {
                "studio mode: edit\navailable datamodels: edit".to_string()
            }
        }
        "datamodels_only" => {
            if in_play {
                "Available DataModels: Client, Server".to_string()
            } else {
                "Available DataModels: Edit".to_string()
            }
        }
        _ => {
            if in_play {
                "- Current Studio Mode: Play\n- Available DataModels: Client, Server".to_string()
            } else {
                "- Current Studio Mode: Edit".to_string()
            }
        }
    }
}

/// Presses Ctrl-C in the console of process `pid`.
#[cfg(windows)]
fn send_ctrl_c(pid: u32) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn FreeConsole() -> i32;
        fn AttachConsole(pid: u32) -> i32;
        fn SetConsoleCtrlHandler(handler: *const std::ffi::c_void, add: i32) -> i32;
        fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
    }
    unsafe {
        FreeConsole();
        AttachConsole(pid) != 0
            && SetConsoleCtrlHandler(std::ptr::null(), 1) != 0
            && GenerateConsoleCtrlEvent(0, 0) != 0
            && {
                // The console delivers the event while its sender is still attached.
                thread::sleep(Duration::from_millis(300));
                true
            }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(windows)]
    if args.get(1).is_some_and(|a| a == "--ctrl-c") {
        let pid = args[2].parse().expect("process id");
        std::process::exit(i32::from(!send_ctrl_c(pid)));
    }
    if std::env::var_os("MOCK_SERVE").is_none() && !args.iter().any(|a| a == "--serve") {
        return;
    }

    let tag = std::env::var("MOCK_TAG").unwrap_or_else(|_| "mock".to_string());
    let fail_play_start = std::env::var("MOCK_FAIL_PLAY_START").ok().as_deref() == Some("1");
    let fail_play_stop_env = std::env::var("MOCK_FAIL_PLAY_STOP").ok().as_deref() == Some("1");
    let fail_play_stop_file = std::env::var("MOCK_FAIL_PLAY_STOP_FILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let edit_delay_ms: u64 = std::env::var("MOCK_EDIT_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let runtime_op_delay_ms: u64 = std::env::var("MOCK_RUNTIME_OP_DELAY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let state_file = std::env::var("MOCK_STATE_FILE").ok();
    let shared_state_file = std::env::var("MOCK_SHARED_STATE_FILE")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let state_format = std::env::var("MOCK_STUDIO_STATE_FORMAT").unwrap_or_default();
    let console_output = std::env::var("MOCK_CONSOLE_OUTPUT").unwrap_or_else(|_| {
        "Info: Booted\nWarn: Minor warning\nError: Attempt to index nil\nError: Attempt to index nil\n"
            .to_string()
    });

    let mut local_in_play: HashMap<String, bool> = HashMap::new();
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
                        } else if !is_start
                            && should_fail_play_stop(
                                fail_play_stop_env,
                                fail_play_stop_file.as_ref(),
                            )
                        {
                            json!({
                                "content": [{ "type": "text", "text": "Studio failed to stop play mode" }],
                                "isError": true
                            })
                        } else {
                            if let Some(shared) = shared_state_file.as_ref() {
                                with_shared_state(shared, |s| {
                                    if is_start {
                                        if *s.in_play.get(&studio_id).unwrap_or(&false) {
                                            s.violations.push(format!(
                                                "{tag}:start_play_while_already_playing:{studio_id}"
                                            ));
                                        }
                                        if s.active_edits
                                            .iter()
                                            .any(|(sid, _, _, _)| sid == &studio_id)
                                        {
                                            s.violations.push(format!(
                                                "{tag}:start_play_during_active_edit:{studio_id}"
                                            ));
                                        }
                                        if s.active_ops.iter().any(|(sid, _, _)| sid == &studio_id)
                                        {
                                            s.violations.push(format!(
                                                "{tag}:start_play_during_active_op:{studio_id}"
                                            ));
                                        }
                                    }
                                    s.in_play.insert(studio_id.clone(), is_start);
                                });
                            } else {
                                local_in_play.insert(studio_id.clone(), is_start);
                            }
                            json!({
                                "content": [{ "type": "text", "text": if is_start { "Play started" } else { "Play stopped" } }],
                                "isError": false
                            })
                        }
                    }
                    "execute_luau" => {
                        let code = tool_args.get("code").and_then(Value::as_str).unwrap_or("");
                        let dm = tool_args
                            .get("datamodel_type")
                            .and_then(Value::as_str)
                            .unwrap_or("Server");
                        if dm == "Edit" {
                            if let Some(shared) = shared_state_file.as_ref() {
                                with_shared_state(shared, |s| {
                                    if *s.in_play.get(&studio_id).unwrap_or(&false) {
                                        s.violations
                                            .push(format!("{tag}:edit_during_play:{studio_id}"));
                                    }
                                    if s.active_edits
                                        .iter()
                                        .any(|(sid, _, _, _)| sid == &studio_id)
                                    {
                                        s.violations.push(format!(
                                            "{tag}:conflicting_concurrent_edits:{studio_id}:execute_luau"
                                        ));
                                    }
                                    s.active_edits.push((
                                        studio_id.clone(),
                                        tag.clone(),
                                        "execute_luau".to_string(),
                                        true,
                                    ));
                                });
                            }
                            if edit_delay_ms > 0 {
                                thread::sleep(Duration::from_millis(edit_delay_ms));
                            }
                            if let Some(shared) = shared_state_file.as_ref() {
                                with_shared_state(shared, |s| {
                                    if let Some(pos) =
                                        s.active_edits.iter().position(|(sid, t, tgt, ex)| {
                                            sid == &studio_id
                                                && t == &tag
                                                && tgt == "execute_luau"
                                                && *ex
                                        })
                                    {
                                        s.active_edits.remove(pos);
                                    }
                                });
                            }
                        }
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
                    "subagent" => {
                        thread::sleep(Duration::from_millis(runtime_op_delay_ms));
                        json!({"content":[],"isError":false})
                    }
                    "screen_capture" => {
                        if let Some(shared) = shared_state_file.as_ref() {
                            with_shared_state(shared, |s| {
                                s.active_ops.push((
                                    studio_id.clone(),
                                    tag.clone(),
                                    name.to_string(),
                                ));
                            });
                        }
                        if runtime_op_delay_ms > 0 {
                            thread::sleep(Duration::from_millis(runtime_op_delay_ms));
                        }
                        if let Some(shared) = shared_state_file.as_ref() {
                            with_shared_state(shared, |s| {
                                if let Some(pos) = s.active_ops.iter().position(|(sid, t, tool)| {
                                    sid == &studio_id && t == &tag && tool == name
                                }) {
                                    s.active_ops.remove(pos);
                                }
                            });
                        }
                        json!({
                            "content": [
                                { "type": "text", "text": "Captured screenshot" },
                                { "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" }
                            ],
                            "isError": false
                        })
                    }
                    "get_console_output" => json!({
                        "content": [{ "type": "text", "text": console_output }],
                        "isError": false
                    }),
                    "get_studio_state" => {
                        let text = if let Some(path) = state_file.as_ref() {
                            fs::read_to_string(path)
                                .unwrap_or_else(|_| format_studio_state(true, &state_format))
                        } else if let Some(shared) = shared_state_file.as_ref() {
                            let playing = with_shared_state(shared, |s| {
                                *s.in_play.get(&studio_id).unwrap_or(&false)
                            });
                            format_studio_state(playing, &state_format)
                        } else {
                            let playing = *local_in_play.get(&studio_id).unwrap_or(&false);
                            format_studio_state(playing, &state_format)
                        };
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        })
                    }
                    "multi_edit" => {
                        let file_path = tool_args
                            .get("file_path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let norm = normalize_target(&file_path);
                        let exclusive = norm.is_empty();
                        if let Some(shared) = shared_state_file.as_ref() {
                            with_shared_state(shared, |s| {
                                if *s.in_play.get(&studio_id).unwrap_or(&false) {
                                    s.violations.push(format!(
                                        "{tag}:edit_during_play:{studio_id}:{file_path}"
                                    ));
                                }
                                let conflicts = s.active_edits.iter().any(|(sid, _, tgt, ex)| {
                                    sid == &studio_id && (*ex || exclusive || tgt == &norm)
                                });
                                if conflicts {
                                    s.violations.push(format!(
                                        "{tag}:conflicting_concurrent_edits:{studio_id}:{file_path}"
                                    ));
                                }
                                s.active_edits.push((
                                    studio_id.clone(),
                                    tag.clone(),
                                    norm.clone(),
                                    exclusive,
                                ));
                            });
                        }
                        if edit_delay_ms > 0 {
                            thread::sleep(Duration::from_millis(edit_delay_ms));
                        }
                        if let Some(shared) = shared_state_file.as_ref() {
                            with_shared_state(shared, |s| {
                                if let Some(pos) =
                                    s.active_edits.iter().position(|(sid, t, tgt, ex)| {
                                        sid == &studio_id
                                            && t == &tag
                                            && tgt == &norm
                                            && *ex == exclusive
                                    })
                                {
                                    s.active_edits.remove(pos);
                                }
                            });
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
