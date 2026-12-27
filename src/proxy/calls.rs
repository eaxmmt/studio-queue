//! Calls that wait for their turn.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::checks::{CHECK, Probe, Then};
use super::messages::Tracked;
use super::{DEFAULT_STUDIO, Proxy, log_failure, push_line};
use crate::playtest::Playtest;
use crate::queue::{Busy, Duty, Lease, Outcome};
use crate::rpc::text_result;
use crate::state::{EditRecord, EditScope, HoldKind};
use crate::tools::{ToolClass, edit_scope, edit_target};

/// A client's tool call that waits for its turn.
#[derive(Debug)]
pub(super) struct Call {
    pub(super) id: Value,
    pub(super) class: ToolClass,
    pub(super) tool: String,
    pub(super) studio: String,
    pub(super) args: Value,
    pub(super) line: Vec<u8>,
    /// When to try next. `None` while something else has to happen first.
    pub(super) due: Option<Instant>,
    /// Set by the first attempt.
    pub(super) begun: Option<Begun>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Begun {
    pub(super) deadline: Instant,
    pub(super) settling_since: Option<Instant>,
    /// A check for this call failed, so it may time out instead of starting another.
    pub(super) check_failed: bool,
}

impl Proxy {
    fn refuse(&mut self, call: &Call, why: &str) -> Option<Call> {
        self.respond(&call.id, &text_result(why, true));
        if call.class == ToolClass::Playtest {
            self.unpark(&call.studio);
        }
        None
    }

    /// Gives up on a call, but keeps its place in line for a retry.
    fn time_out(&mut self, call: &Call, why: &str) -> Option<Call> {
        let done = self.queue.mark_timed_out(&call.studio);
        log_failure("could not keep the place in line", done);
        self.refuse(call, why)
    }

    /// How long a place in line is kept, for people.
    fn grace(&self) -> String {
        match self.queue.config.retry_grace_ms {
            ms @ 0..1_000 => format!("{ms}ms"),
            ms => format!("{}s", ms.div_ceil(1_000)),
        }
    }

    /// Tries to start a call, and gives it back if it must keep waiting.
    pub(super) fn attempt(&mut self, mut call: Call) -> Option<Call> {
        let now = Instant::now();
        let studio = &*call.studio;
        let Some(begun) = call.begun else {
            if call.class == ToolClass::Playtest {
                if studio == DEFAULT_STUDIO {
                    let why = "playtest requires a non-empty 'studio_id' (call list_roblox_studios to get available Studio IDs).";
                    return self.refuse(&call, why);
                }
                // One at a time, even for the same agent.
                let runs = (self.playtests.iter()).any(|running| running.test.studio() == studio);
                let waits = self.calls.iter().any(|other| {
                    other.class == ToolClass::Playtest
                        && other.studio == studio
                        && other.begun.is_some()
                });
                if runs || waits {
                    call.due = None;
                    return Some(call);
                }
            }
            call.begun = Some(Begun {
                deadline: now + self.queue.config.wait(),
                settling_since: None,
                check_failed: false,
            });
            return self.attempt(call);
        };
        let max_edit_wait = self.queue.config.max_edit_wait();
        let settle = (begun.settling_since).is_none_or(|since| now - since < max_edit_wait);
        let tool = &*call.tool;
        let tried = match call.class {
            ToolClass::PlayStart | ToolClass::Playtest => {
                let kind = if tool == "start_stop_play" {
                    HoldKind::ManualPlay
                } else {
                    HoldKind::Playtest
                };
                let tried = self.queue.acquire_play(studio, kind, tool, settle);
                tried.map(|outcome| self.play_or_wait(&call, outcome))
            }
            ToolClass::PlayStop => {
                let tried = self.queue.stop_play(studio, tool);
                let studio = studio.to_owned();
                tried.map(|outcome| {
                    self.track_or_wait(&call, outcome, |()| Tracked::PlayStop { studio })
                })
            }
            ToolClass::Edit => {
                let (scope, target) = call.edit();
                let tried = self.queue.begin_edit(studio, tool, scope, &target);
                let studio = studio.to_owned();
                tried.map(|outcome| {
                    self.track_or_wait(&call, outcome, |id| Tracked::Edit { studio, id })
                })
            }
            ToolClass::Runtime | ToolClass::NonBlocking => {
                let tried = self.queue.begin_op(studio, tool);
                let studio = studio.to_owned();
                tried.map(|outcome| {
                    self.track_or_wait(&call, outcome, |id| Tracked::Op { studio, id })
                })
            }
        };
        match tried {
            Ok(None) => None,
            Ok(Some(Wait::ForEdits { pause, active_work })) => {
                self.wait_for_edits(call, begun, now, pause, active_work)
            }
            Ok(Some(Wait::InLine(busy))) => self.wait_in_line(call, begun, now, busy),
            Err(error) => self.refuse(&call, &format!("studio-queue lock error: {error}")),
        }
    }

