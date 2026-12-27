//! Finding and running Studio's own MCP server.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use process_wrap::std::ChildWrapper;

use crate::config::{local_app_data, text};
use crate::process;

/// Which program the queue stands in front of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Server {
    /// Given by a variable, for tests and other programs.
    Given {
        variable: &'static str,
        value: String,
    },
    /// Studio's own, wherever it keeps it.
    Studio(PathBuf),
}

const COMMAND: &str = "STUDIO_QUEUE_CHILD_CMD";
const SCRIPT: &str = "STUDIO_LOCK_CHILD";

impl Server {
    pub(crate) fn find() -> Self {
        for variable in [COMMAND, SCRIPT] {
            if let Some(value) = text(variable) {
                return Self::Given { variable, value };
            }
        }
        let roblox = local_app_data().join("Roblox");
        let launcher = roblox.join("mcp.bat");
        if launcher.exists() {
            return Self::Studio(launcher);
        }
        Self::Studio(newest_server(&roblox.join("Versions")).unwrap_or(launcher))
    }

    pub(crate) fn exists(&self) -> bool {
        match self {
            Self::Given { value, .. } => Path::new(value).exists(),
            Self::Studio(path) => path.exists(),
        }
    }

    pub(crate) fn command(&self) -> Command {
        match self {
            Self::Given {
                variable: SCRIPT,
                value,
            } => {
                let mut command = Command::new("node");
                command.arg(value);
                command
            }
            Self::Given { value, .. } => {
                let mut command = Command::new(value);
                command.args(given_args());
                command
            }
            Self::Studio(path) => match (path.parent(), path.extension()) {
                (Some(folder), Some(ending)) if ending == "bat" => {
                    let mut command = Command::new("cmd.exe");
                    command.args(["/d", "/c", ".\\mcp.bat"]).current_dir(folder);
                    command
                }
                _ => Command::new(path),
            },
        }
    }
}

/// `STUDIO_QUEUE_CHILD_ARGS`: a JSON array of strings, or words.
fn given_args() -> Vec<String> {
    let raw = text("STUDIO_QUEUE_CHILD_ARGS").unwrap_or_default();
    serde_json::from_str(&raw)
        .unwrap_or_else(|_| raw.split_whitespace().map(str::to_owned).collect())
}

/// The `StudioMCP.exe` that was installed last.
fn newest_server(versions: &Path) -> Option<PathBuf> {
    let programs = fs::read_dir(versions).ok()?.filter_map(|entry| {
        let program = entry.ok()?.path().join("StudioMCP.exe");
        let modified = program.metadata().ok()?.modified().ok()?;
        Some((modified, program))
    });
    programs.max().map(|(_, program)| program)
}

/// The running server, as the proxy uses it. It ends together with the proxy.
#[derive(Debug)]
pub(crate) struct Upstream {
    child: Box<dyn ChildWrapper>,
    input: ChildStdin,
}

impl Upstream {
    pub(crate) fn start(mut command: Command) -> io::Result<(Self, ChildStdout)> {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let program = command.get_program().to_string_lossy().into_owned();
        let mut child = process::start(command)
            .map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
        let (Some(input), Some(output)) = (child.stdin().take(), child.stdout().take()) else {
            return Err(io::Error::other("the program has no input or output"));
        };
        Ok((Self { child, input }, output))
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.input.write_all(bytes)
    }

    /// The exit code, if it ends by itself within `limit`.
    pub(crate) fn exit_code(&mut self, limit: Duration) -> io::Result<Option<i32>> {
        let deadline = Instant::now() + limit;
        loop {
            // Only the program itself: what it started may stay longer.
            if let Some(status) = self.child.inner_mut().try_wait()? {
                return Ok(status.code());
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
