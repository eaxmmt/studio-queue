use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};

use crate::playtest::{check_tool_result, extract_text, run_playtest};
use crate::process::ChildProcessGuard;
use crate::queue::{
    format_recent_edits_notice, AcquireOutcome, EditRecord, EditScope, HoldKind, QueueConfig,
    StudioQueue,
};
use crate::tools::{
    classify_tool, extract_edit_scope, extract_edit_target, extract_optional_studio_id,
    extract_studio_id, parse_studio_mode, playtest_tool_schema, StudioMode, ToolClass,
};

const INTERNAL_PREFIX: &str = "__sq_";

fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn studio_arg_obj(studio_id: &str) -> Map<String, Value> {
    let mut map = Map::new();
    if studio_id != "default" {
        map.insert("studio_id".into(), Value::String(studio_id.to_string()));
    }
    map
}

fn stop_play_args(studio_id: &str) -> Value {
    let mut map = studio_arg_obj(studio_id);
    map.insert("is_start".into(), Value::Bool(false));
    Value::Object(map)
}

#[derive(Clone)]
pub struct InternalClient {
    child_tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    seq: Arc<AtomicU64>,
}

impl InternalClient {
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.call_tool_with_timeout(name, arguments, Duration::from_secs(60))
            .await
    }

    pub async fn call_tool_with_timeout(
        &self,
        name: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = format!(
            "{INTERNAL_PREFIX}{}",
            self.seq.fetch_add(1, Ordering::Relaxed)
        );
        let (tx, rx) = oneshot::channel();
        {
            let mut map = lock_unpoison(&self.pending);
            map.insert(id.clone(), tx);
        }
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": name,
                "arguments": arguments,
            }
        });
        let line = format!("{req}\n");
        if self.child_tx.send(line).is_err() {
            let mut map = lock_unpoison(&self.pending);
            map.remove(&id);
            return Err("upstream Studio MCP process is closed".to_string());
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(msg)) => {
                if let Some(err) = msg.get("error") {
                    Err(err.to_string())
                } else if let Some(res) = msg.get("result") {
                    Ok(res.clone())
                } else {
                    Err("upstream returned neither result nor error".to_string())
                }
            }
            Ok(Err(_)) => Err("upstream Studio MCP closed before responding".to_string()),
            Err(_) => {
                let mut map = lock_unpoison(&self.pending);
                map.remove(&id);
                Err(format!("internal call to '{name}' timed out"))
            }
        }
    }

    pub async fn probe_studio_mode(&self, studio_id: &str) -> StudioMode {
        let Ok(val) = self
            .call_tool_with_timeout(
                "get_studio_state",
                Value::Object(studio_arg_obj(studio_id)),
                Duration::from_secs(10),
            )
            .await
        else {
            return StudioMode::Unknown;
        };
        if val.get("isError").and_then(Value::as_bool) == Some(true) {
            return StudioMode::Unknown;
        }
        parse_studio_mode(&extract_text(&val))
    }

    pub async fn probe_is_edit_mode(&self, studio_id: &str) -> bool {
        self.probe_studio_mode(studio_id).await == StudioMode::Edit
    }

    /// Sends `start_stop_play(is_start: false)` and verifies Studio stopped.
    /// Returns `Ok(())` only if stop succeeded or `get_studio_state` confirms Edit mode.
    pub async fn stop_play_and_verify(
        &self,
        studio_id: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        let res = self
            .call_tool_with_timeout("start_stop_play", stop_play_args(studio_id), timeout)
            .await;
        match check_tool_result(&res) {
            Ok(_) => Ok(()),
            Err(stop_err) => {
                if self.probe_is_edit_mode(studio_id).await {
                    Ok(())
                } else {
                    Err(stop_err)
                }
            }
        }
    }

    /// Verifies Studio is in Edit mode, stopping Play mode if necessary.
    /// Returns `Ok(())` only when Studio is confirmed back in Edit mode.
    pub async fn recover_studio_to_edit(
        &self,
        studio_id: &str,
        timeout: Duration,
    ) -> Result<(), String> {
        if self.probe_is_edit_mode(studio_id).await {
            return Ok(());
        }
        self.stop_play_and_verify(studio_id, timeout).await
    }
}

struct PendingPlayCall {
    studio_id: String,
    is_start: bool,
    subagent: bool,
    recent_other_edits: Vec<EditRecord>,
}

struct PendingEditCall {
    studio_id: String,
    edit_id: String,
}

struct PendingOpCall {
    studio_id: String,
    op_id: String,
}

struct ActiveRequest {
    cancel_tx: watch::Sender<bool>,
    forwarded: bool,
}

struct ProxyState {
    queue: StudioQueue,
    owner_id: String,
    pid: u32,
    child_tx: mpsc::UnboundedSender<String>,
    stdout_tx: mpsc::UnboundedSender<String>,
    internal: InternalClient,
    internal_pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    play_calls: Mutex<HashMap<String, PendingPlayCall>>,
    edit_calls: Mutex<HashMap<String, PendingEditCall>>,
    op_calls: Mutex<HashMap<String, PendingOpCall>>,
    tools_list_ids: Mutex<HashSet<String>>,
    active_requests: Mutex<HashMap<String, ActiveRequest>>,
    held_studios: Mutex<HashSet<String>>,
    active_playtests: Mutex<HashSet<String>>,
    playtest_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    active_waiters: Mutex<HashMap<String, usize>>,
}

impl ProxyState {
    fn mark_held(&self, studio_id: &str) {
        lock_unpoison(&self.held_studios).insert(studio_id.to_string());
    }

    fn unmark_held(&self, studio_id: &str) {
        lock_unpoison(&self.held_studios).remove(studio_id);
    }

    fn held_studios_snapshot(&self) -> Vec<String> {
        lock_unpoison(&self.held_studios).iter().cloned().collect()
    }

    fn mark_playtest_active(&self, studio_id: &str) {
        lock_unpoison(&self.active_playtests).insert(studio_id.to_string());
    }

    fn unmark_playtest_active(&self, studio_id: &str) {
        lock_unpoison(&self.active_playtests).remove(studio_id);
    }

