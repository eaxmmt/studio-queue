use serde_json::{json, Value};

use crate::queue::EditScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolClass {
    NonBlocking,
    PlayStart,
    PlayStop,
    Playtest,
    Edit,
    RuntimeBlocking,
}

const NON_BLOCKING_TOOLS: &[&str] = &[
    "list_roblox_studios",
    "get_studio_state",
    "list_roblox_skills",
    "get_roblox_skill",
    "create_skill",
    "edit_skill",
    "get_best_practices",
    "search_asset",
    "skill",
    "http_get",
    "submit_feedback",
    "store_image",
    "upload_image",
    "wait_job_finished",
    "script_read",
    "script_grep",
    "script_search",
    "list_place",
    "list_plugin_actions",
    "list_plugin_guis",
];

const EDIT_TOOLS: &[&str] = &[
    "open_cloud_invoke",
    "multi_edit",
    "insert_asset",
    "save_place",
    "open_place",
    "close_place",
    "generate_scene",
    "generate_procedural_model",
    "generate_mesh",
    "generate_material",
    "generate_texture",
    "generate_avatar",
    "generate_animation",
    "auto_setup_avatar",
    "segment_mesh",
];

pub(crate) fn observer_read(name: &str, args: Option<&Value>) -> bool {
    match name {
        "get_console_output" | "search_game_tree" | "inspect_instance" => true,
        "screen_capture" => args.is_none_or(|args| {
            args.as_object()
                .is_some_and(|map| map.keys().all(|k| k == "studio_id"))
        }),
        _ => false,
    }
}

pub fn classify_tool(name: &str, args: Option<&Value>) -> ToolClass {
    if name == "subagent" {
        return ToolClass::PlayStart;
    }
    if name == "playtest" {
        return ToolClass::Playtest;
    }
    if name == "start_stop_play" {
        return match args
            .and_then(|a| a.get("is_start"))
            .and_then(Value::as_bool)
        {
            Some(true) => ToolClass::PlayStart,
            Some(false) => ToolClass::PlayStop,
            None => ToolClass::RuntimeBlocking,
        };
    }
    if NON_BLOCKING_TOOLS.contains(&name) {
        return ToolClass::NonBlocking;
    }
    if name == "execute_luau" {
        let dm = args
            .and_then(|a| a.get("datamodel_type"))
            .and_then(Value::as_str);
        return if dm == Some("Edit") {
            ToolClass::Edit
        } else {
            ToolClass::RuntimeBlocking
        };
    }
    if EDIT_TOOLS.contains(&name) {
        return ToolClass::Edit;
    }
    ToolClass::RuntimeBlocking
}

