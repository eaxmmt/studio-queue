//! The `playtest` tool as a state machine: it says what to ask Studio next and builds the final
//! report, while the proxy does the talking.

use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::console::Filter;
use crate::json::Fields as _;
use crate::queue::recent_edits_notice;
use crate::rpc::Reply;
use crate::state::EditRecord;
use crate::tools::first_line;

/// What the proxy waits for the result of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Start,
    Settle,
    Step(usize),
    Console,
    FinalShot,
    Stop,
}

/// What the proxy must do before it calls [`Playtest::advance`] again.
#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    Call { tool: &'static str, args: Value },
    Sleep(Duration),
    Stop,
}

/// How to report the step that runs now.
#[derive(Debug, Default)]
struct Step {
    kind: StepKind,
    label: String,
}

#[derive(Debug, Default, PartialEq)]
enum StepKind {
    Luau,
    Screenshot,
    Console,
    #[default]
    Other,
}

#[derive(Debug)]
pub(crate) struct Playtest {
    studio: String,
    args: Value,
    edits: Vec<EditRecord>,
    started: Instant,
    filter: Filter,
    stage: Stage,
    cancelled: bool,
    failed: bool,
    step: Step,
    /// The lines of the report about the steps so far.
    steps: Vec<String>,
    console: String,
    shot_error: Option<String>,
    images: Vec<Value>,
}

/// A number of seconds from an agent, one if it isn't there.
fn seconds(value: &Value) -> Duration {
    let seconds = value.as_f64().unwrap_or(1.0).clamp(0.0, 30.0);
    Duration::from_millis(
        Duration::from_secs_f64(seconds)
            .as_millis()
            .try_into()
            .unwrap_or(0),
    )
}

/// Copies those of `keys` that `from` has.
fn copy(from: &Value, keys: &[&str], to: &mut Map<String, Value>) {
    for key in keys {
        if let Some(value) = from.get(key) {
            to.insert((*key).to_owned(), value.clone());
        }
    }
}

impl Playtest {
    /// `edits` are what others changed lately, for the report.
    pub(crate) fn new(studio: String, args: Value, edits: Vec<EditRecord>) -> Self {
        Self {
            filter: Filter::named(args.text("console_filter")),
            studio,
            args,
            edits,
            started: Instant::now(),
            stage: Stage::Start,
            cancelled: false,
            failed: false,
            step: Step::default(),
            steps: Vec::new(),
            console: " none".to_owned(),
            shot_error: None,
            images: Vec::new(),
        }
    }