    /// Collects per-studio active edit IDs, runtime op IDs, and whether the holder should have
    /// its activity timestamp refreshed (true during an active playtest or in-flight edit/op).
    fn active_work_snapshot(&self) -> HashMap<String, (Vec<String>, Vec<String>, bool)> {
        let mut by_studio: HashMap<String, (Vec<String>, Vec<String>, bool)> = HashMap::new();
        {
            let edits = lock_unpoison(&self.edit_calls);
            for ec in edits.values() {
                let entry = by_studio.entry(ec.studio_id.clone()).or_default();
                entry.0.push(ec.edit_id.clone());
                entry.2 = true;
            }
        }
        {
            let ops = lock_unpoison(&self.op_calls);
            for oc in ops.values() {
                let entry = by_studio.entry(oc.studio_id.clone()).or_default();
                entry.1.push(oc.op_id.clone());
                entry.2 = true;
            }
        }
        {
            let playtests = lock_unpoison(&self.active_playtests);
            for studio_id in playtests.iter() {
                let entry = by_studio.entry(studio_id.clone()).or_default();
                entry.2 = true;
            }
        }
        by_studio
    }

    fn playtest_lock_for(&self, studio_id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = lock_unpoison(&self.playtest_locks);
        map.entry(studio_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    fn enter_wait(&self, studio_id: &str) -> WaiterScope<'_> {
        {
            let mut map = lock_unpoison(&self.active_waiters);
            *map.entry(studio_id.to_string()).or_insert(0) += 1;
        }
        WaiterScope {
            state: self,
            studio_id: studio_id.to_string(),
        }
    }
}

struct WaiterScope<'a> {
    state: &'a ProxyState,
    studio_id: String,
}

impl WaiterScope<'_> {
    /// Decrements this process's active waiter count for `studio_id` and removes the
    /// queue waiter entry only if no sibling request in this process is still waiting.
    fn cancel_cleanup(self) {
        let should_remove = {
            let mut map = lock_unpoison(&self.state.active_waiters);
            match map.get_mut(&self.studio_id) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                _ => {
                    map.remove(&self.studio_id);
                    true
                }
            }
        };
        if should_remove {
            let _ = self
                .state
                .queue
                .remove_waiter(&self.studio_id, &self.state.owner_id);
        }
        std::mem::forget(self);
    }
}

impl Drop for WaiterScope<'_> {
    fn drop(&mut self) {
        let mut map = lock_unpoison(&self.state.active_waiters);
        if let Some(count) = map.get_mut(&self.studio_id) {
            if *count > 1 {
                *count -= 1;
            } else {
                map.remove(&self.studio_id);
            }
        }
    }
}

fn id_key(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_default()
}

/// Runtime options for [`run_proxy_with_options`].
///
/// Embedders such as Roade can construct this directly instead of mutating
/// process-wide environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxyOptions {
    /// Human-readable owner/agent label shown in queue status and UI.
    /// Defaults to the current process PID if `None` or blank.
    pub owner_id: Option<String>,
    /// Optional override for the upstream Roblox Studio MCP executable.
    pub child_cmd: Option<PathBuf>,
    /// Optional arguments passed when `child_cmd` is set.
    pub child_args: Vec<String>,
}

impl ProxyOptions {
    /// Reads proxy options from `STUDIO_QUEUE_OWNER`, `STUDIO_QUEUE_CHILD_CMD`,
    /// `STUDIO_QUEUE_CHILD_ARGS`, and the legacy `STUDIO_LOCK_CHILD` variable.
    pub fn from_env() -> Self {
        let owner_id = std::env::var("STUDIO_QUEUE_OWNER")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if let Ok(cmd_str) = std::env::var("STUDIO_QUEUE_CHILD_CMD") {
            let cmd_str = cmd_str.trim().to_string();
            if !cmd_str.is_empty() {
                let mut child_args = Vec::new();
                if let Ok(args_raw) = std::env::var("STUDIO_QUEUE_CHILD_ARGS") {
                    let trimmed = args_raw.trim();
                    if !trimmed.is_empty() {
                        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
                            child_args = parsed;
                        } else {
                            child_args = trimmed.split_whitespace().map(str::to_string).collect();
                        }
                    }
                }
                return Self {
                    owner_id,
                    child_cmd: Some(PathBuf::from(cmd_str)),
                    child_args,
                };
            }
        }

        if let Ok(child_script) = std::env::var("STUDIO_LOCK_CHILD") {
            let child_script = child_script.trim().to_string();
            if !child_script.is_empty() {
                return Self {
                    owner_id,
                    child_cmd: Some(PathBuf::from("node")),
                    child_args: vec![child_script],
                };
            }
        }

        Self {
            owner_id,
            child_cmd: None,
            child_args: Vec::new(),
        }
    }
}

#[cfg(windows)]
pub fn windows_mcp_path() -> PathBuf {
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("Roblox");
    let bat = root.join("mcp.bat");
    if bat.is_file() {
        return bat;
    }
    std::fs::read_dir(root.join("Versions"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path().join("StudioMCP.exe");
            let meta = path.metadata().ok()?;
            meta.is_file().then_some((meta.modified().ok()?, path))
        })
        .max()
        .map_or(bat, |(_, path)| path)
}

fn build_child_command(options: &ProxyOptions) -> Command {
    if let Some(cmd_path) = &options.child_cmd {
        let mut cmd = Command::new(cmd_path);
        cmd.args(&options.child_args);
        configure_child(&mut cmd);
        return cmd;
    }

    #[cfg(windows)]
    {
        let path = windows_mcp_path();
        let mut cmd = if path.extension().is_some_and(|ext| ext == "bat") {
            let mut shell = Command::new("cmd.exe");
            shell
                .current_dir(path.parent().unwrap())
                .args(["/d", "/c", r".\mcp.bat"]);
            shell
        } else {
            Command::new(path)
        };
        configure_child(&mut cmd);
        cmd
    }

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/Applications/RobloxStudio.app/Contents/MacOS/StudioMCP");
        configure_child(&mut cmd);
        cmd
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let mut cmd = Command::new("studio-mcp");
        configure_child(&mut cmd);
        cmd
    }
}

