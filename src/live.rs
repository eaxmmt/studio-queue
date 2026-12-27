//! `watch --json`: says what is open in Studio and who uses it, for a program that shows it.
//!
//! Each line is one JSON object with all there is to know, written when it differs from the last.

use std::io::{self, Write as _};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use sysinfo::System;

use crate::cli::waits_out;
use crate::client::Client;
use crate::config::text;
use crate::json::Fields as _;
use crate::process::is_running;
use crate::queue::{Queue, now_ms};
use crate::state::{HoldKind, QueueState};
use crate::studio::Server;

const LIST_REPLY: Duration = Duration::from_secs(10);
/// Asking Studio takes longer than reading the queue, and places open less often.
const LIST_EVERY: Duration = Duration::from_secs(2);
/// Says the same again now and then: writing is how it notices that nobody reads any more.
const REPEAT: Duration = Duration::from_secs(30);

#[derive(Debug, Serialize)]
struct Live {
    studio: Studio,
    places: Vec<Place>,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Studio {
    /// Its MCP server isn't there.
    Missing,
    Closed,
    /// It is open and lists no place.
    Silent,
    Open,
}

/// A place that is open in Studio.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Place {
    id: String,
    name: String,
    /// `""` if it has none.
    #[serde(rename = "place_id")]
    number: String,
    /// `""` if it has none.
    file: String,
    play: Option<Play>,
    waiting: Vec<Work>,
    working: Vec<Work>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Play {
    owner: String,
    kind: HoldKind,
    seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Work {
    owner: String,
    tool: String,
    target: String,
}

/// Writes only what is new.
#[derive(Debug, Default)]
struct Out {
    last: Option<(String, Instant)>,
}

impl Out {
    fn show(&mut self, studio: Studio, places: Vec<Place>) -> io::Result<()> {
        let line = serde_json::to_string(&Live { studio, places })?;
        if let Some((last, at)) = &self.last
            && *last == line
            && at.elapsed() < REPEAT
        {
            return Ok(());
        }
        let mut out = io::stdout().lock();
        out.write_all(format!("{line}\n").as_bytes())?;
        out.flush()?;
        self.last = Some((line, Instant::now()));
        Ok(())
    }
}

/// Reads the answer of Studio's `list_roblox_studios`, by id. `None` if it is something else.
fn read_places(text: &str) -> Option<Vec<Place>> {
    let answer: Value = serde_json::from_str(text).ok()?;
    let mut places: Vec<Place> = (answer.get("studios")?.as_array().into_iter().flatten())
        .filter_map(|studio| {
            let text_of = |key| studio.text(key).filter(|text| !text.is_empty());
            let number = match studio.field("placeId").as_u64() {
                None | Some(0) => String::new(),
                Some(id) => id.to_string(),
            };
            let id = text_of("id")?;
            // Studio takes a moment to name a place that it just opened.
            let name = text_of("name")?;
            let ending = format!(" (placeId: {number})");
            Some(Place {
                id: id.to_owned(),
                name: name.strip_suffix(&ending).unwrap_or(name).to_owned(),
                number,
                file: text_of("file").unwrap_or_default().to_owned(),
                play: None,
                waiting: Vec::new(),
                working: Vec::new(),
            })
        })
        .collect();
    places.sort_by(|a, b| a.id.cmp(&b.id));
    Some(places)
}

impl Place {
    /// Adds who plays, waits and works in it.
    fn with_queue(mut self, state: QueueState, now: u64) -> Self {
        self.play = state.holder.map(|holder| Play {
            owner: holder.owner_id,
            kind: holder.kind,
            seconds: now.saturating_sub(holder.since_ms) / 1000,
        });
        let waiters = (state.waiters.into_iter()).filter(|waiter| waiter.timed_out_at_ms.is_none());
        self.waiting = waiters
            .map(|waiter| Work {
                owner: waiter.owner_id,
                tool: waiter.tool,
                target: String::new(),
            })
            .collect();
        let edits = state.active_edits.into_iter().map(|edit| Work {
            owner: edit.owner_id,
            tool: edit.tool,
            target: edit.target,
        });
        let ops = state.active_ops.into_iter().map(|op| Work {
            owner: op.owner_id,
            tool: op.tool,
            target: String::new(),
        });
        self.working = edits.chain(ops).collect();
        self
    }
}

fn with_queues(queue: &Queue, places: &[Place]) -> Vec<Place> {
    let now = now_ms();
    let place = |place: &Place| {
        let place = place.clone();
        match queue.inspect(&place.id) {
            Ok(state) => place.with_queue(state, now),
            // One that can't be read right now is shown without its queue.
            Err(_) => place,
        }
    };
    places.iter().map(place).collect()
}

/// The open places, or `None` if Studio's server didn't say.
fn ask_places(studio: &mut Client) -> Option<Vec<Place>> {
    let reply = studio.call("list_roblox_studios", LIST_REPLY)?;
    if reply.ok {
        read_places(&reply.text)
    } else {
        None
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// It was asked to stop.
    Stopped,
    /// Studio closed, or its server is gone.
    StudioGone,
}

#[derive(Debug)]
struct Watch<'a> {
    queue: Queue,
    system: System,
    /// The file name of Studio itself.
    exe: String,
    out: Out,
    interval: Duration,
    stop: &'a Receiver<()>,
}

impl Watch<'_> {
    fn run(&mut self) -> io::Result<()> {
        loop {
            if is_running(&mut self.system, &self.exe) {
                let server = Server::find();
                if server.exists() {
                    // Studio's own MCP server knows which places are open.
                    let mut studio = Client::start(server.command(), false)?;
                    studio.initialize("studio-queue-watch", LIST_REPLY);
                    let ended = self.follow(&mut studio);
                    studio.finish()?;
                    if ended? == Ended::Stopped {
                        return Ok(());
                    }
                } else {
                    self.out.show(Studio::Missing, Vec::new())?;
                }
            } else {
                self.out.show(Studio::Closed, Vec::new())?;
            }
            if !waits_out(self.stop, LIST_EVERY) {
                return Ok(());
            }
        }
    }

    /// Follows an open Studio.
    fn follow(&mut self, studio: &mut Client) -> io::Result<Ended> {
        let mut places = Vec::new();
        let mut list_due = Instant::now();
        while is_running(&mut self.system, &self.exe) {
            if Instant::now() >= list_due {
                // If the server is gone, the next round starts another.
                let Some(now) = ask_places(studio) else {
                    return Ok(Ended::StudioGone);
                };
                places = now;
                list_due = Instant::now() + LIST_EVERY;
            }
            let places = with_queues(&self.queue, &places);
            let state = if places.is_empty() {
                Studio::Silent
            } else {
                Studio::Open
            };
            self.out.show(state, places)?;
            if !waits_out(self.stop, self.interval) {
                return Ok(Ended::Stopped);
            }
        }
        Ok(Ended::StudioGone)
    }
}

/// Runs until `stop` says so, or until nobody reads what it says.
pub(crate) fn run(interval: Duration, stop: &Receiver<()>) -> io::Result<()> {
    let mut watch = Watch {
        queue: Queue::outside(),
        system: System::new().map_err(io::Error::other)?,
        exe: text("STUDIO_QUEUE_STUDIO_EXE").unwrap_or_else(|| "RobloxStudioBeta.exe".to_owned()),
        out: Out::default(),
        interval,
        stop,
    };
    watch.run()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn places_are_read_by_id_with_their_number_apart_from_their_name() {
        let text = r#"{"studios":[{"id":"b","name":"Pizza (placeId: 12)","placeId":12},
            {"id":"a","name":"Kart.rbxl","file":"C:\\Kart.rbxl"},{"id":"c","name":null}]}"#;
        let places = read_places(text).unwrap();
        let [kart, pizza] = &places[..] else {
            panic!("{places:?}");
        };
        assert_eq!((&*kart.id, &*kart.file), ("a", "C:\\Kart.rbxl"));
        assert_eq!(kart.number, "");
        assert_eq!((&*pizza.name, &*pizza.number), ("Pizza", "12"));
        assert_eq!(read_places("oops"), None);
    }

    #[test]
    fn a_place_shows_who_plays_waits_and_works() {
        let state = json!({
            "studio_id": "a",
            "holder": { "owner_id": "x", "pid": 7, "kind": "playtest", "since_ms": 1_000, "last_activity_ms": 0 },
            "waiters": [
                // This one gave up its turn, and only its place in line is kept.
                { "owner_id": "y", "pid": 1, "seq": 1, "enqueued_ms": 0, "heartbeat_ms": 0, "tool": "t", "timed_out_at_ms": 1 },
                { "owner_id": "w", "pid": 1, "seq": 2, "enqueued_ms": 0, "heartbeat_ms": 0, "tool": "t" },
            ],
            "active_ops": [{ "id": "1", "owner_id": "z", "pid": 1, "tool": "screen_capture", "started_ms": 0 }],
        });
        let state = serde_json::from_value(state).unwrap();
        let place = read_places(r#"{"studios":[{"id":"a","name":"A"}]}"#)
            .unwrap()
            .remove(0);
        let place = serde_json::to_value(place.with_queue(state, 43_900)).unwrap();
        assert_eq!(
            place["play"],
            json!({ "owner": "x", "kind": "playtest", "seconds": 42 })
        );
        assert_eq!(
            place["waiting"],
            json!([{ "owner": "w", "tool": "t", "target": "" }])
        );
        assert_eq!(
            place["working"],
            json!([{ "owner": "z", "tool": "screen_capture", "target": "" }])
        );
    }
}
