//! Drives a real `studio-queue` process the way an MCP client does.

use std::fs;
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::TempDir;

const REPLY: Duration = Duration::from_secs(10);

pub(crate) const FAKE_STUDIO: &str = env!("CARGO_BIN_EXE_fake-studio");

/// The program under test: `STUDIO_QUEUE_TEST_BIN`, or else this build.
pub(crate) fn program() -> PathBuf {
    let given = std::env::var_os("STUDIO_QUEUE_TEST_BIN");
    given.map_or_else(|| env!("CARGO_BIN_EXE_studio-queue").into(), PathBuf::from)
}

pub(crate) fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// Waits until `look` finds something.
pub(crate) fn wait_for<T>(what: &str, mut look: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(started.elapsed() < REPLY, "never happened: {what}");
        thread::sleep(ms(5));
    }
}

/// Stops the program and waits for it, however the test ends.
#[derive(Debug)]
pub(crate) struct Program {
    pub(crate) child: Child,
    lines: Receiver<String>,
}

impl Drop for Program {
    fn drop(&mut self) {
        // It may have ended already.
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

impl Program {
    /// Starts it in a console of its own, so that Ctrl-Break can reach it alone.
    pub(crate) fn start(mut command: Command) -> Self {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.stderr(Stdio::null()).spawn().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The next line, if one comes in time.
    pub(crate) fn line(&self, within: Duration) -> Option<String> {
        self.lines.recv_timeout(within).ok()
    }

    /// Everything it says until it ends.
    pub(crate) fn rest(&self) -> Vec<String> {
        self.lines.iter().collect()
    }

    /// Waits until it says a line with `text` in it, and returns that line.
    pub(crate) fn says(&self, text: &str) -> String {
        let deadline = Instant::now() + REPLY;
        while let Some(line) = self.line(deadline.saturating_duration_since(Instant::now())) {
            if line.contains(text) {
                return line;
            }
        }
        panic!("it never said {text}");
    }

    /// Waits until it ended by itself, and with success.
    pub(crate) fn must_end(&mut self) {
        let status: ExitStatus = wait_for("the program ends", || self.child.try_wait().unwrap());
        assert!(status.success(), "{status}");
    }

    /// Presses Ctrl-Break in its console. Unlike Ctrl-C, it works even if the tests run in a shell
    /// that ignores it.
    #[cfg(windows)]
    pub(crate) fn press_ctrl_break(&self) {
        // The console tells everyone attached to it, so the sender has to ignore it.
        let script = r#"
            Add-Type -TypeDefinition @"
                using System.Runtime.InteropServices;
                public static class Keys {
                    delegate bool Handler(uint key);
                    [DllImport("kernel32")] static extern bool FreeConsole();
                    [DllImport("kernel32")] static extern bool AttachConsole(uint pid);
                    [DllImport("kernel32")] static extern bool SetConsoleCtrlHandler(Handler handler, bool add);
                    [DllImport("kernel32")] static extern bool GenerateConsoleCtrlEvent(uint key, uint group);
                    static readonly Handler ignore = key => true;
                    public static bool Press(uint pid) {
                        FreeConsole();
                        bool sent = AttachConsole(pid) && SetConsoleCtrlHandler(ignore, true) && GenerateConsoleCtrlEvent(1, 0);
                        System.Threading.Thread.Sleep(300);
                        return sent;
                    }
                }
"@
            if (-not [Keys]::Press(PID)) { exit 1 }
        "#;
        let script = script.replace("PID", &self.child.id().to_string());
        let mut shell = Command::new("powershell.exe");
        shell.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        let sent = shell.output().unwrap();
        assert!(sent.status.success(), "{sent:?}");
    }
}

/// The folder of one test: its queues, and the files of its fake Studio.
#[derive(Debug)]
pub(crate) struct Rig(TempDir);

impl Rig {
    pub(crate) fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub(crate) fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    pub(crate) fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, text).unwrap();
        path
    }

    /// `studio-queue` with `args`, using the queues of this test.
    pub(crate) fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(program());
        for (name, _) in std::env::vars_os() {
            let upper = name.to_string_lossy().to_uppercase();
            if upper.starts_with("STUDIO_") || upper.starts_with("MOCK_") {
                command.env_remove(name);
            }
        }
        command.args(args).env("STUDIO_QUEUE_DIR", self.0.path());
        command
    }

