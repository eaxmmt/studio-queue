//! Who may start and stop Play, and when.

use std::fs;
use std::time::Instant;

use serde_json::json;

use crate::harness::{Agent, Rig, ms, wait_for};

/// Lets `first` and then `second` queue behind `holder`, and checks that they play in that order.
fn check_order(rig: &Rig, holder: &mut Agent, first: &mut Agent, second: &mut Agent) {
    holder.play();
    let early = first.begin_play();
    rig.wait_for_line(1);
    let late = second.begin_play();
    rig.wait_for_line(2);
    holder.stop();
    first.answer(early).passed();
    second.must_wait(ms(20));
    first.stop();
    second.answer(late).passed();
    second.stop();
}

#[test]
fn waiting_agents_get_play_in_the_order_they_asked() {
    let rig = Rig::new();
    let [mut a, mut b, mut c] = ["agent-A", "agent-B", "agent-C"].map(|owner| rig.agent(owner));
    // Without a queue, the right one would often win by chance.
    for _ in 0..5 {
        check_order(&rig, &mut a, &mut b, &mut c);
        check_order(&rig, &mut a, &mut c, &mut b);
    }
    rig.assert_no_violations();
}

#[test]
fn an_agent_that_timed_out_keeps_its_place_in_line() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    let mut b = rig.agent_with("agent-B", &[("STUDIO_QUEUE_WAIT_MS", "250")]);
    let mut c = rig.agent("agent-C");
    a.play();
    let id = b.begin_play();
    let refused = b.answer(id).refused();
    assert!(refused.text().contains("reserved for 90s"));
    let for_c = c.begin_play();
    rig.wait_for_line(2);

    // A new proxy of the same agent takes over the place, ahead of C.
    let mut again = rig.agent("agent-B");
    let for_b = again.begin_play();
    wait_for("B is back in line", || {
        let waiters = rig.queue().waiters;
        waiters
            .iter()
            .all(|waiter| waiter.timed_out_at_ms.is_none())
            .then_some(())
    });
    a.stop();
    again.answer(for_b).passed();
    c.must_wait(ms(200));
    again.stop();
    c.answer(for_c).passed();
}

#[test]
fn tools_that_do_not_touch_the_place_never_wait() {
    let rig = Rig::new();
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent(owner));
    a.play();
    let started = Instant::now();
    for tool in ["script_read", "get_best_practices", "list_roblox_studios"] {
        b.call(tool, json!({ "studio_id": "s1" })).passed();
    }
    assert!(started.elapsed() < ms(2_000));
}

#[test]
fn each_studio_has_its_own_queue() {
    let rig = Rig::new();
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent(owner));
    a.play();
    let started = Instant::now();
    let args = json!({ "studio_id": "s2", "is_start": true });
    b.call("start_stop_play", args).passed();
    assert!(started.elapsed() < ms(2_000));
}

#[test]
fn an_idle_holder_stops_its_own_play_once_somebody_waits() {
    let rig = Rig::new();
    let vars = [("STUDIO_QUEUE_IDLE_HOLD_MS", "350")];
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent_with(owner, &vars));
    a.play();
    b.play();
    // B would stop it later, had A not.
    assert_eq!(rig.plays("agent-A"), ["start", "stop"]);
    rig.assert_no_violations();
}

/// B gets Play after the user stops it in Studio, which then reports `edit` instead of `play`.
fn check_manual_stop(play: &str, edit: &str) {
    let rig = Rig::new();
    let report = rig.write("report", play);
    let vars = [
        ("MOCK_STATE_FILE", report.to_str().unwrap()),
        ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "150"),
    ];
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent_with(owner, &vars));
    a.play();
    let for_b = b.begin_play();
    b.must_wait(ms(250));
    rig.write("report", edit);
    b.answer(for_b).passed();
}

#[test]
fn a_stop_by_the_user_in_studio_frees_it() {
    check_manual_stop(
        "- Current Studio Mode: Play\n- Available DataModels: Client, Server",
        "- Current Studio Mode: Edit",
    );
}

#[test]
fn a_stop_by_the_user_is_also_seen_in_a_json_report() {
    check_manual_stop(
        r#"{"current_studio_mode": "Play", "available_datamodels": ["Client", "Server"]}"#,
        r#"{"current_studio_mode": "Edit", "available_datamodels": ["Edit"]}"#,
    );
}

#[test]
fn a_cancelled_wait_never_reaches_studio() {
    let rig = Rig::new();
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent(owner));
    a.play();
    let for_b = b.begin_play();
    rig.wait_for_line(1);
    b.cancel(for_b);
    rig.wait_for_line(0);
    a.stop();
    b.must_wait(ms(250));
    assert_eq!(rig.plays("agent-B"), [""; 0]);
}

#[test]
fn play_that_fails_to_start_leaves_the_studio_free() {
    let rig = Rig::new();
    let mut a = rig.agent_with("agent-A", &[("MOCK_FAIL_PLAY_START", "1")]);
    let mut b = rig.agent("agent-B");
    let id = a.begin_play();
    a.answer(id).refused();
    assert!(rig.queue().holder.is_none());
    b.play();
}

#[test]
fn a_damaged_state_file_does_not_block_the_queue() {
    let rig = Rig::new();
    rig.write("s1.json", "<<<corrupt json");
    let mut a = rig.agent("agent-A");
    a.play();
    assert_eq!(rig.queue().holder.unwrap().owner_id, "agent-A");
    a.stop();
}

#[test]
fn a_queue_that_cannot_be_written_refuses_calls_and_keeps_the_proxy_alive() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    // Where the lock file would be.
    fs::create_dir(rig.path("s1.lock")).unwrap();
    let id = a.begin_play();
    let refused = a.answer(id).refused();
    assert!(refused.text().contains("lock error"));
    a.warm_up();
    assert_eq!(rig.plays("agent-A"), [""; 0]);
}

#[test]
fn an_agent_cannot_stop_another_agents_play() {
    let rig = Rig::new();
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent(owner));
    a.play();
    let for_b = b.begin_stop();
    b.must_wait(ms(250));
    assert_eq!(rig.plays("agent-B"), [""; 0]);
    a.stop();
    b.answer(for_b).passed();
}

#[test]
fn an_observer_reads_during_another_agents_play_but_does_not_change_anything() {
    let rig = Rig::new();
    let mut a = rig.agent("thread:one");
    let mut b = rig.agent_with("thread:two", &[("STUDIO_QUEUE_OBSERVER", "1")]);
    a.play();
    let studio = json!({ "studio_id": "s1" });
    for tool in [
        "skill",
        "get_console_output",
        "search_game_tree",
        "inspect_instance",
    ] {
        b.call(tool, studio.clone()).passed();
    }
    let plain = json!({ "studio_id": "s1", "capture_id": "c", "datamodel_type": "Client" });
    b.call("screen_capture", plain).passed();
    let queue = rig.queue();
    assert!(queue.waiters.is_empty() && queue.active_ops.is_empty());

    for (tool, args) in [
        (
            "screen_capture",
            json!({ "studio_id": "s1", "camera_position": [0, 9, 0] }),
        ),
        (
            "screen_capture",
            json!({ "studio_id": "s1", "video": true }),
        ),
        ("open_cloud_invoke", studio.clone()),
        ("subagent", studio.clone()),
        (
            "start_stop_play",
            json!({ "studio_id": "s1", "is_start": false }),
        ),
    ] {
        let id = b.begin(tool, args);
        b.must_wait(ms(150));
        b.cancel(id);
    }
    a.hang_up();
    b.call("subagent", studio).passed();
    assert!(rig.queue().holder.is_none());
}
