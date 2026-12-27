//! The `playtest` tool, and Studio's own `subagent`, which also plays.

use serde_json::{Value, json};

use crate::harness::{Rig, wait_for};

fn quick() -> Value {
    json!({ "studio_id": "s1", "wait_seconds": 0, "include_console": false })
}

fn running(code: &str) -> Value {
    let steps = json!([{ "action": "luau", "code": code }]);
    json!({ "studio_id": "s1", "wait_seconds": 0, "steps": steps })
}

#[test]
fn a_playtest_runs_its_steps_reports_errors_and_always_stops_play() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    let listed = a.request("tools/list", json!({}));
    let tools = a.answer(listed).passed();
    let tools = tools.result()["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "playtest"));

    let passed = a.call(
        "playtest",
        json!({
            "studio_id": "s1", "wait_seconds": 0, "include_console": true, "console_filter": "errors",
            "steps": [
                { "action": "luau", "code": "print('hello')", "datamodel_type": "Server" },
                { "action": "screenshot", "capture_id": "shot1" },
            ],
        }),
    );
    let passed = passed.passed();
    let text = passed.text();
    assert!(text.contains("Playtest passed"));
    assert!(text.contains("1. luau (Server): ok — ok: print('hello')"));
    assert!(text.contains("2. screenshot: ok (1 image)"));
    assert!(text.contains("Error: Attempt to index nil (x2)"));
    assert!(!text.contains("Info: Booted"));
    let image = &passed.result()["content"][1];
    assert_eq!(image["type"], "image");
    assert_eq!(image["data"], "iVBORw0KGgo=");

    a.call("playtest", running("FAIL_LUAU")).refused();
    assert!(rig.queue().holder.is_none());
    assert_eq!(rig.plays("agent-A"), ["start", "stop", "start", "stop"]);
}

#[test]
fn two_playtests_of_one_agent_run_one_after_the_other() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    let first = a.begin("playtest", running("FIRST"));
    let second = a.begin("playtest", running("SECOND"));
    a.answer(first).passed();
    a.answer(second).passed();
    assert_eq!(rig.plays("agent-A"), ["start", "stop", "start", "stop"]);
    rig.assert_no_violations();
}

#[test]
fn a_cancelled_playtest_stops_play_and_gets_no_answer() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    let id = a.begin("playtest", json!({ "studio_id": "s1", "wait_seconds": 20 }));
    wait_for("Play started", || {
        let holder = rig.queue().holder;
        holder
            .is_some_and(|holder| holder.play_active)
            .then_some(())
    });
    a.cancel(id);
    wait_for("Play stopped", || {
        rig.queue().holder.is_none().then_some(())
    });
    // The next answer is to the next request.
    a.warm_up();
    assert_eq!(rig.plays("agent-A"), ["start", "stop"]);
}

#[test]
fn a_playtest_without_a_studio_is_refused_before_it_reaches_studio() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    let refused = a.call("playtest", json!({ "wait_seconds": 0 })).refused();
    assert!(refused.text().contains("studio_id"));
    assert_eq!(rig.calls(), [""; 0]);
}

#[test]
fn a_playtest_that_cannot_stop_play_says_so_and_keeps_the_studio_until_it_is_recovered() {
    let rig = Rig::new();
    let stuck = rig.write("stuck", "");
    let vars = [
        ("MOCK_FAIL_PLAY_STOP_FILE", stuck.to_str().unwrap()),
        ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "100"),
    ];
    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent_with(owner, &vars));
    let failed = a.call("playtest", quick()).refused().text();
    assert!(failed.contains("completed with errors"));
    assert!(failed.contains("failed to stop Play mode"));
    assert!(rig.queue().holder.unwrap().needs_recovery);

    std::fs::remove_file(stuck).unwrap();
    b.call("playtest", quick()).passed();
    assert!(rig.queue().holder.is_none());
    rig.assert_no_violations();
}

#[test]
fn a_subagent_holds_play_until_studio_is_back_in_edit_mode() {
    let rig = Rig::new();
    let mut a = rig.agent_with("agent-A", &[("MOCK_RUNTIME_OP_DELAY_MS", "700")]);
    let id = a.begin("subagent", json!({ "studio_id": "s1" }));
    let holder = wait_for("the subagent plays", || rig.queue().holder);
    assert_eq!(holder.kind, "playtest");
    a.answer(id).passed();
    assert!(rig.queue().holder.is_none());
}

#[test]
fn a_playtest_works_for_a_client_that_sends_protocol_fields_with_each_request() {
    let rig = Rig::new();
    let mut a = rig.agent("agent-A");
    a.modernize();
    let passed = a.call("playtest", running("print('hello')")).passed();
    assert!(passed.text().contains("1. luau (Server): ok"));
    assert!(rig.queue().holder.is_none());
    assert_eq!(rig.plays("agent-A"), ["start", "stop"]);
}
