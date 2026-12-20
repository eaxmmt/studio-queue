use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::proxy::InternalClient;
use crate::queue::{format_recent_edits_notice, EditRecord, StudioQueue};

const MAX_CONSOLE_LINES: usize = 200;
const MAX_STACK_FRAMES: usize = 32;

pub struct PlaytestOutcome {
    pub response: Option<Value>,
    pub play_stopped: bool,
}

pub async fn run_playtest(
    client: &InternalClient,
    queue: &StudioQueue,
    owner_id: &str,
    studio_id: &str,
    args: Option<&Value>,
    recent_other_edits: &[EditRecord],
    cancel_rx: &mut watch::Receiver<bool>,
) -> PlaytestOutcome {
    let lost = || PlaytestOutcome {
        response: Some(
            json!({"content":[{"type":"text","text":"Playtest lost its Studio lease"}],"isError":true}),
        ),
        play_stopped: false,
    };
    let owns_lease = || queue.touch_holder(studio_id, owner_id).unwrap_or(false);
    if !owns_lease() {
        return lost();
    }
    let started = Instant::now();
    let wait_seconds = args
        .and_then(|a| a.get("wait_seconds"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0)
        .clamp(0.0, 30.0);
    let include_console = args
        .and_then(|a| a.get("include_console"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let console_filter = args
        .and_then(|a| a.get("console_filter"))
        .and_then(Value::as_str)
        .unwrap_or("errors");
    let capture_screenshot = args
        .and_then(|a| a.get("capture_screenshot"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let steps = args
        .and_then(|a| a.get("steps"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let start_args = json!({
        "is_start": true,
        "studio_id": studio_id,
    });
    let start_res = client.call_tool("start_stop_play", start_args).await;
    if let Err(err) = check_tool_result(&start_res) {
        return PlaytestOutcome {
            response: Some(json!({
                "content": [{ "type": "text", "text": format!("Playtest failed to start: {err}") }],
                "isError": true
            })),
            play_stopped: true,
        };
    }

    if !queue.mark_play_active(studio_id, owner_id).unwrap_or(false) {
        return lost();
    }

    let mut images: Vec<Value> = Vec::new();
    let mut step_lines: Vec<String> = Vec::new();
    let mut had_error = false;
    let mut cancelled = *cancel_rx.borrow();

    if !cancelled
        && wait_seconds > 0.0
        && !sleep_cancellable(Duration::from_secs_f64(wait_seconds), cancel_rx).await
    {
        cancelled = true;
    }

    if !cancelled {
        for (idx, step) in steps.iter().enumerate() {
            if *cancel_rx.borrow() {
                cancelled = true;
                break;
            }
            if !owns_lease() {
                return lost();
            }
            let action = step.get("action").and_then(Value::as_str).unwrap_or("");
            match action {
                "wait" => {
                    let secs = step
                        .get("seconds")
                        .and_then(Value::as_f64)
                        .unwrap_or(1.0)
                        .clamp(0.0, 30.0);
                    if !sleep_cancellable(Duration::from_secs_f64(secs), cancel_rx).await {
                        cancelled = true;
                        break;
                    }
                    step_lines.push(format!("{}. wait {:.2}s: ok", idx + 1, secs));
                }
                "luau" => {
                    let code = step.get("code").and_then(Value::as_str).unwrap_or("");
                    let dm = step
                        .get("datamodel_type")
                        .and_then(Value::as_str)
                        .unwrap_or("Server");
                    let call_args = json!({
                        "code": code,
                        "datamodel_type": dm,
                        "studio_id": studio_id,
                    });
                    let res = call_cancellable(client, "execute_luau", call_args, cancel_rx).await;
                    match res {
                        None => {
                            cancelled = true;
                            break;
                        }
                        Some(r) => match check_tool_result(&r) {
                            Ok(val) => {
                                let txt = extract_text(&val);
                                step_lines.push(format!(
                                    "{}. luau ({dm}): ok{}",
                                    idx + 1,
                                    if txt.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" — {}", truncate_one_line(&txt, 160))
                                    }
                                ));
                            }
                            Err(err) => {
                                had_error = true;
                                step_lines.push(format!("{}. luau ({dm}): ERROR — {err}", idx + 1));
                                break;
                            }
                        },
                    }
                }
                "screenshot" => {
                    let mut map = Map::new();
                    let capture_id = step
                        .get("capture_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("playtest_{}", idx + 1));
                    map.insert("capture_id".into(), Value::String(capture_id));
                    map.insert("studio_id".into(), Value::String(studio_id.to_string()));
                    if let Some(pos) = step.get("camera_position") {
                        map.insert("camera_position".into(), pos.clone());
                    }
                    if let Some(look) = step.get("look_at_position") {
                        map.insert("look_at_position".into(), look.clone());
                    }
                    let res =
                        call_cancellable(client, "screen_capture", Value::Object(map), cancel_rx)
                            .await;
                    match res {
                        None => {
                            cancelled = true;
                            break;
                        }
                        Some(r) => match check_tool_result(&r) {
                            Ok(val) => {
                                let count = collect_images(&val, &mut images);
                                step_lines.push(format!(
                                    "{}. screenshot: ok ({count} image{})",
                                    idx + 1,
                                    if count == 1 { "" } else { "s" }
                                ));
                            }
                            Err(err) => {
                                had_error = true;
                                step_lines.push(format!("{}. screenshot: ERROR — {err}", idx + 1));
                                break;
                            }
                        },
                    }
                }
                "console" => {
                    let call_args = json!({ "studio_id": studio_id });
                    let res =
                        call_cancellable(client, "get_console_output", call_args, cancel_rx).await;
                    match res {
                        None => {
                            cancelled = true;
                            break;
                        }
                        Some(r) => match check_tool_result(&r) {
                            Ok(val) => {
                                let filtered = filter_console(&extract_text(&val), console_filter);
                                step_lines.push(format!(
                                    "{}. console ({console_filter}): {}",
                                    idx + 1,
                                    if filtered.is_empty() {
                                        "clean".to_string()
                                    } else {
                                        filtered.join(" | ")
                                    }
                                ));
                            }
                            Err(err) => {
                                had_error = true;
                                step_lines.push(format!("{}. console: ERROR — {err}", idx + 1));
                                break;
                            }
                        },
                    }
                }
                "keyboard" | "mouse" => {
                    let tool_name = if action == "keyboard" {
                        "user_keyboard_input"
                    } else {
                        "user_mouse_input"
                    };
                    let dm = step
                        .get("datamodel_type")
                        .and_then(Value::as_str)
                        .unwrap_or("Client");
                    let actions = step.get("actions").cloned().unwrap_or_else(|| json!([]));
                    let mut map = Map::new();
                    map.insert("actions".into(), actions);
                    map.insert("datamodel_type".into(), Value::String(dm.to_string()));
                    map.insert("studio_id".into(), Value::String(studio_id.to_string()));
                    if let Some(gui_id) = step.get("plugin_gui_id") {
                        map.insert("plugin_gui_id".into(), gui_id.clone());
                    }
                    let res =
                        call_cancellable(client, tool_name, Value::Object(map), cancel_rx).await;
                    match res {
                        None => {
                            cancelled = true;
                            break;
                        }
                        Some(r) => match check_tool_result(&r) {
                            Ok(_) => step_lines.push(format!("{}. {action}: ok", idx + 1)),
                            Err(err) => {
                                had_error = true;
                                step_lines.push(format!("{}. {action}: ERROR — {err}", idx + 1));
                                break;
                            }
                        },
                    }
                }
                "navigate" => {
                    let mut map = Map::new();
                    let dm = step
                        .get("datamodel_type")
                        .and_then(Value::as_str)
                        .unwrap_or("Client");
                    map.insert("datamodel_type".into(), Value::String(dm.to_string()));
                    map.insert("studio_id".into(), Value::String(studio_id.to_string()));
                    for key in ["x", "y", "z", "instance_path", "speed_multiplier"] {
                        if let Some(v) = step.get(key) {
                            map.insert(key.into(), v.clone());
                        }
                    }
                    let res = call_cancellable(
                        client,
                        "character_navigation",
                        Value::Object(map),
                        cancel_rx,
                    )
                    .await;
                    match res {
                        None => {
                            cancelled = true;
                            break;
                        }
                        Some(r) => match check_tool_result(&r) {
                            Ok(_) => step_lines.push(format!("{}. navigate: ok", idx + 1)),
                            Err(err) => {
                                had_error = true;
                                step_lines.push(format!("{}. navigate: ERROR — {err}", idx + 1));
                                break;
                            }
                        },
                    }
                }
                other => {
                    had_error = true;
                    step_lines.push(format!("{}. unknown action '{other}'", idx + 1));
                    break;
                }
            }
        }
    }

    let mut console_lines: Vec<String> = Vec::new();
    let mut console_error: Option<String> = None;
    if !cancelled && include_console {
        if !owns_lease() {
            return lost();
        }
        let call_args = json!({ "studio_id": studio_id });
        if let Some(res) =
            call_cancellable(client, "get_console_output", call_args, cancel_rx).await
        {
            match check_tool_result(&res) {
                Ok(val) => {
                    console_lines = filter_console(&extract_text(&val), console_filter);
                }
                Err(err) => {
                    console_error = Some(err);
                }
            }
        } else {
            cancelled = true;
        }
    }

    let mut screenshot_error: Option<String> = None;
    if !cancelled && capture_screenshot {
        if !owns_lease() {
            return lost();
        }
        let call_args = json!({
            "capture_id": "playtest_final",
            "studio_id": studio_id,
        });
        if let Some(res) = call_cancellable(client, "screen_capture", call_args, cancel_rx).await {
            match check_tool_result(&res) {
                Ok(val) => {
                    collect_images(&val, &mut images);
                }
                Err(err) => {
                    screenshot_error = Some(err);
                }
            }
        } else {
            cancelled = true;
        }
    }

    // Always stop Play mode, even on error or cancellation.
    let stop_args = json!({
        "is_start": false,
        "studio_id": studio_id,
    });
    if !owns_lease() {
        return lost();
    }
    let stop_res = client.call_tool("start_stop_play", stop_args).await;
    let mut stop_error = check_tool_result(&stop_res).err();
    let mut play_stopped = stop_error.is_none();
    if stop_error.is_some() && client.probe_is_edit_mode(studio_id).await {
        stop_error = None;
        play_stopped = true;
    }
    if stop_error.is_some() {
        had_error = true;
    }

    if cancelled {
        return PlaytestOutcome {
            response: None,
            play_stopped,
        };
    }

    let elapsed = started.elapsed().as_secs_f64();
    let mut summary = String::new();
    summary.push_str(&format!(
        "Playtest {} in {:.2}s (studio: {studio_id}).",
        if had_error {
            "completed with errors"
        } else {
            "passed"
        },
        elapsed
    ));

    if !step_lines.is_empty() {
        summary.push_str("\nSteps:\n");
        for line in &step_lines {
            summary.push_str("  ");
            summary.push_str(line);
            summary.push('\n');
        }
    }

    if include_console {
        summary.push_str(&format!("\nConsole ({console_filter}):"));
        if let Some(err) = console_error {
            summary.push_str(&format!(" failed to fetch — {err}"));
        } else if console_lines.is_empty() {
            summary.push_str(" none");
        } else {
            summary.push('\n');
            for line in &console_lines {
                summary.push_str("  ");
                summary.push_str(line);
                summary.push('\n');
            }
        }
    }

    if let Some(err) = screenshot_error {
        summary.push_str(&format!("\nFinal screenshot failed: {err}"));
    }

    if let Some(err) = stop_error {
        summary.push_str(&format!(
            "\n[studio-queue] Warning: failed to stop Play mode cleanly — {err}"
        ));
    }

    if let Some(notice) = format_recent_edits_notice(recent_other_edits) {
        summary.push('\n');
        summary.push_str(&notice);
    }

    let mut content = vec![json!({ "type": "text", "text": summary.trim_end() })];
    content.extend(images);

    PlaytestOutcome {
        response: Some(json!({
            "content": content,
            "isError": had_error
        })),
        play_stopped,
    }
}

async fn sleep_cancellable(dur: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if *cancel_rx.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => true,
        _ = wait_cancelled(cancel_rx) => false,
    }
}

async fn call_cancellable(
    client: &InternalClient,
    name: &str,
    args: Value,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<Result<Value, String>> {
    if *cancel_rx.borrow() {
        return None;
    }
    tokio::select! {
        res = client.call_tool(name, args) => Some(res),
        _ = wait_cancelled(cancel_rx) => None,
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow() {
        if cancel_rx.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) fn check_tool_result(res: &Result<Value, String>) -> Result<Value, String> {
    match res {
        Err(e) => Err(e.clone()),
        Ok(val) => {
            if val.get("isError").and_then(Value::as_bool) == Some(true) {
                let msg = extract_text(val);
                Err(if msg.is_empty() {
                    "tool returned isError=true".to_string()
                } else {
                    msg
                })
            } else {
                Ok(val.clone())
            }
        }
    }
}

pub fn extract_text(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    parts.push(t);
                }
            }
        }
    }
    parts.join("\n")
}

fn collect_images(result: &Value, out: &mut Vec<Value>) -> usize {
    let mut count = 0;
    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            if item.get("type").and_then(Value::as_str) == Some("image") {
                out.push(item.clone());
                count += 1;
            }
        }
    }
    count
}

fn truncate_one_line(text: &str, max_chars: usize) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let truncated: String = first.chars().take(max_chars).collect();
    truncated
}

pub fn filter_console(raw: &str, filter: &str) -> Vec<String> {
    // Group each entry with any immediately following `Stack Begin .. Stack End` block so
    // Luau tracebacks stay intact and identical error+stack pairs deduplicate together.
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut in_stack = false;
    let mut stack_frames = 0usize;
    let mut last_line_kept = false;
    let mut pending_line: Option<String> = None;

    for line in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let lower = line.to_ascii_lowercase();
        if lower.contains("stack begin") {
            in_stack = true;
            stack_frames = 0;
            if last_line_kept {
                if let Some(prev) = blocks.last_mut() {
                    prev.push(line.to_string());
                } else {
                    blocks.push(vec![line.to_string()]);
                }
            } else if let Some(prev_line) = pending_line.take() {
                // Capture custom Luau `error("...")` messages that lack the literal word "error"
                // without attaching their stack trace to an earlier unrelated error block.
                blocks.push(vec![prev_line, line.to_string()]);
            } else {
                blocks.push(vec![line.to_string()]);
            }
            last_line_kept = false;
            continue;
        }
        if in_stack {
            if let Some(prev) = blocks.last_mut() {
                prev.push(line.to_string());
            }
            stack_frames += 1;
            if lower.contains("stack end") || stack_frames >= MAX_STACK_FRAMES {
                in_stack = false;
                pending_line = None;
                last_line_kept = false;
            }
            continue;
        }

        let keep = match filter {
            "all" => true,
            "warnings" => is_error_line(&lower) || is_warning_line(&lower),
            _ => is_error_line(&lower),
        };
        if keep {
            blocks.push(vec![line.to_string()]);
            last_line_kept = true;
            pending_line = None;
        } else {
            last_line_kept = false;
            pending_line = Some(line.to_string());
        }
    }

    let mut deduped: Vec<(Vec<String>, usize)> = Vec::new();
    for block in blocks {
        if let Some(entry) = deduped.iter_mut().find(|(b, _)| b == &block) {
            entry.1 += 1;
        } else {
            deduped.push((block, 1));
        }
    }

    let mut out = Vec::new();
    for (block, count) in deduped {
        for (i, line) in block.into_iter().enumerate() {
            if i == 0 && count > 1 {
                out.push(format!("{line} (x{count})"));
            } else {
                out.push(line);
            }
        }
    }

    if out.len() > MAX_CONSOLE_LINES {
        let omitted = out.len() - MAX_CONSOLE_LINES;
        out.truncate(MAX_CONSOLE_LINES);
        out.push(format!("... ({omitted} more console lines omitted)"));
    }
    out
}

