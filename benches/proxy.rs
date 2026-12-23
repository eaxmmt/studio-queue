//! Black-box benchmark for any studio-queue proxy binary.
//!
//! The proxy is driven over stdio exactly as an MCP client drives it, with this same
//! executable acting as a trivial upstream, so implementations in different languages are
//! measured identically. `direct` rows talk to the upstream without a proxy.
//!
//!   cargo bench --bench proxy
//!   cargo bench --bench proxy -- --proxy <other-binary> --label other [--json]
//!   cargo bench --bench proxy -- --only latency,handoff

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

const LARGE_BYTES: usize = 2 * 1024 * 1024;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--upstream") {
        return upstream();
    }
    let opt = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let proxy = opt("--proxy")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_studio-queue")));
    let label = opt("--label").unwrap_or_else(|| "rust".into());

    let only = opt("--only");
    let wants = |section: &str| {
        only.as_ref()
            .is_none_or(|o| o.split(',').any(|s| s == section))
    };

    let mut out = Report::default();
    let size = std::fs::metadata(&proxy).map_or(0, |m| m.len());
    out.add("binary_size_mb", size as f64 / 1048576.0);
    if wants("latency") {
        latency(None, &mut out);
        latency(Some(&proxy), &mut out);
    }
    if wants("startup") {
        startup(&proxy, &mut out);
    }
    if wants("handoff") {
        handoff(&proxy, &mut out);
    }
    if wants("contention") {
        contention(&proxy, &mut out);
    }
    if wants("footprint") {
        footprint(&proxy, &mut out);
    }

    if args.iter().any(|a| a == "--json") {
        println!("{}", json!({ "label": label, "metrics": out.0 }));
    } else {
        println!("== {label}: {}", proxy.display());
        for (name, value) in &out.0 {
            println!("{name:<34} {:>12.3}", value.as_f64().unwrap_or(0.0));
        }
    }
}

#[derive(Default)]
struct Report(Map<String, Value>);

impl Report {
    fn add(&mut self, name: &str, value: f64) {
        self.0.insert(name.into(), json!(value));
    }

    fn percentiles(&mut self, name: &str, mut samples: Vec<f64>) {
        samples.sort_by(f64::total_cmp);
        let at = |p: f64| samples[((samples.len() - 1) as f64 * p).round() as usize];
        self.add(&format!("{name}_p50"), at(0.50));
        self.add(&format!("{name}_p99"), at(0.99));
    }
}