    pub(crate) fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    pub(crate) fn agent(&self, owner: &str) -> Agent {
        self.agent_with(owner, &[])
    }

    /// Starts a proxy for `owner` in front of a fake Studio.
    pub(crate) fn agent_with(&self, owner: &str, vars: &[(&str, &str)]) -> Agent {
        let mut command = self.command(&[]);
        command
            .env("STUDIO_QUEUE_OWNER", owner)
            .env("STUDIO_QUEUE_CHILD_CMD", FAKE_STUDIO)
            .env("MOCK_TAG", owner)
            .env("MOCK_LOG_FILE", self.path("calls.log"))
            .env("MOCK_SHARED_STATE_FILE", self.path("world"))
            .envs(vars.iter().copied());
        let mut program = Program::start(command);
        Agent {
            input: program.child.stdin.take(),
            program,
            last_id: 0,
            meta: Value::Null,
        }
    }

    pub(crate) fn queue(&self) -> QueueView {
        self.queue_with(&[])
    }

    /// The queue of `s1`.
    pub(crate) fn queue_with(&self, vars: &[(&str, &str)]) -> QueueView {
        let mut command = self.command(&["status", "--json", "--studio", "s1"]);
        let output = command.envs(vars.iter().copied()).output().unwrap();
        let mut queues: Vec<QueueView> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(queues.len(), 1);
        queues.remove(0)
    }

    /// Waits until `count` agents stand in line.
    pub(crate) fn wait_for_line(&self, count: usize) {
        wait_for("the line is that long", || {
            (self.queue().waiters.len() == count).then_some(())
        });
    }

    /// The tool calls that reached Studio, as `owner|tool|arguments`.
    pub(crate) fn calls(&self) -> Vec<String> {
        let log = fs::read_to_string(self.path("calls.log"));
        log.unwrap_or_default().lines().map(str::to_owned).collect()
    }

    /// The starts and stops of Play that `owner` sent to Studio.
    pub(crate) fn plays(&self, owner: &str) -> Vec<&'static str> {
        let calls = self.calls().into_iter();
        let own = calls.filter(|call| call.starts_with(&format!("{owner}|start_stop_play|")));
        own.map(|call| {
            if call.contains(r#""is_start":true"#) {
                "start"
            } else {
                "stop"
            }
        })
        .collect()
    }

    /// Checks that the fake Studio saw nothing that the queue should have prevented.
    pub(crate) fn assert_no_violations(&self) {
        let world: Value = serde_json::from_slice(&fs::read(self.path("world")).unwrap()).unwrap();
        assert_eq!(world["violations"], json!([]));
    }
}

