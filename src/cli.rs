//! The commands that look at or repair the queues from outside a proxy.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use crate::process::is_alive;
use crate::queue::{Queue, now_ms};
use crate::state::{Holder, QueueState};
use crate::{doctor, live, proxy};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str =
    "FIFO queue and MCP proxy for coordinating multiple AI agents sharing Roblox Studio.

USAGE:
  studio-queue [proxy]                      Run as an MCP stdio proxy (default)
  studio-queue status [--studio <id>] [--json]
                                            Inspect queue state once
  studio-queue watch [--studio <id>] [--interval <ms>]
                                            Live-updating terminal view of the queue
  studio-queue watch --json [--interval <ms>]
                                            The open places and who uses them, as lines of JSON
  studio-queue clear [--studio <id>]        Force-clear active holder lock(s)
  studio-queue doctor                       Check Roblox MCP setup and run a live proxy self-test
  studio-queue --help | --version";

/// Clears the terminal and moves to its top left.
const CLEAR_SCREEN: &str = "\u{1b}[2J\u{1b}[H";

const USAGE_ERROR: u8 = 2;

fn write_out(text: &str) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// Prints a line. A reader that hung up is no reason to fail.
pub(crate) fn say(line: &str) {
    write_out(&format!("{line}\n")).ok();
}

/// Prints a line to stderr, where nobody may be reading either.
pub(crate) fn complain(line: &str) {
    writeln!(io::stderr(), "{line}").ok();
}

/// Runs what the arguments ask for, which come without the name of the program.
pub fn run(args: impl IntoIterator<Item = OsString>) -> ExitCode {
    // One that isn't Unicode is none of those that this knows.
    let args = args
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned());
    let args: Vec<String> = args.collect();
    let (command, rest) = match args.split_first() {
        Some((command, rest)) => (&**command, rest),
        None => ("proxy", &args[..]),
    };
    let done = match command {
        "proxy" => return proxy::run(),
        "doctor" => return doctor::run(),
        "status" => status(rest),
        "watch" => watch(rest),
        "clear" => clear(rest),
        "-h" | "--help" | "help" => {
            say(&format!("studio-queue {VERSION}\n{USAGE}"));
            Ok(())
        }
        "-V" | "--version" | "version" => {
            say(&format!("studio-queue {VERSION}"));
            Ok(())
        }
        _ => {
            say(&format!("studio-queue {VERSION}\n{USAGE}"));
            Err(Failure::Usage(format!("Unknown command: {command}")))
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(why)) => {
            complain(&why);
            USAGE_ERROR.into()
        }
        Err(Failure::Io(what, error)) => {
            complain(&format!("{what}: {error}"));
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
enum Failure {
    /// The arguments are wrong in this way.
    Usage(String),
    /// What could not be done, and why.
    Io(&'static str, io::Error),
}

fn unreadable(error: io::Error) -> Failure {
    Failure::Io("Failed to read the queue state", error)
}

fn stopped(error: io::Error) -> Failure {
    Failure::Io("Stopped watching", error)
}

#[derive(Debug, PartialEq, Eq)]
struct Flags {
    studio: Option<String>,
    json: bool,
    interval: Duration,
}

impl Flags {
    /// Reads the flags of a command that takes only those in `accepted`.
    fn parse(args: &[String], accepted: &[&str]) -> Result<Self, Failure> {
        let mut flags = Self {
            studio: None,
            json: false,
            interval: Duration::from_millis(500),
        };
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            if !accepted.contains(&&**flag) {
                return Err(Failure::Usage(format!("Unknown flag: {flag}")));
            }
            match &**flag {
                "--json" => flags.json = true,
                "--studio" => {
                    let missing = || Failure::Usage("--studio requires a value".to_owned());
                    flags.studio = Some(args.next().ok_or_else(missing)?.clone());
                }
                _ => {
                    let ms: Option<u64> = args.next().and_then(|ms| ms.parse().ok());
                    let ms = ms.ok_or_else(|| {
                        Failure::Usage("--interval requires a millisecond integer".to_owned())
                    })?;
                    flags.interval = Duration::from_millis(ms.clamp(100, 10_000));
                }
            }
        }
        Ok(flags)
    }
}

fn age(now: u64, then: u64) -> String {
    match now.saturating_sub(then) {
        ms @ 0..1_000 => format!("{ms}ms"),
        ms => {
            let tenths = (ms + 50) / 100;
            format!("{}.{}s", tenths / 10, tenths % 10)
        }
    }
}

fn holder_line(holder: &Holder, now: u64) -> String {
    let mut flags = Vec::new();
    if holder.needs_recovery {
        flags.push("needs_recovery");
    }
    if !is_alive(holder.pid) {
        flags.push("dead_pid");
    }
    let flags = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.join(", "))
    };
    let Holder {
        owner_id,
        pid,
        kind,
        ..
    } = holder;
    let held = age(now, holder.since_ms);
    let idle = age(now, holder.last_activity_ms);
    format!("  Holder: owner={owner_id} pid={pid} kind={kind:?} held={held} idle={idle}{flags}")
}

