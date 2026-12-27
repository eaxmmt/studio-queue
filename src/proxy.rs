//! The proxy: one loop that owns all state.
//!
//! Threads turn what the client and Studio say into [`Event`]s. Everything else happens in the loop,
//! so nothing here needs a lock, and a call can't race its own cancellation.

mod calls;
mod checks;
mod messages;
mod playtests;

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Write as _};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use self::calls::Call;
use self::checks::{Asked, CHECK, Probe, Then};
use self::messages::Tracked;
use self::playtests::{Running, WaitsFor};
use crate::config::{Config, text};
use crate::queue::Queue;
use crate::rpc::{ProtocolFields, Reply};
use crate::studio::{Server, Upstream};
use crate::wake::Bell;

const SHUTDOWN_CHECK: Duration = Duration::from_secs(2);
/// How long Studio's server may take to end after it closed its output.
const EXIT: Duration = Duration::from_secs(2);
const FLUSH_BYTES: usize = 65_536;
/// What a call without a `studio_id` is about.
const DEFAULT_STUDIO: &str = "default";

#[derive(Debug)]
enum Event {
    Client(Vec<u8>),
    Studio(Vec<u8>),
    /// A place that somebody waits for may be free.
    Wake,
    ClientEnd,
    StudioEnd,
}

#[derive(Debug)]
struct Proxy {
    queue: Queue,
    upstream: Upstream,
    observer: bool,
    to_client: Vec<u8>,
    to_studio: Vec<u8>,
    calls: Vec<Call>,
    /// By the id of the request, as JSON.
    tracked: HashMap<String, Tracked>,
    checks: Vec<Asked>,
    playtests: Vec<Running>,
    /// Studios that this proxy may have left in Play mode.
    held: BTreeSet<String>,
    last_ask: u64,
    fields: Option<ProtocolFields>,
    /// When to send the next heartbeat. `None` while there is nothing to keep alive.
    beat_due: Option<Instant>,
}

fn log(what: &str, error: &io::Error) {
    // Without a stderr there is nobody to tell.
    writeln!(io::stderr(), "[studio-queue] {what}: {error}").ok();
}

/// Reports what went wrong with a change that the proxy can go on without.
fn log_failure(what: &str, done: io::Result<()>) {
    if let Err(error) = done {
        log(what, &error);
    }
}

fn push_line(out: &mut Vec<u8>, line: &[u8]) {
    out.extend_from_slice(line);
    out.push(b'\n');
}

/// Takes the first item that `found` says yes to.
fn take<T>(items: &mut Vec<T>, found: impl FnMut(&T) -> bool) -> Option<T> {
    let index = items.iter().position(found)?;
    Some(items.remove(index))
}

/// Runs the proxy until its client or Studio hangs up.
pub(crate) fn run() -> ExitCode {
    match serve() {
        Ok(code) => code,
        Err(error) => {
            log("proxy error", &error);
            ExitCode::FAILURE
        }
    }
}

fn serve() -> io::Result<ExitCode> {
    let owner = text("STUDIO_QUEUE_OWNER").unwrap_or_else(|| std::process::id().to_string());
    let observer = text("STUDIO_QUEUE_OBSERVER").as_deref() == Some("1");
    let (upstream, output) = Upstream::start(Server::find().command())?;
    let (events, inbox) = mpsc::channel();

    let sender = events.clone();
    thread::Builder::new().spawn(move || {
        read_lines(io::stdin().lock(), &sender, Event::Client);
        sender.send(Event::ClientEnd)
    })?;
    let sender = events.clone();
    thread::Builder::new().spawn(move || {
        read_lines(
            BufReader::with_capacity(65_536, output),
            &sender,
            Event::Studio,
        );
        sender.send(Event::StudioEnd)
    })?;
    let wake_port = match listen_for_wakes(events.clone()) {
        Ok(port) => Some(port),
        Err(error) => {
            log("waiting calls may start a little later", &error);
            None
        }
    };
    // Ctrl-C, Ctrl-Break and a closed console count as a client that hung up.
    let watching = ctrlc::set_handler(move || {
        // The loop is over already if nobody hears it.
        events.send(Event::ClientEnd).ok();
    });
    if let Err(error) = watching {
        log("cannot watch for Ctrl-C", &io::Error::other(error));
    }

    let proxy = Proxy {
        queue: Queue::new(Config::from_env(), owner, wake_port),
        upstream,
        observer,
        to_client: Vec::new(),
        to_studio: Vec::new(),
        calls: Vec::new(),
        tracked: HashMap::new(),
        checks: Vec::new(),
        playtests: Vec::new(),
        held: BTreeSet::new(),
        last_ask: 0,
        fields: None,
        beat_due: None,
    };
    // The readers may sit in a read that never ends. They end with the process.
    Ok(proxy.serve(&inbox))
}

