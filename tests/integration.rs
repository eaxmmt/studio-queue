use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(name: &str) -> PathBuf {
    let n = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "studio-queue-it-{}-{}-{}-{}",
        name,
        std::process::id(),
        now_ms(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The program under test: `STUDIO_QUEUE_TEST_BIN`, or else the build that the README describes.
fn studio_queue_bin() -> PathBuf {
    let bin = std::env::var_os("STUDIO_QUEUE_TEST_BIN").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("blood/studio-queue.exe"),
        PathBuf::from,
    );
    assert!(
        bin.is_file(),
        "{} is missing: build it as the README describes",
        bin.display()
    );
    bin
}

fn now_ms() -> u128 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_millis()
}

/// The parts of a queue's state that the scenarios check.
#[derive(Deserialize)]
struct QueueState {
    holder: Option<Holder>,
    waiters: Vec<Waiter>,
    active_edits: Vec<Value>,
    active_ops: Vec<Value>,
}

#[derive(Deserialize)]
struct Holder {
    owner_id: String,
    pid: u32,
    kind: String,
    play_active: bool,
    needs_recovery: bool,
}

#[derive(Deserialize)]
struct Waiter {
    owner_id: String,
    timed_out_at_ms: Option<u64>,
}

fn inspect(dir: &Path, studio: &str) -> QueueState {
    inspect_with(dir, studio, &[])
}

fn inspect_with(dir: &Path, studio: &str, env: &[(&str, &str)]) -> QueueState {
    let output = Command::new(studio_queue_bin())
        .args(["status", "--json", "--studio", studio])
        .env("STUDIO_QUEUE_DIR", dir)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let mut states: Vec<QueueState> =
        serde_json::from_slice(&output.stdout).expect("status prints the queue as JSON");
    states.remove(0)
}

/// Takes the lease away from the current holder, as if it had gone silent.
fn force_recovery(dir: &Path, studio: &str) {
    let lock = fs::File::create(dir.join(format!("{studio}.lock"))).unwrap();
    lock.lock().unwrap();
    let path = dir.join(format!("{studio}.json"));
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    state["holder"]["needs_recovery"] = json!(true);
    fs::write(path, state.to_string()).unwrap();
}

fn find_mock_studio_bin() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = exe.parent() {
        search_dirs.push(parent.to_path_buf());
        // Cargo 1.100+ per-artifact layout: target/<profile>/build/<pkg>/<hash>/out/<bin>.exe
        if let Some(pkg_build_dir) = parent.parent().and_then(|p| p.parent()) {
            if let Ok(entries) = fs::read_dir(pkg_build_dir) {
                for entry in entries.flatten() {
                    let out_dir = entry.path().join("out");
                    if out_dir.is_dir() {
                        search_dirs.push(out_dir);
                    }
                }
            }
        }
    }

    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for dir in search_dirs {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !fname.starts_with("mock_studio-")
                && fname != "mock_studio"
                && fname != "mock_studio.exe"
            {
                continue;
            }
            #[cfg(windows)]
            if path.extension().and_then(|s| s.to_str()) != Some("exe") {
                continue;
            }
            #[cfg(not(windows))]
            if path.extension().is_some() {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                best = Some((mtime, path));
            }
        }
    }
    best.expect("mock_studio test binary not found").1
}

struct ProxyAgent {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
}

impl ProxyAgent {
    fn spawn(state_dir: &Path, owner: &str, extra_env: &[(&str, &str)]) -> Self {
        Self::spawn_with(state_dir, owner, extra_env, |_| {})
    }

