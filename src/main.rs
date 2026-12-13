use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use studio_queue::process::is_pid_alive;
use studio_queue::proxy::run_proxy;
use studio_queue::queue::{now_ms, QueueConfig, QueueState, StudioQueue};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("proxy") => {
            let config = QueueConfig::from_env();
            match run_proxy(config).await {
                Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
                Err(err) => {
                    eprintln!("[studio-queue] proxy error: {err}");
                    ExitCode::from(1)
                }
            }
        }
        Some("status") => run_status(&args[1..]),
        Some("watch") => run_watch(&args[1..]).await,
        Some("clear") => run_clear(&args[1..]),
        Some("doctor") => run_doctor(),
        Some("-h") | Some("--help") | Some("help") => {
            print_help();
            ExitCode::SUCCESS
        }
        Some("-V") | Some("--version") | Some("version") => {
            println!("studio-queue {VERSION}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("Unknown command: {other}\n");
            print_help();
            ExitCode::from(2)
        }
    }
}

fn print_help() {
    println!(
        "studio-queue {VERSION}
FIFO queue and MCP proxy for coordinating multiple AI agents sharing Roblox Studio.

USAGE:
  studio-queue [proxy]                      Run as an MCP stdio proxy (default)
  studio-queue status [--studio <id>] [--json]
                                            Inspect queue state once
  studio-queue watch [--studio <id>] [--interval <ms>]
                                            Live-updating terminal view of the queue
  studio-queue clear [--studio <id>]        Force-clear active holder lock(s)
  studio-queue doctor                       Check Roblox MCP setup and run a live proxy self-test
  studio-queue --help | --version"
    );
}

fn format_age_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

fn render_states(states: &[QueueState], now: u64) -> String {
    if states.is_empty() {
        return "No active Roblox Studio queues.\n".to_string();
    }
    let mut out = String::new();
    for state in states {
        out.push_str(&format!("Studio: {}\n", state.studio_id));
        match &state.holder {
            Some(h) => {
                let held = format_age_ms(now.saturating_sub(h.since_ms));
                let idle = format_age_ms(now.saturating_sub(h.last_activity_ms));
                let mut flags = Vec::new();
                if h.needs_recovery {
                    flags.push("needs_recovery");
                }
                if !is_pid_alive(h.pid) {
                    flags.push("dead_pid");
                }
                let flag_suffix = if flags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", flags.join(", "))
                };
                out.push_str(&format!(
                    "  Holder: owner={} pid={} kind={:?} held={} idle={}{}\n",
                    h.owner_id, h.pid, h.kind, held, idle, flag_suffix
                ));
            }
            None => out.push_str("  Holder: none\n"),
        }
        if state.waiters.is_empty() {
            out.push_str("  Waiters: none\n");
        } else {
            out.push_str(&format!("  Waiters ({}):\n", state.waiters.len()));
            let mut waiters = state.waiters.clone();
            waiters.sort_by_key(|w| w.seq);
            for (idx, w) in waiters.iter().enumerate() {
                let status = if w.timed_out_at_ms.is_some() {
                    "grace"
                } else {
                    "waiting"
                };
                let waited = format_age_ms(now.saturating_sub(w.enqueued_ms));
                out.push_str(&format!(
                    "    #{} owner={} pid={} tool={} state={} waited={}\n",
                    idx + 1,
                    w.owner_id,
                    w.pid,
                    w.tool,
                    status,
                    waited
                ));
            }
        }
        if !state.active_edits.is_empty() {
            out.push_str(&format!("  Active edits ({}):\n", state.active_edits.len()));
            for e in &state.active_edits {
                out.push_str(&format!(
                    "    owner={} scope={:?} tool={} target={}\n",
                    e.owner_id, e.scope, e.tool, e.target
                ));
            }
        }
        if !state.active_ops.is_empty() {
            out.push_str(&format!(
                "  Active runtime ops ({}):\n",
                state.active_ops.len()
            ));
            for o in &state.active_ops {
                out.push_str(&format!("    owner={} tool={}\n", o.owner_id, o.tool));
            }
        }
        if !state.recent_edits.is_empty() {
            out.push_str("  Recent edits:\n");
            for r in state.recent_edits.iter().rev().take(3) {
                let ago = format_age_ms(now.saturating_sub(r.finished_ms));
                out.push_str(&format!(
                    "    owner={} {} ({}) {} ago\n",
                    r.owner_id, r.target, r.tool, ago
                ));
            }
        }
    }
    out
}

fn load_states(queue: &StudioQueue, studio: Option<&str>) -> Result<Vec<QueueState>, String> {
    match studio {
        Some(id) => queue
            .inspect(id)
            .map(|s| vec![s])
            .map_err(|e| format!("Failed to inspect studio '{id}': {e}")),
        None => queue
            .list_studios()
            .map_err(|e| format!("Failed to list studios: {e}")),
    }
}