/// Sends each line, without its line end, until there are no more.
fn read_lines(mut from: impl BufRead, to: &Sender<Event>, event: fn(Vec<u8>) -> Event) {
    loop {
        let mut line = Vec::new();
        // One that can't be read any more has ended too.
        if from.read_until(b'\n', &mut line).unwrap_or(0) == 0 {
            return;
        }
        if line.ends_with(b"\n") {
            line.pop();
        }
        if line.ends_with(b"\r") {
            line.pop();
        }
        if !line.trim_ascii().is_empty() && to.send(event(line)).is_err() {
            return;
        }
    }
}

/// Passes on the bell, so that a freed place is taken at once.
fn listen_for_wakes(events: Sender<Event>) -> io::Result<u16> {
    let bell = Bell::new()?;
    let port = bell.port()?;
    thread::Builder::new().spawn(move || {
        while bell.wait().is_ok() && events.send(Event::Wake).is_ok() {}
    })?;
    Ok(port)
}

/// The next event, unless `due` comes first.
fn next_event(inbox: &Receiver<Event>, due: Option<Instant>) -> Option<Event> {
    let Some(due) = due else {
        return Some(inbox.recv().unwrap_or(Event::StudioEnd));
    };
    match inbox.recv_timeout(due.saturating_duration_since(Instant::now())) {
        Ok(event) => Some(event),
        Err(RecvTimeoutError::Timeout) => None,
        Err(RecvTimeoutError::Disconnected) => Some(Event::StudioEnd),
    }
}

impl Proxy {
    fn serve(mut self, inbox: &Receiver<Event>) -> ExitCode {
        loop {
            let due = self.run_due();
            self.flush();
            let mut event = next_event(inbox, due);
            while let Some(now) = event {
                match now {
                    Event::Client(line) => self.hear_client(line),
                    Event::Studio(line) => self.hear_studio(line),
                    Event::Wake => self.retry_waiting(),
                    Event::ClientEnd => {
                        self.shut_down(inbox);
                        return ExitCode::SUCCESS;
                    }
                    Event::StudioEnd => return self.follow_studio(),
                }
                // Everything that is there already goes out together, up to a limit.
                if self.to_client.len() + self.to_studio.len() > FLUSH_BYTES {
                    break;
                }
                event = inbox.try_recv().ok();
            }
        }
    }

    /// Ends because Studio's server did, with its exit code.
    fn follow_studio(mut self) -> ExitCode {
        self.flush();
        let code = self.upstream.exit_code(EXIT).unwrap_or_else(|error| {
            log("cannot tell how Studio's server ended", &error);
            None
        });
        self.leave();
        u8::try_from(code.unwrap_or(1)).map_or(ExitCode::FAILURE, ExitCode::from)
    }

    /// Stops Play wherever this proxy still has it, so that the next agent finds Studio usable.
    fn shut_down(mut self, inbox: &Receiver<Event>) {
        self.calls.clear();
        self.playtests.clear();
        self.checks.clear();
        for studio in self.held.clone() {
            if self.has_lease(&studio) {
                self.start_check(studio, Probe::Stopping, SHUTDOWN_CHECK, Then::Exit);
            }
        }
        while !self.checks.is_empty() {
            let due = self.run_due();
            self.flush();
            match next_event(inbox, due) {
                Some(Event::Studio(line)) => self.hear_studio(line),
                Some(Event::StudioEnd) => break,
                _ => {}
            }
        }
        self.flush();
        self.leave();
    }

    fn leave(&self) {
        let done = self.queue.clean_up_on_exit(&self.held);
        log_failure("could not clean up the queue", done);
    }

    fn flush(&mut self) {
        if !self.to_studio.is_empty() {
            // A closed pipe also ends Studio's output, which ends the loop.
            self.upstream.write(&self.to_studio).ok();
            self.to_studio.clear();
        }
        if !self.to_client.is_empty() {
            let mut out = io::stdout().lock();
            // A client that stopped reading also closes stdin, which ends the loop.
            out.write_all(&self.to_client)
                .and_then(|()| out.flush())
                .ok();
            self.to_client.clear();
        }
    }