/// One Studio's queue, as lines for people.
fn lines_of(state: &QueueState, now: u64) -> Vec<String> {
    let mut lines = vec![format!("Studio: {}", state.studio_id)];
    lines.push(match &state.holder {
        Some(holder) => holder_line(holder, now),
        None => "  Holder: none".to_owned(),
    });
    lines.push(match state.waiters.len() {
        0 => "  Waiters: none".to_owned(),
        count => format!("  Waiters ({count}):"),
    });
    for (index, waiter) in state.waiters.iter().enumerate() {
        lines.push(format!(
            "    #{} owner={} pid={} tool={} state={} waited={}",
            index + 1,
            waiter.owner_id,
            waiter.pid,
            waiter.tool,
            if waiter.is_waiting() {
                "waiting"
            } else {
                "grace"
            },
            age(now, waiter.enqueued_ms)
        ));
    }
    if !state.active_edits.is_empty() {
        lines.push(format!("  Active edits ({}):", state.active_edits.len()));
    }
    for edit in &state.active_edits {
        lines.push(format!(
            "    owner={} scope={:?} tool={} target={}",
            edit.owner_id, edit.scope, edit.tool, edit.target
        ));
    }
    if !state.active_ops.is_empty() {
        lines.push(format!(
            "  Active runtime ops ({}):",
            state.active_ops.len()
        ));
    }
    for op in &state.active_ops {
        lines.push(format!("    owner={} tool={}", op.owner_id, op.tool));
    }
    if !state.recent_edits.is_empty() {
        lines.push("  Recent edits:".to_owned());
    }
    for edit in state.recent_edits.iter().rev().take(3) {
        lines.push(format!(
            "    owner={} {} ({}) {} ago",
            edit.owner_id,
            edit.target,
            edit.tool,
            age(now, edit.finished_ms)
        ));
    }
    lines
}

fn render(states: &[QueueState]) -> String {
    if states.is_empty() {
        return "No active Roblox Studio queues.\n".to_owned();
    }
    let now = now_ms();
    let lines = states.iter().flat_map(|state| lines_of(state, now));
    lines.map(|line| line + "\n").collect()
}

fn load(queue: &Queue, studio: Option<&str>) -> io::Result<Vec<QueueState>> {
    match studio {
        Some(id) => Ok(vec![queue.inspect(id)?]),
        None => queue.list_studios(),
    }
}

fn status(args: &[String]) -> Result<(), Failure> {
    let flags = Flags::parse(args, &["--studio", "--json"])?;
    let states = load(&Queue::outside(), flags.studio.as_deref()).map_err(unreadable)?;
    if flags.json {
        let states = serde_json::to_string_pretty(&states).map_err(io::Error::other);
        say(&states.map_err(unreadable)?);
    } else {
        // A reader that hung up is no reason to fail.
        write_out(&render(&states)).ok();
    }
    Ok(())
}

/// Hears Ctrl-C, Ctrl-Break and a closed console.
fn stop_signal() -> io::Result<Receiver<()>> {
    let (sender, stop) = mpsc::channel();
    ctrlc::set_handler(move || {
        // The program is ending already if nobody hears it.
        sender.send(()).ok();
    })
    .map_err(io::Error::other)?;
    Ok(stop)
}