    pub(crate) fn studio(&self) -> &str {
        &self.studio
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Whether Studio has not said yet that Play started.
    pub(crate) fn is_starting(&self) -> bool {
        self.stage == Stage::Start
    }

    pub(crate) fn begin(&self) -> Next {
        self.call("start_stop_play", json!({ "is_start": true }))
    }

    /// A tool call for this Studio.
    fn call(&self, tool: &'static str, args: Value) -> Next {
        let mut all = Map::new();
        all.insert("studio_id".to_owned(), self.studio.clone().into());
        if let Value::Object(args) = args {
            all.extend(args);
        }
        Next::Call {
            tool,
            args: all.into(),
        }
    }

    fn start_step(&mut self, step: &Value, number: usize) -> Next {
        let action = step.text("action").unwrap_or_default();
        self.step = Step {
            kind: StepKind::Other,
            label: action.to_owned(),
        };
        let default_model = if action == "luau" { "Server" } else { "Client" };
        let model = step.text("datamodel_type").unwrap_or(default_model);
        let mut fields = Map::new();
        fields.insert("datamodel_type".to_owned(), model.into());
        let tool = match action {
            "wait" => {
                let pause = seconds(step.field("seconds"));
                self.step.label = format!("wait {:.2}s", pause.as_secs_f64());
                return Next::Sleep(pause);
            }
            "console" => {
                self.step.kind = StepKind::Console;
                return self.call("get_console_output", json!({}));
            }
            "luau" => {
                self.step = Step {
                    kind: StepKind::Luau,
                    label: format!("luau ({model})"),
                };
                let code = step.text("code").unwrap_or_default();
                fields.insert("code".to_owned(), code.into());
                "execute_luau"
            }
            "screenshot" => {
                self.step.kind = StepKind::Screenshot;
                let id = step.text("capture_id").map(str::to_owned);
                let id = id.unwrap_or_else(|| format!("playtest_{number}"));
                fields.insert("capture_id".to_owned(), id.into());
                copy(step, &["camera_position", "look_at_position"], &mut fields);
                "screen_capture"
            }
            "navigate" => {
                let keys = ["x", "y", "z", "instance_path", "speed_multiplier"];
                copy(step, &keys, &mut fields);
                "character_navigation"
            }
            "keyboard" | "mouse" => {
                fields.insert("actions".to_owned(), json!([]));
                copy(step, &["actions", "plugin_gui_id"], &mut fields);
                if action == "keyboard" {
                    "user_keyboard_input"
                } else {
                    "user_mouse_input"
                }
            }
            _ => {
                self.failed = true;
                self.steps
                    .push(format!("{number}. unknown action '{action}'"));
                return self.enter(Stage::Console);
            }
        };
        self.call(tool, fields.into())
    }

    /// Moves to `stage`, or past it if the agent didn't ask for it.
    fn enter(&mut self, stage: Stage) -> Next {
        self.stage = if self.cancelled { Stage::Stop } else { stage };
        match self.stage {
            Stage::Start => self.begin(),
            Stage::Settle => {
                let pause = seconds(self.args.field("wait_seconds"));
                if pause.is_zero() {
                    return self.enter(Stage::Step(0));
                }
                Next::Sleep(pause)
            }
            Stage::Step(index) => match self.args.field("steps").get(index).cloned() {
                Some(step) if !self.failed => self.start_step(&step, index + 1),
                _ => self.enter(Stage::Console),
            },
            Stage::Console if self.wants_console() => self.call("get_console_output", json!({})),
            Stage::Console => self.enter(Stage::FinalShot),
            Stage::FinalShot if self.args.field("capture_screenshot") == true => self.call(
                "screen_capture",
                json!({ "datamodel_type": "Client", "capture_id": "playtest_final" }),
            ),
            Stage::FinalShot => self.enter(Stage::Stop),
            Stage::Stop => Next::Stop,
        }
    }

    fn wants_console(&self) -> bool {
        self.args.field("include_console") != false
    }

    fn finish_step(&mut self, number: usize, reply: Reply) {
        let Reply { ok, text, images } = reply;
        let label = &self.step.label;
        if !ok {
            self.failed = true;
            self.steps
                .push(format!("{number}. {label}: ERROR — {text}"));
            return;
        }
        self.steps.push(match self.step.kind {
            StepKind::Luau if !text.is_empty() => {
                format!("{number}. {label}: ok — {}", first_line(&text, 160))
            }
            StepKind::Screenshot => {
                let count = images.len();
                let ending = if count == 1 { "" } else { "s" };
                self.images.extend(images);
                format!("{number}. {label}: ok ({count} image{ending})")
            }
            StepKind::Console => {
                let mut found = self.filter.apply(&text).join(" | ");
                if found.is_empty() {
                    "clean".clone_into(&mut found);
                }
                format!("{number}. console ({}): {found}", self.filter.name())
            }
            StepKind::Luau | StepKind::Other => format!("{number}. {label}: ok"),
        });
    }

    /// Takes the result of the last [`Next`] and moves on. A pause counts as an empty success.
    pub(crate) fn advance(&mut self, reply: Reply) -> Next {
        match self.stage {
            Stage::Start => self.enter(Stage::Settle),
            Stage::Settle => self.enter(Stage::Step(0)),
            Stage::Step(index) => {
                self.finish_step(index + 1, reply);
                self.enter(Stage::Step(index + 1))
            }
            Stage::Console => {
                if reply.ok {
                    let found = self.filter.apply(&reply.text);
                    if !found.is_empty() {
                        self.console = format!("\n  {}\n", found.join("\n  "));
                    }
                } else {
                    self.console = format!(" failed to fetch — {}", reply.text);
                }
                self.enter(Stage::FinalShot)
            }
            Stage::FinalShot => {
                if reply.ok {
                    self.images.extend(reply.images);
                } else {
                    self.shot_error = Some(reply.text);
                }
                self.enter(Stage::Stop)
            }
            Stage::Stop => Next::Stop,
        }
    }

    /// Skips to the stop. A start that was already sent is awaited first, so that the stop can't
    /// overtake it.
    pub(crate) fn cancel(&mut self) -> Option<Next> {
        self.cancelled = true;
        match self.stage {
            Stage::Start | Stage::Stop => None,
            _ => Some(self.enter(Stage::Stop)),
        }
    }

    /// The tool's result, once Studio stopped or refused to with `stop_error`.
    pub(crate) fn report(self, stop_error: Option<&str>) -> Value {
        let failed = self.failed || stop_error.is_some();
        let verdict = if failed {
            "completed with errors"
        } else {
            "passed"
        };
        let mut parts = vec![format!(
            "Playtest {verdict} in {:.2}s (studio: {}).",
            self.started.elapsed().as_secs_f64(),
            self.studio
        )];
        if !self.steps.is_empty() {
            parts.push(format!("\nSteps:\n  {}\n", self.steps.join("\n  ")));
        }
        if self.wants_console() {
            parts.push(format!(
                "\nConsole ({}):{}",
                self.filter.name(),
                self.console
            ));
        }
        if let Some(error) = &self.shot_error {
            parts.push(format!("\nFinal screenshot failed: {error}"));
        }
        if let Some(error) = stop_error {
            parts.push(format!(
                "\n[studio-queue] Warning: failed to stop Play mode cleanly — {error}"
            ));
        }
        if let Some(notice) = recent_edits_notice(&self.edits) {
            parts.push(format!("\n{notice}"));
        }
        let mut content = vec![json!({ "type": "text", "text": parts.concat().trim() })];
        content.extend(self.images);
        json!({ "content": content, "isError": failed })
    }
}

/// How `tools/list` describes the tool.
pub(crate) fn schema() -> Value {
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

    fn ok(text: &str) -> Reply {
        Reply {
            ok: true,
            text: text.to_owned(),
            images: Vec::new(),
        }
    }

    fn playtest(args: Value) -> Playtest {
        Playtest::new("s1".to_owned(), args, Vec::new())
    }

    fn tool(next: &Next) -> &str {
        match next {
            Next::Call { tool, .. } => tool,
            other => panic!("not a call: {other:?}"),
        }
    }

    #[test]
    fn a_playtest_runs_its_steps_collects_the_console_and_always_stops() {
        let steps = json!([{ "action": "luau", "code": "x()" }, { "action": "wait" }]);
        let mut run = playtest(json!({ "wait_seconds": 0, "steps": steps }));
        assert_eq!(tool(&run.advance(ok(""))), "execute_luau");
        assert_eq!(
            tool(&run.advance(Reply::failed("boom"))),
            "get_console_output"
        );
        assert_eq!(run.advance(ok("")), Next::Stop);
        let report = run.report(None);
        assert_eq!(report["isError"], true);
        let text = report["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Playtest completed with errors in 0.0"));
        assert!(text.contains("1. luau (Server): ERROR — boom"));
        assert!(text.contains("Console (errors): none"));
    }

    #[test]
    fn every_screenshot_names_the_data_model_that_studio_requires() {
        let mut test = playtest(json!({
            "wait_seconds": 0, "include_console": false, "capture_screenshot": true,
            "steps": [{ "action": "screenshot" }],
        }));
        for id in ["playtest_1", "playtest_final"] {
            let args = json!({ "studio_id": "s1", "datamodel_type": "Client", "capture_id": id });
            let tool = "screen_capture";
            assert_eq!(test.advance(ok("")), Next::Call { tool, args });
        }
        assert_eq!(test.advance(ok("")), Next::Stop);
    }

    #[test]
    fn a_cancelled_playtest_waits_for_the_start_before_it_stops() {
        let mut test = playtest(json!({}));
        assert_eq!(test.cancel(), None);
        assert_eq!(test.advance(ok("")), Next::Stop);
    }

    #[test]
    fn pauses_are_limited() {
        assert_eq!(seconds(&Value::Null), Duration::from_secs(1));
        assert_eq!(seconds(&json!(-5)), Duration::ZERO);
        assert_eq!(seconds(&json!(0.15)), Duration::from_millis(150));
        assert_eq!(seconds(&json!(1e300)), Duration::from_secs(30));
    }
}
