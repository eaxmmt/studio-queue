//! Edits and other running calls, which keep Play and each other waiting.

use std::thread;
use std::time::Instant;

use serde_json::{Value, json};

use crate::harness::{Rig, ms, wait_for};

fn edit_of(script: &str) -> Value {
    json!({ "studio_id": "s1", "file_path": script, "edits": [] })
}

const COMBAT: &str = "game.ServerScriptService.Combat";

impl Rig {
    /// Waits until Studio works on something of an agent.
    fn wait_for_work(&self) {
        wait_for("somebody works", || {
            let queue = self.queue();
            (queue.active_edits.len() + queue.active_ops.len() > 0).then_some(())
        });
    }
}

#[test]
fn play_waits_for_an_edit_to_settle_and_names_it() {
    let rig = Rig::new();
    let settle = ("STUDIO_QUEUE_EDIT_SETTLE_MS", "300");
    let mut editor = rig.agent_with("agent-editor", &[settle, ("MOCK_EDIT_DELAY_MS", "250")]);
    let mut tester = rig.agent_with("agent-tester", &[settle]);
    editor.warm_up();
    tester.warm_up();
    let edit = editor.begin("multi_edit", edit_of("Server/Combat.luau"));
    rig.wait_for_work();
    let play = tester.begin_play();
    editor.answer(edit).passed();
    let edited = Instant::now();
    let played = tester.answer(play).passed().text();
    // The edit ended a little before its answer came here.
    assert!(edited.elapsed() >= ms(250), "{:?}", edited.elapsed());
    assert!(played.contains("[studio-queue] Recent edits by other agents:"));
    assert!(played.contains("Server/Combat.luau"));
    rig.assert_no_violations();
}

#[test]
fn play_never_starts_during_a_slow_edit_but_keeps_its_place_in_line() {
    let rig = Rig::new();
    let settle = ("STUDIO_QUEUE_EDIT_SETTLE_MS", "50");
    let mut editor = rig.agent_with("agent-editor", &[settle, ("MOCK_EDIT_DELAY_MS", "900")]);
    let patience = ("STUDIO_QUEUE_MAX_EDIT_WAIT_MS", "220");
    let mut tester = rig.agent_with("agent-tester", &[settle, patience]);
    editor.warm_up();
    tester.warm_up();
    let edit = editor.begin("multi_edit", edit_of(COMBAT));
    rig.wait_for_work();
    let id = tester.begin_play();
    tester.answer(id).refused();
    let queue = rig.queue();
    assert!(queue.holder.is_none());
    let [waiter] = &queue.waiters[..] else {
        panic!("{queue:?}");
    };
    assert!(waiter.owner_id == "agent-tester" && waiter.timed_out_at_ms.is_some());

    editor.answer(edit).passed();
    tester.play();
    tester.stop();
    rig.assert_no_violations();
}

#[test]
fn edits_to_one_script_take_turns_and_edits_to_others_do_not_wait() {
    let rig = Rig::new();
    let vars = [("MOCK_EDIT_DELAY_MS", "300")];
    let [mut a, mut b, mut c] =
        ["agent-A", "agent-B", "agent-C"].map(|owner| rig.agent_with(owner, &vars));
    for agent in [&mut a, &mut b, &mut c] {
        agent.warm_up();
    }
    let started = Instant::now();
    let for_a = a.begin("multi_edit", edit_of(COMBAT));
    rig.wait_for_work();
    // The same script as A's, spelled in another way.
    let for_b = b.begin("multi_edit", edit_of("ServerScriptService/Combat"));
    let for_c = c.begin("multi_edit", edit_of("ServerScriptService.Shop"));
    a.answer(for_a).passed();
    c.answer(for_c).passed();
    let c_took = started.elapsed();
    b.answer(for_b).passed();
    let b_took = started.elapsed();
    assert!(b_took >= ms(600), "B did not wait for A: {b_took:?}");
    assert!(c_took < b_took, "C took {c_took:?} and B {b_took:?}");
    rig.assert_no_violations();
}

#[test]
fn play_waits_for_a_call_that_is_still_running() {
    let rig = Rig::new();
    let mut a = rig.agent_with("agent-A", &[("MOCK_RUNTIME_OP_DELAY_MS", "400")]);
    let mut b = rig.agent("agent-B");
    a.warm_up();
    b.warm_up();
    let shot = json!({ "studio_id": "s1", "capture_id": "shot1" });
    let capture = a.begin("screen_capture", shot);
    rig.wait_for_work();
    b.play();
    a.answer(capture).passed();
    rig.assert_no_violations();
}

#[test]
fn a_cancelled_edit_does_not_keep_others_waiting() {
    let rig = Rig::new();
    let mut a = rig.agent_with("agent-A", &[("MOCK_EDIT_DELAY_MS", "3000")]);
    let mut b = rig.agent("agent-B");
    let edit = a.begin("multi_edit", edit_of(COMBAT));
    rig.wait_for_work();
    a.cancel(edit);
    wait_for("the edit is over", || {
        rig.queue().active_edits.is_empty().then_some(())
    });
    b.play();
}

#[test]
fn a_long_edit_is_kept_alive_past_the_time_after_which_a_silent_one_is_dropped() {
    let rig = Rig::new();
    let max_hold = ("STUDIO_QUEUE_MAX_HOLD_MS", "300");
    let vars = [
        max_hold,
        ("MOCK_EDIT_DELAY_MS", "650"),
        ("STUDIO_QUEUE_IDLE_HOLD_MS", "200"),
        ("STUDIO_QUEUE_EDIT_SETTLE_MS", "50"),
        ("STUDIO_QUEUE_MAX_EDIT_WAIT_MS", "2000"),
    ];
    let [mut editor, mut tester] =
        ["agent-editor", "agent-tester"].map(|owner| rig.agent_with(owner, &vars));
    editor.warm_up();
    tester.warm_up();
    let edit = editor.begin("multi_edit", edit_of(COMBAT));
    thread::sleep(ms(380));
    assert_eq!(rig.queue_with(&[max_hold]).active_edits.len(), 1);
    tester.play();
    editor.answer(edit).passed();
    tester.stop();
    rig.assert_no_violations();
}