fn is_error_line(lower: &str) -> bool {
    lower.contains("error")
        || lower.contains("exception")
        || lower.contains("failed")
        || lower.contains("stack begin")
        || lower.contains("stack end")
        || lower.contains("attempt to")
}

fn is_warning_line(lower: &str) -> bool {
    lower.contains("warn")
}

#[cfg(test)]
mod tests {
    use super::filter_console;

    #[test]
    fn filters_and_dedupes_console() {
        let raw =
            "Info: Booted\nWarn: Slow load\nError: Nil value\nError: Nil value\nError: Nil value\n";
        assert_eq!(filter_console(raw, "errors"), vec!["Error: Nil value (x3)"]);
        assert_eq!(
            filter_console(raw, "warnings"),
            vec!["Warn: Slow load", "Error: Nil value (x3)"]
        );
        assert_eq!(
            filter_console(raw, "all"),
            vec!["Info: Booted", "Warn: Slow load", "Error: Nil value (x3)"]
        );
    }

    #[test]
    fn preserves_luau_stack_traces_and_dedupes_blocks() {
        let raw = "\
Info: Booted
Workspace.Main:12: attempt to index nil with 'Name'
Stack Begin
Script 'Workspace.Main', Line 12
Script 'ReplicatedStorage.Util', Line 5 - function helper
Stack End
Workspace.Main:12: attempt to index nil with 'Name'
Stack Begin
Script 'Workspace.Main', Line 12
Script 'ReplicatedStorage.Util', Line 5 - function helper
Stack End
Workspace.Other:4: attempt to call a nil value
Stack Begin
Script 'Workspace.Other', Line 4
Stack End
";
        assert_eq!(
            filter_console(raw, "errors"),
            vec![
                "Workspace.Main:12: attempt to index nil with 'Name' (x2)",
                "Stack Begin",
                "Script 'Workspace.Main', Line 12",
                "Script 'ReplicatedStorage.Util', Line 5 - function helper",
                "Stack End",
                "Workspace.Other:4: attempt to call a nil value",
                "Stack Begin",
                "Script 'Workspace.Other', Line 4",
                "Stack End",
            ]
        );
    }

    #[test]
    fn custom_luau_error_with_stack_does_not_corrupt_earlier_error() {
        let raw = "\
Error: First failure
Info: Unrelated log
ServerScriptService.Health:42: player health invalid
Stack Begin
Script 'ServerScriptService.Health', Line 42
Stack End
";
        assert_eq!(
            filter_console(raw, "errors"),
            vec![
                "Error: First failure",
                "ServerScriptService.Health:42: player health invalid",
                "Stack Begin",
                "Script 'ServerScriptService.Health', Line 42",
                "Stack End",
            ]
        );
    }
}
