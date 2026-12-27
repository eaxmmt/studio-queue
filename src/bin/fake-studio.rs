//! A stand-in for Studio's MCP server, for the tests. It misbehaves as `MOCK_*` variables tell it to.

use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// What is going on in the fake Studio. The proxies of one test share it through a file, so that
/// anything the queue should have prevented ends up in `violations`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct World {
    playing: Vec<String>,
    edits: Vec<Edit>,
    ops: Vec<Op>,
    violations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Edit {
    studio: String,
    tag: String,
    /// All of the place if it is `""`.
    target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Op {
    studio: String,
    tag: String,
}

#[derive(Debug)]
struct Studio {
    tag: String,
    log: Option<PathBuf>,
    /// Replaces the answer to `get_studio_state`.
    state: Option<PathBuf>,
    shared: Option<PathBuf>,
    /// The file with the answer to `list_roblox_studios`.
    studios: Option<PathBuf>,
    fails_to_play: bool,
    /// Play cannot be stopped while this file exists.
    stuck: Option<PathBuf>,
    edit_delay: Duration,
    op_delay: Duration,
    /// The tool that makes it end with code 3.
    exits_on: Option<String>,
    /// Set once a request carried the protocol fields. Like Studio, every later one then needs them.
    modern: bool,
    /// Used without `shared`.
    own: World,
}

fn path(name: &str) -> Option<PathBuf> {
    env::var_os(name).map(PathBuf::from)
}

fn delay(name: &str) -> Duration {
    let ms = env::var(name).ok().and_then(|ms| ms.parse().ok());
    Duration::from_millis(ms.unwrap_or(0))
}

fn remove_first<T: PartialEq>(items: &mut Vec<T>, item: &T) {
    if let Some(index) = items.iter().position(|other| other == item) {
        items.remove(index);
    }
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn says(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
}

fn fails(why: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": why }], "isError": true })
}

impl World {
    fn begin_play(&mut self, tag: &str, studio: &str) {
        let mut violation = |what: &str| self.violations.push(format!("{tag}:{what}:{studio}"));
        if self.playing.iter().any(|other| other == studio) {
            violation("start_play_while_already_playing");
        }
        if self.edits.iter().any(|edit| edit.studio == studio) {
            violation("start_play_during_active_edit");
        }
        if self.ops.iter().any(|op| op.studio == studio) {
            violation("start_play_during_active_op");
        }
        self.playing.push(studio.to_owned());
    }

    fn begin_edit(&mut self, edit: &Edit) {
        let Edit {
            studio,
            tag,
            target,
        } = edit;
        if self.playing.contains(studio) {
            self.violations
                .push(format!("{tag}:edit_during_play:{studio}:{target}"));
        }
        let clashes = |other: &Edit| {
            other.studio == *studio
                && (other.target.is_empty() || target.is_empty() || other.target == *target)
        };
        if self.edits.iter().any(clashes) {
            self.violations
                .push(format!("{tag}:conflicting_edits:{studio}:{target}"));
        }
        self.edits.push(edit.clone());
    }
}

impl Studio {
    fn from_env() -> Self {
        Self {
            tag: env::var("MOCK_TAG").unwrap_or_default(),
            log: path("MOCK_LOG_FILE"),
            state: path("MOCK_STATE_FILE"),
            shared: path("MOCK_SHARED_STATE_FILE"),
            studios: path("MOCK_STUDIOS_FILE"),
            fails_to_play: env::var_os("MOCK_FAIL_PLAY_START").is_some(),
            stuck: path("MOCK_FAIL_PLAY_STOP_FILE"),
            edit_delay: delay("MOCK_EDIT_DELAY_MS"),
            op_delay: delay("MOCK_RUNTIME_OP_DELAY_MS"),
            exits_on: env::var("MOCK_EXIT_ON").ok(),
            modern: false,
            own: World::default(),
        }
    }

    /// Changes the world, under the lock of its file if it has one.
    fn change<R>(&mut self, change: impl FnOnce(&mut World) -> R) -> io::Result<R> {
        let Some(shared) = &self.shared else {
            return Ok(change(&mut self.own));
        };
        let lock = File::create(shared.with_extension("lock"))?;
        lock.lock()?;
        // The first one to look finds nothing.
        let raw = fs::read(shared).unwrap_or_default();
        let mut world = serde_json::from_slice(&raw).unwrap_or_default();
        let result = change(&mut world);
        fs::write(shared, serde_json::to_vec(&world)?)?;
        Ok(result)
    }

    fn write_log(&self, tool: &str, args: &Value) -> io::Result<()> {
        let Some(log) = &self.log else {
            return Ok(());
        };
        let mut log = File::options().create(true).append(true).open(log)?;
        log.write_all(format!("{}|{tool}|{args}\n", self.tag).as_bytes())
    }

    fn start_stop_play(&mut self, studio: &str, start: bool) -> io::Result<Value> {
        if start && self.fails_to_play {
            return Ok(fails("Studio failed to start play mode"));
        }
        if !start && self.stuck.as_ref().is_some_and(|stuck| stuck.exists()) {
            return Ok(fails("Studio failed to stop play mode"));
        }
        let tag = self.tag.clone();
        self.change(|world| {
            if start {
                world.begin_play(&tag, studio);
            } else {
                world.playing.retain(|other| other != studio);
            }
        })?;
        Ok(says(if start {
            "Play started"
        } else {
            "Play stopped"
        }))
    }

    fn edit(&mut self, studio: &str, target: &str) -> io::Result<()> {
        let edit = Edit {
            studio: studio.to_owned(),
            tag: self.tag.clone(),
            target: target.to_owned(),
        };
        self.change(|world| world.begin_edit(&edit))?;
        thread::sleep(self.edit_delay);
        self.change(|world| remove_first(&mut world.edits, &edit))
    }

    fn capture(&mut self, studio: &str) -> io::Result<Value> {
        let op = Op {
            studio: studio.to_owned(),
            tag: self.tag.clone(),
        };
        self.change(|world| world.ops.push(op.clone()))?;
        thread::sleep(self.op_delay);
        self.change(|world| remove_first(&mut world.ops, &op))?;
        let image = json!({ "type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png" });
        let text = json!({ "type": "text", "text": "Captured screenshot" });
        Ok(json!({ "content": [text, image], "isError": false }))
    }

    fn state_of(&mut self, studio: &str) -> io::Result<String> {
        let playing = "- Current Studio Mode: Play\n- Available DataModels: Client, Server";
        if let Some(state) = &self.state {
            // The test may be replacing the file right now.
            return Ok(fs::read_to_string(state).unwrap_or_else(|_| playing.to_owned()));
        }
        let plays = self.change(|world| world.playing.iter().any(|other| other == studio))?;
        let editing = "- Current Studio Mode: Edit";
        Ok(if plays { playing } else { editing }.to_owned())
    }

    /// The result of a `tools/call`.
    fn call(&mut self, tool: &str, args: &Value) -> io::Result<Value> {
        self.write_log(tool, args)?;
        let studio = text_of(args, "studio_id");
        Ok(match tool {
            "start_stop_play" => {
                self.start_stop_play(studio, args.get("is_start") == Some(&Value::Bool(true)))?
            }
            "execute_luau" => {
                if text_of(args, "datamodel_type") == "Edit" {
                    self.edit(studio, "")?;
                }
                let code = text_of(args, "code");
                if code.contains("FAIL_LUAU") {
                    fails("Luau runtime error: FAIL_LUAU")
                } else {
                    says(&format!("ok: {code}"))
                }
            }
            "multi_edit" => {
                // One spelling for each script. The queue has its own version of this, which is
                // under test.
                let script = text_of(args, "file_path").to_lowercase();
                let script = script.replace(['/', '\\'], ".");
                self.edit(studio, script.trim_start_matches("game."))?;
                says("Edit applied")
            }
            "subagent" => {
                thread::sleep(self.op_delay);
                says("done")
            }
            "screen_capture" => self.capture(studio)?,
            "get_console_output" => says(
                "Info: Booted\nWarn: Minor warning\nError: Attempt to index nil\nError: Attempt to index nil\n",
            ),
            "get_studio_state" => says(&self.state_of(studio)?),
            "list_roblox_studios" if let Some(studios) = &self.studios => {
                says(&fs::read_to_string(studios).unwrap_or_default())
            }
            _ => says(&format!("ok:{tool}")),
        })
    }

    /// What a request gets back: a result, or an error.
    fn answer(&mut self, request: &Value) -> io::Result<(&'static str, Value)> {
        let none = Value::Null;
        let params = request.get("params").unwrap_or(&none);
        let complete = has_protocol_fields(params);
        self.modern |= complete;
        if self.modern && !complete {
            let message = "request _meta is missing or has malformed required fields";
            return Ok(("error", json!({ "code": -32602, "message": message })));
        }
        let result = match text_of(request, "method") {
            "initialize" => json!({
                "protocolVersion": "2024-11-05",
                "serverInfo": { "name": "fake-studio", "version": "0.1.0" },
                "capabilities": { "tools": {} },
            }),
            "tools/list" => {
                let tools = [
                    "start_stop_play",
                    "execute_luau",
                    "multi_edit",
                    "script_read",
                ]
                .map(|name| json!({ "name": name, "inputSchema": { "type": "object" } }));
                json!({ "tools": tools })
            }
            "tools/call" => {
                let args = params.get("arguments").unwrap_or(&none);
                self.call(text_of(params, "name"), args)?
            }
            _ => json!({}),
        };
        Ok(("result", result))
    }
}

/// Whether a request has what clients send since MCP 2026-07-28.
fn has_protocol_fields(params: &Value) -> bool {
    let Some(meta) = params.get("_meta") else {
        return false;
    };
    let capabilities = meta.get("io.modelcontextprotocol/clientCapabilities");
    capabilities.is_some_and(Value::is_object)
        && !text_of(meta, "io.modelcontextprotocol/protocolVersion").is_empty()
}

fn main() -> io::Result<ExitCode> {
    let mut studio = Studio::from_env();
    for line in io::stdin().lock().lines() {
        let Ok(request) = serde_json::from_str::<Value>(&line?) else {
            continue;
        };
        let Some(id) = request.get("id") else {
            continue;
        };
        let tool = request.pointer("/params/name").and_then(Value::as_str);
        if tool.is_some() && tool == studio.exits_on.as_deref() {
            return Ok(ExitCode::from(3));
        }
        let (kind, content) = studio.answer(&request)?;
        let mut answer = serde_json::Map::new();
        answer.insert("jsonrpc".to_owned(), "2.0".into());
        answer.insert("id".to_owned(), id.clone());
        answer.insert(kind.to_owned(), content);
        let mut out = io::stdout().lock();
        out.write_all(format!("{}\n", Value::from(answer)).as_bytes())?;
        out.flush()?;
    }
    Ok(ExitCode::SUCCESS)
}