    fn spawn_with(
        state_dir: &Path,
        owner: &str,
        extra_env: &[(&str, &str)],
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mock_bin = find_mock_studio_bin();

        let mut cmd = Command::new(studio_queue_bin());
        cmd.env("STUDIO_QUEUE_DIR", state_dir)
            .env("STUDIO_QUEUE_OWNER", owner)
            .env("STUDIO_QUEUE_CHILD_CMD", &mock_bin)
            .env("STUDIO_QUEUE_CHILD_ARGS", r#"["--serve"]"#)
            .env("MOCK_TAG", owner)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        configure(&mut cmd);

        let mut child = cmd.spawn().expect("spawn studio-queue");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(val) = serde_json::from_str::<Value>(&line) {
                    if tx.send(val).is_err() {
                        break;
                    }
                }
            }
        });

        Self {
            child,
            stdin: Some(stdin),
            rx,
        }
    }

    fn send(&mut self, msg: Value) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin_and_wait(&mut self) -> std::process::ExitStatus {
        self.stdin.take();
        self.child.wait().expect("wait for proxy exit")
    }

    fn recv_timeout(&self, timeout: Duration) -> Option<Value> {
        self.rx.recv_timeout(timeout).ok()
    }

    fn call_tool_async(&mut self, id: i64, name: &str, args: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }));
    }

    fn call_tool(&mut self, id: i64, name: &str, args: Value) -> Value {
        self.call_tool_async(id, name, args);
        self.recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for tool response")
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProxyAgent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn response_text(msg: &Value) -> String {
    msg.get("result")
        .and_then(|r| r.get("content"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn response_is_error(msg: &Value) -> bool {
    msg.get("result")
        .and_then(|r| r.get("isError"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

// Scenario 1: FIFO ordering A -> B -> C
#[test]
fn scenario_01_fifo_ordering() {
    let dir = temp_dir("fifo");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let env = [("MOCK_LOG_FILE", log_str.as_str())];

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);
    let mut c = ProxyAgent::spawn(&dir, "agent-C", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    b.call_tool_async(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(180));
    c.call_tool_async(
        3,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(180));

    // Release A -> B must acquire before C
    let _ = a.call_tool(
        4,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let r_b = b
        .recv_timeout(Duration::from_secs(5))
        .expect("B should acquire");
    assert!(!response_is_error(&r_b));
    assert!(
        c.recv_timeout(Duration::from_millis(200)).is_none(),
        "C must still wait while B holds"
    );

    let _ = b.call_tool(
        5,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let r_c = c
        .recv_timeout(Duration::from_secs(5))
        .expect("C should acquire after B");
    assert!(!response_is_error(&r_c));

    let _ = c.call_tool(
        6,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 2: Timeout keeps place in line over later waiter C
#[test]
fn scenario_02_timeout_keeps_place_in_line() {
    let dir = temp_dir("retry-grace");
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[]);
    let mut b = ProxyAgent::spawn(
        &dir,
        "agent-B",
        &[
            ("STUDIO_QUEUE_WAIT_MS", "250"),
            ("STUDIO_QUEUE_RETRY_GRACE_MS", "15000"),
        ],
    );
    let mut c = ProxyAgent::spawn(&dir, "agent-C", &[("STUDIO_QUEUE_WAIT_MS", "5000")]);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // B waits and times out, entering retry grace
    let r_b1 = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(response_is_error(&r_b1));

    // C queues after B
    c.call_tool_async(
        3,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(180));

    // B retries within grace -> reclaims original seq ahead of C
    let mut b2 = ProxyAgent::spawn(&dir, "agent-B", &[("STUDIO_QUEUE_WAIT_MS", "5000")]);
    b2.call_tool_async(
        4,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(180));

    let _ = a.call_tool(
        5,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );

    let r_b2 = b2
        .recv_timeout(Duration::from_secs(5))
        .expect("B must win over C");
    assert!(!response_is_error(&r_b2));
    assert!(c.recv_timeout(Duration::from_millis(200)).is_none());

    let _ = b2.call_tool(
        6,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let r_c = c
        .recv_timeout(Duration::from_secs(5))
        .expect("C acquires after B");
    assert!(!response_is_error(&r_c));
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 3: Non-blocking tools bypass play lock immediately
#[test]
fn scenario_03_non_blocking_tools_bypass_lock() {
    let dir = temp_dir("non-blocking");
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[]);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &[]);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    let t0 = Instant::now();
    for (i, tool) in ["script_read", "get_best_practices", "list_roblox_studios"]
        .iter()
        .enumerate()
    {
        let r = b.call_tool(10 + i as i64, tool, json!({"studio_id": "s1"}));
        assert!(!response_is_error(&r));
    }
    assert!(t0.elapsed() < Duration::from_secs(2));

    let _ = a.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 4: Per-studio_id isolation
#[test]
fn scenario_04_per_studio_isolation() {
    let dir = temp_dir("isolation");
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[]);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &[]);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "studio-1"}),
    );
    assert!(!response_is_error(&r_a));

    let t0 = Instant::now();
    let r_b = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "studio-2"}),
    );
    assert!(!response_is_error(&r_b));
    assert!(t0.elapsed() < Duration::from_secs(2));

    let _ = a.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "studio-1"}),
    );
    let _ = b.call_tool(
        4,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "studio-2"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 5: playtest in tools/list, runs steps, filters console, preserves image, always stops on Luau error
#[test]
fn scenario_05_playtest_tool_and_error_cleanup() {
    let dir = temp_dir("playtest");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[("MOCK_LOG_FILE", log_str.as_str())]);

    // Check tools/list injects playtest
    a.send(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}));
    let list_resp = a.recv_timeout(Duration::from_secs(5)).unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "playtest"));

    // Successful playtest with luau + screenshot + console filter
    let resp = a.call_tool(
        2,
        "playtest",
        json!({
            "studio_id": "s1",
            "wait_seconds": 0.0,
            "steps": [
                { "action": "luau", "code": "print('hello')", "datamodel_type": "Server" },
                { "action": "screenshot", "capture_id": "shot1" }
            ],
            "include_console": true,
            "console_filter": "errors"
        }),
    );
    assert!(!response_is_error(&resp));
    let txt = response_text(&resp);
    assert!(txt.contains("Playtest passed"));
    assert!(txt.contains("Error: Attempt to index nil (x2)"));
    assert!(!txt.contains("Info: Booted"));
    let has_image = resp["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["type"] == "image" && c["data"] == "iVBORw0KGgo=");
    assert!(has_image, "screenshot image block must be preserved");

    // Failing Luau step must still stop Play mode and release lock
    let fail_resp = a.call_tool(
        3,
        "playtest",
        json!({
            "studio_id": "s1",
            "wait_seconds": 0.0,
            "steps": [
                { "action": "luau", "code": "FAIL_LUAU", "datamodel_type": "Server" }
            ]
        }),
    );
    assert!(response_is_error(&fail_resp));

    assert!(inspect(&dir, "s1").holder.is_none());

    let log_text = fs::read_to_string(&log).unwrap();
    let stop_count = log_text
        .lines()
        .filter(|l| l.contains("|start_stop_play|") && l.contains("\"is_start\":false"))
        .count();
    assert_eq!(
        stop_count, 2,
        "both playtests must call start_stop_play(false)"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 6: Edit settle wait + recent-edits notice from another agent
#[test]
fn scenario_06_edit_settle_and_recent_edits_notice() {
    let dir = temp_dir("edit-settle");
    let mut editor = ProxyAgent::spawn(
        &dir,
        "agent-editor",
        &[
            ("MOCK_EDIT_DELAY_MS", "250"),
            ("STUDIO_QUEUE_EDIT_SETTLE_MS", "300"),
        ],
    );
    let mut tester = ProxyAgent::spawn(
        &dir,
        "agent-tester",
        &[("STUDIO_QUEUE_EDIT_SETTLE_MS", "300")],
    );

    // Warm up both proxies so process startup doesn't skew timing
    editor.send(json!({"jsonrpc": "2.0", "id": 100, "method": "ping", "params": {}}));
    tester.send(json!({"jsonrpc": "2.0", "id": 101, "method": "ping", "params": {}}));
    editor
        .recv_timeout(Duration::from_secs(5))
        .expect("editor ping");
    tester
        .recv_timeout(Duration::from_secs(5))
        .expect("tester ping");

    editor.call_tool_async(
        1,
        "multi_edit",
        json!({"file_path": "Server/Combat.luau", "edits": [], "datamodel_type": "Edit", "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(80));

    let t0 = Instant::now();
    let r_play = tester.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    let waited = t0.elapsed();
    let _ = editor.recv_timeout(Duration::from_secs(5));

    assert!(!response_is_error(&r_play));
    assert!(
        waited >= Duration::from_millis(350),
        "expected play to wait for edit + settle, waited {:?}",
        waited
    );
    let txt = response_text(&r_play);
    assert!(
        txt.contains("[studio-queue] Recent edits by other agents:")
            && txt.contains("Server/Combat.luau"),
        "expected recent edits notice, got: {txt}"
    );

    let _ = tester.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 7: Idle holder auto-stop when waiter arrives
#[test]
fn scenario_07_idle_holder_auto_stop() {
    let dir = temp_dir("idle-evict");
    let env = [("STUDIO_QUEUE_IDLE_HOLD_MS", "350")];
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // Waiter B arrives while A sits idle; A's watchdog should auto-stop A and let B in.
    let r_b = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_b));

    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 8: Manual stop detection via get_studio_state returning Edit mode
#[test]
fn scenario_08_manual_stop_detection() {
    let dir = temp_dir("manual-stop");
    let state_file = dir.join("studio_state.txt");
    fs::write(
        &state_file,
        "- Current Studio Mode: Play\n- Available DataModels: Client, Server",
    )
    .unwrap();
    let state_file_str = state_file.to_string_lossy().to_string();

    let mut a = ProxyAgent::spawn(
        &dir,
        "agent-A",
        &[
            ("MOCK_STATE_FILE", state_file_str.as_str()),
            ("STUDIO_QUEUE_IDLE_HOLD_MS", "60000"),
            ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "200"),
        ],
    );
    let mut b = ProxyAgent::spawn(
        &dir,
        "agent-B",
        &[
            ("MOCK_STATE_FILE", state_file_str.as_str()),
            ("STUDIO_QUEUE_IDLE_HOLD_MS", "60000"),
            ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "200"),
        ],
    );

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    b.call_tool_async(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(250));

    // User manually clicks Stop in Roblox Studio -> state file switches to Edit
    fs::write(&state_file, "- Current Studio Mode: Edit").unwrap();

    let r_b = b
        .recv_timeout(Duration::from_secs(5))
        .expect("B should detect manual stop via get_studio_state and acquire");
    assert!(!response_is_error(&r_b));

    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 9: Dead holder (killed process) cleanup
#[test]
fn scenario_09_dead_holder_cleanup() {
    let dir = temp_dir("dead-holder");
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[]);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &[]);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // Hard-kill holder process without clean shutdown
    a.kill();

    let r_b = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_b));

    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 10: notifications/cancelled removes waiter cleanly without hitting server
#[test]
fn scenario_10_cancelled_waiter_never_hits_server() {
    let dir = temp_dir("cancelled");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let env = [("MOCK_LOG_FILE", log_str.as_str())];

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    b.call_tool_async(
        42,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(180));

    // Cancel B's queued request
    b.send(json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 42 }
    }));
    thread::sleep(Duration::from_millis(180));

    assert!(inspect(&dir, "s1").waiters.is_empty());

    let _ = a.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    assert!(b.recv_timeout(Duration::from_millis(250)).is_none());

    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        !log_text.contains("agent-B|start_stop_play"),
        "cancelled waiter must never hit upstream server: {log_text}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 11: Failed start_stop_play(is_start: true) releases lock immediately