/// Minimal MCP server: every call succeeds at once; `large` answers a screenshot-sized body.
fn upstream() {
    let big = "A".repeat(LARGE_BYTES);
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = msg.get("id") else { continue };
        let name = msg["params"]["name"].as_str().unwrap_or("");
        let text = match name {
            "get_studio_state" => "- Current Studio Mode: Edit",
            "http_get" => &big,
            _ => "ok",
        };
        let reply = json!({"jsonrpc":"2.0","id":id,"result":{
            "content":[{"type":"text","text":text}],"isError":false}});
        if writeln!(stdout, "{reply}").is_err() || stdout.flush().is_err() {
            break;
        }
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sq-bench-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create bench dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Agent {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Agent {
    fn spawn(proxy: Option<&Path>, dir: &Path, owner: &str) -> Self {
        let me = std::env::current_exe().expect("bench path");
        let mut cmd = match proxy {
            Some(path) => {
                let mut cmd = Command::new(path);
                cmd.env("STUDIO_QUEUE_CHILD_CMD", &me)
                    .env("STUDIO_QUEUE_CHILD_ARGS", r#"["--upstream"]"#)
                    .env("STUDIO_QUEUE_DIR", dir)
                    .env("STUDIO_QUEUE_OWNER", owner)
                    .env("STUDIO_QUEUE_EDIT_SETTLE_MS", "0")
                    .env_remove("STUDIO_QUEUE_OBSERVER");
                cmd
            }
            None => {
                let mut cmd = Command::new(&me);
                cmd.arg("--upstream");
                cmd
            }
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn agent");
        Self {
            stdin: child.stdin.take(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
            next_id: 0,
        }
    }

    fn send(&mut self, tool: &str, args: Value) {
        self.next_id += 1;
        let req = json!({"jsonrpc":"2.0","id":self.next_id,"method":"tools/call",
            "params":{"name":tool,"arguments":args}});
        let stdin = self.stdin.as_mut().expect("open stdin");
        stdin
            .write_all(format!("{req}\n").as_bytes())
            .expect("write request");
    }

    fn recv(&mut self) -> String {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("read reply");
        assert!(n > 0, "agent closed its output");
        assert!(
            line.contains(r#""isError":false"#),
            "call failed: {}",
            &line[..line.len().min(300)]
        );
        line
    }

    fn call(&mut self, tool: &str, args: Value) -> f64 {
        let started = Instant::now();
        self.send(tool, args);
        self.recv();
        started.elapsed().as_secs_f64() * 1e6
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        eprintln!("warning: agent did not exit within 5s of stdin closing");
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn edit_args() -> Value {
    json!({"studio_id":"s1","file_path":"game.ServerScriptService.Main"})
}

fn latency(proxy: Option<&Path>, out: &mut Report) {
    let dir = TempDir::new("latency");
    let mut agent = Agent::spawn(proxy, &dir.0, "A");
    let kind = if proxy.is_some() { "proxy" } else { "direct" };
    let read = json!({"studio_id":"s1","path":"game.ServerScriptService.Main"});
    for _ in 0..200 {
        agent.call("script_read", read.clone());
    }
    let samples = (0..5000)
        .map(|_| agent.call("script_read", read.clone()))
        .collect();
    out.percentiles(&format!("{kind}_read_us"), samples);

    let samples = (0..40)
        .map(|_| agent.call("http_get", json!({})) / 1000.0)
        .collect();
    out.percentiles(&format!("{kind}_2mb_reply_ms"), samples);

    // Bounded window, so neither side can fill a pipe while the other is blocked writing.
    const BATCHES: u32 = 400;
    const WINDOW: u32 = 50;
    let started = Instant::now();
    for _ in 0..BATCHES {
        for _ in 0..WINDOW {
            agent.send("script_read", read.clone());
        }
        for _ in 0..WINDOW {
            agent.recv();
        }
    }
    let rate = f64::from(BATCHES * WINDOW) / started.elapsed().as_secs_f64();
    out.add(&format!("{kind}_pipelined_reads_per_s"), rate);

    if proxy.is_some() {
        for _ in 0..50 {
            agent.call("multi_edit", edit_args());
        }
        let samples = (0..1000)
            .map(|_| agent.call("multi_edit", edit_args()) / 1000.0)
            .collect();
        out.percentiles("proxy_edit_ms", samples);
    }
}

fn startup(proxy: &Path, out: &mut Report) {
    let dir = TempDir::new("startup");
    let run = |proxy| {
        let started = Instant::now();
        let mut agent = Agent::spawn(proxy, &dir.0, "A");
        agent.call("script_read", json!({}));
        started.elapsed().as_secs_f64() * 1000.0
    };
    run(Some(proxy));
    out.percentiles("direct_startup_ms", (0..25).map(|_| run(None)).collect());
    let samples = (0..25).map(|_| run(Some(proxy))).collect();
    out.percentiles("proxy_startup_ms", samples);
}

/// Time from one agent's Play stop being confirmed to the next queued agent's Play start.
fn handoff(proxy: &Path, out: &mut Report) {
    let dir = TempDir::new("handoff");
    let mut a = Agent::spawn(Some(proxy), &dir.0, "A");
    let mut b = Agent::spawn(Some(proxy), &dir.0, "B");
    let play = |start: bool| json!({"studio_id":"s1","is_start":start});
    let mut samples = Vec::new();
    for i in 0..60u64 {
        a.call("start_stop_play", play(true));
        b.send("start_stop_play", play(true));
        // Vary the phase so a polling waiter is sampled across its whole interval.
        thread::sleep(Duration::from_millis(60 + (i * 37) % 110));
        a.call("start_stop_play", play(false));
        let freed = Instant::now();
        b.recv();
        samples.push(freed.elapsed().as_secs_f64() * 1000.0);
        b.call("start_stop_play", play(false));
    }
    out.percentiles("handoff_ms", samples);
}

/// Four agents editing the same script as fast as the queue lets them.
fn contention(proxy: &Path, out: &mut Report) {
    const AGENTS: usize = 4;
    const EDITS: usize = 40;
    let dir = TempDir::new("contention");
    let mut agents: Vec<Agent> = (0..AGENTS)
        .map(|i| Agent::spawn(Some(proxy), &dir.0, &format!("agent-{i}")))
        .collect();
    for agent in &mut agents {
        agent.call("script_read", json!({}));
    }
    let started = Instant::now();
    thread::scope(|s| {
        for agent in &mut agents {
            s.spawn(move || {
                for _ in 0..EDITS {
                    agent.call("multi_edit", edit_args());
                }
            });
        }
    });
    let rate = (AGENTS * EDITS) as f64 / started.elapsed().as_secs_f64();
    out.add("contended_edits_per_s", rate);
}

/// CPU and memory of a proxy that is idle, then of one waiting in line.
fn footprint(proxy: &Path, out: &mut Report) {
    const WINDOW: Duration = Duration::from_secs(4);
    let dir = TempDir::new("footprint");
    let mut a = Agent::spawn(Some(proxy), &dir.0, "A");
    let mut b = Agent::spawn(Some(proxy), &dir.0, "B");
    a.call("script_read", json!({}));
    b.call("script_read", json!({}));
    let Some(before) = usage::sample(&b.child) else {
        return;
    };
    thread::sleep(WINDOW);
    let idle = usage::sample(&b.child).unwrap();
    let per_s = |later: f64, earlier: f64| (later - earlier) / WINDOW.as_secs_f64();
    out.add("idle_cpu_ms_per_s", per_s(idle.cpu_ms, before.cpu_ms));
    out.add("idle_private_mb", idle.private_mb);

    a.call("start_stop_play", json!({"studio_id":"s1","is_start":true}));
    b.send("start_stop_play", json!({"studio_id":"s1","is_start":true}));
    thread::sleep(Duration::from_millis(200));
    let before = usage::sample(&b.child).unwrap();
    thread::sleep(WINDOW);
    let waiting = usage::sample(&b.child).unwrap();
    out.add("waiting_cpu_ms_per_s", per_s(waiting.cpu_ms, before.cpu_ms));
    a.call(
        "start_stop_play",
        json!({"studio_id":"s1","is_start":false}),
    );
    b.recv();
    b.call(
        "start_stop_play",
        json!({"studio_id":"s1","is_start":false}),
    );
}

struct Usage {
    cpu_ms: f64,
    private_mb: f64,
}

#[cfg(windows)]
mod usage {
    use super::Usage;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    #[repr(C)]
    #[derive(Default)]
    struct MemoryCounters {
        cb: u32,
        page_fault_count: u32,
        sizes: [usize; 8],
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetProcessTimes(
            process: *mut c_void,
            creation: *mut u64,
            exit: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut MemoryCounters,
            size: u32,
        ) -> i32;
    }

    pub fn sample(child: &Child) -> Option<Usage> {
        let handle = child.as_raw_handle();
        let (mut creation, mut exit, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
        let mut mem = MemoryCounters::default();
        let size = std::mem::size_of::<MemoryCounters>() as u32;
        mem.cb = size;
        // SAFETY: `child` keeps the handle open, and FILETIME is a little-endian u64 of 100ns units.
        let ok = unsafe {
            GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0
                && K32GetProcessMemoryInfo(handle, &mut mem, size) != 0
        };
        ok.then(|| Usage {
            cpu_ms: (kernel + user) as f64 / 10_000.0,
            private_mb: mem.private_usage as f64 / 1_048_576.0,
        })
    }
}

#[cfg(not(windows))]
mod usage {
    use super::Usage;
    use std::process::Child;

    pub fn sample(_child: &Child) -> Option<Usage> {
        None
    }
}
