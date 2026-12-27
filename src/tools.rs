//! What each Studio tool needs from the queue, and how to read Studio's replies.

use serde_json::Value;

use crate::json::Fields as _;
use crate::state::EditScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolClass {
    NonBlocking,
    PlayStart,
    PlayStop,
    Playtest,
    Edit,
    Runtime,
}

pub(crate) fn classify(name: &str, args: &Value) -> ToolClass {
    match name {
        "subagent" => ToolClass::PlayStart,
        "playtest" => ToolClass::Playtest,
        "start_stop_play" => match args.field("is_start").as_bool() {
            Some(true) => ToolClass::PlayStart,
            Some(false) => ToolClass::PlayStop,
            None => ToolClass::Runtime,
        },
        "execute_luau" if args.field("datamodel_type") == "Edit" => ToolClass::Edit,
        "list_roblox_studios"
        | "get_studio_state"
        | "list_roblox_skills"
        | "get_roblox_skill"
        | "create_skill"
        | "edit_skill"
        | "get_best_practices"
        | "search_asset"
        | "skill"
        | "http_get"
        | "submit_feedback"
        | "store_image"
        | "upload_image"
        | "wait_job_finished"
        | "script_read"
        | "script_grep"
        | "script_search"
        | "list_place"
        | "list_plugin_actions"
        | "list_plugin_guis" => ToolClass::NonBlocking,
        "open_cloud_invoke"
        | "multi_edit"
        | "insert_asset"
        | "save_place"
        | "open_place"
        | "close_place"
        | "generate_scene"
        | "generate_procedural_model"
        | "generate_mesh"
        | "generate_material"
        | "generate_texture"
        | "generate_avatar"
        | "generate_animation"
        | "auto_setup_avatar"
        | "segment_mesh" => ToolClass::Edit,
        _ => ToolClass::Runtime,
    }
}

/// Reads that an observer may make during another agent's Play session.
pub(crate) fn is_observer_read(name: &str, args: &Value) -> bool {
    match name {
        "get_console_output" | "search_game_tree" | "inspect_instance" => true,
        // Anything else, such as a camera position, would disturb the session.
        "screen_capture" => match args {
            Value::Null => true,
            Value::Object(fields) => fields
                .keys()
                .all(|key| matches!(&**key, "studio_id" | "capture_id" | "datamodel_type")),
            _ => false,
        },
        _ => false,
    }
}

/// The `studio_id` argument, unless it is empty.
pub(crate) fn studio_of(args: &Value) -> Option<&str> {
    let id = args.text("studio_id")?.trim();
    (!id.is_empty()).then_some(id)
}

fn file_path(args: &Value) -> &str {
    args.text("file_path").unwrap_or_default().trim()
}

pub(crate) fn edit_scope(name: &str, args: &Value) -> EditScope {
    if name == "multi_edit" && !file_path(args).is_empty() {
        EditScope::Script
    } else {
        EditScope::Exclusive
    }
}

pub(crate) fn edit_target(name: &str, args: &Value) -> String {
    let target = match name {
        "multi_edit" => file_path(args).to_owned(),
        "execute_luau" => first_line(args.text("code").unwrap_or_default(), 60),
        _ => String::new(),
    };
    if target.is_empty() {
        name.to_owned()
    } else {
        target
    }
}

/// The first line of `text` that isn't blank, trimmed and cut to `max_chars` characters.
pub(crate) fn first_line(text: &str, max_chars: usize) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    line.unwrap_or_default().chars().take(max_chars).collect()
}

