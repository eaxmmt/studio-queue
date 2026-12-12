use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use studio_queue::queue::{now_ms, QueueConfig, StudioQueue};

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
        let proxy_bin = env!("CARGO_BIN_EXE_studio-queue");
        let mock_bin = find_mock_studio_bin();

        let mut cmd = Command::new(proxy_bin);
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

    let q = StudioQueue::new(QueueConfig::with_state_dir(dir.clone()));
    assert!(q.inspect("s1").unwrap().holder.is_none());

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

    let q = StudioQueue::new(QueueConfig::with_state_dir(dir.clone()));
    assert!(q.inspect("s1").unwrap().waiters.is_empty());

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

    let q = StudioQueue::new(QueueConfig::with_state_dir(dir.clone()));
    assert!(q.inspect("s1").unwrap().holder.is_none());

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

    let q = StudioQueue::new(QueueConfig::with_state_dir(dir.clone()));
    assert!(q.inspect("s1").unwrap().holder.is_none());

    let log_text = fs::read_to_string(&log).unwrap();
    assert!(
        log_text.contains("|start_stop_play|") && log_text.contains("\"is_start\":false"),
        "graceful shutdown must send best-effort start_stop_play(false): {log_text}"
    );
    let _ = fs::remove_dir_all(&dir);
}
