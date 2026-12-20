use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::process::is_pid_alive;
use crate::tools::normalize_edit_target;

const RECENT_EDIT_RETENTION_MS: u64 = 600_000;
const RECENT_EDIT_NOTICE_WINDOW_MS: u64 = 300_000;
const RECENT_EDIT_CAP: usize = 50;
const PLAY_STARTUP_GRACE_MS: u64 = 30_000;
const ACTIVE_EDIT_MIN_STALE_MS: u64 = 60_000;

static EDIT_SEQ: AtomicU64 = AtomicU64::new(1);
static OP_SEQ: AtomicU64 = AtomicU64::new(1);
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueConfig {
    pub state_dir: PathBuf,
    pub wait_ms: u64,
    pub max_hold_ms: u64,
    pub idle_hold_ms: u64,
    pub edit_settle_ms: u64,
    pub max_edit_wait_ms: u64,
    pub retry_grace_ms: u64,
    pub probe_interval_ms: u64,
    pub waiter_stale_ms: u64,
}

impl QueueConfig {
    pub fn from_env() -> Self {
        let state_dir = std::env::var("STUDIO_QUEUE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_state_dir);

        Self {
            state_dir,
            wait_ms: env_u64("STUDIO_QUEUE_WAIT_MS")
                .or_else(|| env_u64("STUDIO_LOCK_WAIT_MS"))
                .unwrap_or(240_000),
            max_hold_ms: env_u64("STUDIO_QUEUE_MAX_HOLD_MS")
                .or_else(|| env_u64("STUDIO_LOCK_MAX_HOLD_MS"))
                .unwrap_or(600_000),
            idle_hold_ms: env_u64("STUDIO_QUEUE_IDLE_HOLD_MS").unwrap_or(60_000),
            edit_settle_ms: env_u64("STUDIO_QUEUE_EDIT_SETTLE_MS").unwrap_or(5_000),
            max_edit_wait_ms: env_u64("STUDIO_QUEUE_MAX_EDIT_WAIT_MS").unwrap_or(30_000),
            retry_grace_ms: env_u64("STUDIO_QUEUE_RETRY_GRACE_MS").unwrap_or(90_000),
            probe_interval_ms: env_u64("STUDIO_QUEUE_PROBE_INTERVAL_MS").unwrap_or(10_000),
            waiter_stale_ms: env_u64("STUDIO_QUEUE_WAITER_STALE_MS").unwrap_or(15_000),
        }
    }

    pub fn with_state_dir(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            wait_ms: 240_000,
            max_hold_ms: 600_000,
            idle_hold_ms: 60_000,
            edit_settle_ms: 5_000,
            max_edit_wait_ms: 30_000,
            retry_grace_ms: 90_000,
            probe_interval_ms: 10_000,
            waiter_stale_ms: 15_000,
        }
    }
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self::with_state_dir(default_state_dir())
    }
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse::<u64>().ok()
}

pub fn default_state_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("Roblox").join("studio-queue");
        }
        std::env::temp_dir().join("studio-queue")
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("studio-queue");
        }
        std::env::temp_dir().join("studio-queue")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
            if !xdg.trim().is_empty() {
                return PathBuf::from(xdg).join("studio-queue");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("studio-queue");
        }
        std::env::temp_dir().join("studio-queue")
    }
    #[cfg(not(any(windows, unix)))]
    {
        std::env::temp_dir().join("studio-queue")
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn fnv1a64(input: &str) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn is_windows_reserved_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

pub fn sanitize_studio_id(studio_id: &str) -> String {
    if studio_id.is_empty() {
        return "default".to_string();
    }
    let mut replaced = false;
    let sanitized: String = studio_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                replaced = true;
                '_'
            }
        })
        .collect();

    let mut base = if replaced || sanitized.len() > 64 {
        let prefix: String = sanitized.chars().take(48).collect();
        format!("{prefix}_{:016x}", fnv1a64(studio_id))
    } else {
        sanitized
    };

    if is_windows_reserved_name(&base) {
        base.insert(0, '_');
    }
    base
}