/// One spelling for each script path: `game.` dropped, dots between parts, lower case.
pub(crate) fn normalize_edit_target(target: &str) -> String {
    let lower = target.trim().to_ascii_lowercase();
    let parts: Vec<&str> = lower
        .split(['.', '/', '\\'])
        .filter(|part| !part.is_empty())
        .collect();
    match parts.as_slice() {
        ["game", rest @ ..] if !rest.is_empty() => rest.join("."),
        all => all.join("."),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StudioMode {
    Edit,
    Play,
    Unknown,
}

/// What the lines of a state report say, before weighing them.
#[derive(Debug, Default)]
struct ModeSigns {
    /// It says that Studio is in Edit mode, or in Play mode.
    mode: Signs,
    /// It lists the data model of Edit mode, or those of Play mode.
    data_model: Signs,
}

#[derive(Debug, Default)]
struct Signs {
    edit: bool,
    play: bool,
}

fn has_word(text: &str, wanted: &[&str]) -> bool {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| wanted.iter().any(|want| word.eq_ignore_ascii_case(want)))
}

impl ModeSigns {
    fn read(&mut self, key: &str, value: &str) {
        let key = key.to_ascii_lowercase();
        let says = |wanted| has_word(value, wanted);
        if key.contains("datamodel") || key.contains("data model") {
            self.data_model.play |= says(&["client", "server"]);
            self.data_model.edit |= says(&["edit"]);
        } else if ["playing", "play_mode", "playmode"]
            .iter()
            .any(|name| key.contains(name))
        {
            self.mode.play |= says(&["true", "yes"]);
            self.mode.edit |= says(&["false", "no"]);
        } else if key.contains("mode") {
            let edit = says(&["edit"]);
            let play = says(&["play", "playing", "playtest", "run", "running"]);
            self.mode.edit |= edit && !play;
            self.mode.play |= play && !edit;
        }
    }

    fn verdict(&self) -> StudioMode {
        match (&self.mode, &self.data_model) {
            // An "Edit" label beside live Client or Server data models is a contradiction, not an
            // answer.
            (Signs { edit: true, play }, models) if *play || models.play => StudioMode::Unknown,
            (Signs { edit: true, .. }, _) => StudioMode::Edit,
            (Signs { play: true, .. }, _) | (_, Signs { play: true, .. }) => StudioMode::Play,
            (_, Signs { edit: true, .. }) => StudioMode::Edit,
            _ => StudioMode::Unknown,
        }
    }
}

/// Reads `get_studio_state` text or JSON. Anything unclear is `Unknown`.
pub(crate) fn parse_studio_mode(text: &str) -> StudioMode {
    let mut signs = ModeSigns::default();
    if let Ok(Value::Object(fields)) = serde_json::from_str(text.trim()) {
        for (key, value) in &fields {
            signs.read(key, &value.to_string());
        }
        return signs.verdict();
    }
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':') {
            signs.read(key, value);
            continue;
        }
        let line = line.to_ascii_lowercase();
        let says = |phrases: &[&str]| phrases.iter().any(|phrase| line.contains(phrase));
        signs.mode.edit |= says(&["in edit mode", "mode is edit"]);
        signs.mode.play |= says(&["in play mode", "mode is play", "currently playing"]);
    }
    signs.verdict()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn tools_are_classified_by_what_they_touch() {
        let none = Value::Null;
        assert_eq!(classify("script_read", &none), ToolClass::NonBlocking);
        let start = json!({"is_start": true});
        assert_eq!(classify("start_stop_play", &start), ToolClass::PlayStart);
        let stop = json!({"is_start": false});
        assert_eq!(classify("start_stop_play", &stop), ToolClass::PlayStop);
        assert_eq!(classify("start_stop_play", &none), ToolClass::Runtime);
        assert_eq!(classify("playtest", &none), ToolClass::Playtest);
        assert_eq!(classify("subagent", &none), ToolClass::PlayStart);
        let edit = json!({"datamodel_type": "Edit"});
        assert_eq!(classify("execute_luau", &edit), ToolClass::Edit);
        let server = json!({"datamodel_type": "Server"});
        assert_eq!(classify("execute_luau", &server), ToolClass::Runtime);
        assert_eq!(classify("multi_edit", &none), ToolClass::Edit);
        assert_eq!(classify("screen_capture", &none), ToolClass::Runtime);
        assert_eq!(classify("", &none), ToolClass::Runtime);
    }

    #[test]
    fn edit_targets_compare_by_script_and_not_by_spelling() {
        let dotted = normalize_edit_target("game.ServerScriptService.Main");
        assert_eq!(dotted, normalize_edit_target("ServerScriptService/Main"));
        let slashed = normalize_edit_target("  Game\\ReplicatedStorage\\Util  ");
        assert_eq!(slashed, "replicatedstorage.util");
        assert_eq!(normalize_edit_target("game"), "game");
        assert_eq!(
            first_line("\n  print('hi')\nprint('bye')", 60),
            "print('hi')"
        );
    }

    #[test]
    fn studio_mode_is_read_from_every_known_report_format() {
        for (text, mode) in [
            ("- Current Studio Mode: Edit", StudioMode::Edit),
            (
                "- Current Studio Mode: Play\n- Available DataModels: Client, Server",
                StudioMode::Play,
            ),
            (
                "Studio Mode: edit\nAvailable DataModels: Edit",
                StudioMode::Edit,
            ),
            ("Available DataModels: Edit", StudioMode::Edit),
            ("Available DataModels: Client, Server", StudioMode::Play),
            (
                r#"{"current_studio_mode": "Edit", "available_datamodels": ["Edit"]}"#,
                StudioMode::Edit,
            ),
            (r#"{"is_playing": true}"#, StudioMode::Play),
            ("Studio is currently in Edit mode.", StudioMode::Edit),
            ("Studio is currently in Play mode.", StudioMode::Play),
            (
                "Current Studio Mode: Edit\nAvailable DataModels: Client, Server",
                StudioMode::Unknown,
            ),
            ("Mode: Edit\nIs playing: true", StudioMode::Unknown),
            ("Error: studio not connected", StudioMode::Unknown),
        ] {
            assert_eq!(parse_studio_mode(text), mode, "{text}");
        }
    }
}