fn configure_child(cmd: &mut Command) {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

pub async fn run_proxy(config: QueueConfig) -> io::Result<i32> {
    run_proxy_with_options(config, ProxyOptions::from_env()).await
}

pub async fn run_proxy_with_options(config: QueueConfig, options: ProxyOptions) -> io::Result<i32> {
    let pid = std::process::id();
    let owner_id = options
        .owner_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| pid.to_string());

    let queue = StudioQueue::new(config);
    let mut cmd = build_child_command(&options);
    let mut child = cmd.spawn()?;

    let child_guard = ChildProcessGuard::new();
    if let (Some(guard), Some(child_pid)) = (&child_guard, child.id()) {
        guard.assign_pid(child_pid);
    }

    let mut child_stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("failed to open child stdin"))?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("failed to open child stdout"))?;

    let (child_tx, mut child_rx) = mpsc::unbounded_channel::<String>();
    let (stdout_tx, mut stdout_rx) = mpsc::unbounded_channel::<String>();

    let internal_pending = Arc::new(Mutex::new(HashMap::new()));
    let internal = InternalClient {
        child_tx: child_tx.clone(),
        pending: internal_pending.clone(),
        seq: Arc::new(AtomicU64::new(1)),
    };

    let state = Arc::new(ProxyState {
        queue,
        owner_id,
        pid,
        child_tx,
        stdout_tx,
        internal,
        internal_pending,
        play_calls: Mutex::new(HashMap::new()),
        edit_calls: Mutex::new(HashMap::new()),
        op_calls: Mutex::new(HashMap::new()),
        tools_list_ids: Mutex::new(HashSet::new()),
        active_requests: Mutex::new(HashMap::new()),
        held_studios: Mutex::new(HashSet::new()),
        active_playtests: Mutex::new(HashSet::new()),
        playtest_locks: Mutex::new(HashMap::new()),
        active_waiters: Mutex::new(HashMap::new()),
    });

    // Writer task -> child stdin
    let child_writer = tokio::spawn(async move {
        while let Some(line) = child_rx.recv().await {
            if child_stdin.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if child_stdin.flush().await.is_err() {
                break;
            }
        }
    });

    // Writer task -> proxy stdout
    let stdout_writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(line) = stdout_rx.recv().await {
            if out.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if out.flush().await.is_err() {
                break;
            }
        }
    });

    // Reader task <- child stdout
    let state_out = state.clone();
    let mut child_reader = tokio::spawn(async move {
        let mut lines = BufReader::new(child_stdout).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => handle_child_line(&state_out, line),
                Ok(None) => break,
                Err(err) => {
                    eprintln!("[studio-queue] upstream stdout read error: {err}");
                    break;
                }
            }
        }
    });

    // Watchdog: heartbeats in-flight edits/ops/playtests and self-evicts idle manual Play locks.
    // Performs zero disk I/O while this proxy holds no locks and has no in-flight work.
    let state_wd = state.clone();
    let watchdog = tokio::spawn(async move {
        let idle_ms = state_wd.queue.config().idle_hold_ms;
        let poll_ms = (idle_ms / 4).clamp(50, 2000);
        let mut interval = tokio::time::interval(Duration::from_millis(poll_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let active_work = state_wd.active_work_snapshot();
            for (studio_id, (edit_ids, op_ids, touch_holder)) in active_work {
                let _ = state_wd.queue.heartbeat_active_work(
                    &studio_id,
                    &state_wd.owner_id,
                    &edit_ids,
                    &op_ids,
                    touch_holder,
                );
            }
            let studios = state_wd.held_studios_snapshot();
            if studios.is_empty() {
                continue;
            }
            for studio_id in studios {
                if state_wd
                    .queue
                    .should_self_evict_idle(&studio_id, &state_wd.owner_id)
                    .unwrap_or(false)
                {
                    match state_wd
                        .internal
                        .stop_play_and_verify(&studio_id, Duration::from_secs(10))
                        .await
                    {
                        Ok(()) => {
                            let _ = state_wd
                                .queue
                                .release_holder(&studio_id, &state_wd.owner_id);
                            state_wd.unmark_held(&studio_id);
                        }
                        Err(_) => {
                            let _ = state_wd
                                .queue
                                .mark_holder_needs_recovery(&studio_id, &state_wd.owner_id);
                        }
                    }
                }
            }
        }
    });

    // Reader task <- proxy stdin
    let state_in = state.clone();
    let mut stdin_reader = tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => handle_client_line(&state_in, line),
                Ok(None) => break,
                Err(err) => {
                    eprintln!("[studio-queue] client stdin read error: {err}");
                    break;
                }
            }
        }
    });

    let (exit_code, child_still_running) = tokio::select! {
        _ = &mut stdin_reader => (0, true),
        status = child.wait() => {
            (status.ok().and_then(|s| s.code()).unwrap_or(1), false)
        }
        _ = shutdown_signal() => (0, true),
    };

    watchdog.abort();
    stdin_reader.abort();

    // Signal all in-flight waits and playtests to cancel before shutting down.
    {
        let mut map = lock_unpoison(&state.active_requests);
        for (_, active) in map.drain() {
            let _ = active.cancel_tx.send(true);
        }
    }

    // Best-effort verified Play stop if this proxy is exiting while still holding Play mode so
    // Studio isn't left stuck in Play for the next agent. If stopping fails or upstream exited
    // unexpectedly, mark the holder as needing recovery instead of clearing it blindly.
    let mut unstopped_studios = HashSet::new();
    if child_still_running {
        let held = state.held_studios_snapshot();
        for studio_id in held {
            if !state
                .queue
                .touch_holder(&studio_id, &state.owner_id)
                .unwrap_or(false)
            {
                unstopped_studios.insert(studio_id);
                continue;
            }
            match state
                .internal
                .stop_play_and_verify(&studio_id, Duration::from_secs(2))
                .await
            {
                Ok(()) => state.unmark_held(&studio_id),
                Err(_) => {
                    unstopped_studios.insert(studio_id);
                }
            }
        }
    } else {
        for studio_id in state.held_studios_snapshot() {
            unstopped_studios.insert(studio_id);
        }
        // Give child_reader a brief chance to flush any final stdout messages before exit.
        let _ = tokio::time::timeout(Duration::from_millis(200), &mut child_reader).await;
    }

    let _ = state
        .queue
        .cleanup_owner_on_exit(&state.owner_id, &unstopped_studios);
    if child_still_running {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    child_reader.abort();
    child_writer.abort();
    stdout_writer.abort();
    drop(child_guard);
    Ok(exit_code)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn handle_client_line(state: &Arc<ProxyState>, raw_line: String) {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return;
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            let _ = state.child_tx.send(format!("{raw_line}\n"));
            return;
        }
    };

    let method = parsed.get("method").and_then(Value::as_str);

    if method == Some("notifications/cancelled") {
        if let Some(req_id) = parsed.get("params").and_then(|p| p.get("requestId")) {
            let key = id_key(req_id);
            let forwarded = {
                let mut map = lock_unpoison(&state.active_requests);
                if let Some(active) = map.remove(&key) {
                    let _ = active.cancel_tx.send(true);
                    active.forwarded
                } else {
                    true
                }
            };
            // Clean up any tracked active edit or runtime op if the client cancelled a forwarded
            // request, since MCP servers may omit responses to cancelled requests.
            let cancelled_edit = {
                let mut map = lock_unpoison(&state.edit_calls);
                map.remove(&key)
            };
            if let Some(ec) = cancelled_edit {
                let _ = state.queue.end_edit(&ec.studio_id, &ec.edit_id, false);
            }
            let cancelled_op = {
                let mut map = lock_unpoison(&state.op_calls);
                map.remove(&key)
            };
            if let Some(oc) = cancelled_op {
                let _ = state.queue.end_runtime_op(&oc.studio_id, &oc.op_id);
            }
            let cancelled_subagent = {
                let mut calls = lock_unpoison(&state.play_calls);
                if calls.get(&key).is_some_and(|call| call.subagent) {
                    calls.remove(&key)
                } else {
                    None
                }
            };
            if let Some(call) = cancelled_subagent {
                state.unmark_playtest_active(&call.studio_id);
                let _ = state
                    .queue
                    .mark_holder_needs_recovery(&call.studio_id, &state.owner_id);
                state.unmark_held(&call.studio_id);
            }
            if forwarded {
                let _ = state.child_tx.send(format!("{raw_line}\n"));
            }
        } else {
            let _ = state.child_tx.send(format!("{raw_line}\n"));
        }
        return;
    }

    if method == Some("tools/list") {
        if let Some(id) = parsed.get("id") {
            let mut ids = lock_unpoison(&state.tools_list_ids);
            ids.insert(id_key(id));
        }
        let _ = state.child_tx.send(format!("{raw_line}\n"));
        return;
    }

    if method == Some("tools/call") && parsed.get("id").is_some() {
        let id = parsed.get("id").cloned().unwrap();
        let params = parsed.get("params");
        let tool_name = params
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let args = params.and_then(|p| p.get("arguments")).cloned();
        let class = classify_tool(&tool_name, args.as_ref());

        if class == ToolClass::NonBlocking
            || (std::env::var("STUDIO_QUEUE_OBSERVER").as_deref() == Ok("1")
                && crate::tools::observer_read(&tool_name, args.as_ref()))
        {
            let _ = state.child_tx.send(format!("{raw_line}\n"));
            return;
        }

        let key = id_key(&id);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        {
            let mut map = lock_unpoison(&state.active_requests);
            map.insert(
                key.clone(),
                ActiveRequest {
                    cancel_tx,
                    forwarded: false,
                },
            );
        }

        let state_clone = state.clone();
        tokio::spawn(async move {
            handle_tool_call(
                state_clone,
                id,
                key,
                raw_line,
                tool_name,
                args,
                class,
                cancel_rx,
            )
            .await;
        });
        return;
    }

    let _ = state.child_tx.send(format!("{raw_line}\n"));
}