    /// Does everything that is due and returns when to look again.
    fn run_due(&mut self) -> Option<Instant> {
        if self.is_quiet() {
            self.beat_due = None;
            return None;
        }
        let now = Instant::now();
        while let Some(asked) = take(&mut self.checks, |asked| asked.due <= now) {
            self.check_answered(asked.check, Reply::failed("Studio did not answer in time"));
        }
        let is_due = |due: Option<Instant>| due.is_some_and(|due| due <= now);
        while let Some(running) = take(&mut self.playtests, |test| is_due(test.waits_for.due())) {
            let reply = match running.waits_for {
                WaitsFor::Pause(_) | WaitsFor::Stop => Reply {
                    ok: true,
                    text: String::new(),
                    images: Vec::new(),
                },
                WaitsFor::Answer { .. } => Reply::failed("Studio did not answer in time"),
            };
            self.playtest_answered(running, reply);
        }
        let mut index = 0;
        while let Some(call) = self.calls.get(index) {
            if !is_due(call.due) {
                index += 1;
                continue;
            }
            let call = self.calls.remove(index);
            if let Some(call) = self.attempt(call) {
                self.calls.insert(index, call);
                index += 1;
            }
        }
        self.beat(now);
        let checks = self.checks.iter().map(|asked| asked.due);
        let playtests = (self.playtests.iter()).filter_map(|test| test.waits_for.due());
        let calls = self.calls.iter().filter_map(|call| call.due);
        checks
            .chain(playtests)
            .chain(calls)
            .chain(self.beat_due)
            .min()
    }

    fn is_quiet(&self) -> bool {
        self.calls.is_empty()
            && self.tracked.is_empty()
            && self.checks.is_empty()
            && self.playtests.is_empty()
            && self.held.is_empty()
    }

    /// Keeps running work alive in the queue, and gives up a manual Play that sits idle while others
    /// wait.
    fn beat(&mut self, now: Instant) {
        if self.is_quiet() {
            self.beat_due = None;
            return;
        }
        let period = Duration::from_millis((self.queue.config.idle_hold_ms / 4).clamp(50, 2_000));
        if now < *self.beat_due.get_or_insert(now + period) {
            return;
        }
        self.beat_due = Some(now + period);
        let tracked = self.tracked.values().filter_map(|tracked| match tracked {
            Tracked::Edit { studio, .. }
            | Tracked::Op { studio, .. }
            | Tracked::Subagent { studio } => Some(&**studio),
            // An agent that only holds Play has to show some activity of its own.
            Tracked::PlayStart { .. } | Tracked::PlayStop { .. } | Tracked::ToolsList => None,
        });
        let playing = self.playtests.iter().map(|running| running.test.studio());
        let working: BTreeSet<&str> = tracked.chain(playing).collect();
        for studio in working {
            log_failure("could not send a heartbeat", self.queue.heartbeat(studio));
        }
        for studio in self.held.clone() {
            let evicting = self.checks.iter().any(|asked| {
                asked.check.studio == studio && matches!(asked.check.then, Then::EvictIdle)
            });
            if !evicting && self.queue.should_evict_idle(&studio).unwrap_or(false) {
                self.start_check(studio, Probe::Stopping, CHECK, Then::EvictIdle);
            }
        }
    }

    /// Lets every call in line try again now. Those that wait for something else keep waiting.
    fn retry_waiting(&mut self) {
        let now = Instant::now();
        for call in &mut self.calls {
            call.due = call.due.map(|_| now);
        }
    }

    /// Whether this proxy still has Play. If that can't be read, it must not act as if.
    fn has_lease(&self, studio: &str) -> bool {
        self.queue.touch_holder(studio).unwrap_or_else(|error| {
            log("could not read the queue", &error);
            false
        })
    }

    fn end_hold(&mut self, studio: &str, stopped: bool) {
        let done = self.queue.end_hold(studio, stopped);
        log_failure("could not end the Play lease", done);
        if stopped {
            self.held.remove(studio);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_cut_at_their_ends() {
        let (sender, inbox) = mpsc::channel();
        read_lines(&b"abc\r\n\n  \nde\nf"[..], &sender, Event::Client);
        drop(sender);
        let lines = inbox.iter().map(|event| match event {
            Event::Client(line) => String::from_utf8(line).unwrap(),
            other => panic!("not a line: {other:?}"),
        });
        assert_eq!(lines.collect::<Vec<_>>(), ["abc", "de", "f"]);
    }
}
