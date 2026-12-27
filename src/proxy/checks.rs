//! Finding out whether a Studio is in Edit mode, and stopping its Play.

use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::playtests::{Running, WaitsFor};
use super::{DEFAULT_STUDIO, Proxy, log_failure, push_line, take};
use crate::queue::Lease;
use crate::rpc::{self, AskId, Reply};
use crate::tools::{StudioMode, parse_studio_mode};

pub(super) const CHECK: Duration = Duration::from_secs(10);

/// Finds out whether a Studio is in Edit mode.
#[derive(Debug)]
pub(super) struct Check {
    pub(super) studio: String,
    pub(super) stage: Probe,
    /// Whether to stop Play if there is any.
    pub(super) may_stop: bool,
    pub(super) limit: Duration,
    /// Why Play could not be stopped.
    pub(super) error: String,
    pub(super) then: Then,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Probe {
    First,
    Stopping,
    Last,
}

/// What to do once a [`Check`] knows.
#[derive(Debug)]
pub(super) enum Then {
    /// Free the lease that this call waits behind.
    Retry {
        call: Value,
        lease: Lease,
    },
    /// End this proxy's lease, then pass on the response that ended it.
    Answer {
        line: Vec<u8>,
        forget: bool,
    },
    EvictIdle,
    /// End the playtest with this id.
    Playtest {
        id: Value,
    },
    Exit,
}

/// A check that waits for Studio's answer.
#[derive(Debug)]
pub(super) struct Asked {
    pub(super) ask: AskId,
    pub(super) due: Instant,
    pub(super) check: Check,
}

impl Proxy {
    pub(super) fn ask(&mut self, tool: &str, args: &Value) -> AskId {
        self.last_ask += 1;
        let id = AskId(self.last_ask);
        let line = rpc::call(id, tool, args, self.fields.as_ref());
        push_line(&mut self.to_studio, line.as_bytes());
        id
    }

    /// Starts a check that stops Play if it finds any.
    pub(super) fn start_check(
        &mut self,
        studio: String,
        stage: Probe,
        limit: Duration,
        then: Then,
    ) {
        self.ask_check(Check {
            studio,
            stage,
            may_stop: true,
            limit,
            error: String::new(),
            then,
        });
    }

    /// Starts a check that changes nothing in Studio.
    pub(super) fn start_look(&mut self, studio: String, then: Then) {
        self.ask_check(Check {
            studio,
            stage: Probe::First,
            may_stop: false,
            limit: CHECK,
            error: String::new(),
            then,
        });
    }

    fn ask_check(&mut self, check: Check) {
        let mut args = Map::new();
        if check.studio != DEFAULT_STUDIO {
            args.insert("studio_id".to_owned(), check.studio.clone().into());
        }
        let (tool, limit) = if check.stage == Probe::Stopping {
            args.insert("is_start".to_owned(), false.into());
            ("start_stop_play", check.limit)
        } else {
            ("get_studio_state", check.limit.min(CHECK))
        };
        let ask = self.ask(tool, &args.into());
        let due = Instant::now() + limit;
        self.checks.push(Asked { ask, due, check });
    }

    pub(super) fn check_answered(&mut self, mut check: Check, reply: Reply) {
        if check.stage == Probe::Stopping {
            if reply.ok {
                self.check_done(check, true);
            } else {
                check.error = reply.text;
                check.stage = Probe::Last;
                self.ask_check(check);
            }
            return;
        }
        let in_edit = reply.ok && parse_studio_mode(&reply.text) == StudioMode::Edit;
        if !in_edit && check.stage == Probe::First && check.may_stop {
            check.stage = Probe::Stopping;
            self.ask_check(check);
        } else {
            self.check_done(check, in_edit);
        }
    }

    fn check_done(&mut self, check: Check, stopped: bool) {
        let studio = check.studio;
        match check.then {
            Then::Retry { call: id, lease } => {
                if stopped {
                    let done = self.queue.clear_if_matches(&studio, &lease);
                    log_failure("could not free the Play lease", done);
                }
                if let Some(call) = self.calls.iter_mut().find(|call| call.id == id) {
                    let pause = Duration::from_millis(if stopped { 0 } else { 100 });
                    call.due = Some(Instant::now() + pause);
                    if let Some(begun) = &mut call.begun {
                        begun.check_failed = !stopped;
                    }
                }
            }
            Then::Answer { line, forget } => {
                self.end_hold(&studio, stopped);
                if forget {
                    self.held.remove(&studio);
                }
                push_line(&mut self.to_client, &line);
            }
            Then::EvictIdle => self.end_hold(&studio, stopped),
            Then::Playtest { id } => {
                if let Some(running) = take(&mut self.playtests, |running| running.id == id) {
                    let cancelled = running.test.is_cancelled();
                    let error = (!stopped).then_some(&*check.error);
                    let report = running.test.report(error);
                    self.end_playtest(&studio, stopped, (!cancelled).then_some((id, report)));
                }
            }
            Then::Exit => {
                if stopped {
                    self.held.remove(&studio);
                }
            }
        }
    }

    /// Handles the answer to a request of the proxy's own. One that came too late has no taker.
    pub(super) fn own_answered(&mut self, id: AskId, reply: Reply) {
        if let Some(asked) = take(&mut self.checks, |asked| asked.ask == id) {
            self.check_answered(asked.check, reply);
            return;
        }
        let waits = |running: &Running| matches!(running.waits_for, WaitsFor::Answer { ask, .. } if ask == id);
        if let Some(running) = take(&mut self.playtests, waits) {
            self.playtest_answered(running, reply);
        }
    }
}