fn run_status(args: &[String]) -> ExitCode {
    let mut studio: Option<String> = None;
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--studio" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    studio = Some(val.clone());
                } else {
                    eprintln!("--studio requires a value");
                    return ExitCode::from(2);
                }
            }
            other => {
                eprintln!("Unknown flag: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let queue = StudioQueue::new(QueueConfig::from_env());
    let states = match load_states(&queue, studio.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };

    if as_json {
        match serde_json::to_string_pretty(&states) {
            Ok(out) => println!("{out}"),
            Err(e) => {
                eprintln!("Failed to serialize status: {e}");
                return ExitCode::from(1);
            }
        }
        return ExitCode::SUCCESS;
    }

    print!("{}", render_states(&states, now_ms()));
    ExitCode::SUCCESS
}

async fn run_watch(args: &[String]) -> ExitCode {
    let mut studio: Option<String> = None;
    let mut interval_ms: u64 = 500;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--studio" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    studio = Some(val.clone());
                } else {
                    eprintln!("--studio requires a value");
                    return ExitCode::from(2);
                }
            }
            "--interval" => {
                i += 1;
                if let Some(val) = args.get(i).and_then(|s| s.parse::<u64>().ok()) {
                    interval_ms = val.clamp(100, 10_000);
                } else {
                    eprintln!("--interval requires a millisecond integer");
                    return ExitCode::from(2);
                }
            }
            other => {
                eprintln!("Unknown flag: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let config = QueueConfig::from_env();
    let state_dir = config.state_dir.display().to_string();
    let queue = StudioQueue::new(config);
    let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\nStopped watching.");
                return ExitCode::SUCCESS;
            }
            _ = ticker.tick() => {
                print!("\x1b[2J\x1b[H");
                println!("studio-queue v{VERSION} watch (Ctrl+C to quit)");
                println!("State dir: {state_dir}\n");
                match load_states(&queue, studio.as_deref()) {
                    Ok(states) => print!("{}", render_states(&states, now_ms())),
                    Err(e) => eprintln!("{e}"),
                }
                let _ = std::io::stdout().flush();
            }
        }
    }
}

fn run_clear(args: &[String]) -> ExitCode {
    let mut studio: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--studio" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    studio = Some(val.clone());
                } else {
                    eprintln!("--studio requires a value");
                    return ExitCode::from(2);
                }
            }
            other => {
                eprintln!("Unknown flag: {other}");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let queue = StudioQueue::new(QueueConfig::from_env());
    let targets: Vec<String> = match studio {
        Some(id) => vec![id],
        None => match queue.list_studios() {
            Ok(list) => list.into_iter().map(|s| s.studio_id).collect(),
            Err(e) => {
                eprintln!("Failed to list studios: {e}");
                return ExitCode::from(1);
            }
        },
    };

    if targets.is_empty() {
        println!("No studios to clear.");
        return ExitCode::SUCCESS;
    }

    for id in targets {
        match queue.force_clear_holder(&id) {
            Ok(Some(h)) => {
                println!(
                    "Cleared holder '{}' (pid {}) for studio '{}'.",
                    h.owner_id, h.pid, id
                )
            }
            Ok(None) => println!("No holder active for studio '{}'.", id),
            Err(e) => {
                eprintln!("Failed to clear studio '{id}': {e}");
                return ExitCode::from(1);
            }
        }
    }
    ExitCode::SUCCESS
}