fn write_state_atomic(state_path: &Path, serialized: &[u8]) -> io::Result<()> {
    let file_name = state_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("state.json");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = state_path.with_file_name(tmp_name);

    fs::write(&tmp_path, serialized)?;

    let mut last_err: Option<io::Error> = None;
    for attempt in 0..5u64 {
        match fs::rename(&tmp_path, state_path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied && attempt < 4 => {
                last_err = Some(err);
                thread::sleep(Duration::from_millis(5 * (attempt + 1)));
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err(last_err.unwrap_or_else(|| io::Error::other("failed to rename state file")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    ManualPlay,
    Playtest,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EditScope {
    /// Targets a single script path (e.g. `multi_edit` with `file_path`).
    Script,
    /// Place-wide or arbitrary DataModel mutation (`execute_luau(Edit)`, `save_place`, `open_place`, etc.).
    #[default]
    Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holder {
    pub owner_id: String,
    pub pid: u32,
    pub kind: HoldKind,
    pub since_ms: u64,
    pub last_activity_ms: u64,
    #[serde(default)]
    pub last_probe_ms: Option<u64>,
    #[serde(default = "default_true")]
    pub play_active: bool,
    #[serde(default)]
    pub needs_recovery: bool,
    #[serde(default)]
    pub last_recovery_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiter {
    pub owner_id: String,
    pub pid: u32,
    pub seq: u64,
    pub enqueued_ms: u64,
    pub heartbeat_ms: u64,
    #[serde(default)]
    pub timed_out_at_ms: Option<u64>,
    pub tool: String,
    #[serde(default)]
    pub edit_scope: Option<EditScope>,
    #[serde(default)]
    pub edit_target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveEdit {
    pub id: String,
    pub owner_id: String,
    pub pid: u32,
    pub tool: String,
    pub target: String,
    #[serde(default)]
    pub scope: EditScope,
    pub started_ms: u64,
    #[serde(default)]
    pub heartbeat_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveOp {
    pub id: String,
    pub owner_id: String,
    pub pid: u32,
    pub tool: String,
    pub started_ms: u64,
    #[serde(default)]
    pub heartbeat_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRecord {
    pub owner_id: String,
    pub tool: String,
    pub target: String,
    pub finished_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueState {
    pub studio_id: String,
    #[serde(default)]
    pub holder: Option<Holder>,
    #[serde(default)]
    pub waiters: Vec<Waiter>,
    #[serde(default)]
    pub active_edits: Vec<ActiveEdit>,
    #[serde(default)]
    pub active_ops: Vec<ActiveOp>,
    #[serde(default)]
    pub recent_edits: Vec<EditRecord>,
    #[serde(default = "default_next_seq")]
    pub next_seq: u64,
}

fn default_next_seq() -> u64 {
    1
}

impl QueueState {
    pub fn empty(studio_id: &str) -> Self {
        Self {
            studio_id: studio_id.to_string(),
            holder: None,
            waiters: Vec::new(),
            active_edits: Vec::new(),
            active_ops: Vec::new(),
            recent_edits: Vec::new(),
            next_seq: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireOutcome {
    Granted {
        recent_other_edits: Vec<EditRecord>,
    },
    WaitingForEdits {
        remaining_ms: u64,
        has_active_work: bool,
    },
    Busy {
        holder: Option<Holder>,
        position: usize,
        queue_len: usize,
        can_probe_manual_stop: bool,
        holder_idle_needs_force_stop: bool,
        holder_needs_recovery: bool,
    },
}

#[derive(Debug, Clone)]
pub struct StudioQueue {
    config: QueueConfig,
}

impl StudioQueue {
    pub fn new(config: QueueConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &QueueConfig {
        &self.config
    }

    fn paths(&self, studio_id: &str) -> (PathBuf, PathBuf) {
        let base = sanitize_studio_id(studio_id);
        let lock_path = self.config.state_dir.join(format!("{base}.lock"));
        let state_path = self.config.state_dir.join(format!("{base}.json"));
        (lock_path, state_path)
    }

    fn with_locked_state<F, R>(&self, studio_id: &str, f: F) -> io::Result<R>
    where
        F: FnOnce(&mut QueueState, u64) -> R,
    {
        fs::create_dir_all(&self.config.state_dir)?;
        let (lock_path, state_path) = self.paths(studio_id);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        lock_file.lock()?;

        let (mut state, loaded_snapshot) = match fs::read_to_string(&state_path) {
            Ok(raw) => match serde_json::from_str::<QueueState>(&raw) {
                Ok(parsed) => {
                    let snapshot = parsed.clone();
                    (parsed, Some(snapshot))
                }
                Err(_) => (QueueState::empty(studio_id), None),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (QueueState::empty(studio_id), None),
            Err(e) => return Err(e),
        };
        if state.studio_id.is_empty() {
            state.studio_id = studio_id.to_string();
        }

        let now = now_ms();
        prune_state(&mut state, now, &self.config);
        let result = f(&mut state, now);

        if loaded_snapshot.as_ref() != Some(&state) {
            let serialized = serde_json::to_vec_pretty(&state).map_err(io::Error::other)?;
            write_state_atomic(&state_path, &serialized)?;
        }
        drop(lock_file);
        Ok(result)
    }

    pub fn try_acquire_play(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        kind: HoldKind,
        tool: &str,
        wait_for_settle: bool,
    ) -> io::Result<AcquireOutcome> {
        let config = self.config.clone();
        self.with_locked_state(studio_id, |state, now| {
            if let Some(holder) = state.holder.as_mut() {
                if holder.owner_id == owner_id
                    && holder.pid == pid
                    && holder.kind != HoldKind::Playtest
                    && !holder.needs_recovery
                {
                    holder.last_activity_ms = now;
                    holder.kind = kind;
                    state
                        .waiters
                        .retain(|w| w.owner_id != owner_id || w.pid != pid);
                    return AcquireOutcome::Granted {
                        recent_other_edits: collect_recent_other_edits(state, owner_id, now),
                    };
                }
            }

            let my_seq = upsert_waiter(state, owner_id, pid, tool, None, None, now);
            let min_active_seq = min_active_waiter_seq(state);

            if state.holder.is_none() && min_active_seq == Some(my_seq) {
                let has_active_other_edit = state
                    .active_edits
                    .iter()
                    .any(|e| e.owner_id != owner_id || e.pid != pid);
                let has_active_other_op = state
                    .active_ops
                    .iter()
                    .any(|o| o.owner_id != owner_id || o.pid != pid);
                if has_active_other_edit || has_active_other_op {
                    return AcquireOutcome::WaitingForEdits {
                        remaining_ms: config.edit_settle_ms.clamp(50, 100),
                        has_active_work: true,
                    };
                }
                if wait_for_settle {
                    if let Some(remaining_ms) =
                        edit_settle_cooldown_remaining(state, owner_id, now, &config)
                    {
                        return AcquireOutcome::WaitingForEdits {
                            remaining_ms,
                            has_active_work: false,
                        };
                    }
                }
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != pid);
                state.holder = Some(Holder {
                    owner_id: owner_id.to_string(),
                    pid,
                    kind,
                    since_ms: now,
                    last_activity_ms: now,
                    last_probe_ms: None,
                    play_active: false,
                    needs_recovery: false,
                    last_recovery_ms: None,
                });
                return AcquireOutcome::Granted {
                    recent_other_edits: collect_recent_other_edits(state, owner_id, now),
                };
            }

            build_busy(state, my_seq, min_active_seq, now, &config)
        })
    }

    pub fn try_pass_through(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        tool: &str,
        is_edit: bool,
    ) -> io::Result<AcquireOutcome> {
        let config = self.config.clone();
        self.with_locked_state(studio_id, |state, now| {
            if let Some(holder) = state.holder.as_mut() {
                if holder.owner_id == owner_id && holder.pid == pid && !holder.needs_recovery {
                    holder.last_activity_ms = now;
                    state
                        .waiters
                        .retain(|w| w.owner_id != owner_id || w.pid != pid);
                    return AcquireOutcome::Granted {
                        recent_other_edits: Vec::new(),
                    };
                }
            }

            if state.holder.is_none() && is_edit {
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != pid);
                return AcquireOutcome::Granted {
                    recent_other_edits: Vec::new(),
                };
            }

            let my_seq = upsert_waiter(state, owner_id, pid, tool, None, None, now);
            let min_active_seq = min_active_waiter_seq(state);

            if state.holder.is_none() && min_active_seq == Some(my_seq) {
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != pid);
                return AcquireOutcome::Granted {
                    recent_other_edits: Vec::new(),
                };
            }

            build_busy(state, my_seq, min_active_seq, now, &config)
        })
    }

    /// Atomically verifies Play mode is not held by another agent and registers an
    /// in-flight `ActiveOp` reservation under the same file lock, preventing another agent
    /// from starting Play mode while this runtime operation is still executing.
    pub fn try_begin_runtime_op(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        tool: &str,
    ) -> io::Result<(AcquireOutcome, Option<String>)> {
        let config = self.config.clone();
        self.with_locked_state(studio_id, |state, now| {
            if let Some(holder) = state.holder.as_mut() {
                if holder.owner_id == owner_id && holder.pid == pid && !holder.needs_recovery {
                    holder.last_activity_ms = now;
                    state
                        .waiters
                        .retain(|w| w.owner_id != owner_id || w.pid != pid);
                    let id = format!(
                        "{}-{pid}-op-{}",
                        owner_id,
                        OP_SEQ.fetch_add(1, Ordering::Relaxed)
                    );
                    state.active_ops.push(ActiveOp {
                        id: id.clone(),
                        owner_id: owner_id.to_string(),
                        pid,
                        tool: tool.to_string(),
                        started_ms: now,
                        heartbeat_ms: now,
                    });
                    return (
                        AcquireOutcome::Granted {
                            recent_other_edits: Vec::new(),
                        },
                        Some(id),
                    );
                }
            }

            let my_seq = upsert_waiter(state, owner_id, pid, tool, None, None, now);
            let min_active_seq = min_active_waiter_seq(state);

            if state.holder.is_none() && min_active_seq == Some(my_seq) {
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != pid);
                let id = format!(
                    "{}-{pid}-op-{}",
                    owner_id,
                    OP_SEQ.fetch_add(1, Ordering::Relaxed)
                );
                state.active_ops.push(ActiveOp {
                    id: id.clone(),
                    owner_id: owner_id.to_string(),
                    pid,
                    tool: tool.to_string(),
                    started_ms: now,
                    heartbeat_ms: now,
                });
                return (
                    AcquireOutcome::Granted {
                        recent_other_edits: Vec::new(),
                    },
                    Some(id),
                );
            }

            (
                build_busy(state, my_seq, min_active_seq, now, &config),
                None,
            )
        })
    }

    pub fn end_runtime_op(&self, studio_id: &str, op_id: &str) -> io::Result<()> {
        self.with_locked_state(studio_id, |state, _| {
            state.active_ops.retain(|o| o.id != op_id);
        })
    }

    /// Atomically verifies Play mode is not held by another agent, checks for conflicting
    /// active edits, and registers an `ActiveEdit` under the same file lock.
    pub fn try_begin_edit(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        tool: &str,
        target: &str,
    ) -> io::Result<(AcquireOutcome, Option<String>)> {
        let scope = if tool == "multi_edit" && !target.trim().is_empty() && target != "multi_edit" {
            EditScope::Script
        } else {
            EditScope::Exclusive
        };
        self.try_begin_edit_scoped(studio_id, owner_id, pid, tool, target, scope)
    }

    /// Scoped variant of [`Self::try_begin_edit`] allowing callers to specify whether the edit
    /// targets a single script (`EditScope::Script`) or is place-wide (`EditScope::Exclusive`).
    pub fn try_begin_edit_scoped(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        tool: &str,
        target: &str,
        scope: EditScope,
    ) -> io::Result<(AcquireOutcome, Option<String>)> {
        let config = self.config.clone();
        self.with_locked_state(studio_id, |state, now| {
            let blocked_by_holder = match state.holder.as_mut() {
                None => false,
                Some(holder)
                    if holder.owner_id == owner_id
                        && holder.pid == pid
                        && !holder.needs_recovery =>
                {
                    holder.last_activity_ms = now;
                    false
                }
                Some(_) => true,
            };

            let has_conflicting_active_edit = state
                .active_edits
                .iter()
                .any(|e| edits_conflict(e.scope, &e.target, scope, target));

            let existing_seq = state
                .waiters
                .iter()
                .find(|w| w.owner_id == owner_id && w.pid == pid)
                .map(|w| w.seq);
            let my_effective_seq = existing_seq.unwrap_or(u64::MAX);

            let blocked_by_earlier_waiter = state.waiters.iter().any(|w| {
                if w.owner_id == owner_id && w.pid == pid || w.timed_out_at_ms.is_some() {
                    return false;
                }
                if w.seq >= my_effective_seq {
                    return false;
                }
                match w.edit_scope {
                    Some(w_scope) => {
                        let w_target = w.edit_target.as_deref().unwrap_or("");
                        edits_conflict(w_scope, w_target, scope, target)
                    }
                    // Respect FIFO if this editor was already queued behind an earlier Play waiter;
                    // fresh non-conflicting edits during settle cooldown are still allowed through.
                    None => existing_seq.is_some(),
                }
            });

            if !blocked_by_holder && !has_conflicting_active_edit && !blocked_by_earlier_waiter {
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != pid);
                let id = format!(
                    "{}-{pid}-{}",
                    owner_id,
                    EDIT_SEQ.fetch_add(1, Ordering::Relaxed)
                );
                state.active_edits.push(ActiveEdit {
                    id: id.clone(),
                    owner_id: owner_id.to_string(),
                    pid,
                    tool: tool.to_string(),
                    target: target.to_string(),
                    scope,
                    started_ms: now,
                    heartbeat_ms: now,
                });
                return (
                    AcquireOutcome::Granted {
                        recent_other_edits: Vec::new(),
                    },
                    Some(id),
                );
            }

            let my_seq = upsert_waiter(state, owner_id, pid, tool, Some(scope), Some(target), now);
            let min_active_seq = min_active_waiter_seq(state);
            (
                build_busy(state, my_seq, min_active_seq, now, &config),
                None,
            )
        })
    }

    /// Allows `start_stop_play(is_start: false)` immediately if `owner_id` holds Play mode
    /// or no one holds Play mode; queues if another agent holds an active Play session.
    pub fn try_play_stop(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        tool: &str,
    ) -> io::Result<AcquireOutcome> {
        let config = self.config.clone();
        self.with_locked_state(studio_id, |state, now| {
            let can_stop = state
                .holder
                .as_ref()
                .is_none_or(|h| h.owner_id == owner_id && h.pid == pid && !h.needs_recovery);
            if can_stop {
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != pid);
                return AcquireOutcome::Granted {
                    recent_other_edits: Vec::new(),
                };
            }

            let my_seq = upsert_waiter(state, owner_id, pid, tool, None, None, now);
            let min_active_seq = min_active_waiter_seq(state);
            build_busy(state, my_seq, min_active_seq, now, &config)
        })
    }

    pub fn mark_holder_needs_recovery(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        self.with_locked_state(studio_id, |state, _| {
            if let Some(holder) = state.holder.as_mut() {
                if holder.owner_id == owner_id && holder.pid == std::process::id() {
                    holder.needs_recovery = true;
                    holder.last_recovery_ms = None;
                    return true;
                }
            }
            false
        })
    }

    /// Refreshes heartbeat timestamps for active edits, active runtime operations, and
    /// optionally the Play holder owned by `owner_id` in a single locked state update.
    pub fn heartbeat_active_work(
        &self,
        studio_id: &str,
        owner_id: &str,
        edit_ids: &[String],
        op_ids: &[String],
        touch_holder: bool,
    ) -> io::Result<()> {
        if edit_ids.is_empty() && op_ids.is_empty() && !touch_holder {
            return Ok(());
        }
        let (_, state_path) = self.paths(studio_id);
        if !state_path.exists() {
            return Ok(());
        }
        self.with_locked_state(studio_id, |state, now| {
            for edit in state.active_edits.iter_mut() {
                if edit.owner_id == owner_id
                    && edit.pid == std::process::id()
                    && edit_ids.iter().any(|id| id == &edit.id)
                {
                    edit.heartbeat_ms = now;
                }
            }
            for op in state.active_ops.iter_mut() {
                if op.owner_id == owner_id
                    && op.pid == std::process::id()
                    && op_ids.iter().any(|id| id == &op.id)
                {
                    op.heartbeat_ms = now;
                }
            }
            if touch_holder {
                if let Some(holder) = state.holder.as_mut() {
                    if holder.owner_id == owner_id
                        && holder.pid == std::process::id()
                        && !holder.needs_recovery
                    {
                        holder.last_activity_ms = now;
                    }
                }
            }
        })
    }

    pub fn mark_play_active(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        self.with_locked_state(studio_id, |state, now| {
            if let Some(holder) = state.holder.as_mut() {
                if holder.owner_id == owner_id
                    && holder.pid == std::process::id()
                    && !holder.needs_recovery
                {
                    holder.play_active = true;
                    holder.last_activity_ms = now;
                    return true;
                }
            }
            false
        })
    }

    pub fn mark_timed_out(&self, studio_id: &str, owner_id: &str) -> io::Result<()> {
        self.with_locked_state(studio_id, |state, now| {
            if let Some(waiter) = state
                .waiters
                .iter_mut()
                .find(|w| w.owner_id == owner_id && w.pid == std::process::id())
            {
                waiter.timed_out_at_ms = Some(now);
            }
        })
    }

    pub fn touch_holder(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        self.with_locked_state(studio_id, |state, now| {
            if let Some(holder) = state.holder.as_mut() {
                if holder.owner_id == owner_id
                    && holder.pid == std::process::id()
                    && !holder.needs_recovery
                {
                    holder.last_activity_ms = now;
                    return true;
                }
            }
            false
        })
    }

    pub fn release_holder(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        self.with_locked_state(studio_id, |state, _| {
            if state.holder.as_ref().is_some_and(|h| {
                h.owner_id == owner_id && h.pid == std::process::id() && !h.needs_recovery
            }) {
                state.holder = None;
                true
            } else {
                false
            }
        })
    }

    /// Request verified recovery only for the lease the caller inspected.
    pub fn request_recovery_if_matches(
        &self,
        studio_id: &str,
        owner_id: &str,
        since_ms: u64,
    ) -> io::Result<bool> {
        self.with_locked_state(studio_id, |state, _| {
            let Some(holder) = state.holder.as_mut() else {
                return false;
            };
            if holder.owner_id != owner_id || holder.since_ms != since_ms {
                return false;
            }
            if !holder.needs_recovery {
                holder.needs_recovery = true;
                holder.last_recovery_ms = None;
            }
            true
        })
    }

    pub fn clear_holder_if_matches(
        &self,
        studio_id: &str,
        expected_owner_id: &str,
        expected_since_ms: u64,
    ) -> io::Result<bool> {
        self.with_locked_state(studio_id, |state, _| {
            let matches = state.holder.as_ref().is_some_and(|h| {
                h.owner_id == expected_owner_id && h.since_ms == expected_since_ms
            });
            if matches {
                state.holder = None;
                true
            } else {
                false
            }
        })
    }

    pub fn begin_edit(
        &self,
        studio_id: &str,
        owner_id: &str,
        pid: u32,
        tool: &str,
        target: &str,
    ) -> io::Result<String> {
        let scope = if tool == "multi_edit" && !target.trim().is_empty() && target != "multi_edit" {
            EditScope::Script
        } else {
            EditScope::Exclusive
        };
        let id = format!(
            "{}-{pid}-{}",
            owner_id,
            EDIT_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        self.with_locked_state(studio_id, |state, now| {
            state.active_edits.push(ActiveEdit {
                id: id.clone(),
                owner_id: owner_id.to_string(),
                pid,
                tool: tool.to_string(),
                target: target.to_string(),
                scope,
                started_ms: now,
                heartbeat_ms: now,
            });
        })?;
        Ok(id)
    }

    pub fn end_edit(&self, studio_id: &str, edit_id: &str, record_recent: bool) -> io::Result<()> {
        self.with_locked_state(studio_id, |state, now| {
            if let Some(idx) = state.active_edits.iter().position(|e| e.id == edit_id) {
                let edit = state.active_edits.remove(idx);
                if record_recent {
                    state.recent_edits.push(EditRecord {
                        owner_id: edit.owner_id,
                        tool: edit.tool,
                        target: edit.target,
                        finished_ms: now,
                    });
                    if state.recent_edits.len() > RECENT_EDIT_CAP {
                        let excess = state.recent_edits.len() - RECENT_EDIT_CAP;
                        state.recent_edits.drain(0..excess);
                    }
                }
            }
        })
    }

    pub fn should_self_evict_idle(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        let idle_hold_ms = self.config.idle_hold_ms;
        self.with_locked_state(studio_id, |state, now| {
            let Some(holder) = state.holder.as_ref() else {
                return false;
            };
            if holder.owner_id != owner_id
                || holder.pid != std::process::id()
                || holder.kind != HoldKind::ManualPlay
            {
                return false;
            }
            if holder.needs_recovery {
                return false;
            }
            let has_active_waiter = state.waiters.iter().any(|w| {
                w.timed_out_at_ms.is_none()
                    && (w.owner_id != owner_id || w.pid != std::process::id())
            });
            has_active_waiter && now.saturating_sub(holder.last_activity_ms) >= idle_hold_ms
        })
    }

    pub fn held_studios_for_owner(&self, owner_id: &str) -> io::Result<Vec<String>> {
        let mut studios = Vec::new();
        for state in self.list_studios()? {
            if state.holder.as_ref().is_some_and(|h| {
                h.owner_id == owner_id && h.pid == std::process::id() && !h.needs_recovery
            }) {
                studios.push(state.studio_id);
            }
        }
        Ok(studios)
    }

    pub fn release_all_for_owner(&self, owner_id: &str) -> io::Result<()> {
        self.cleanup_owner_on_exit(owner_id, &HashSet::new())
    }

    /// Cleans up all queue entries for `owner_id` when a proxy exits.
    /// For any studio listed in `unstopped_studios` (where Play mode could not be verified stopped),
    /// the holder is retained with `needs_recovery = true` instead of being unconditionally cleared.
    pub fn cleanup_owner_on_exit(
        &self,
        owner_id: &str,
        unstopped_studios: &HashSet<String>,
    ) -> io::Result<()> {
        let studio_ids = self.discover_studio_ids()?;
        for studio_id in studio_ids {
            let _ = self.with_locked_state(&studio_id, |state, _| {
                if let Some(holder) = state.holder.as_mut() {
                    if holder.owner_id == owner_id && holder.pid == std::process::id() {
                        if unstopped_studios.contains(&studio_id) || holder.needs_recovery {
                            holder.needs_recovery = true;
                            holder.last_recovery_ms = None;
                        } else {
                            state.holder = None;
                        }
                    }
                }
                state
                    .waiters
                    .retain(|w| w.owner_id != owner_id || w.pid != std::process::id());
                state
                    .active_edits
                    .retain(|e| e.owner_id != owner_id || e.pid != std::process::id());
                state
                    .active_ops
                    .retain(|o| o.owner_id != owner_id || o.pid != std::process::id());
            });
        }
        Ok(())
    }

    pub fn inspect(&self, studio_id: &str) -> io::Result<QueueState> {
        let (_, state_path) = self.paths(studio_id);
        if !state_path.exists() {
            return Ok(QueueState::empty(studio_id));
        }
        self.with_locked_state(studio_id, |state, _| state.clone())
    }

    pub fn list_studios(&self) -> io::Result<Vec<QueueState>> {
        let studio_ids = self.discover_studio_ids()?;
        let mut states = Vec::with_capacity(studio_ids.len());
        for studio_id in studio_ids {
            if let Ok(state) = self.inspect(&studio_id) {
                states.push(state);
            }
        }
        states.sort_by(|a, b| a.studio_id.cmp(&b.studio_id));
        Ok(states)
    }

    pub fn promote_waiter(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        let (_, state_path) = self.paths(studio_id);
        if !state_path.exists() {
            return Ok(false);
        }
        self.with_locked_state(studio_id, |state, now| {
            let Some(min_seq) = state.waiters.iter().map(|w| w.seq).min() else {
                return false;
            };
            let Some(target) = state.waiters.iter_mut().find(|w| w.owner_id == owner_id) else {
                return false;
            };
            if target.seq > min_seq {
                if min_seq > 0 {
                    target.seq = min_seq - 1;
                } else {
                    for w in state.waiters.iter_mut() {
                        w.seq = w.seq.saturating_add(1);
                    }
                    if let Some(t) = state.waiters.iter_mut().find(|w| w.owner_id == owner_id) {
                        t.seq = 0;
                    }
                    let max_seq = state.waiters.iter().map(|w| w.seq).max().unwrap_or(0);
                    state.next_seq = state.next_seq.max(max_seq.saturating_add(1));
                }
            }
            if let Some(t) = state.waiters.iter_mut().find(|w| w.owner_id == owner_id) {
                t.timed_out_at_ms = None;
                t.heartbeat_ms = now;
            }
            state.waiters.sort_by_key(|w| w.seq);
            true
        })
    }

    pub fn remove_waiter(&self, studio_id: &str, owner_id: &str) -> io::Result<bool> {
        let (_, state_path) = self.paths(studio_id);
        if !state_path.exists() {
            return Ok(false);
        }
        self.with_locked_state(studio_id, |state, _| {
            let before = state.waiters.len();
            state
                .waiters
                .retain(|w| w.owner_id != owner_id || w.pid != std::process::id());
            state.waiters.len() != before
        })
    }

    pub fn force_clear_holder(&self, studio_id: &str) -> io::Result<Option<Holder>> {
        let (_, state_path) = self.paths(studio_id);
        if !state_path.exists() {
            return Ok(None);
        }
        self.with_locked_state(studio_id, |state, _| state.holder.take())
    }

    fn discover_studio_ids(&self) -> io::Result<Vec<String>> {
        let mut ids = Vec::new();
        let entries = match fs::read_dir(&self.config.state_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ids),
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(id) = read_studio_id_hint(&path) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        Ok(ids)
    }
}

fn read_studio_id_hint(path: &Path) -> Option<String> {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(state) = serde_json::from_str::<QueueState>(&raw) {
            if !state.studio_id.is_empty() {
                return Some(state.studio_id);
            }
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string())
}

fn edits_conflict(a_scope: EditScope, a_target: &str, b_scope: EditScope, b_target: &str) -> bool {
    if a_scope == EditScope::Exclusive || b_scope == EditScope::Exclusive {
        return true;
    }
    let norm_a = normalize_edit_target(a_target);
    let norm_b = normalize_edit_target(b_target);
    norm_a.is_empty() || norm_b.is_empty() || norm_a == norm_b
}

fn prune_state(state: &mut QueueState, now: u64, config: &QueueConfig) {
    if let Some(holder) = state.holder.as_mut() {
        let dead = !is_pid_alive(holder.pid);
        let inactive_expired = now.saturating_sub(holder.last_activity_ms) > config.max_hold_ms;
        if dead || inactive_expired {
            holder.needs_recovery = true;
        }
    }

    state.waiters.retain(|w| {
        if !is_pid_alive(w.pid) {
            return false;
        }
        match w.timed_out_at_ms {
            Some(t) => now.saturating_sub(t) <= config.retry_grace_ms,
            None => now.saturating_sub(w.heartbeat_ms) <= config.waiter_stale_ms,
        }
    });
    state.waiters.sort_by_key(|w| w.seq);

    let active_work_stale_ms = config
        .max_edit_wait_ms
        .max(ACTIVE_EDIT_MIN_STALE_MS)
        .min(config.max_hold_ms);
    state.active_edits.retain(|e| {
        let last_seen = if e.heartbeat_ms > 0 {
            e.heartbeat_ms
        } else {
            e.started_ms
        };
        is_pid_alive(e.pid) && now.saturating_sub(last_seen) <= active_work_stale_ms
    });
    state.active_ops.retain(|o| {
        let last_seen = if o.heartbeat_ms > 0 {
            o.heartbeat_ms
        } else {
            o.started_ms
        };
        is_pid_alive(o.pid) && now.saturating_sub(last_seen) <= active_work_stale_ms
    });

    state
        .recent_edits
        .retain(|r| now.saturating_sub(r.finished_ms) <= RECENT_EDIT_RETENTION_MS);
    if state.recent_edits.len() > RECENT_EDIT_CAP {
        let excess = state.recent_edits.len() - RECENT_EDIT_CAP;
        state.recent_edits.drain(0..excess);
    }
}

fn upsert_waiter(
    state: &mut QueueState,
    owner_id: &str,
    pid: u32,
    tool: &str,
    edit_scope: Option<EditScope>,
    edit_target: Option<&str>,
    now: u64,
) -> u64 {
    if let Some(existing) = state
        .waiters
        .iter_mut()
        // A replacement proxy can reclaim a dormant retry slot, never a live wait.
        .filter(|w| w.owner_id == owner_id && (w.pid == pid || w.timed_out_at_ms.is_some()))
        .min_by_key(|w| (w.pid != pid, w.seq))
    {
        existing.pid = pid;
        existing.heartbeat_ms = now;
        existing.timed_out_at_ms = None;
        existing.tool = tool.to_string();
        existing.edit_scope = edit_scope;
        existing.edit_target = edit_target.map(str::to_string);
        return existing.seq;
    }
    let seq = state.next_seq.max(1);
    state.next_seq = seq.saturating_add(1);
    state.waiters.push(Waiter {
        owner_id: owner_id.to_string(),
        pid,
        seq,
        enqueued_ms: now,
        heartbeat_ms: now,
        timed_out_at_ms: None,
        tool: tool.to_string(),
        edit_scope,
        edit_target: edit_target.map(str::to_string),
    });
    seq
}

fn min_active_waiter_seq(state: &QueueState) -> Option<u64> {
    state
        .waiters
        .iter()
        .filter(|w| w.timed_out_at_ms.is_none())
        .map(|w| w.seq)
        .min()
}

fn edit_settle_cooldown_remaining(
    state: &QueueState,
    owner_id: &str,
    now: u64,
    config: &QueueConfig,
) -> Option<u64> {
    let newest_other = state
        .recent_edits
        .iter()
        .filter(|r| r.owner_id != owner_id)
        .map(|r| r.finished_ms)
        .max();
    if let Some(finished_ms) = newest_other {
        let elapsed = now.saturating_sub(finished_ms);
        if elapsed < config.edit_settle_ms {
            return Some(config.edit_settle_ms - elapsed);
        }
    }
    None
}

fn collect_recent_other_edits(state: &QueueState, owner_id: &str, now: u64) -> Vec<EditRecord> {
    state
        .recent_edits
        .iter()
        .filter(|r| {
            r.owner_id != owner_id
                && now.saturating_sub(r.finished_ms) <= RECENT_EDIT_NOTICE_WINDOW_MS
        })
        .cloned()
        .collect()
}

fn build_busy(
    state: &mut QueueState,
    my_seq: u64,
    min_active_seq: Option<u64>,
    now: u64,
    config: &QueueConfig,
) -> AcquireOutcome {
    let mut active_seqs: Vec<u64> = state
        .waiters
        .iter()
        .filter(|w| w.timed_out_at_ms.is_none())
        .map(|w| w.seq)
        .collect();
    active_seqs.sort_unstable();
    let position = active_seqs
        .iter()
        .position(|&s| s == my_seq)
        .map(|i| i + 1)
        .unwrap_or(1);
    let queue_len = active_seqs.len().max(1);

    let mut can_probe_manual_stop = false;
    let mut holder_idle_needs_force_stop = false;
    let mut holder_needs_recovery = false;
    if let Some(holder) = state.holder.as_mut() {
        let recovery_interval_ms = config.probe_interval_ms.clamp(100, 2_000);
        if holder.needs_recovery {
            if min_active_seq == Some(my_seq)
                && holder
                    .last_recovery_ms
                    .is_none_or(|t| now.saturating_sub(t) >= recovery_interval_ms)
            {
                holder.last_recovery_ms = Some(now);
                holder_needs_recovery = true;
            }
        } else {
            let idle_ms = now.saturating_sub(holder.last_activity_ms);
            let force_threshold = config
                .idle_hold_ms
                .saturating_add(config.idle_hold_ms.min(10_000));
            if holder.kind == HoldKind::ManualPlay
                && idle_ms >= force_threshold
                && min_active_seq == Some(my_seq)
                && holder
                    .last_recovery_ms
                    .is_none_or(|t| now.saturating_sub(t) >= recovery_interval_ms)
            {
                holder.last_recovery_ms = Some(now);
                holder_idle_needs_force_stop = true;
            }
            let startup_settled =
                holder.play_active || now.saturating_sub(holder.since_ms) >= PLAY_STARTUP_GRACE_MS;
            // A subagent can be between Play sessions while it still owns the lease.
            if holder.kind == HoldKind::ManualPlay
                && startup_settled
                && idle_ms >= config.probe_interval_ms
                && holder
                    .last_probe_ms
                    .is_none_or(|p| now.saturating_sub(p) >= config.probe_interval_ms)
            {
                holder.last_probe_ms = Some(now);
                can_probe_manual_stop = true;
            }
        }
    }

    AcquireOutcome::Busy {
        holder: state.holder.clone(),
        position,
        queue_len,
        can_probe_manual_stop,
        holder_idle_needs_force_stop,
        holder_needs_recovery,
    }
}

pub fn format_recent_edits_notice(edits: &[EditRecord]) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let mut seen = Vec::new();
    for edit in edits.iter().rev() {
        let entry = format!("{} ({})", edit.target, edit.tool);
        if !seen.contains(&entry) {
            seen.push(entry);
            if seen.len() >= 5 {
                break;
            }
        }
    }
    seen.reverse();
    Some(format!(
        "[studio-queue] Recent edits by other agents: {}",
        seen.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_queue(name: &str) -> (StudioQueue, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "studio-queue-unit-{}-{}-{}",
            name,
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        let mut cfg = QueueConfig::with_state_dir(dir.clone());
        cfg.edit_settle_ms = 200;
        (StudioQueue::new(cfg), dir)
    }

    #[test]
    fn fifo_and_retry_grace_preserve_order() {
        let (q, dir) = temp_queue("fifo-grace");
        let pid = std::process::id();

        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "A",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Granted { .. }
        ));
        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "B",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Busy { position: 1, .. }
        ));
        q.mark_timed_out("s1", "B").unwrap();
        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "C",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Busy { position: 1, .. }
        ));
        // B retries within grace and regains position 1 ahead of C
        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "B",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Busy {
                position: 1,
                queue_len: 2,
                ..
            }
        ));

        q.release_holder("s1", "A").unwrap();
        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "C",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Busy { position: 2, .. }
        ));
        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "B",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Granted { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_state_recovers_cleanly() {
        let (q, dir) = temp_queue("corrupt");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("s1.json"), "{not valid json!!!").unwrap();

        let state = q.inspect("s1").unwrap();
        assert!(state.holder.is_none());
        assert!(state.waiters.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn roade_promote_and_force_clear() {
        let (q, dir) = temp_queue("roade-ctl");
        let pid = std::process::id();

        q.try_acquire_play(
            "s1",
            "A",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();
        q.try_acquire_play(
            "s1",
            "B",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();
        q.try_acquire_play(
            "s1",
            "C",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();

        assert!(q.promote_waiter("s1", "C").unwrap());
        let cleared = q.force_clear_holder("s1").unwrap();
        assert_eq!(cleared.unwrap().owner_id, "A");
        assert!(matches!(
            q.try_acquire_play(
                "s1",
                "C",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false
            )
            .unwrap(),
            AcquireOutcome::Granted { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inspect_does_not_create_ghost_studio_files() {
        let (q, dir) = temp_queue("no-ghost");
        let state = q.inspect("nonexistent").unwrap();
        assert_eq!(state.studio_id, "nonexistent");
        assert!(state.holder.is_none());
        assert!(
            !dir.exists(),
            "inspect on missing studio must not create files"
        );
        assert!(q.list_studios().unwrap().is_empty());
    }

    #[test]
    fn sanitize_avoids_reserved_names_and_collisions() {
        assert_eq!(sanitize_studio_id("s1"), "s1");
        assert_eq!(sanitize_studio_id("con"), "_con");
        assert_eq!(sanitize_studio_id("NUL"), "_NUL");
        assert_ne!(sanitize_studio_id("a/b"), sanitize_studio_id("a:b"));
        let long = "x".repeat(200);
        assert!(sanitize_studio_id(&long).len() <= 65);
    }

    #[test]
    fn playtest_hold_is_not_reentrant_for_same_owner() {
        let (q, dir) = temp_queue("non-reentrant-playtest");
        let pid = std::process::id();
        assert!(matches!(
            q.try_acquire_play("s1", "A", pid, HoldKind::Playtest, "playtest", false)
                .unwrap(),
            AcquireOutcome::Granted { .. }
        ));
        assert!(matches!(
            q.try_acquire_play("s1", "A", pid, HoldKind::Playtest, "playtest", false)
                .unwrap(),
            AcquireOutcome::Busy { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn play_stop_blocks_non_holder_and_allows_holder() {
        let (q, dir) = temp_queue("play-stop-guard");
        let pid = std::process::id();
        q.try_acquire_play("s1", "A", pid, HoldKind::Playtest, "playtest", false)
            .unwrap();
        assert!(matches!(
            q.try_play_stop("s1", "B", pid, "start_stop_play").unwrap(),
            AcquireOutcome::Busy { .. }
        ));
        assert!(matches!(
            q.try_play_stop("s1", "A", pid, "start_stop_play").unwrap(),
            AcquireOutcome::Granted { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_begin_edit_registers_edit_immediately() {
        let (q, dir) = temp_queue("atomic-edit");
        let pid = std::process::id();
        let (outcome, edit_id) = q
            .try_begin_edit("s1", "editor", pid, "multi_edit", "Server/Main.luau")
            .unwrap();
        assert!(matches!(outcome, AcquireOutcome::Granted { .. }));
        let edit_id = edit_id.expect("edit_id must be returned");
        assert_eq!(q.inspect("s1").unwrap().active_edits.len(), 1);
        assert!(matches!(
            q.try_acquire_play("s1", "tester", pid, HoldKind::Playtest, "playtest", true)
                .unwrap(),
            AcquireOutcome::WaitingForEdits { .. }
        ));
        q.end_edit("s1", &edit_id, true).unwrap();
        assert!(q.inspect("s1").unwrap().active_edits.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_waits_for_play_active() {
        let (_q, dir) = temp_queue("probe-startup");
        let pid = std::process::id();
        let mut cfg = QueueConfig::with_state_dir(dir.clone());
        cfg.probe_interval_ms = 0;
        let q = StudioQueue::new(cfg);

        q.try_acquire_play(
            "s1",
            "A",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();
        match q
            .try_acquire_play(
                "s1",
                "B",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false,
            )
            .unwrap()
        {
            AcquireOutcome::Busy {
                can_probe_manual_stop,
                ..
            } => assert!(
                !can_probe_manual_stop,
                "must not probe while play startup is still in flight"
            ),
            other => panic!("expected Busy, got {other:?}"),
        }

        q.mark_play_active("s1", "A").unwrap();
        match q
            .try_acquire_play(
                "s1",
                "B",
                pid,
                HoldKind::ManualPlay,
                "start_stop_play",
                false,
            )
            .unwrap()
        {
            AcquireOutcome::Busy {
                can_probe_manual_stop,
                ..
            } => assert!(can_probe_manual_stop, "should probe once play is active"),
            other => panic!("expected Busy, got {other:?}"),
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn promote_waiter_does_not_create_ghost_files_and_maintains_sorted_order() {
        let (q, dir) = temp_queue("promote-ghost-order");
        assert!(!q.promote_waiter("missing", "X").unwrap());
        assert!(
            !dir.exists(),
            "promote_waiter on missing studio must not create files"
        );

        let pid = std::process::id();
        q.try_acquire_play(
            "s1",
            "A",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();
        q.try_acquire_play(
            "s1",
            "B",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();
        q.try_acquire_play(
            "s1",
            "C",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();

        // Promote C to front (seq 0), then promote B ahead of C (triggers min_seq == 0 shift)
        assert!(q.promote_waiter("s1", "C").unwrap());
        let order1: Vec<String> = q
            .inspect("s1")
            .unwrap()
            .waiters
            .into_iter()
            .map(|w| w.owner_id)
            .collect();
        assert_eq!(order1, vec!["C", "B"]);

        assert!(q.promote_waiter("s1", "B").unwrap());
        // Adding D after min_seq == 0 shift must assign a strictly greater seq than existing waiters
        q.try_acquire_play(
            "s1",
            "D",
            pid,
            HoldKind::ManualPlay,
            "start_stop_play",
            false,
        )
        .unwrap();
        let state = q.inspect("s1").unwrap();
        let order2: Vec<String> = state.waiters.iter().map(|w| w.owner_id.clone()).collect();
        assert_eq!(order2, vec!["B", "C", "D"]);
        assert!(state.waiters[0].seq < state.waiters[1].seq);
        assert!(state.waiters[1].seq < state.waiters[2].seq);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_types_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StudioQueue>();
        assert_send_sync::<QueueConfig>();
        assert_send_sync::<QueueState>();
    }

    #[test]
    fn conflicting_edits_serialize_while_distinct_scripts_run_in_parallel() {
        let (q, dir) = temp_queue("edit-conflicts");
        let pid = std::process::id();

        let (o_a, id_a) = q
            .try_begin_edit_scoped(
                "s1",
                "A",
                pid,
                "multi_edit",
                "game.ServerScriptService.Combat",
                EditScope::Script,
            )
            .unwrap();
        assert!(matches!(o_a, AcquireOutcome::Granted { .. }));
        let id_a = id_a.unwrap();

        // Same script via normalized path -> blocked
        let (o_b, id_b) = q
            .try_begin_edit_scoped(
                "s1",
                "B",
                pid,
                "multi_edit",
                "ServerScriptService/Combat",
                EditScope::Script,
            )
            .unwrap();
        assert!(matches!(o_b, AcquireOutcome::Busy { .. }));
        assert!(id_b.is_none());

        // Different script -> allowed concurrently!
        let (o_c, id_c) = q
            .try_begin_edit_scoped(
                "s1",
                "C",
                pid,
                "multi_edit",
                "ServerScriptService.Shop",
                EditScope::Script,
            )
            .unwrap();
        assert!(matches!(o_c, AcquireOutcome::Granted { .. }));
        let id_c = id_c.unwrap();

        // Place-wide exclusive edit -> blocked while any edit is active
        let (o_d, id_d) = q
            .try_begin_edit_scoped(
                "s1",
                "D",
                pid,
                "execute_luau",
                "workspace.Gravity = 50",
                EditScope::Exclusive,
            )
            .unwrap();
        assert!(matches!(o_d, AcquireOutcome::Busy { .. }));
        assert!(id_d.is_none());

        // Finish A -> B (queued before D) can now acquire Combat even while C edits Shop
        q.end_edit("s1", &id_a, true).unwrap();
        let (o_b2, id_b2) = q
            .try_begin_edit_scoped(
                "s1",
                "B",
                pid,
                "multi_edit",
                "ServerScriptService/Combat",
                EditScope::Script,
            )
            .unwrap();
        assert!(matches!(o_b2, AcquireOutcome::Granted { .. }));
        let id_b2 = id_b2.unwrap();

        // Finish B & C -> D can now acquire Exclusive
        q.end_edit("s1", &id_b2, true).unwrap();
        q.end_edit("s1", &id_c, true).unwrap();
        let (o_d2, id_d2) = q
            .try_begin_edit_scoped(
                "s1",
                "D",
                pid,
                "execute_luau",
                "workspace.Gravity = 50",
                EditScope::Exclusive,
            )
            .unwrap();
        assert!(matches!(o_d2, AcquireOutcome::Granted { .. }));
        assert!(id_d2.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_op_blocks_play_start_even_without_settle_wait() {
        let (q, dir) = temp_queue("active-op-blocks-play");
        let pid = std::process::id();

        let (o_op, op_id) = q
            .try_begin_runtime_op("s1", "A", pid, "screen_capture")
            .unwrap();
        assert!(matches!(o_op, AcquireOutcome::Granted { .. }));
        let op_id = op_id.unwrap();

        // Play must wait even when wait_for_settle=false while an active runtime op is in flight
        assert!(matches!(
            q.try_acquire_play("s1", "B", pid, HoldKind::Playtest, "playtest", false)
                .unwrap(),
            AcquireOutcome::WaitingForEdits {
                has_active_work: true,
                ..
            }
        ));

        q.end_runtime_op("s1", &op_id).unwrap();
        assert!(matches!(
            q.try_acquire_play("s1", "B", pid, HoldKind::Playtest, "playtest", true)
                .unwrap(),
            AcquireOutcome::Granted { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dead_or_inactive_holder_marks_needs_recovery_while_active_long_session_stays_held() {
        let (_q, dir) = temp_queue("recovery-not-drop");
        let mut cfg = QueueConfig::with_state_dir(dir.clone());
        cfg.max_hold_ms = 500;
        let q = StudioQueue::new(cfg);
        let pid = std::process::id();

        // 1. Live holder whose since_ms is older than max_hold_ms, but last_activity_ms is fresh
        let now = now_ms();
        let active_long = QueueState {
            studio_id: "s1".into(),
            holder: Some(Holder {
                owner_id: "active-agent".into(),
                pid,
                kind: HoldKind::ManualPlay,
                since_ms: now.saturating_sub(2_000),
                last_activity_ms: now,
                last_probe_ms: None,
                play_active: true,
                needs_recovery: false,
                last_recovery_ms: None,
            }),
            waiters: Vec::new(),
            active_edits: Vec::new(),
            active_ops: Vec::new(),
            recent_edits: Vec::new(),
            next_seq: 1,
        };
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("s1.json"),
            serde_json::to_vec_pretty(&active_long).unwrap(),
        )
        .unwrap();
        let inspected = q.inspect("s1").unwrap();
        let h = inspected.holder.expect("live active holder must stay held");
        assert!(
            !h.needs_recovery,
            "active long-running session must not lose lock"
        );

        // 2. Dead PID holder must stay in state with needs_recovery = true (never silently dropped)
        let dead_state = QueueState {
            studio_id: "s2".into(),
            holder: Some(Holder {
                owner_id: "crashed-agent".into(),
                pid: 999_999_999,
                kind: HoldKind::Playtest,
                since_ms: now,
                last_activity_ms: now,
                last_probe_ms: None,
                play_active: true,
                needs_recovery: false,
                last_recovery_ms: None,
            }),
            waiters: Vec::new(),
            active_edits: Vec::new(),
            active_ops: Vec::new(),
            recent_edits: Vec::new(),
            next_seq: 1,
        };
        fs::write(
            dir.join("s2.json"),
            serde_json::to_vec_pretty(&dead_state).unwrap(),
        )
        .unwrap();
        let inspected_dead = q.inspect("s2").unwrap();
        let h_dead = inspected_dead
            .holder
            .expect("dead holder must wait for verified recovery");
        assert!(h_dead.needs_recovery);

        let outcome = q
            .try_acquire_play("s2", "B", pid, HoldKind::Playtest, "playtest", false)
            .unwrap();
        assert!(matches!(
            outcome,
            AcquireOutcome::Busy {
                holder_needs_recovery: true,
                ..
            }
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_edit_heartbeat_prevents_premature_expiration() {
        let (_q, dir) = temp_queue("edit-heartbeat");
        let mut cfg = QueueConfig::with_state_dir(dir.clone());
        cfg.max_hold_ms = 180;
        let q = StudioQueue::new(cfg);
        let pid = std::process::id();

        let (_, edit_id) = q
            .try_begin_edit("s1", "A", pid, "generate_mesh", "generate_mesh")
            .unwrap();
        let edit_id = edit_id.unwrap();

        for _ in 0..4 {
            thread::sleep(Duration::from_millis(65));
            q.heartbeat_active_work("s1", "A", std::slice::from_ref(&edit_id), &[], false)
                .unwrap();
        }
        assert_eq!(
            q.inspect("s1").unwrap().active_edits.len(),
            1,
            "heartbeated edit must remain active past stale window"
        );

        thread::sleep(Duration::from_millis(240));
        assert!(
            q.inspect("s1").unwrap().active_edits.is_empty(),
            "unheartbeated stale edit must eventually be pruned"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
