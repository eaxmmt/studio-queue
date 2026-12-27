//! An MCP server that this program started to talk to as a client: a proxy for `doctor`, or Studio's
//! own for `watch --json`.

use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use process_wrap::std::ChildWrapper;
use serde_json::{Value, json};

use crate::json::Fields as _;
use crate::process;
use crate::rpc::Reply;

const EXIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub(crate) struct Client {
    child: Box<dyn ChildWrapper>,
    /// Dropped to hang up.
    input: Option<ChildStdin>,
    messages: Receiver<Value>,
    /// What the server said to its stderr, once that is closed.
    errors: Option<Receiver<String>>,
    last_id: u64,
}

impl Client {
    pub(crate) fn start(mut command: Command, keep_errors: bool) -> io::Result<Self> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        command.stderr(if keep_errors {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = process::start(command)?;
        let Some(output) = child.stdout().take() else {
            return Err(io::Error::other("the server has no output"));
        };
        let (sender, messages) = mpsc::channel();
        thread::Builder::new().spawn(move || {
            for line in BufReader::new(output).split(b'\n').map_while(Result::ok) {
                // What isn't JSON is no message.
                if let Ok(message) = serde_json::from_slice(&line)
                    && sender.send(message).is_err()
                {
                    break;
                }
            }
        })?;
        let errors = match child.stderr().take() {
            Some(mut stderr) => {
                let (sender, errors) = mpsc::channel();
                thread::Builder::new().spawn(move || {
                    let mut said = Vec::new();
                    // What came before an error is still worth showing.
                    stderr.read_to_end(&mut said).ok();
                    sender.send(String::from_utf8_lossy(&said).into_owned())
                })?;
                Some(errors)
            }
            None => None,
        };
        Ok(Self {
            input: child.stdin().take(),
            child,
            messages,
            errors,
            last_id: 0,
        })
    }

    fn send(&mut self, message: &Value) {
        if let Some(input) = &mut self.input {
            // A server that is gone shows in the missing answer.
            input.write_all(format!("{message}\n").as_bytes()).ok();
        }
    }

    /// The response to a request, or `None` if it doesn't come within `limit`.
    pub(crate) fn request(
        &mut self,
        method: &str,
        params: &Value,
        limit: Duration,
    ) -> Option<Value> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self.messages.recv_timeout(left).ok()?;
            if message.field("id") == id && message.get("method").is_none() {
                return Some(message);
            }
        }
    }

    pub(crate) fn initialize(&mut self, name: &str, limit: Duration) -> Option<Value> {
        let params = json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": name, "version": env!("CARGO_PKG_VERSION") },
        });
        let hello = self.request("initialize", &params, limit)?;
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        Some(hello)
    }

    /// Calls a tool that needs no arguments.
    pub(crate) fn call(&mut self, tool: &str, limit: Duration) -> Option<Reply> {
        let params = json!({ "name": tool, "arguments": {} });
        let answer = self.request("tools/call", &params, limit)?;
        Some(match answer.get("error") {
            Some(error) => Reply::failed(error.to_string()),
            None => Reply::of(&answer.field("result").to_string()),
        })
    }

    /// Lets the server end by itself, so that it can clean up, and returns what it said to stderr.
    pub(crate) fn finish(mut self) -> io::Result<String> {
        drop(self.input.take());
        let deadline = Instant::now() + EXIT;
        while self.child.try_wait()?.is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        self.child.kill()?;
        let said = self.errors.and_then(|said| said.recv_timeout(EXIT).ok());
        Ok(said.unwrap_or_default())
    }
}