/// Waits for `pause`; `false` if it should stop instead.
pub(crate) fn waits_out(stop: &Receiver<()>, pause: Duration) -> bool {
    stop.recv_timeout(pause) == Err(RecvTimeoutError::Timeout)
}

fn watch(args: &[String]) -> Result<(), Failure> {
    let flags = Flags::parse(args, &["--studio", "--interval", "--json"])?;
    if flags.json && flags.studio.is_some() {
        let why = "--json shows every studio, so it takes no --studio";
        return Err(Failure::Usage(why.to_owned()));
    }
    let stop = stop_signal().map_err(stopped)?;
    if flags.json {
        return live::run(flags.interval, &stop).map_err(stopped);
    }
    let queue = Queue::outside();
    loop {
        let states = load(&queue, flags.studio.as_deref());
        let body = states.map_or_else(|error| format!("{error}\n"), |states| render(&states));
        let dir = queue.config.dir.display();
        write_out(&format!(
            "{CLEAR_SCREEN}studio-queue v{VERSION} watch (Ctrl+C to quit)\nState dir: {dir}\n\n{body}"
        ))
        .map_err(stopped)?;
        if !waits_out(&stop, flags.interval) {
            say("\nStopped watching.");
            return Ok(());
        }
    }
}

fn clear(args: &[String]) -> Result<(), Failure> {
    let flags = Flags::parse(args, &["--studio"])?;
    let queue = Queue::outside();
    let ids = if let Some(id) = flags.studio {
        vec![id]
    } else {
        let states = queue.list_studios().map_err(unreadable)?;
        states.into_iter().map(|state| state.studio_id).collect()
    };
    if ids.is_empty() {
        say("No studios to clear.");
    }
    for id in ids {
        say(&match queue.force_clear_holder(&id).map_err(unreadable)? {
            Some(Holder { owner_id, pid, .. }) => {
                format!("Cleared holder '{owner_id}' (pid {pid}) for studio '{id}'.")
            }
            None => format!("No holder active for studio '{id}'."),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn flags_are_parsed_limited_and_refused_by_name() {
        let args = ["--studio", "s1", "--interval", "5"].map(str::to_owned);
        let flags = Flags::parse(&args, &["--studio", "--interval"]).unwrap();
        assert_eq!(flags.studio.as_deref(), Some("s1"));
        assert_eq!(flags.interval, Duration::from_millis(100));
        for (args, accepted, why) in [
            (&args[..], &["--studio"][..], "Unknown flag: --interval"),
            (&args[..1], &["--studio"], "--studio requires a value"),
            (
                &args[2..3],
                &["--interval"],
                "--interval requires a millisecond integer",
            ),
        ] {
            let refused = Flags::parse(args, accepted);
            assert!(matches!(refused, Err(Failure::Usage(said)) if said == why));
        }
    }

    #[test]
    fn a_queue_is_shown_with_its_holder_line_and_work() {
        let state = json!({
            "studio_id": "s1",
            "holder": {
                "owner_id": "a", "pid": 999_999_999, "kind": "manual_play", "since_ms": 0,
                "last_activity_ms": 9_500, "needs_recovery": true,
            },
            "waiters": [{
                "owner_id": "b", "pid": 1, "seq": 1, "enqueued_ms": 0, "heartbeat_ms": 0,
                "tool": "multi_edit", "timed_out_at_ms": 1,
            }],
            "recent_edits": [{ "owner_id": "c", "tool": "multi_edit", "target": "Main", "finished_ms": 8_000 }],
        });
        let state: QueueState = serde_json::from_value(state).unwrap();
        assert_eq!(
            lines_of(&state, 10_000),
            [
                "Studio: s1",
                "  Holder: owner=a pid=999999999 kind=ManualPlay held=10.0s idle=500ms [needs_recovery, dead_pid]",
                "  Waiters (1):",
                "    #1 owner=b pid=1 tool=multi_edit state=grace waited=10.0s",
                "  Recent edits:",
                "    owner=c Main (multi_edit) 2.0s ago",
            ]
        );
    }
}
