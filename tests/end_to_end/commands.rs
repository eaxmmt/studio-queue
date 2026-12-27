//! The commands other than the proxy itself.

use std::fs;
use std::time::SystemTime;

use serde_json::json;

use crate::harness::{FAKE_STUDIO, Program, Rig, program};

/// What a command printed, after it ended well.
fn output(rig: &Rig, args: &[&str]) -> String {
    let output = rig.run(args);
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn status_and_clear_show_and_free_a_held_studio() {
    let rig = Rig::new();
    let empty = output(&rig, &["status"]);
    assert_eq!(empty, "No active Roblox Studio queues.\n");

    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent(owner));
    a.play();
    let for_b = b.begin_play();
    rig.wait_for_line(1);
    let shown = output(&rig, &["status", "--studio", "s1"]);
    assert!(shown.contains("Holder: owner=agent-A"));
    assert!(shown.contains("#1 owner=agent-B"));
    assert_eq!(rig.queue().holder.unwrap().pid, a.pid());

    let cleared = output(&rig, &["clear"]);
    assert!(cleared.contains("Cleared holder 'agent-A'") && cleared.contains("'s1'"));
    b.answer(for_b).passed();
}

#[test]
fn wrong_arguments_are_refused() {
    let rig = Rig::new();
    for args in [
        &["status", "--studio"][..],
        &["watch", "--json", "--studio", "s1"],
        &["no-such-command"],
    ] {
        assert_eq!(rig.run(args).status.code(), Some(2), "{args:?}");
    }
}

#[cfg(windows)]
#[test]
fn watch_redraws_until_ctrl_break() {
    let rig = Rig::new();
    let mut watch = Program::start(rig.command(&["watch", "--interval", "100"]));
    let top = "\u{1b}[2J\u{1b}[Hstudio-queue v";
    watch.says(top);
    watch.says(top);
    watch.press_ctrl_break();
    watch.must_end();
    assert_eq!(watch.rest().last().unwrap(), "Stopped watching.");
}

#[cfg(windows)]
#[test]
fn doctor_finds_the_newest_studio_without_its_batch_file() {
    let rig = Rig::new();
    for version in ["old", "new"] {
        let folder = rig.path("Roblox/Versions").join(version);
        fs::create_dir_all(&folder).unwrap();
        fs::copy(FAKE_STUDIO, folder.join("StudioMCP.exe")).unwrap();
    }
    let old = rig.path("Roblox/Versions/old/StudioMCP.exe");
    let old = fs::File::options().write(true).open(old).unwrap();
    old.set_modified(SystemTime::UNIX_EPOCH).unwrap();
    let mut command = rig.command(&["doctor"]);
    let output = command.env("LOCALAPPDATA", rig.path("")).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.contains("new\\StudioMCP.exe"));
    assert!(said.contains("'playtest' injected"));
}

#[test]
fn doctor_says_when_studios_server_does_not_run() {
    let rig = Rig::new();
    let mut command = rig.command(&["doctor"]);
    command.env("STUDIO_QUEUE_CHILD_CMD", rig.path("gone.exe"));
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("NO RESPONSE") && said.contains("gone.exe"));
}

#[test]
fn watch_json_says_which_places_are_open_and_who_uses_them() {
    let rig = Rig::new();
    let place = json!({ "id": "s1", "name": "Pizza (placeId: 12)", "placeId": 12 });
    let studios = rig.write("studios", &json!({ "studios": [place] }).to_string());
    let mut command = rig.command(&["watch", "--json", "--interval", "100"]);
    command
        .env("STUDIO_QUEUE_CHILD_CMD", FAKE_STUDIO)
        .env("MOCK_STUDIOS_FILE", studios)
        // It runs itself, so its Studio is open.
        .env("STUDIO_QUEUE_STUDIO_EXE", program().file_name().unwrap());
    let watch = Program::start(command);
    let first = watch.says("Pizza");
    assert!(first.contains(r#""studio":"open""#) && first.contains(r#""place_id":"12""#));
    assert!(first.contains(r#""play":null"#));

    let [mut a, mut b] = ["agent-A", "agent-B"].map(|owner| rig.agent(owner));
    a.play();
    let playing = watch.says(r#""play":{"owner":"agent-A""#);
    assert!(playing.contains(r#""waiting":[]"#));
    b.begin_play();
    watch.says(r#""waiting":[{"owner":"agent-B""#);

    rig.write("studios", r#"{"studios":[]}"#);
    watch.says(r#"{"studio":"silent","places":[]}"#);
}

#[test]
fn watch_json_says_when_studio_is_closed_or_has_no_server() {
    let rig = Rig::new();
    let mut command = rig.command(&["watch", "--json"]);
    command.env("STUDIO_QUEUE_STUDIO_EXE", "no-such.exe");
    Program::start(command).says(r#"{"studio":"closed","places":[]}"#);

    let mut command = rig.command(&["watch", "--json"]);
    command
        .env("STUDIO_QUEUE_STUDIO_EXE", program().file_name().unwrap())
        .env("STUDIO_QUEUE_CHILD_CMD", rig.path("gone.exe"));
    Program::start(command).says(r#"{"studio":"missing","places":[]}"#);
}