#[test]
fn scenario_11_failed_play_start_releases_lock() {
    let dir = temp_dir("failed-start");
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[("MOCK_FAIL_PLAY_START", "1")]);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &[]);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(response_is_error(&r_a));

    assert!(inspect(&dir, "s1").holder.is_none());

    let r_b = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_b));
    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 12: Corrupt state JSON recovers cleanly
#[test]
fn scenario_12_corrupt_state_json_recovery() {
    let dir = temp_dir("corrupt-it");
    fs::write(dir.join("s1.json"), "<<<corrupt json").unwrap();

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[]);
    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    let _ = a.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 13: Non-holder PlayStop cannot kill another agent's active playtest
#[test]
fn scenario_13_non_holder_play_stop_does_not_abort_active_holder() {
    let dir = temp_dir("playstop-guard");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let env = [("MOCK_LOG_FILE", log_str.as_str())];

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // Agent B defensively tries to stop play while A holds it -> must wait, not kill A
    b.call_tool_async(
        2,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    assert!(
        b.recv_timeout(Duration::from_millis(250)).is_none(),
        "agent B must not stop play while agent A holds it"
    );

    let log_before = fs::read_to_string(&log).unwrap();
    assert!(
        !log_before.contains("agent-B|start_stop_play"),
        "agent B's PlayStop must not reach server while A holds Play: {log_before}"
    );

    // Once A stops, B's stop proceeds
    let _ = a.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let r_b = b
        .recv_timeout(Duration::from_secs(5))
        .expect("B stop completes after A");
    assert!(!response_is_error(&r_b));
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 14: Parallel playtest calls from the same agent serialize without interleaving
#[test]
fn scenario_14_same_agent_parallel_playtests_serialize() {
    let dir = temp_dir("parallel-playtest");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[("MOCK_LOG_FILE", log_str.as_str())]);

    a.call_tool_async(
        1,
        "playtest",
        json!({
            "studio_id": "s1",
            "wait_seconds": 0.15,
            "steps": [{ "action": "luau", "code": "FIRST_RUN", "datamodel_type": "Server" }]
        }),
    );
    a.call_tool_async(
        2,
        "playtest",
        json!({
            "studio_id": "s1",
            "wait_seconds": 0.15,
            "steps": [{ "action": "luau", "code": "SECOND_RUN", "datamodel_type": "Server" }]
        }),
    );

    let r1 = a
        .recv_timeout(Duration::from_secs(10))
        .expect("first playtest");
    let r2 = a
        .recv_timeout(Duration::from_secs(10))
        .expect("second playtest");
    assert!(!response_is_error(&r1));
    assert!(!response_is_error(&r2));

    let log_text = fs::read_to_string(&log).unwrap();
    let play_events: Vec<bool> = log_text
        .lines()
        .filter(|l| l.contains("|start_stop_play|"))
        .map(|l| l.contains("\"is_start\":true"))
        .collect();
    assert_eq!(
        play_events,
        vec![true, false, true, false],
        "parallel playtests from the same agent must not overlap: {log_text}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 15: playtest without studio_id returns a clear validation error without hitting upstream
#[test]
fn scenario_15_playtest_requires_studio_id() {
    let dir = temp_dir("playtest-missing-studio");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[("MOCK_LOG_FILE", log_str.as_str())]);

    let resp = a.call_tool(1, "playtest", json!({ "wait_seconds": 0.0 }));
    assert!(response_is_error(&resp));
    assert!(response_text(&resp).contains("studio_id"));
    assert!(
        !log.exists(),
        "playtest missing studio_id must not forward 'default' to upstream"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 16: Graceful shutdown (stdin EOF) stops held Play mode and releases lock
#[test]
fn scenario_16_graceful_shutdown_stops_play_and_releases_lock() {
    let dir = temp_dir("graceful-stop");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[("MOCK_LOG_FILE", log_str.as_str())]);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // Close stdin cleanly (EOF) without calling stop
    let status = a.close_stdin_and_wait();
    assert!(status.success());

    assert!(inspect(&dir, "s1").holder.is_none());

    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        log_text.contains("|start_stop_play|") && log_text.contains("\"is_start\":false"),
        "graceful shutdown must send best-effort start_stop_play(false): {log_text}"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn read_shared_violations(shared_state_path: &Path) -> Vec<String> {
    let raw = match fs::read_to_string(shared_state_path) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let val: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
    val.get("violations")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn warm_up(agent: &mut ProxyAgent, id: i64) {
    agent.send(json!({"jsonrpc": "2.0", "id": id, "method": "ping", "params": {}}));
    agent
        .recv_timeout(Duration::from_secs(5))
        .expect("warmup ping");
}

// Scenario 17: Slow active edit never allows Play start past max_edit_wait_ms; returns retryable timeout preserving FIFO slot
#[test]
fn scenario_17_slow_edit_never_allows_play_start_past_max_edit_wait() {
    let dir = temp_dir("slow-edit-block");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();

    let mut editor = ProxyAgent::spawn(
        &dir,
        "agent-editor",
        &[
            ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
            ("MOCK_EDIT_DELAY_MS", "900"),
            ("STUDIO_QUEUE_EDIT_SETTLE_MS", "50"),
        ],
    );
    let mut tester = ProxyAgent::spawn(
        &dir,
        "agent-tester",
        &[
            ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
            ("STUDIO_QUEUE_EDIT_SETTLE_MS", "50"),
            ("STUDIO_QUEUE_MAX_EDIT_WAIT_MS", "220"),
            ("STUDIO_QUEUE_WAIT_MS", "5000"),
            ("STUDIO_QUEUE_RETRY_GRACE_MS", "15000"),
        ],
    );
    warm_up(&mut editor, 100);
    warm_up(&mut tester, 101);

    editor.call_tool_async(
        1,
        "multi_edit",
        json!({"file_path": "game.ServerScriptService.Main", "edits": [], "datamodel_type": "Edit", "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(80));

    // Tester tries to start Play while slow edit is still running past max_edit_wait_ms
    let r_timeout = tester.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(
        response_is_error(&r_timeout),
        "Play must NOT start while another agent is still actively editing: {r_timeout}"
    );
    let state = inspect(&dir, "s1");
    assert!(
        state.holder.is_none(),
        "queue holder must remain None after edit-wait timeout"
    );
    assert!(
        state
            .waiters
            .iter()
            .any(|w| w.owner_id == "agent-tester" && w.timed_out_at_ms.is_some()),
        "timed-out tester must keep retry-grace waiter slot"
    );

    // Wait for editor to finish, then retry -> succeeds cleanly
    let r_edit = editor
        .recv_timeout(Duration::from_secs(5))
        .expect("editor finishes");
    assert!(!response_is_error(&r_edit));

    let r_play = tester.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_play));
    let _ = tester.call_tool(
        4,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );

    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 18: Failed manual stop retains ownership until verified recovery confirms Edit mode
#[test]
fn scenario_18_failed_manual_stop_retains_lock_until_verified_recovery() {
    let dir = temp_dir("failed-manual-stop");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();
    let fail_stop_flag = dir.join("fail_stop.flag");
    let fail_stop_str = fail_stop_flag.to_string_lossy().to_string();

    let env = [
        ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
        ("MOCK_FAIL_PLAY_STOP_FILE", fail_stop_str.as_str()),
        ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "100"),
    ];
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b_short = ProxyAgent::spawn(
        &dir,
        "agent-B-short",
        &[
            ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
            ("MOCK_FAIL_PLAY_STOP_FILE", fail_stop_str.as_str()),
            ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "100"),
            ("STUDIO_QUEUE_WAIT_MS", "350"),
        ],
    );
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // Cause stop to fail while Studio stays in Play mode
    fs::write(&fail_stop_flag, "1").unwrap();
    let r_stop_fail = a.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    assert!(response_is_error(&r_stop_fail));

    let holder = inspect(&dir, "s1")
        .holder
        .expect("holder MUST remain set when stop fails and Studio is still in Play");
    assert_eq!(holder.owner_id, "agent-A");
    assert!(holder.needs_recovery);

    // Another agent cannot acquire while stop keeps failing
    let r_b_fail = b_short.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(
        response_is_error(&r_b_fail),
        "agent B must not acquire while Studio failed to stop"
    );

    // Clear the stop fault -> agent B recovers Studio (stops A's Play), clears holder, and starts cleanly
    fs::remove_file(&fail_stop_flag).unwrap();
    let r_b_ok = b.call_tool(
        4,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_b_ok));
    let _ = b.call_tool(
        5,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );

    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 19: Failed playtest cleanup stop reports error and retains lock until verified recovery
#[test]
fn scenario_19_failed_playtest_stop_reports_error_and_retains_lock() {
    let dir = temp_dir("failed-playtest-stop");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();
    let fail_stop_flag = dir.join("fail_stop.flag");
    let fail_stop_str = fail_stop_flag.to_string_lossy().to_string();
    fs::write(&fail_stop_flag, "1").unwrap();

    let env = [
        ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
        ("MOCK_FAIL_PLAY_STOP_FILE", fail_stop_str.as_str()),
        ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "100"),
    ];
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "playtest",
        json!({
            "studio_id": "s1",
            "wait_seconds": 0.0,
            "include_console": false
        }),
    );
    assert!(
        response_is_error(&r_a),
        "playtest must return isError=true when Play fails to stop: {r_a}"
    );
    let txt = response_text(&r_a);
    assert!(
        txt.contains("completed with errors") && txt.contains("failed to stop Play mode"),
        "expected error summary for failed stop, got: {txt}"
    );

    let holder = inspect(&dir, "s1")
        .holder
        .expect("holder must remain marked for recovery when playtest stop fails");
    assert!(holder.needs_recovery);

    // Fix stop fault -> agent B's playtest recovers Studio and succeeds cleanly
    fs::remove_file(&fail_stop_flag).unwrap();
    let r_b = b.call_tool(
        2,
        "playtest",
        json!({
            "studio_id": "s1",
            "wait_seconds": 0.0,
            "include_console": false
        }),
    );
    assert!(!response_is_error(&r_b));
    assert!(inspect(&dir, "s1").holder.is_none());

    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 20: Dead holder that crashed mid-Play is stopped via verified recovery before next agent acquires
#[test]
fn scenario_20_dead_holder_in_shared_play_mode_is_stopped_before_next_agent() {
    let dir = temp_dir("dead-shared-play");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();
    let env = [
        ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
        ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "100"),
    ];

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    // Hard-kill A while shared Studio is STILL in Play mode
    a.kill();

    let holder = inspect(&dir, "s1")
        .holder
        .expect("dead holder must not be silently dropped before Studio is verified stopped");
    assert!(holder.needs_recovery);

    // B must probe/stop shared Studio first, then start its own Play cleanly (zero violations!)
    let r_b = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_b));
    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );

    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 21: Conflicting edits serialize while edits to distinct scripts run concurrently
#[test]
fn scenario_21_conflicting_edits_serialize_and_distinct_scripts_run_in_parallel() {
    let dir = temp_dir("concurrent-edits");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();
    let env = [
        ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
        ("MOCK_EDIT_DELAY_MS", "300"),
    ];

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);
    let mut c = ProxyAgent::spawn(&dir, "agent-C", &env);
    warm_up(&mut a, 100);
    warm_up(&mut b, 101);
    warm_up(&mut c, 102);

    let t0 = Instant::now();
    a.call_tool_async(
        1,
        "multi_edit",
        json!({"file_path": "game.ServerScriptService.Combat", "edits": [], "datamodel_type": "Edit", "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(50));

    // B targets the SAME script via different path syntax -> must serialize behind A
    b.call_tool_async(
        2,
        "multi_edit",
        json!({"file_path": "ServerScriptService/Combat", "edits": [], "datamodel_type": "Edit", "studio_id": "s1"}),
    );
    // C targets a DIFFERENT script -> runs in parallel with A
    c.call_tool_async(
        3,
        "multi_edit",
        json!({"file_path": "ServerScriptService.Shop", "edits": [], "datamodel_type": "Edit", "studio_id": "s1"}),
    );

    let r_a = a.recv_timeout(Duration::from_secs(5)).expect("A finishes");
    let r_c = c.recv_timeout(Duration::from_secs(5)).expect("C finishes");
    let c_elapsed = t0.elapsed();
    let r_b = b.recv_timeout(Duration::from_secs(5)).expect("B finishes");
    let b_elapsed = t0.elapsed();

    assert!(!response_is_error(&r_a));
    assert!(!response_is_error(&r_b));
    assert!(!response_is_error(&r_c));
    assert!(
        b_elapsed >= Duration::from_millis(520),
        "conflicting edit B should have serialized after A, elapsed={b_elapsed:?}"
    );
    assert!(
        c_elapsed < b_elapsed,
        "distinct script edit C ({c_elapsed:?}) should finish before serialized conflicting edit B ({b_elapsed:?})"
    );

    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 22: In-flight runtime operation reserves Studio against Play mode transitions
#[test]
fn scenario_22_in_flight_runtime_op_blocks_play_start() {
    let dir = temp_dir("runtime-op-reservation");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();

    let mut a = ProxyAgent::spawn(
        &dir,
        "agent-A",
        &[
            ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
            ("MOCK_RUNTIME_OP_DELAY_MS", "400"),
        ],
    );
    let mut b = ProxyAgent::spawn(
        &dir,
        "agent-B",
        &[("MOCK_SHARED_STATE_FILE", shared_str.as_str())],
    );
    warm_up(&mut a, 100);
    warm_up(&mut b, 101);

    a.call_tool_async(
        1,
        "screen_capture",
        json!({"capture_id": "shot1", "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(80));

    let t0 = Instant::now();
    let r_b = b.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    let waited = t0.elapsed();
    let r_a = a.recv_timeout(Duration::from_secs(5)).expect("A finishes");

    assert!(!response_is_error(&r_a));
    assert!(!response_is_error(&r_b));
    assert!(
        waited >= Duration::from_millis(240),
        "Play start should wait for in-flight runtime op, waited={waited:?}"
    );

    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 23: Manual stop detection works with JSON/varied get_studio_state formats
#[test]
fn scenario_23_flexible_studio_state_format_manual_stop_detection() {
    let dir = temp_dir("json-studio-state");
    let state_file = dir.join("studio_state.txt");
    fs::write(
        &state_file,
        r#"{"current_studio_mode": "Play", "available_datamodels": ["Client", "Server"]}"#,
    )
    .unwrap();
    let state_file_str = state_file.to_string_lossy().to_string();

    let env = [
        ("MOCK_STATE_FILE", state_file_str.as_str()),
        ("STUDIO_QUEUE_IDLE_HOLD_MS", "60000"),
        ("STUDIO_QUEUE_PROBE_INTERVAL_MS", "150"),
    ];
    let mut a = ProxyAgent::spawn(&dir, "agent-A", &env);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &env);

    let r_a = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&r_a));

    b.call_tool_async(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    thread::sleep(Duration::from_millis(200));

    // Switch to JSON Edit mode
    fs::write(
        &state_file,
        r#"{"current_studio_mode": "Edit", "available_datamodels": ["Edit"]}"#,
    )
    .unwrap();

    let r_b = b
        .recv_timeout(Duration::from_secs(5))
        .expect("B should detect JSON Edit mode and acquire");
    assert!(!response_is_error(&r_b));

    let _ = b.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let _ = fs::remove_dir_all(&dir);
}

// Scenario 24: Watchdog heartbeats keep long-running edits active past the stale threshold
#[test]
fn scenario_24_long_running_edit_heartbeat_survives_past_stale_window() {
    let dir = temp_dir("edit-heartbeat-it");
    let shared = dir.join("shared_studio.json");
    let shared_str = shared.to_string_lossy().to_string();

    let mut editor = ProxyAgent::spawn(
        &dir,
        "agent-editor",
        &[
            ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
            ("MOCK_EDIT_DELAY_MS", "650"),
            ("STUDIO_QUEUE_MAX_HOLD_MS", "300"),
            ("STUDIO_QUEUE_IDLE_HOLD_MS", "200"),
            ("STUDIO_QUEUE_EDIT_SETTLE_MS", "50"),
        ],
    );
    let mut tester = ProxyAgent::spawn(
        &dir,
        "agent-tester",
        &[
            ("MOCK_SHARED_STATE_FILE", shared_str.as_str()),
            ("STUDIO_QUEUE_MAX_HOLD_MS", "300"),
            ("STUDIO_QUEUE_IDLE_HOLD_MS", "200"),
            ("STUDIO_QUEUE_EDIT_SETTLE_MS", "50"),
            ("STUDIO_QUEUE_MAX_EDIT_WAIT_MS", "2000"),
        ],
    );
    warm_up(&mut editor, 100);
    warm_up(&mut tester, 101);

    editor.call_tool_async(
        1,
        "multi_edit",
        json!({"file_path": "Server/Heavy.luau", "edits": [], "datamodel_type": "Edit", "studio_id": "s1"}),
    );
    // Sleep past the 300ms stale threshold while the 650ms edit is still in flight
    thread::sleep(Duration::from_millis(380));

    assert_eq!(
        inspect_with(&dir, "s1", &[("STUDIO_QUEUE_MAX_HOLD_MS", "300")])
            .active_edits
            .len(),
        1,
        "watchdog heartbeat must keep live long-running edit from expiring"
    );

    let r_play = tester.call_tool(
        2,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    let r_edit = editor
        .recv_timeout(Duration::from_secs(5))
        .expect("editor finishes");
    assert!(!response_is_error(&r_edit));
    assert!(!response_is_error(&r_play));

    let _ = tester.call_tool(
        3,
        "start_stop_play",
        json!({"is_start": false, "studio_id": "s1"}),
    );
    let violations = read_shared_violations(&shared);
    assert!(
        violations.is_empty(),
        "expected zero shared-studio violations, got: {violations:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn doctor_discovers_newest_studio_without_batch_file() {
    let dir = temp_dir("doctor");
    let versions = dir.join("Roblox/Versions");
    for version in ["old", "new"] {
        let folder = versions.join(version);
        fs::create_dir_all(&folder).unwrap();
        let path = folder.join("StudioMCP.exe");
        if version == "old" {
            fs::File::create(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
        } else {
            fs::copy(find_mock_studio_bin(), path).unwrap();
        }
    }
    let output = Command::new(studio_queue_bin())
        .arg("doctor")
        .env("LOCALAPPDATA", &dir)
        .env("MOCK_SERVE", "1")
        .env_remove("STUDIO_QUEUE_CHILD_CMD")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(r"new\StudioMCP.exe") && output.status.success(),
        "{stdout} {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn same_owner_restart_and_forced_recovery_preserve_successor() {
    let dir = temp_dir("restart");
    let log = dir.join("old.log");
    let mut old = ProxyAgent::spawn(&dir, "thread", &[("MOCK_LOG_FILE", log.to_str().unwrap())]);
    let mut new = ProxyAgent::spawn(&dir, "thread", &[]);
    old.call_tool_async(1, "playtest", json!({"studio_id":"s","wait_seconds":2}));
    let deadline = Instant::now() + Duration::from_secs(5);
    while inspect(&dir, "s")
        .holder
        .filter(|h| h.play_active)
        .is_none()
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(20));
    }
    new.call_tool_async(
        2,
        "start_stop_play",
        json!({"studio_id":"s","is_start":true}),
    );
    assert!(new.recv_timeout(Duration::from_millis(200)).is_none());
    force_recovery(&dir, "s");
    assert!(!response_is_error(
        &new.recv_timeout(Duration::from_secs(5)).unwrap()
    ));
    let result = old.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(response_is_error(&result) && response_text(&result).contains("lost"));
    old.close_stdin_and_wait();
    let successor = inspect(&dir, "s").holder.unwrap();
    assert_eq!(successor.pid, new.child.id());
    assert!(!successor.needs_recovery);
    assert_eq!(
        fs::read_to_string(log)
            .unwrap()
            .matches("|start_stop_play|")
            .count(),
        1
    );
    new.close_stdin_and_wait();
}

#[test]
fn observer_reads_during_play_but_mutations_wait() {
    let dir = temp_dir("observer");
    let mut a = ProxyAgent::spawn(&dir, "thread:one", &[]);
    let mut b = ProxyAgent::spawn(&dir, "thread:two", &[("STUDIO_QUEUE_OBSERVER", "1")]);
    assert!(!response_is_error(&a.call_tool(
        1,
        "start_stop_play",
        json!({"studio_id":"s","is_start":true})
    )));
    let plain = json!({"studio_id":"s"});
    let shot = json!({"studio_id":"s","capture_id":"c","datamodel_type":"Client"});
    for (i, (name, args)) in [
        ("skill", plain.clone()),
        ("get_console_output", plain.clone()),
        ("search_game_tree", plain.clone()),
        ("inspect_instance", plain),
        ("screen_capture", shot),
    ]
    .into_iter()
    .enumerate()
    {
        assert!(!response_is_error(&b.call_tool(i as i64 + 2, name, args)));
    }
    let state = inspect(&dir, "s");
    assert!(state.waiters.is_empty() && state.active_ops.is_empty());
    for (i, (name, args)) in [
        (
            "screen_capture",
            json!({"studio_id":"s","camera_position":[0,9,0]}),
        ),
        ("screen_capture", json!({"studio_id":"s","video":true})),
        ("open_cloud_invoke", json!({"studio_id":"s"})),
        ("subagent", json!({"studio_id":"s"})),
        ("start_stop_play", json!({"studio_id":"s","is_start":false})),
    ]
    .into_iter()
    .enumerate()
    {
        let id = 10 + i as i64;
        b.call_tool_async(id, name, args);
        assert!(
            b.recv_timeout(Duration::from_millis(150)).is_none(),
            "{name}"
        );
        b.send(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}),
        );
    }
    a.close_stdin_and_wait();
    assert!(!response_is_error(&b.call_tool(
        20,
        "subagent",
        json!({"studio_id":"s"})
    )));
    assert!(inspect(&dir, "s").holder.is_none());
}

#[test]
fn subagent_holds_play_until_edit_is_verified() {
    let dir = temp_dir("subagent");
    let mut agent = ProxyAgent::spawn(&dir, "agent", &[("MOCK_RUNTIME_OP_DELAY_MS", "700")]);
    agent.call_tool_async(1, "subagent", json!({"studio_id":"s"}));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(h) = inspect(&dir, "s").holder {
            assert_eq!(h.kind, "playtest");
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(15));
    }
    assert!(!response_is_error(
        &agent.recv_timeout(Duration::from_secs(5)).unwrap()
    ));
    assert!(inspect(&dir, "s").holder.is_none());
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Some shells make their children ignore Ctrl-C, which a spawned `studio-queue` would inherit.
#[cfg(windows)]
fn allow_ctrl_c_in_children() {
    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(handler: *const std::ffi::c_void, add: i32) -> i32;
    }
    unsafe { SetConsoleCtrlHandler(std::ptr::null(), 0) };
}

/// Presses Ctrl-C for a process that has its own console, so that this test does not get it too.
#[cfg(windows)]
fn press_ctrl_c(pid: u32) {
    let sent = Command::new(find_mock_studio_bin())
        .args(["--ctrl-c", &pid.to_string()])
        .status()
        .unwrap();
    assert!(sent.success(), "could not send Ctrl-C");
}

#[cfg(windows)]
fn wait_for_exit(child: &mut Child, otherwise: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "{otherwise}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
#[test]
fn ctrl_c_stops_play_and_releases_lock() {
    use std::os::windows::process::CommandExt;
    allow_ctrl_c_in_children();
    let dir = temp_dir("ctrl-c");
    let log = dir.join("calls.log");
    let log_str = log.to_string_lossy().to_string();
    let mut a = ProxyAgent::spawn_with(&dir, "agent-A", &[("MOCK_LOG_FILE", &log_str)], |cmd| {
        // Its own console, so that Ctrl-C reaches the proxy and not this test.
        cmd.creation_flags(CREATE_NO_WINDOW);
    });
    let started = a.call_tool(
        1,
        "start_stop_play",
        json!({"is_start": true, "studio_id": "s1"}),
    );
    assert!(!response_is_error(&started));

    press_ctrl_c(a.child.id());
    let status = wait_for_exit(&mut a.child, "proxy ignored Ctrl-C");
    assert!(status.success(), "{status}");

    assert!(inspect(&dir, "s1").holder.is_none());
    assert!(fs::read_to_string(&log)
        .unwrap()
        .contains("\"is_start\":false"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn status_and_clear_show_and_free_a_held_studio() {
    let dir = temp_dir("cli");
    let run = |args: &[&str]| {
        let output = Command::new(studio_queue_bin())
            .args(args)
            .env("STUDIO_QUEUE_DIR", &dir)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (output.status.code().unwrap(), text)
    };
    assert_eq!(
        run(&["status"]),
        (0, "No active Roblox Studio queues.\n".to_string())
    );

    let mut a = ProxyAgent::spawn(&dir, "agent-A", &[]);
    let mut b = ProxyAgent::spawn(&dir, "agent-B", &[]);
    let play = json!({"is_start": true, "studio_id": "s1"});
    assert!(!response_is_error(&a.call_tool(
        1,
        "start_stop_play",
        play.clone()
    )));
    b.call_tool_async(1, "start_stop_play", play);
    assert!(b.recv_timeout(Duration::from_millis(300)).is_none());

    let (code, text) = run(&["status", "--studio", "s1"]);
    assert_eq!(code, 0);
    assert!(text.contains("Holder: owner=agent-A") && text.contains("#1 owner=agent-B"));
    let states: Vec<QueueState> = serde_json::from_str(&run(&["status", "--json"]).1).unwrap();
    assert_eq!(states[0].holder.as_ref().unwrap().pid, a.child.id());

    let (code, text) = run(&["clear"]);
    assert_eq!(code, 0);
    assert!(
        text.contains("Cleared holder 'agent-A'") && text.contains("'s1'"),
        "{text}"
    );
    let started = b
        .recv_timeout(Duration::from_secs(5))
        .expect("B takes over the cleared studio");
    assert!(!response_is_error(&started));

    assert_eq!(run(&["status", "--studio"]).0, 2);
    assert_eq!(run(&["no-such-command"]).0, 2);
    drop((a, b));
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn watch_redraws_until_ctrl_c() {
    use std::os::windows::process::CommandExt;
    allow_ctrl_c_in_children();
    let dir = temp_dir("watch");
    let mut child = Command::new(studio_queue_bin())
        .args(["watch", "--interval", "100"])
        .env("STUDIO_QUEUE_DIR", &dir)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(600));
    press_ctrl_c(child.id());
    let status = wait_for_exit(&mut child, "watch ignored Ctrl-C");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut text).unwrap();
    assert!(status.success(), "{status}");
    assert!(
        text.matches("\x1b[2J\x1b[Hstudio-queue v").count() > 1,
        "{text}"
    );
    assert!(text.ends_with("Stopped watching.\n"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}