pub fn extract_optional_studio_id(args: Option<&Value>) -> Option<String> {
    args.and_then(|a| a.get("studio_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub fn extract_studio_id(args: Option<&Value>) -> String {
    extract_optional_studio_id(args).unwrap_or_else(|| "default".to_string())
}

pub fn extract_edit_target(name: &str, args: Option<&Value>) -> String {
    if name == "multi_edit" {
        if let Some(path) = args
            .and_then(|a| a.get("file_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return path.to_string();
        }
    }
    if name == "execute_luau" {
        if let Some(code) = args.and_then(|a| a.get("code")).and_then(Value::as_str) {
            if let Some(line) = code.lines().map(str::trim).find(|l| !l.is_empty()) {
                let truncated: String = line.chars().take(60).collect();
                return truncated;
            }
        }
    }
    name.to_string()
}

pub fn extract_edit_scope(name: &str, args: Option<&Value>) -> EditScope {
    if name == "multi_edit"
        && args
            .and_then(|a| a.get("file_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    {
        EditScope::Script
    } else {
        EditScope::Exclusive
    }
}

pub fn normalize_edit_target(target: &str) -> String {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudioMode {
    Edit,
    Play,
    Unknown,
}

fn contains_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == word)
}

fn parse_mode_str(val: &str) -> StudioMode {
    let lower = val.trim().to_ascii_lowercase();
    let has_edit = contains_word(&lower, "edit");
    let has_play = contains_word(&lower, "play")
        || contains_word(&lower, "playing")
        || contains_word(&lower, "playtest")
        || contains_word(&lower, "run")
        || contains_word(&lower, "running");
    match (has_edit, has_play) {
        (true, false) => StudioMode::Edit,
        (false, true) => StudioMode::Play,
        _ => StudioMode::Unknown,
    }
}

fn parse_studio_mode_json(val: &Value) -> Option<StudioMode> {
    let obj = val.as_object()?;
    let mut mode_signal: Option<StudioMode> = None;
    let mut dm_edit = false;
    let mut dm_play = false;

    for (k, v) in obj {
        let key = k.to_ascii_lowercase();
        if key == "mode"
            || key == "studio_mode"
            || key == "current_studio_mode"
            || key == "studiomode"
            || key == "currentstudiomode"
        {
            if let Some(s) = v.as_str() {
                let parsed = parse_mode_str(s);
                if parsed != StudioMode::Unknown {
                    mode_signal = Some(parsed);
                }
            }
        } else if key == "is_playing"
            || key == "isplaying"
            || key == "playing"
            || key == "in_play_mode"
            || key == "inplaymode"
        {
            if let Some(b) = v.as_bool() {
                mode_signal = Some(if b {
                    StudioMode::Play
                } else {
                    StudioMode::Edit
                });
            }
        } else if key.contains("datamodel") {
            if let Some(arr) = v.as_array() {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        let lower = s.to_ascii_lowercase();
                        if contains_word(&lower, "client") || contains_word(&lower, "server") {
                            dm_play = true;
                        }
                        if contains_word(&lower, "edit") {
                            dm_edit = true;
                        }
                    }
                }
            } else if let Some(s) = v.as_str() {
                let lower = s.to_ascii_lowercase();
                if contains_word(&lower, "client") || contains_word(&lower, "server") {
                    dm_play = true;
                }
                if contains_word(&lower, "edit") {
                    dm_edit = true;
                }
            }
        }
    }

    match mode_signal {
        Some(StudioMode::Play) => Some(StudioMode::Play),
        Some(StudioMode::Edit) => Some(if dm_play {
            StudioMode::Unknown
        } else {
            StudioMode::Edit
        }),
        _ => {
            if dm_play {
                Some(StudioMode::Play)
            } else if dm_edit {
                Some(StudioMode::Edit)
            } else {
                None
            }
        }
    }
}

/// Parses Roblox Studio's `get_studio_state` text or JSON output into a [`StudioMode`].
/// Conservative on ambiguity or unrecognized output: returns [`StudioMode::Unknown`].
pub fn parse_studio_mode(text: &str) -> StudioMode {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return StudioMode::Unknown;
    }

    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if let Some(mode) = parse_studio_mode_json(&val) {
                return mode;
            }
        }
    }

    let mut saw_edit = false;
    let mut saw_play = false;
    let mut dm_edit = false;
    let mut dm_play = false;

    for raw_line in trimmed.lines() {
        let line = raw_line.trim().trim_start_matches(['-', '*', '•']).trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if let Some((key, val)) = lower.split_once(':') {
            let key = key.trim();
            let val = val.trim();
            if key.contains("datamodel") || key.contains("data model") {
                if contains_word(val, "client") || contains_word(val, "server") {
                    dm_play = true;
                }
                if contains_word(val, "edit") {
                    dm_edit = true;
                }
            } else if contains_word(key, "mode") {
                match parse_mode_str(val) {
                    StudioMode::Edit => saw_edit = true,
                    StudioMode::Play => saw_play = true,
                    StudioMode::Unknown => {}
                }
            } else if key.contains("playing") {
                if contains_word(val, "true") || contains_word(val, "yes") {
                    saw_play = true;
                } else if contains_word(val, "false") || contains_word(val, "no") {
                    saw_edit = true;
                }
            }
        } else {
            if lower.contains("in edit mode") || lower.contains("mode is edit") {
                saw_edit = true;
            }
            if lower.contains("in play mode")
                || lower.contains("mode is play")
                || lower.contains("currently playing")
            {
                saw_play = true;
            }
        }
    }

    match (saw_edit, saw_play) {
        (false, true) => StudioMode::Play,
        (true, false) => {
            if dm_play {
                StudioMode::Unknown
            } else {
                StudioMode::Edit
            }
        }
        (true, true) => StudioMode::Unknown,
        (false, false) => {
            if dm_play {
                StudioMode::Play
            } else if dm_edit {
                StudioMode::Edit
            } else {
                StudioMode::Unknown
            }
        }
    }
}