fn run_doctor() -> ExitCode {
    println!("studio-queue v{VERSION} doctor\n");

    let config = QueueConfig::from_env();
    println!("[1/3] State directory: {}", config.state_dir.display());
    if let Err(e) = std::fs::create_dir_all(&config.state_dir) {
        eprintln!("  FAIL: could not create state dir: {e}");
        return ExitCode::from(1);
    }
    println!("  OK");

    println!("[2/3] Upstream Roblox Studio MCP:");
    if let Ok(cmd) = std::env::var("STUDIO_QUEUE_CHILD_CMD") {
        println!("  OK (override via STUDIO_QUEUE_CHILD_CMD={cmd})");
    } else if let Ok(script) = std::env::var("STUDIO_LOCK_CHILD") {
        println!("  OK (override via STUDIO_LOCK_CHILD={script})");
    } else {
        #[cfg(windows)]
        {
            let mcp_bat = std::env::var("LOCALAPPDATA")
                .map(|l| PathBuf::from(l).join("Roblox").join("mcp.bat"))
                .unwrap_or_else(|_| PathBuf::from("mcp.bat"));
            if mcp_bat.exists() {
                println!("  OK (found {})", mcp_bat.display());
            } else {
                eprintln!(
                    "  WARN: {} not found — is Roblox Studio installed?",
                    mcp_bat.display()
                );
            }
        }
        #[cfg(target_os = "macos")]
        {
            let bin = PathBuf::from("/Applications/RobloxStudio.app/Contents/MacOS/StudioMCP");
            if bin.exists() {
                println!("  OK (found {})", bin.display());
            } else {
                eprintln!("  WARN: {} not found", bin.display());
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            println!(
                "  INFO (defaulting to 'studio-mcp' on PATH; override via STUDIO_QUEUE_CHILD_CMD)"
            );
        }
    }

    println!("[3/3] Live MCP proxy handshake (initialize -> tools/list -> list_roblox_studios):");
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("  FAIL: could not locate current exe: {e}");
            return ExitCode::from(1);
        }
    };
    let mut child = match Command::new(&exe)
        .arg("proxy")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("  FAIL: could not spawn proxy: {e}");
            return ExitCode::from(1);
        }
    };

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stderr_lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let stderr_sink = stderr_lines.clone();
    thread::spawn(move || {
        let reader = BufReader::new(stderr);
        for line in reader.lines().map_while(Result::ok) {
            let mut buf = stderr_sink.lock().unwrap_or_else(|e| e.into_inner());
            if buf.len() >= 20 {
                buf.remove(0);
            }
            buf.push(line);
        }
    });

    let (tx, rx) = mpsc::channel::<Value>();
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

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "studio-queue-doctor", "version": VERSION }
        }
    });
    let _ = writeln!(stdin, "{init_req}");
    let _ = stdin.flush();

    let init_ok = match recv_response_by_id(&rx, 1, Duration::from_secs(10)) {
        Some(msg) if msg.get("result").is_some() => {
            println!("  initialize: OK");
            true
        }
        Some(msg) => {
            eprintln!("  initialize: unexpected response: {msg}");
            false
        }
        None => {
            eprintln!("  initialize: TIMED OUT (10s) — upstream Studio MCP did not respond");
            false
        }
    };

    let mut ok = init_ok;
    if ok {
        let _ = writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        );
        let _ = writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        );
        let _ = stdin.flush();

        match recv_response_by_id(&rx, 2, Duration::from_secs(10)) {
            Some(msg) => {
                let tools = msg["result"]["tools"].as_array();
                let count = tools.map(|t| t.len()).unwrap_or(0);
                let has_playtest = tools
                    .map(|t| t.iter().any(|item| item["name"] == "playtest"))
                    .unwrap_or(false);
                if has_playtest {
                    println!("  tools/list: OK ({count} tools, 'playtest' injected)");
                } else {
                    eprintln!("  tools/list: FAIL ('playtest' missing; {count} tools returned)");
                    ok = false;
                }
            }
            None => {
                eprintln!("  tools/list: TIMED OUT");
                ok = false;
            }
        }
    }

    if ok {
        let _ = writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "list_roblox_studios", "arguments": {} }
            })
        );
        let _ = stdin.flush();

        match recv_response_by_id(&rx, 3, Duration::from_secs(10)) {
            Some(msg) if msg.get("error").is_some() => {
                println!(
                    "  list_roblox_studios: WARN — upstream error: {}",
                    msg["error"]
                );
            }
            Some(msg) => {
                let text = msg["result"]["content"]
                    .as_array()
                    .and_then(|arr| arr.first())
                    .and_then(|item| item["text"].as_str())
                    .unwrap_or("(no text)");
                let preview: String = text.lines().take(3).collect::<Vec<_>>().join(" | ");
                let is_err = msg["result"]["isError"].as_bool() == Some(true);
                if is_err {
                    println!("  list_roblox_studios: WARN — {preview}");
                } else {
                    println!("  list_roblox_studios: OK — {preview}");
                }
            }
            None => {
                println!("  list_roblox_studios: timed out (Roblox Studio may not be open)");
            }
        }
    }

    // Close stdin first so the proxy can gracefully stop and clean up its child process.
    drop(stdin);
    let stop_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < stop_deadline => thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }

    if ok {
        println!("\nAll checks passed.");
        ExitCode::SUCCESS
    } else {
        let captured = stderr_lines.lock().unwrap_or_else(|e| e.into_inner());
        if !captured.is_empty() {
            eprintln!("\nProxy/upstream stderr:");
            for line in captured.iter() {
                eprintln!("  {line}");
            }
        }
        ExitCode::from(1)
    }
}

fn recv_response_by_id(
    rx: &mpsc::Receiver<Value>,
    expected_id: i64,
    timeout: Duration,
) -> Option<Value> {
    let deadline = Instant::now() + timeout;
    let target = json!(expected_id);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match rx.recv_timeout(remaining) {
            Ok(msg) if msg.get("id") == Some(&target) => return Some(msg),
            Ok(_) => continue, // Ignore unrelated notifications
            Err(_) => return None,
        }
    }
}