/// The parts of a queue that the tests check.
#[derive(Debug, Deserialize)]
pub(crate) struct QueueView {
    pub(crate) holder: Option<HolderView>,
    pub(crate) waiters: Vec<WaiterView>,
    pub(crate) active_edits: Vec<Value>,
    pub(crate) active_ops: Vec<Value>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HolderView {
    pub(crate) owner_id: String,
    pub(crate) pid: u32,
    pub(crate) kind: String,
    pub(crate) play_active: bool,
    pub(crate) needs_recovery: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct WaiterView {
    pub(crate) owner_id: String,
    pub(crate) timed_out_at_ms: Option<u64>,
}

/// A proxy's response to one request.
#[derive(Debug)]
pub(crate) struct Answer(Value);

impl Answer {
    fn failed(&self) -> bool {
        self.0.get("error").is_some() || self.0["result"]["isError"] == true
    }

    /// Its result, which must be a success.
    #[track_caller]
    pub(crate) fn passed(self) -> Self {
        assert!(!self.failed(), "refused: {}", self.0);
        self
    }

    #[track_caller]
    pub(crate) fn refused(self) -> Self {
        assert!(self.failed(), "accepted: {}", self.0);
        self
    }

    pub(crate) fn result(&self) -> &Value {
        &self.0["result"]
    }

    pub(crate) fn text(&self) -> String {
        let content = self.0["result"]["content"].as_array();
        let texts = content.into_iter().flatten();
        let texts: Vec<&str> = texts.filter_map(|item| item["text"].as_str()).collect();
        texts.join("\n")
    }
}

/// A proxy and the client end of its pipes.
#[derive(Debug)]
pub(crate) struct Agent {
    program: Program,
    input: Option<ChildStdin>,
    last_id: u64,
    /// The protocol fields to send with each request, or `null`.
    meta: Value,
}

impl Agent {
    pub(crate) fn pid(&self) -> u32 {
        self.program.child.id()
    }

    fn send(&mut self, message: &Value) {
        let input = self.input.as_mut().unwrap();
        input.write_all(format!("{message}\n").as_bytes()).unwrap();
    }

    /// Sends a request and returns its id.
    pub(crate) fn request(&mut self, method: &str, mut params: Value) -> u64 {
        if !self.meta.is_null() {
            params["_meta"] = self.meta.clone();
        }
        self.last_id += 1;
        let id = self.last_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    /// Makes the agent talk as clients do since MCP 2026-07-28: every request has the protocol
    /// fields, starting with the one for the tools.
    pub(crate) fn modernize(&mut self) {
        self.meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientInfo": { "name": "agent", "version": "1" },
            "io.modelcontextprotocol/clientCapabilities": { "elicitation": { "form": {} } },
            "progressToken": 1,
        });
        let id = self.request("tools/list", json!({}));
        self.answer(id).passed();
    }

    /// Calls a tool without waiting for its answer.
    pub(crate) fn begin(&mut self, tool: &str, args: Value) -> u64 {
        let mut params = json!({ "name": tool });
        params["arguments"] = args;
        self.request("tools/call", params)
    }

    pub(crate) fn cancel(&mut self, id: u64) {
        let params = json!({ "requestId": id });
        self.send(
            &json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": params }),
        );
    }

    /// Checks that no answer comes for a while.
    #[track_caller]
    pub(crate) fn must_wait(&self, time: Duration) {
        let line = self.program.line(time);
        assert!(line.is_none(), "it did not wait: {line:?}");
    }

    /// The answer to a request, which must be the next one.
    #[track_caller]
    pub(crate) fn answer(&self, id: u64) -> Answer {
        let line = self.program.line(REPLY).expect("an answer");
        let answer: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(answer["id"], id, "{answer}");
        Answer(answer)
    }

    #[track_caller]
    pub(crate) fn call(&mut self, tool: &str, args: Value) -> Answer {
        let id = self.begin(tool, args);
        self.answer(id)
    }

    /// Waits until the proxy and its Studio run, so that starting them doesn't count in a
    /// measurement.
    pub(crate) fn warm_up(&mut self) {
        let id = self.request("ping", json!({}));
        self.answer(id).passed();
    }

    pub(crate) fn begin_play(&mut self) -> u64 {
        self.begin(
            "start_stop_play",
            json!({ "studio_id": "s1", "is_start": true }),
        )
    }

    pub(crate) fn begin_stop(&mut self) -> u64 {
        self.begin(
            "start_stop_play",
            json!({ "studio_id": "s1", "is_start": false }),
        )
    }

    #[track_caller]
    pub(crate) fn play(&mut self) -> Answer {
        let id = self.begin_play();
        self.answer(id).passed()
    }

    #[track_caller]
    pub(crate) fn stop(&mut self) {
        let id = self.begin_stop();
        self.answer(id).passed();
    }

    /// Closes the proxy's input, as a client that is done does, and waits for it to end by itself.
    pub(crate) fn hang_up(&mut self) {
        self.input.take();
        self.program.must_end();
    }

    /// Waits until the proxy ended by itself.
    pub(crate) fn exit_code(&mut self) -> Option<i32> {
        let child = &mut self.program.child;
        wait_for("the proxy ends", || child.try_wait().unwrap()).code()
    }

    #[cfg(windows)]
    pub(crate) fn interrupt(&mut self) {
        self.program.press_ctrl_break();
        self.program.must_end();
    }
}
