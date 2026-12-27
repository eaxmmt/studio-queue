//! Proxies that end, crash or fall silent while Studio plays.

use std::fs;

use serde_json::{Value, json};

use crate::harness::{Rig, ms, wait_for};

const OFTEN: (&str, &str) = ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "100");

impl Rig {
    /// Starts Play for `agent-A` and then kills its proxy.
    fn crash_during_play(&self) {
        self.agent("agent-A").play();
    }
}

#[test]
fn a_crashed_holder_is_not_dropped_before_studio_is_stopped() {
    let rig = Rig::new();
    let mut b = rig.agent_with("agent-B", &[OFTEN]);
    rig.crash_during_play();
    let holder = rig.queue().holder.unwrap();
    assert!(holder.owner_id == "agent-A" && holder.needs_recovery);
    // The fake Studio still plays, so B has to stop it first.
    b.play();
    assert_eq!(rig.plays("agent-B"), ["stop", "start"]);
    rig.assert_no_violations();
}

#[test]
fn a_crashed_holder_whose_studio_already_stopped_makes_way() {
    let rig = Rig::new();
    let mut b = rig.agent("agent-B");
    rig.crash_during_play();
    // Studio was started again.
    fs::remove_file(rig.path("world")).unwrap();
    b.play();
    assert_eq!(rig.plays("agent-B"), ["start"]);
}

#[test]
fn an_agent_that_hangs_up_stops_its_play_first() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    a.play();
    a.hang_up();
    assert!(rig.queue().holder.is_none());
    assert_eq!(rig.plays("agent-A"), ["start", "stop"]);
}

#[cfg(windows)]
#[test]
fn ctrl_break_stops_play_and_frees_the_studio() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    a.play();
    a.interrupt();
    assert!(rig.queue().holder.is_none());
    assert_eq!(rig.plays("agent-A"), ["start", "stop"]);
}

#[test]
fn a_holder_that_cannot_stop_play_keeps_the_studio_until_another_agent_recovers_it() {
    let rig = Rig::new();
    let stuck = rig.path("stuck");
    let stuck_var = ("MOCK_FAIL_PLAY_STOP_FILE", stuck.to_str().unwrap());
    let vars = [stuck_var, OFTEN];
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent_with(owner, &vars));
    let impatient = [stuck_var, OFTEN, ("STUDIO_QUEUE_WAIT_MS", "350")];
    let mut c = rig.agent_with("agent-C", &impatient);
    a.play();

    rig.write("stuck", "");
    let id = a.begin_stop();
    a.answer(id).refused();
    let holder = rig.queue().holder.unwrap();
    assert!(holder.owner_id == "agent-A" && holder.needs_recovery);
    let id = c.begin_play();
    let refused = c.answer(id).refused();
    assert!(refused.text().contains("still in Play mode"));

    fs::remove_file(stuck).unwrap();
    // C gave up, but it is still first in line until B asks.
    b.play();
    b.stop();
    rig.assert_no_violations();
}

/// Takes the lease away from the current holder, as if it had gone silent.
fn force_recovery(rig: &Rig) {
    let lock = fs::File::create(rig.path("s1.lock")).unwrap();
    lock.lock().unwrap();
    let state = fs::read(rig.path("s1.json")).unwrap();
    let mut state: Value = serde_json::from_slice(&state).unwrap();
    assert_eq!(state["holder"]["needs_recovery"], false);
    state["holder"]["needs_recovery"] = json!(true);
    rig.write("s1.json", &state.to_string());
}

#[test]
fn a_replaced_proxy_of_the_same_agent_leaves_its_successors_play_alone() {
    let rig = Rig::new();
    let old_log = rig.path("old.log");
    let mut old = rig.agent_with("thread", &[("MOCK_LOG_FILE", old_log.to_str().unwrap())]);
    let mut new = rig.agent("thread");
    let args = json!({ "studio_id": "s1", "wait_seconds": 2 });
    let playtest = old.begin("playtest", args);
    wait_for("the playtest plays", || {
        let holder = rig.queue().holder;
        holder
            .is_some_and(|holder| holder.play_active)
            .then_some(())
    });
    let play = new.begin_play();
    new.must_wait(ms(200));
    force_recovery(&rig);
    new.answer(play).passed();
    let lost = old.answer(playtest).refused();
    assert!(lost.text().contains("lost"));
    old.hang_up();
    let holder = rig.queue().holder.unwrap();
    assert!(holder.pid == new.pid() && !holder.needs_recovery);
    // It started Play once, and left the stop to its successor.
    let old_calls = fs::read_to_string(old_log).unwrap();
    assert_eq!(old_calls.matches("start_stop_play").count(), 1);
}

#[test]
fn a_client_that_sends_protocol_fields_has_its_play_stopped_when_it_hangs_up() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    a.modernize();
    a.play();
    a.hang_up();
    assert!(rig.queue().holder.is_none());
    assert_eq!(rig.plays("agent-A"), ["start", "stop"]);
}

#[test]
fn a_client_that_sends_protocol_fields_recovers_studio_from_a_crashed_holder() {
    let rig = Rig::new();
    let mut b = rig.agent_with("agent-B", &[OFTEN]);
    b.modernize();
    rig.crash_during_play();
    b.play();
    rig.assert_no_violations();
}

#[test]
fn a_proxy_ends_when_studio_does_and_leaves_its_play_for_others_to_recover() {
    let rig = Rig::new();
    let mut a = rig.agent_with("agent-A", &[("MOCK_EXIT_ON", "script_read")]);
    a.play();
    a.begin("script_read", json!({ "studio_id": "s1" }));
    let code = a.exit_code();
    assert_eq!(code, Some(3));
    assert!(rig.queue().holder.unwrap().needs_recovery);
}
