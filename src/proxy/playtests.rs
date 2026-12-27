//! Playtests, which the proxy runs by itself.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::checks::{Probe, Then};
use super::{Proxy, log_failure};
use crate::playtest::{Next, Playtest};
use crate::rpc::{AskId, Reply, text_result};
use crate::tools::ToolClass;

const PLAYTEST_CALL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(super) struct Running {
    pub(super) id: Value,
    pub(super) test: Playtest,
    pub(super) waits_for: WaitsFor,
}

#[derive(Debug)]
pub(super) enum WaitsFor {
    Answer {
        ask: AskId,
        due: Instant,
    },
    Pause(Instant),
    /// Its [`Check`] ends it.
    Stop,
}

impl WaitsFor {
    pub(super) fn due(&self) -> Option<Instant> {
        match self {
            Self::Answer { due, .. } | Self::Pause(due) => Some(*due),
            Self::Stop => None,
        }
    }
}

impl Proxy {
    /// Ends the lease of a playtest, and answers its call with `answer`.
    pub(super) fn end_playtest(
        &mut self,
        studio: &str,
        stopped: bool,
        answer: Option<(Value, Value)>,
    ) {
        self.end_hold(studio, stopped);
        if let Some((id, result)) = answer {
            self.respond(&id, &result);
        }
        self.unpark(studio);
    }

    /// Ends a playtest that never got to its report.
    fn break_off(&mut self, running: Running, stopped: bool, why: &str) {
        let Running { id, test, .. } = running;
        let answer = (!test.is_cancelled()).then(|| (id, text_result(why, true)));
        self.end_playtest(test.studio(), stopped, answer);
    }

    /// Lets the next playtest of `studio` have its turn.
    pub(super) fn unpark(&mut self, studio: &str) {
        for call in &mut self.calls {
            if call.class == ToolClass::Playtest && call.studio == studio && call.begun.is_none() {
                call.due = Some(Instant::now());
            }
        }
    }

    pub(super) fn run_playtest(&mut self, id: Value, test: Playtest, next: Next) {
        let mut running = Running {
            id,
            test,
            waits_for: WaitsFor::Stop,
        };
        if let Next::Sleep(pause) = next {
            running.waits_for = WaitsFor::Pause(Instant::now() + pause);
            self.playtests.push(running);
            return;
        }
        let studio = running.test.studio();
        if !self.has_lease(studio) {
            self.break_off(running, false, "Playtest lost its Studio lease");
            return;
        }
        if let Next::Call { tool, args } = next {
            let ask = self.ask(tool, &args);
            let due = Instant::now() + PLAYTEST_CALL;
            running.waits_for = WaitsFor::Answer { ask, due };
        } else {
            let id = running.id.clone();
            let studio = studio.to_owned();
            self.start_check(
                studio,
                Probe::Stopping,
                PLAYTEST_CALL,
                Then::Playtest { id },
            );
        }
        self.playtests.push(running);
    }

    pub(super) fn playtest_answered(&mut self, mut running: Running, reply: Reply) {
        if running.test.is_starting() {
            if !reply.ok {
                let why = format!("Playtest failed to start: {}", reply.text);
                self.break_off(running, true, &why);
                return;
            }
            self.mark_play_active(running.test.studio());
        }
        let next = running.test.advance(reply);
        self.run_playtest(running.id, running.test, next);
    }

    pub(super) fn mark_play_active(&self, studio: &str) {
        // A lease that was lost meanwhile is somebody else's to manage, and shows at the next step.
        let done = self.queue.mark_play_active(studio).map(drop);
        log_failure("could not mark Play as started", done);
    }
}