    /// Starts Play for `call` if it got its turn, and otherwise says what it waits for.
    fn play_or_wait(&mut self, call: &Call, outcome: Outcome<Vec<EditRecord>>) -> Option<Wait> {
        let edits = match Wait::unless_granted(outcome) {
            Ok(edits) => edits,
            Err(wait) => return Some(wait),
        };
        let studio = call.studio.clone();
        self.held.insert(studio.clone());
        if call.class == ToolClass::Playtest {
            let test = Playtest::new(studio, call.args.clone(), edits);
            let first = test.begin();
            self.run_playtest(call.id.clone(), test, first);
        } else if call.tool == "subagent" {
            self.forward(call, Tracked::Subagent { studio });
        } else {
            self.forward(call, Tracked::PlayStart { studio, edits });
        }
        None
    }

    /// Passes `call` on if it got its turn, and otherwise says what it waits for.
    fn track_or_wait<T>(
        &mut self,
        call: &Call,
        outcome: Outcome<T>,
        tracked: impl FnOnce(T) -> Tracked,
    ) -> Option<Wait> {
        match Wait::unless_granted(outcome) {
            Ok(granted) => {
                self.forward(call, tracked(granted));
                None
            }
            Err(wait) => Some(wait),
        }
    }

    fn forward(&mut self, call: &Call, tracked: Tracked) {
        self.tracked.insert(call.id.to_string(), tracked);
        push_line(&mut self.to_studio, &call.line);
    }

    fn wait_for_edits(
        &mut self,
        mut call: Call,
        mut begun: Begun,
        now: Instant,
        pause: Duration,
        active_work: bool,
    ) -> Option<Call> {
        let since = *begun.settling_since.get_or_insert(now);
        call.begun = Some(begun);
        let end = if active_work {
            (begun.deadline).min(since + self.queue.config.max_edit_wait())
        } else {
            begun.deadline
        };
        if now >= end {
            let why = if active_work {
                "active edits or operations from another agent are still in progress"
            } else {
                "settling recent edits from another agent"
            };
            let studio = &call.studio;
            let grace = self.grace();
            let why = format!(
                "Roblox Studio '{studio}' is busy ({why}). Your place in line is reserved for {grace} — retry this exact call."
            );
            return self.time_out(&call, &why);
        }
        let least = Duration::from_millis(20);
        let most = (end - now).clamp(least, Duration::from_millis(100));
        call.due = Some(now + pause.clamp(least, most));
        Some(call)
    }

    fn wait_in_line(
        &mut self,
        mut call: Call,
        begun: Begun,
        now: Instant,
        busy: Busy,
    ) -> Option<Call> {
        let late = now >= begun.deadline;
        if let (Some(holder), Some(duty)) = (&busy.holder, busy.duty)
            && !(late && begun.check_failed)
        {
            let studio = call.studio.clone();
            let then = Then::Retry {
                call: call.id.clone(),
                lease: Lease::of(holder),
            };
            match duty {
                Duty::Probe => self.start_look(studio, then),
                Duty::Recover => self.start_check(studio, Probe::First, CHECK, then),
                Duty::ForceStop => self.start_check(studio, Probe::Stopping, CHECK, then),
            }
            call.due = None;
            return Some(call);
        }
        if late {
            let studio = &call.studio;
            let place = format!(
                "(queue position {}/{}). Your place in line is reserved for {} — retry",
                busy.position,
                busy.queue_len,
                self.grace()
            );
            let why = if busy.holder.is_some_and(|holder| holder.needs_recovery) {
                format!(
                    "Roblox Studio '{studio}' is still in Play mode after an interrupted or failed stop {place} once Studio returns to Edit mode or run `studio-queue clear`."
                )
            } else {
                format!("Roblox Studio '{studio}' is busy {place} this exact call.")
            };
            return self.time_out(&call, &why);
        }
        let limits = (Duration::from_millis(10), Duration::from_millis(100));
        call.due = Some(now + (begun.deadline - now).clamp(limits.0, limits.1));
        Some(call)
    }
}

/// What a call has to wait for.
#[derive(Debug)]
enum Wait {
    ForEdits { pause: Duration, active_work: bool },
    InLine(Busy),
}

impl Wait {
    fn unless_granted<T>(outcome: Outcome<T>) -> Result<T, Self> {
        match outcome {
            Outcome::Granted(granted) => Ok(granted),
            Outcome::WaitingForEdits {
                remaining_ms,
                active_work,
            } => Err(Self::ForEdits {
                pause: Duration::from_millis(remaining_ms),
                active_work,
            }),
            Outcome::Busy(busy) => Err(Self::InLine(busy)),
        }
    }
}

impl Call {
    fn edit(&self) -> (EditScope, String) {
        let scope = edit_scope(&self.tool, &self.args);
        (scope, edit_target(&self.tool, &self.args))
    }
}
