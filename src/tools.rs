use serde_json::{json, Value};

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
    "open_cloud_invoke",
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

pub fn classify_tool(name: &str, args: Option<&Value>) -> ToolClass {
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
    }
}
