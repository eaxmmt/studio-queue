//! What the client and Studio say, and where it goes.

use std::time::Instant;

use serde_json::{Value, json};

use super::calls::Call;
use super::checks::Then;
use super::{DEFAULT_STUDIO, Proxy, log_failure, push_line, take};
use crate::json::Fields as _;
use crate::playtest;
use crate::queue::recent_edits_notice;
use crate::rpc::{self, FromClient, FromStudio};
use crate::state::EditRecord;
use crate::tools::{ToolClass, classify, is_observer_read, studio_of};

/// A request that Studio works on, and whose answer the proxy must see.
#[derive(Debug)]
pub(super) enum Tracked {
    ToolsList,
    Edit {
        studio: String,
        id: String,
    },
    Op {
        studio: String,
        id: String,
    },
    PlayStart {
        studio: String,
        edits: Vec<EditRecord>,
    },
    /// Studio's own agent, which plays as long as it works.
    Subagent {
        studio: String,
    },
    PlayStop {
        studio: String,
    },
}

impl Proxy {
    pub(super) fn respond(&mut self, id: &Value, result: &Value) {
        push_line(&mut self.to_client, rpc::response(id, result).as_bytes());
    }

    pub(super) fn hear_client(&mut self, line: Vec<u8>) {
        match rpc::read_client(&line, &mut self.fields) {
            FromClient::Other => push_line(&mut self.to_studio, &line),
            FromClient::ToolsList { id } => {
                self.tracked.insert(id.to_string(), Tracked::ToolsList);
                push_line(&mut self.to_studio, &line);
            }
            FromClient::Cancel { id } => {
                if self.cancel(&id) {
                    push_line(&mut self.to_studio, &line);
                }
            }
            FromClient::Call { id, tool, args } => {
                let class = classify(&tool, &args);
                let reads = self.observer && is_observer_read(&tool, &args);
                if class == ToolClass::NonBlocking || reads {
                    push_line(&mut self.to_studio, &line);
                    return;
                }
                self.calls.push(Call {
                    id,
                    class,
                    tool,
                    studio: studio_of(&args).unwrap_or(DEFAULT_STUDIO).to_owned(),
                    args,
                    line,
                    due: Some(Instant::now()),
                    begun: None,
                });
            }
        }
    }

    /// Stops waiting for a request; `true` if Studio knows it and must be told too.
    fn cancel(&mut self, id: &Value) -> bool {
        if let Some(call) = take(&mut self.calls, |call| call.id == *id) {
            let studio = &*call.studio;
            let others = |other: &Call| other.studio == studio && other.begun.is_some();
            if !self.calls.iter().any(others) {
                let done = self.queue.leave_line(studio);
                log_failure("could not leave the line", done);
            }
            if call.class == ToolClass::Playtest {
                self.unpark(studio);
            }
            return false;
        }
        if let Some(mut running) = take(&mut self.playtests, |running| running.id == *id) {
            match running.test.cancel() {
                Some(next) => self.run_playtest(running.id, running.test, next),
                None => self.playtests.push(running),
            }
            return false;
        }
        // Studio may leave a cancelled request unanswered.
        let key = id.to_string();
        match self.tracked.remove(&key) {
            Some(Tracked::Edit { studio, id }) => self.finish_edit(&studio, &id, false),
            Some(Tracked::Op { studio, id }) => self.finish_op(&studio, &id),
            Some(Tracked::Subagent { studio }) => {
                self.end_hold(&studio, false);
                self.held.remove(&studio);
            }
            Some(other) => {
                self.tracked.insert(key, other);
            }
            None => {}
        }
        true
    }

    /// Ends an edit. One that is `recorded` makes the next Play of others wait until it settled.
    fn finish_edit(&self, studio: &str, id: &str, recorded: bool) {
        let done = self.queue.end_edit(studio, id, recorded);
        log_failure("could not end the edit", done);
    }

    fn finish_op(&self, studio: &str, id: &str) {
        log_failure("could not end the operation", self.queue.end_op(studio, id));
    }

    pub(super) fn hear_studio(&mut self, line: Vec<u8>) {
        match rpc::read_studio(&line) {
            FromStudio::Own { id, reply } => self.own_answered(id, reply),
            FromStudio::Response { id, failed } => match self.tracked.remove(&id.to_string()) {
                Some(tracked) => self.answered(tracked, failed, line),
                None => push_line(&mut self.to_client, &line),
            },
            FromStudio::Other => push_line(&mut self.to_client, &line),
        }
    }

    fn answered(&mut self, tracked: Tracked, failed: bool, mut line: Vec<u8>) {
        // The queue's file is slow next to the messages that are ready to go out.
        self.flush();
        match tracked {
            Tracked::ToolsList => {
                let changed = rpc::change_list(&mut line, "tools", |tools| {
                    if !tools.iter().any(|tool| tool.field("name") == "playtest") {
                        tools.push(playtest::schema());
                    }
                });
                log_failure("could not offer playtest", changed.map_err(Into::into));
            }
            Tracked::Edit { studio, id } => self.finish_edit(&studio, &id, !failed),
            Tracked::Op { studio, id } => self.finish_op(&studio, &id),
            Tracked::Subagent { studio } => {
                self.start_look(studio, Then::Answer { line, forget: true });
                return;
            }
            Tracked::PlayStart { studio, .. } if failed => self.end_hold(&studio, true),
            Tracked::PlayStart { studio, edits } => {
                self.mark_play_active(&studio);
                if let Some(notice) = recent_edits_notice(&edits) {
                    let changed = rpc::change_list(&mut line, "content", |content| {
                        content.push(json!({ "type": "text", "text": notice }));
                    });
                    log_failure("could not name recent edits", changed.map_err(Into::into));
                }
            }
            Tracked::PlayStop { studio } if failed => {
                let forget = false;
                self.start_look(studio, Then::Answer { line, forget });
                return;
            }
            Tracked::PlayStop { studio } => self.end_hold(&studio, true),
        }
        push_line(&mut self.to_client, &line);
    }
}