pub fn playtest_tool_schema() -> Value {
    json!({
        "name": "playtest",
        "description": "Run an atomic queued Roblox Studio playtest session: starts Play mode, executes optional steps, collects filtered console output and screenshots, and always stops Play mode when finished.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "studio_id": {
                    "type": "string",
                    "description": "Target Roblox Studio instance ID. Call list_roblox_studios to get available Studio IDs."
                },
                "wait_seconds": {
                    "type": "number",
                    "description": "Seconds to wait after starting Play mode before running steps (default 1.0, clamped 0..30)."
                },
                "steps": {
                    "type": "array",
                    "description": "Optional sequence of actions to run during Play mode.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "action": {
                                "type": "string",
                                "enum": ["luau", "wait", "screenshot", "console", "keyboard", "mouse", "navigate"]
                            },
                            "code": { "type": "string" },
                            "datamodel_type": { "type": "string", "enum": ["Client", "Server", "Edit"] },
                            "seconds": { "type": "number" },
                            "capture_id": { "type": "string" },
                            "camera_position": { "type": "array", "items": { "type": "number" } },
                            "look_at_position": { "type": "array", "items": { "type": "number" } },
                            "actions": { "type": "array" },
                            "plugin_gui_id": { "type": "string" },
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "z": { "type": "number" },
                            "instance_path": { "type": "string" },
                            "speed_multiplier": { "type": "number" }
                        },
                        "required": ["action"]
                    }
                },
                "include_console": {
                    "type": "boolean",
                    "description": "Fetch console output before stopping (default true)."
                },
                "console_filter": {
                    "type": "string",
                    "enum": ["errors", "warnings", "all"],
                    "description": "Console severity filter (default 'errors')."
                },
                "capture_screenshot": {
                    "type": "boolean",
                    "description": "Take a final screenshot before stopping (default false)."
                }
            },
            "required": ["studio_id"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_tools_correctly() {
        assert_eq!(classify_tool("script_read", None), ToolClass::NonBlocking);
        assert_eq!(
            classify_tool("get_best_practices", None),
            ToolClass::NonBlocking
        );
        assert_eq!(
            classify_tool("list_roblox_studios", None),
            ToolClass::NonBlocking
        );
        assert_eq!(classify_tool("list_place", None), ToolClass::NonBlocking);
        assert_eq!(
            classify_tool("list_plugin_actions", None),
            ToolClass::NonBlocking
        );
        assert_eq!(
            classify_tool("list_plugin_guis", None),
            ToolClass::NonBlocking
        );
        assert_eq!(
            classify_tool("start_stop_play", Some(&json!({"is_start": true}))),
            ToolClass::PlayStart
        );
        assert_eq!(
            classify_tool("start_stop_play", Some(&json!({"is_start": false}))),
            ToolClass::PlayStop
        );
        assert_eq!(classify_tool("playtest", None), ToolClass::Playtest);
        assert_eq!(
            classify_tool("execute_luau", Some(&json!({"datamodel_type": "Edit"}))),
            ToolClass::Edit
        );
        assert_eq!(
            classify_tool("execute_luau", Some(&json!({"datamodel_type": "Server"}))),
            ToolClass::RuntimeBlocking
        );
        assert_eq!(classify_tool("multi_edit", None), ToolClass::Edit);
        assert_eq!(classify_tool("generate_animation", None), ToolClass::Edit);
        assert_eq!(
            classify_tool("screen_capture", None),
            ToolClass::RuntimeBlocking
        );
    }

    #[test]
    fn extracts_studio_id_and_edit_target() {
        assert_eq!(extract_optional_studio_id(None), None);
        assert_eq!(
            extract_optional_studio_id(Some(&json!({"studio_id": "  "}))),
            None
        );
        assert_eq!(
            extract_optional_studio_id(Some(&json!({"studio_id": "studio-1"}))),
            Some("studio-1".to_string())
        );
        assert_eq!(extract_studio_id(None), "default");
        assert_eq!(
            extract_studio_id(Some(&json!({"studio_id": "  "}))),
            "default"
        );
        assert_eq!(
            extract_studio_id(Some(&json!({"studio_id": "studio-1"}))),
            "studio-1"
        );
        assert_eq!(
            extract_edit_target(
                "multi_edit",
                Some(&json!({"file_path": "Server/Main.luau"}))
            ),
            "Server/Main.luau"
        );
        assert_eq!(
            extract_edit_target(
                "execute_luau",
                Some(&json!({"code": "\n  print('hi')\nprint('bye')"}))
            ),
            "print('hi')"
        );
        assert_eq!(
            extract_edit_scope(
                "multi_edit",
                Some(&json!({"file_path": "game.ServerScriptService.Main"}))
            ),
            EditScope::Script
        );
        assert_eq!(extract_edit_scope("multi_edit", None), EditScope::Exclusive);
        assert_eq!(
            extract_edit_scope("execute_luau", Some(&json!({"datamodel_type": "Edit"}))),
            EditScope::Exclusive
        );
        assert_eq!(
            normalize_edit_target("game.ServerScriptService.Main"),
            normalize_edit_target("ServerScriptService/Main")
        );
        assert_eq!(
            normalize_edit_target("  Game\\ReplicatedStorage\\Util  "),
            "replicatedstorage.util"
        );
    }

    #[test]
    fn parses_varied_studio_mode_formats() {
        assert_eq!(
            parse_studio_mode("- Current Studio Mode: Edit"),
            StudioMode::Edit
        );
        assert_eq!(
            parse_studio_mode(
                "- Current Studio Mode: Play\n- Available DataModels: Client, Server"
            ),
            StudioMode::Play
        );
        assert_eq!(
            parse_studio_mode("Studio Mode: edit\nAvailable DataModels: Edit"),
            StudioMode::Edit
        );
        assert_eq!(
            parse_studio_mode("Available DataModels: Edit"),
            StudioMode::Edit
        );
        assert_eq!(
            parse_studio_mode("Available DataModels: Client, Server"),
            StudioMode::Play
        );
        assert_eq!(
            parse_studio_mode(
                r#"{"current_studio_mode": "Edit", "available_datamodels": ["Edit"]}"#
            ),
            StudioMode::Edit
        );
        assert_eq!(
            parse_studio_mode(r#"{"is_playing": true}"#),
            StudioMode::Play
        );
        assert_eq!(
            parse_studio_mode("Studio is currently in Edit mode."),
            StudioMode::Edit
        );
        assert_eq!(
            parse_studio_mode("Studio is currently in Play mode."),
            StudioMode::Play
        );
        assert_eq!(
            parse_studio_mode("Current Studio Mode: Edit\nAvailable DataModels: Client, Server"),
            StudioMode::Unknown
        );
        assert_eq!(
            parse_studio_mode("Error: studio not connected"),
            StudioMode::Unknown
        );
    }
}