#[allow(clippy::too_many_arguments)]
async fn handle_tool_call(
    state: Arc<ProxyState>,
    id: Value,
    key: String,
    raw_line: String,
    tool_name: String,
    args: Option<Value>,
    class: ToolClass,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let studio_id = extract_studio_id(args.as_ref());

    match class {
        ToolClass::PlayStop => {
            let scope = state.enter_wait(&studio_id);
            match wait_for_play_stop(&state, &studio_id, &tool_name, &mut cancel_rx).await {
                WaitResult::Granted(_) => {
                    drop(scope);
                    if !mark_forwarded(&state, &key) {
                        return;
                    }
                    {
                        let mut map = lock_unpoison(&state.play_calls);
                        map.insert(
                            key.clone(),
                            PendingPlayCall {
                                studio_id,
                                is_start: false,
                                subagent: false,
                                recent_other_edits: Vec::new(),
                            },
                        );
                    }
                    let _ = state.child_tx.send(format!("{raw_line}\n"));
                }
                WaitResult::TimedOut(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
                WaitResult::Cancelled => {
                    scope.cancel_cleanup();
                    remove_active_request(&state, &key);
                }
                WaitResult::Error(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
            }
        }
        ToolClass::PlayStart => {
            let subagent = tool_name == "subagent";
            let scope = state.enter_wait(&studio_id);
            match wait_for_play(
                &state,
                &studio_id,
                if subagent {
                    HoldKind::Playtest
                } else {
                    HoldKind::ManualPlay
                },
                &tool_name,
                &mut cancel_rx,
            )
            .await
            {
                WaitResult::Granted(recent_other_edits) => {
                    drop(scope);
                    if !mark_forwarded(&state, &key) {
                        let _ = state.queue.release_holder(&studio_id, &state.owner_id);
                        state.unmark_held(&studio_id);
                        return;
                    }
                    state.mark_held(&studio_id);
                    if subagent {
                        state.mark_playtest_active(&studio_id);
                    }
                    {
                        let mut map = lock_unpoison(&state.play_calls);
                        map.insert(
                            key.clone(),
                            PendingPlayCall {
                                studio_id,
                                is_start: true,
                                subagent,
                                recent_other_edits,
                            },
                        );
                    }
                    let _ = state.child_tx.send(format!("{raw_line}\n"));
                }
                WaitResult::TimedOut(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
                WaitResult::Cancelled => {
                    scope.cancel_cleanup();
                    remove_active_request(&state, &key);
                }
                WaitResult::Error(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
            }
        }
        ToolClass::Playtest => {
            let Some(explicit_studio_id) = extract_optional_studio_id(args.as_ref()) else {
                remove_active_request(&state, &key);
                send_tool_error(
                    &state.stdout_tx,
                    &id,
                    "playtest requires a non-empty 'studio_id' (call list_roblox_studios to get available Studio IDs).",
                );
                return;
            };

            // Serialize concurrent `playtest` calls from the same agent targeting the same studio.
            let local_lock = state.playtest_lock_for(&explicit_studio_id);
            let _local_guard = match acquire_local_lock(&local_lock, &mut cancel_rx).await {
                Some(g) => g,
                None => {
                    remove_active_request(&state, &key);
                    return;
                }
            };

            let scope = state.enter_wait(&explicit_studio_id);
            match wait_for_play(
                &state,
                &explicit_studio_id,
                HoldKind::Playtest,
                &tool_name,
                &mut cancel_rx,
            )
            .await
            {
                WaitResult::Granted(recent_other_edits) => {
                    drop(scope);
                    if *cancel_rx.borrow() {
                        let _ = state
                            .queue
                            .release_holder(&explicit_studio_id, &state.owner_id);
                        remove_active_request(&state, &key);
                        return;
                    }
                    state.mark_held(&explicit_studio_id);
                    state.mark_playtest_active(&explicit_studio_id);
                    let outcome = run_playtest(
                        &state.internal,
                        &state.queue,
                        &state.owner_id,
                        &explicit_studio_id,
                        args.as_ref(),
                        &recent_other_edits,
                        &mut cancel_rx,
                    )
                    .await;
                    state.unmark_playtest_active(&explicit_studio_id);
                    if outcome.play_stopped {
                        let _ = state
                            .queue
                            .release_holder(&explicit_studio_id, &state.owner_id);
                        state.unmark_held(&explicit_studio_id);
                    } else {
                        let _ = state
                            .queue
                            .mark_holder_needs_recovery(&explicit_studio_id, &state.owner_id);
                    }
                    remove_active_request(&state, &key);
                    if let Some(res) = outcome.response {
                        let resp = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": res,
                        });
                        let _ = state.stdout_tx.send(format!("{resp}\n"));
                    }
                }
                WaitResult::TimedOut(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
                WaitResult::Cancelled => {
                    scope.cancel_cleanup();
                    remove_active_request(&state, &key);
                }
                WaitResult::Error(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
            }
        }
        ToolClass::Edit => {
            let target = extract_edit_target(&tool_name, args.as_ref());
            let scope = extract_edit_scope(&tool_name, args.as_ref());
            let scope_guard = state.enter_wait(&studio_id);
            match wait_for_begin_edit(
                &state,
                &studio_id,
                &tool_name,
                &target,
                scope,
                &mut cancel_rx,
            )
            .await
            {
                EditWaitResult::Granted(edit_id) => {
                    drop(scope_guard);
                    if !mark_forwarded(&state, &key) {
                        if let Some(eid) = edit_id {
                            let _ = state.queue.end_edit(&studio_id, &eid, false);
                        }
                        return;
                    }
                    if let Some(edit_id) = edit_id {
                        let mut map = lock_unpoison(&state.edit_calls);
                        map.insert(key.clone(), PendingEditCall { studio_id, edit_id });
                    }
                    let _ = state.child_tx.send(format!("{raw_line}\n"));
                }
                EditWaitResult::TimedOut(msg) => {
                    drop(scope_guard);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
                EditWaitResult::Cancelled => {
                    scope_guard.cancel_cleanup();
                    remove_active_request(&state, &key);
                }
                EditWaitResult::Error(msg) => {
                    drop(scope_guard);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
            }
        }
        ToolClass::RuntimeBlocking => {
            let scope = state.enter_wait(&studio_id);
            match wait_for_begin_runtime_op(&state, &studio_id, &tool_name, &mut cancel_rx).await {
                OpWaitResult::Granted(op_id) => {
                    drop(scope);
                    if !mark_forwarded(&state, &key) {
                        if let Some(oid) = op_id {
                            let _ = state.queue.end_runtime_op(&studio_id, &oid);
                        }
                        return;
                    }
                    if let Some(op_id) = op_id {
                        let mut map = lock_unpoison(&state.op_calls);
                        map.insert(key.clone(), PendingOpCall { studio_id, op_id });
                    }
                    let _ = state.child_tx.send(format!("{raw_line}\n"));
                }
                OpWaitResult::TimedOut(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
                OpWaitResult::Cancelled => {
                    scope.cancel_cleanup();
                    remove_active_request(&state, &key);
                }
                OpWaitResult::Error(msg) => {
                    drop(scope);
                    remove_active_request(&state, &key);
                    send_tool_error(&state.stdout_tx, &id, &msg);
                }
            }
        }
        ToolClass::NonBlocking => {}
    }
}

async fn acquire_local_lock<'a>(
    lock: &'a AsyncMutex<()>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<tokio::sync::MutexGuard<'a, ()>> {
    if *cancel_rx.borrow() {
        return None;
    }
    tokio::select! {
        guard = lock.lock() => Some(guard),
        _ = wait_cancelled(cancel_rx) => None,
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    while !*cancel_rx.borrow() {
        if cancel_rx.changed().await.is_err() {
            return;
        }
    }
}

enum WaitResult {
    Granted(Vec<EditRecord>),
    TimedOut(String),
    Cancelled,
    Error(String),
}

enum EditWaitResult {
    Granted(Option<String>),
    TimedOut(String),
    Cancelled,
    Error(String),
}

enum OpWaitResult {
    Granted(Option<String>),
    TimedOut(String),
    Cancelled,
    Error(String),
}

enum BusyAction {
    Continue,
    TimedOut(String),
    Cancelled,
}

fn format_grace_duration(grace_ms: u64) -> String {
    if grace_ms >= 1000 {
        format!("{}s", grace_ms.div_ceil(1000))
    } else {
        format!("{grace_ms}ms")
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_busy_outcome(
    state: &Arc<ProxyState>,
    studio_id: &str,
    holder: Option<crate::queue::Holder>,
    position: usize,
    queue_len: usize,
    can_probe_manual_stop: bool,
    holder_idle_needs_force_stop: bool,
    holder_needs_recovery: bool,
    deadline: Instant,
    cancel_rx: &mut watch::Receiver<bool>,
) -> BusyAction {
    if holder_needs_recovery {
        if let Some(h) = holder.as_ref() {
            let recovered = tokio::select! {
                res = state.internal.recover_studio_to_edit(studio_id, Duration::from_secs(10)) => Some(res),
                _ = wait_cancelled(cancel_rx) => None,
            };
            match recovered {
                None => return BusyAction::Cancelled,
                Some(Ok(())) => {
                    let _ = state
                        .queue
                        .clear_holder_if_matches(studio_id, &h.owner_id, h.since_ms);
                    return BusyAction::Continue;
                }
                Some(Err(_)) => {}
            }
        }
    }
    if holder_idle_needs_force_stop {
        if let Some(h) = holder.as_ref() {
            let stopped = tokio::select! {
                res = state.internal.stop_play_and_verify(studio_id, Duration::from_secs(10)) => Some(res),
                _ = wait_cancelled(cancel_rx) => None,
            };
            match stopped {
                None => return BusyAction::Cancelled,
                Some(Ok(())) => {
                    let _ = state
                        .queue
                        .clear_holder_if_matches(studio_id, &h.owner_id, h.since_ms);
                    return BusyAction::Continue;
                }
                Some(Err(_)) => {}
            }
        }
    }
    if can_probe_manual_stop {
        if let Some(h) = holder.as_ref() {
            let is_edit = tokio::select! {
                res = state.internal.probe_is_edit_mode(studio_id) => Some(res),
                _ = wait_cancelled(cancel_rx) => None,
            };
            match is_edit {
                None => return BusyAction::Cancelled,
                Some(true) => {
                    let _ = state
                        .queue
                        .clear_holder_if_matches(studio_id, &h.owner_id, h.since_ms);
                    return BusyAction::Continue;
                }
                Some(false) => {}
            }
        }
    }
    let now = Instant::now();
    if now >= deadline {
        let _ = state.queue.mark_timed_out(studio_id, &state.owner_id);
        let grace_str = format_grace_duration(state.queue.config().retry_grace_ms);
        let detail = if holder.as_ref().is_some_and(|h| h.needs_recovery) {
            format!(
                "Roblox Studio '{studio_id}' is still in Play mode after an interrupted or failed stop (queue position {position}/{queue_len}). Your place in line is reserved for {grace_str} — retry once Studio returns to Edit mode or run `studio-queue clear`."
            )
        } else {
            format!(
                "Roblox Studio '{studio_id}' is busy (queue position {position}/{queue_len}). Your place in line is reserved for {grace_str} — retry this exact call."
            )
        };
        return BusyAction::TimedOut(detail);
    }
    let sleep_ms = (deadline - now).as_millis().min(100) as u64;
    if !sleep_or_cancel(Duration::from_millis(sleep_ms.max(10)), cancel_rx).await {
        return BusyAction::Cancelled;
    }
    BusyAction::Continue
}

async fn wait_for_play(
    state: &Arc<ProxyState>,
    studio_id: &str,
    kind: HoldKind,
    tool_name: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> WaitResult {
    let wait_ms = state.queue.config().wait_ms;
    let max_edit_wait_ms = state.queue.config().max_edit_wait_ms;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut edit_wait_started: Option<Instant> = None;

    loop {
        if *cancel_rx.borrow() {
            return WaitResult::Cancelled;
        }
        // Only relax the post-edit settle cooldown after max_edit_wait_ms; active edits
        // and in-flight runtime ops are ALWAYS enforced in `try_acquire_play`.
        let wait_for_settle = edit_wait_started
            .map(|t| t.elapsed() < Duration::from_millis(max_edit_wait_ms))
            .unwrap_or(true);

        let outcome = match state.queue.try_acquire_play(
            studio_id,
            &state.owner_id,
            state.pid,
            kind,
            tool_name,
            wait_for_settle,
        ) {
            Ok(o) => o,
            Err(e) => return WaitResult::Error(format!("studio-queue lock error: {e}")),
        };

        match outcome {
            AcquireOutcome::Granted { recent_other_edits } => {
                return WaitResult::Granted(recent_other_edits);
            }
            AcquireOutcome::WaitingForEdits {
                remaining_ms,
                has_active_work,
            } => {
                let started = *edit_wait_started.get_or_insert_with(Instant::now);
                let now = Instant::now();
                let edit_deadline = started + Duration::from_millis(max_edit_wait_ms);
                let effective_deadline = if has_active_work {
                    deadline.min(edit_deadline)
                } else {
                    deadline
                };
                if now >= effective_deadline {
                    let _ = state.queue.mark_timed_out(studio_id, &state.owner_id);
                    let grace_str = format_grace_duration(state.queue.config().retry_grace_ms);
                    let reason = if has_active_work {
                        "active edits or operations from another agent are still in progress"
                    } else {
                        "settling recent edits from another agent"
                    };
                    return WaitResult::TimedOut(format!(
                        "Roblox Studio '{studio_id}' is busy ({reason}). Your place in line is reserved for {grace_str} — retry this exact call."
                    ));
                }
                let max_sleep = (effective_deadline - now).as_millis().min(100) as u64;
                let sleep_ms = remaining_ms.clamp(20, max_sleep.max(20));
                if !sleep_or_cancel(Duration::from_millis(sleep_ms), cancel_rx).await {
                    return WaitResult::Cancelled;
                }
            }
            AcquireOutcome::Busy {
                holder,
                position,
                queue_len,
                can_probe_manual_stop,
                holder_idle_needs_force_stop,
                holder_needs_recovery,
            } => {
                match handle_busy_outcome(
                    state,
                    studio_id,
                    holder,
                    position,
                    queue_len,
                    can_probe_manual_stop,
                    holder_idle_needs_force_stop,
                    holder_needs_recovery,
                    deadline,
                    cancel_rx,
                )
                .await
                {
                    BusyAction::Continue => continue,
                    BusyAction::TimedOut(msg) => return WaitResult::TimedOut(msg),
                    BusyAction::Cancelled => return WaitResult::Cancelled,
                }
            }
        }
    }
}

async fn wait_for_play_stop(
    state: &Arc<ProxyState>,
    studio_id: &str,
    tool_name: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> WaitResult {
    let wait_ms = state.queue.config().wait_ms;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);

    loop {
        if *cancel_rx.borrow() {
            return WaitResult::Cancelled;
        }
        let outcome =
            match state
                .queue
                .try_play_stop(studio_id, &state.owner_id, state.pid, tool_name)
            {
                Ok(o) => o,
                Err(e) => return WaitResult::Error(format!("studio-queue lock error: {e}")),
            };

        match outcome {
            AcquireOutcome::Granted { recent_other_edits } => {
                return WaitResult::Granted(recent_other_edits);
            }
            AcquireOutcome::WaitingForEdits { remaining_ms, .. } => {
                let sleep_ms = remaining_ms.clamp(20, 100);
                if !sleep_or_cancel(Duration::from_millis(sleep_ms), cancel_rx).await {
                    return WaitResult::Cancelled;
                }
            }
            AcquireOutcome::Busy {
                holder,
                position,
                queue_len,
                can_probe_manual_stop,
                holder_idle_needs_force_stop,
                holder_needs_recovery,
            } => {
                match handle_busy_outcome(
                    state,
                    studio_id,
                    holder,
                    position,
                    queue_len,
                    can_probe_manual_stop,
                    holder_idle_needs_force_stop,
                    holder_needs_recovery,
                    deadline,
                    cancel_rx,
                )
                .await
                {
                    BusyAction::Continue => continue,
                    BusyAction::TimedOut(msg) => return WaitResult::TimedOut(msg),
                    BusyAction::Cancelled => return WaitResult::Cancelled,
                }
            }
        }
    }
}

async fn wait_for_begin_edit(
    state: &Arc<ProxyState>,
    studio_id: &str,
    tool_name: &str,
    target: &str,
    scope: EditScope,
    cancel_rx: &mut watch::Receiver<bool>,
) -> EditWaitResult {
    let wait_ms = state.queue.config().wait_ms;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);

    loop {
        if *cancel_rx.borrow() {
            return EditWaitResult::Cancelled;
        }
        let (outcome, edit_id) = match state.queue.try_begin_edit_scoped(
            studio_id,
            &state.owner_id,
            state.pid,
            tool_name,
            target,
            scope,
        ) {
            Ok(pair) => pair,
            Err(e) => return EditWaitResult::Error(format!("studio-queue lock error: {e}")),
        };

        match outcome {
            AcquireOutcome::Granted { .. } => {
                return EditWaitResult::Granted(edit_id);
            }
            AcquireOutcome::WaitingForEdits { remaining_ms, .. } => {
                let sleep_ms = remaining_ms.clamp(20, 100);
                if !sleep_or_cancel(Duration::from_millis(sleep_ms), cancel_rx).await {
                    return EditWaitResult::Cancelled;
                }
            }
            AcquireOutcome::Busy {
                holder,
                position,
                queue_len,
                can_probe_manual_stop,
                holder_idle_needs_force_stop,
                holder_needs_recovery,
            } => {
                match handle_busy_outcome(
                    state,
                    studio_id,
                    holder,
                    position,
                    queue_len,
                    can_probe_manual_stop,
                    holder_idle_needs_force_stop,
                    holder_needs_recovery,
                    deadline,
                    cancel_rx,
                )
                .await
                {
                    BusyAction::Continue => continue,
                    BusyAction::TimedOut(msg) => return EditWaitResult::TimedOut(msg),
                    BusyAction::Cancelled => return EditWaitResult::Cancelled,
                }
            }
        }
    }
}

async fn wait_for_begin_runtime_op(
    state: &Arc<ProxyState>,
    studio_id: &str,
    tool_name: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> OpWaitResult {
    let wait_ms = state.queue.config().wait_ms;
    let deadline = Instant::now() + Duration::from_millis(wait_ms);

    loop {
        if *cancel_rx.borrow() {
            return OpWaitResult::Cancelled;
        }
        let (outcome, op_id) =
            match state
                .queue
                .try_begin_runtime_op(studio_id, &state.owner_id, state.pid, tool_name)
            {
                Ok(pair) => pair,
                Err(e) => return OpWaitResult::Error(format!("studio-queue lock error: {e}")),
            };

        match outcome {
            AcquireOutcome::Granted { .. } => {
                return OpWaitResult::Granted(op_id);
            }
            AcquireOutcome::WaitingForEdits { remaining_ms, .. } => {
                let sleep_ms = remaining_ms.clamp(20, 100);
                if !sleep_or_cancel(Duration::from_millis(sleep_ms), cancel_rx).await {
                    return OpWaitResult::Cancelled;
                }
            }
            AcquireOutcome::Busy {
                holder,
                position,
                queue_len,
                can_probe_manual_stop,
                holder_idle_needs_force_stop,
                holder_needs_recovery,
            } => {
                match handle_busy_outcome(
                    state,
                    studio_id,
                    holder,
                    position,
                    queue_len,
                    can_probe_manual_stop,
                    holder_idle_needs_force_stop,
                    holder_needs_recovery,
                    deadline,
                    cancel_rx,
                )
                .await
                {
                    BusyAction::Continue => continue,
                    BusyAction::TimedOut(msg) => return OpWaitResult::TimedOut(msg),
                    BusyAction::Cancelled => return OpWaitResult::Cancelled,
                }
            }
        }
    }
}

async fn sleep_or_cancel(dur: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if *cancel_rx.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => true,
        _ = wait_cancelled(cancel_rx) => false,
    }
}

fn handle_child_line(state: &Arc<ProxyState>, raw_line: String) {
    let trimmed = raw_line.trim();
    if trimmed.is_empty() {
        return;
    }
    let mut msg: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            let _ = state.stdout_tx.send(format!("{raw_line}\n"));
            return;
        }
    };

    if let Some(id_str) = msg.get("id").and_then(Value::as_str) {
        if id_str.starts_with(INTERNAL_PREFIX) {
            let sender = {
                let mut map = lock_unpoison(&state.internal_pending);
                map.remove(id_str)
            };
            if let Some(tx) = sender {
                let _ = tx.send(msg);
            }
            return;
        }
    }

    let is_response = msg.get("result").is_some() || msg.get("error").is_some();
    if is_response {
        if let Some(id) = msg.get("id") {
            let key = id_key(id);
            remove_active_request(state, &key);

            // Inject `playtest` into `tools/list` responses
            let is_tools_list = {
                let mut set = lock_unpoison(&state.tools_list_ids);
                set.remove(&key)
            };
            if is_tools_list {
                if let Some(tools) = msg
                    .get_mut("result")
                    .and_then(|r| r.get_mut("tools"))
                    .and_then(Value::as_array_mut)
                {
                    let already_present = tools
                        .iter()
                        .any(|t| t.get("name").and_then(Value::as_str) == Some("playtest"));
                    if !already_present {
                        tools.push(playtest_tool_schema());
                    }
                    let _ = state.stdout_tx.send(format!("{msg}\n"));
                    return;
                }
            }

            let is_err = msg.get("error").is_some()
                || msg
                    .get("result")
                    .and_then(|r| r.get("isError"))
                    .and_then(Value::as_bool)
                    == Some(true);

            // Handle PlayStart / PlayStop completion
            let play_call = {
                let mut map = lock_unpoison(&state.play_calls);
                map.remove(&key)
            };
            if let Some(pc) = play_call {
                if pc.subagent {
                    let state = state.clone();
                    tokio::spawn(async move {
                        let studio = pc.studio_id;
                        let stopped = state.internal.probe_is_edit_mode(&studio).await;
                        state.unmark_playtest_active(&studio);
                        if stopped {
                            let _ = state.queue.release_holder(&studio, &state.owner_id);
                        } else {
                            let _ = state
                                .queue
                                .mark_holder_needs_recovery(&studio, &state.owner_id);
                        }
                        state.unmark_held(&studio);
                        let _ = state.stdout_tx.send(format!("{raw_line}\n"));
                    });
                    return;
                }
                if pc.is_start && is_err {
                    // Failed to start Play mode: release lock immediately.
                    let _ = state.queue.release_holder(&pc.studio_id, &state.owner_id);
                    state.unmark_held(&pc.studio_id);
                } else if !pc.is_start && !is_err {
                    // Stopped Play mode cleanly: release lock immediately.
                    let _ = state.queue.release_holder(&pc.studio_id, &state.owner_id);
                    state.unmark_held(&pc.studio_id);
                } else if !pc.is_start && is_err {
                    // Stop Play failed! Verify Studio actually returned to Edit mode before
                    // releasing ownership. Spawned asynchronously so child_reader stays free
                    // to receive the get_studio_state probe response.
                    let state_clone = state.clone();
                    let studio_id = pc.studio_id;
                    tokio::spawn(async move {
                        if state_clone.internal.probe_is_edit_mode(&studio_id).await {
                            let _ = state_clone
                                .queue
                                .release_holder(&studio_id, &state_clone.owner_id);
                            state_clone.unmark_held(&studio_id);
                        } else {
                            let _ = state_clone
                                .queue
                                .mark_holder_needs_recovery(&studio_id, &state_clone.owner_id);
                        }
                        let _ = state_clone.stdout_tx.send(format!("{raw_line}\n"));
                    });
                    return;
                } else {
                    let _ = state.queue.mark_play_active(&pc.studio_id, &state.owner_id);
                    if let Some(notice) = format_recent_edits_notice(&pc.recent_other_edits) {
                        if let Some(content) = msg
                            .get_mut("result")
                            .and_then(|r| r.get_mut("content"))
                            .and_then(Value::as_array_mut)
                        {
                            content.push(json!({ "type": "text", "text": notice }));
                            let _ = state.stdout_tx.send(format!("{msg}\n"));
                            return;
                        }
                    }
                }
            }

            // Handle Edit completion
            let edit_call = {
                let mut map = lock_unpoison(&state.edit_calls);
                map.remove(&key)
            };
            if let Some(ec) = edit_call {
                let _ = state.queue.end_edit(&ec.studio_id, &ec.edit_id, !is_err);
            }

            // Handle RuntimeBlocking op completion
            let op_call = {
                let mut map = lock_unpoison(&state.op_calls);
                map.remove(&key)
            };
            if let Some(oc) = op_call {
                let _ = state.queue.end_runtime_op(&oc.studio_id, &oc.op_id);
            }
        }
    }

    let _ = state.stdout_tx.send(format!("{raw_line}\n"));
}

fn mark_forwarded(state: &ProxyState, key: &str) -> bool {
    let mut map = lock_unpoison(&state.active_requests);
    if let Some(active) = map.get_mut(key) {
        active.forwarded = true;
        true
    } else {
        false
    }
}

fn remove_active_request(state: &ProxyState, key: &str) {
    let mut map = lock_unpoison(&state.active_requests);
    map.remove(key);
}

fn send_tool_error(stdout_tx: &mpsc::UnboundedSender<String>, id: &Value, text: &str) {
    let resp = json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": true
        }
    });
    let _ = stdout_tx.send(format!("{resp}\n"));
}
