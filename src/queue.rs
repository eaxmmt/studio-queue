//! The line in front of each Studio, first come, first served, and who may do what in it.
//!
//! The rules are functions of a [`QueueState`] and the time. [`Queue`] runs them on the shared file.

use std::collections::BTreeSet;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::process::is_alive;
use crate::state::{
    self, ActiveEdit, ActiveOp, EditRecord, EditScope, HoldKind, Holder, Locked, QueueState, Waiter,
};
use crate::tools::normalize_edit_target;
use crate::wake;

const RECENT_EDIT_RETENTION_MS: u64 = 600_000;
const RECENT_EDIT_NOTICE_WINDOW_MS: u64 = 300_000;
const RECENT_EDIT_CAP: usize = 50;
const PLAY_STARTUP_GRACE_MS: u64 = 30_000;
const ACTIVE_EDIT_MIN_STALE_MS: u64 = 60_000;

pub(crate) fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

/// What whoever has to wait is told, and what they should do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Busy {
    pub(crate) holder: Option<Holder>,
    pub(crate) position: usize,
    pub(crate) queue_len: usize,
    pub(crate) duty: Option<Duty>,
}

/// Work for the first in line, which gets each one only now and then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Duty {
    /// See whether somebody stopped Play in Studio itself.
    Probe,
    /// The holder has been idle for too long: stop its Play.
    ForceStop,
    /// The holder is gone: stop its Play unless it has stopped.
    Recover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome<T> {
    Granted(T),
    WaitingForEdits {
        remaining_ms: u64,
        active_work: bool,
    },
    Busy(Busy),
}

/// Two edits may run at once if they are of different scripts.
fn edits_conflict(a: (EditScope, &str), b: (EditScope, &str)) -> bool {
    if a.0 == EditScope::Exclusive || b.0 == EditScope::Exclusive {
        return true;
    }
    let (a, b) = (normalize_edit_target(a.1), normalize_edit_target(b.1));
    a.is_empty() || b.is_empty() || a == b
}

/// `true` when `last` is unset or at least `interval` ago.
fn is_due(last: Option<u64>, now: u64, interval: u64) -> bool {
    last.is_none_or(|last| now.saturating_sub(last) >= interval)
}

/// Drops what is too old or belongs to a process that ended.
fn prune(state: &mut QueueState, now: u64, config: &Config) {
    let age = |then: u64| now.saturating_sub(then);
    if let Some(holder) = &mut state.holder
        && (age(holder.last_activity_ms) > config.max_hold_ms || !is_alive(holder.pid))
    {
        holder.needs_recovery = true;
    }
    state.waiters.retain(|waiter| {
        let fresh = match waiter.timed_out_at_ms {
            Some(then) => age(then) <= config.retry_grace_ms,
            None => age(waiter.heartbeat_ms) <= config.waiter_stale_ms,
        };
        fresh && is_alive(waiter.pid)
    });
    state.waiters.sort_by_key(|waiter| waiter.seq);
    let stale_ms = config
        .max_edit_wait_ms
        .max(ACTIVE_EDIT_MIN_STALE_MS)
        .min(config.max_hold_ms);
    let is_running = |pid, started: u64, heartbeat: u64| {
        age(started.max(heartbeat)) <= stale_ms && is_alive(pid)
    };
    state
        .active_edits
        .retain(|edit| is_running(edit.pid, edit.started_ms, edit.heartbeat_ms));
    state
        .active_ops
        .retain(|op| is_running(op.pid, op.started_ms, op.heartbeat_ms));
    let recent = &mut state.recent_edits;
    recent.retain(|edit| age(edit.finished_ms) <= RECENT_EDIT_RETENTION_MS);
    recent.drain(..recent.len().saturating_sub(RECENT_EDIT_CAP));
}

/// Whether somebody who waits may now get their turn.
fn frees_a_place(before: &QueueState, after: &QueueState) -> bool {
    (before.holder.is_some() && after.holder.is_none())
        || after.active_edits.len() < before.active_edits.len()
        || after.active_ops.len() < before.active_ops.len()
        || after.waiters.len() < before.waiters.len()
}

/// The queues as one proxy sees them: every change is on behalf of `owner` and `pid`.
#[derive(Debug)]
pub(crate) struct Queue {
    pub(crate) config: Config,
    me: Me,
    next_id: u64,
}

#[derive(Debug)]
struct Me {
    owner: String,
    pid: u32,
    wake_port: Option<u16>,
}

impl Me {
    fn is(&self, owner: &str, pid: u32) -> bool {
        pid == self.pid && owner == self.owner
    }

    fn is_waiter(&self, waiter: &Waiter) -> bool {
        self.is(&waiter.owner_id, waiter.pid)
    }

    /// The lease that this proxy may act on: its own, and not waiting for recovery.
    fn lease<'a>(&self, state: &'a mut QueueState) -> Option<&'a mut Holder> {
        let holder = state.holder.as_mut()?;
        (self.is(&holder.owner_id, holder.pid) && !holder.needs_recovery).then_some(holder)
    }

    /// Refreshes this proxy's lease; `false` if it no longer has one.
    fn touch(&self, state: &mut QueueState, now: u64) -> bool {
        let lease = self.lease(state);
        let has_one = lease.is_some();
        if let Some(lease) = lease {
            lease.last_activity_ms = now;
        }
        has_one
    }

    fn leave_line(&self, state: &mut QueueState) {
        state.waiters.retain(|waiter| !self.is_waiter(waiter));
    }

    /// Takes a place in line, or keeps the one it has. Returns its number.
    fn join_line(
        &self,
        state: &mut QueueState,
        now: u64,
        tool: &str,
        edit: Option<(EditScope, &str)>,
    ) -> u64 {
        let waiters = &mut state.waiters;
        let mine = waiters.iter().position(|waiter| self.is_waiter(waiter));
        // A new proxy of the same agent can take over a place that is kept for a retry, but not that
        // of a live wait.
        let slot = mine.or_else(|| {
            waiters
                .iter()
                .position(|waiter| waiter.owner_id == self.owner && !waiter.is_waiting())
        });
        let mut waiter = Waiter {
            owner_id: self.owner.clone(),
            pid: self.pid,
            seq: state.next_seq.max(1),
            enqueued_ms: now,
            heartbeat_ms: now,
            timed_out_at_ms: None,
            tool: tool.to_owned(),
            edit_scope: edit.map(|(scope, _)| scope),
            edit_target: edit.map(|(_, target)| target.to_owned()),
            wake_port: self.wake_port,
        };
        if let Some(old) = slot.and_then(|slot| waiters.get_mut(slot)) {
            waiter.seq = old.seq;
            waiter.enqueued_ms = old.enqueued_ms;
            let seq = waiter.seq;
            *old = waiter;
            return seq;
        }
        let seq = waiter.seq;
        state.next_seq = seq + 1;
        waiters.push(waiter);
        seq
    }

    fn other_recent_edits(&self, state: &QueueState, now: u64) -> Vec<EditRecord> {
        let recent = |edit: &&EditRecord| {
            edit.owner_id != self.owner
                && now.saturating_sub(edit.finished_ms) <= RECENT_EDIT_NOTICE_WINDOW_MS
        };
        state.recent_edits.iter().filter(recent).cloned().collect()
    }

    /// Ends this proxy's lease. Unless Play has `stopped`, it stays for the next agent to recover.
    fn settle(&self, state: &mut QueueState, stopped: bool) {
        let Some(holder) = &mut state.holder else {
            return;
        };
        if !self.is(&holder.owner_id, holder.pid) {
            return;
        }
        if stopped && !holder.needs_recovery {
            state.holder = None;
        } else {
            holder.needs_recovery = true;
            holder.last_recovery_ms = None;
        }
    }

    fn acquire_play(
        &self,
        state: &mut QueueState,
        now: u64,
        config: &Config,
        kind: HoldKind,
        tool: &str,
        wait_for_settle: bool,
    ) -> Outcome<Vec<EditRecord>> {
        if let Some(lease) = self.lease(state)
            && lease.kind != HoldKind::Playtest
        {
            lease.last_activity_ms = now;
            lease.kind = kind;
            self.leave_line(state);
            return Outcome::Granted(self.other_recent_edits(state, now));
        }
        let seq = self.join_line(state, now, tool, None);
        if state.holder.is_some() || !is_first(state, seq) {
            return Outcome::Busy(busy(state, seq, now, config));
        }
        let others_edit =
            (state.active_edits.iter()).any(|edit| !self.is(&edit.owner_id, edit.pid));
        let others_run = (state.active_ops.iter()).any(|op| !self.is(&op.owner_id, op.pid));
        if others_edit || others_run {
            return Outcome::WaitingForEdits {
                remaining_ms: config.edit_settle_ms.clamp(50, 100),
                active_work: true,
            };
        }
        let others = (state.recent_edits.iter()).filter(|edit| edit.owner_id != self.owner);
        if wait_for_settle && let Some(newest) = others.map(|edit| edit.finished_ms).max() {
            let elapsed = now.saturating_sub(newest);
            if elapsed < config.edit_settle_ms {
                return Outcome::WaitingForEdits {
                    remaining_ms: config.edit_settle_ms - elapsed,
                    active_work: false,
                };
            }
        }
        self.leave_line(state);
        state.holder = Some(Holder {
            owner_id: self.owner.clone(),
            pid: self.pid,
            kind,
            since_ms: now,
            last_activity_ms: now,
            last_probe_ms: None,
            play_active: false,
            needs_recovery: false,
            last_recovery_ms: None,
        });
        Outcome::Granted(self.other_recent_edits(state, now))
    }

    fn begin_op(
        &self,
        state: &mut QueueState,
        now: u64,
        config: &Config,
        id: String,
        tool: &str,
    ) -> Outcome<String> {
        if !self.touch(state, now) {
            let seq = self.join_line(state, now, tool, None);
            if state.holder.is_some() || !is_first(state, seq) {
                return Outcome::Busy(busy(state, seq, now, config));
            }
        }
        self.leave_line(state);
        state.active_ops.push(ActiveOp {
            id: id.clone(),
            owner_id: self.owner.clone(),
            pid: self.pid,
            tool: tool.to_owned(),
            started_ms: now,
            heartbeat_ms: now,
        });
        Outcome::Granted(id)
    }

    fn begin_edit(
        &self,
        state: &mut QueueState,
        now: u64,
        config: &Config,
        id: String,
        tool: &str,
        edit: (EditScope, &str),
    ) -> Outcome<String> {
        let held_by_other = state.holder.is_some() && !self.touch(state, now);
        let mut active = state.active_edits.iter();
        let conflict = active.any(|other| edits_conflict((other.scope, &other.target), edit));
        let mine = (state.waiters.iter()).find(|waiter| self.is_waiter(waiter));
        let my_seq = mine.map(|waiter| waiter.seq);
        let behind = state.waiters.iter().any(|waiter| {
            !self.is_waiter(waiter)
                && waiter.is_waiting()
                && my_seq.is_none_or(|seq| waiter.seq < seq)
                && match waiter.edit_scope {
                    Some(scope) => {
                        let target = waiter.edit_target.as_deref().unwrap_or_default();
                        edits_conflict((scope, target), edit)
                    }
                    // An edit that is already in line behind a Play stays there. A new one may pass.
                    None => my_seq.is_some(),
                }
        });
        if held_by_other || conflict || behind {
            let seq = self.join_line(state, now, tool, Some(edit));
            return Outcome::Busy(busy(state, seq, now, config));
        }
        self.leave_line(state);
        state.active_edits.push(ActiveEdit {
            id: id.clone(),
            owner_id: self.owner.clone(),
            pid: self.pid,
            tool: tool.to_owned(),
            target: edit.1.to_owned(),
            scope: edit.0,
            started_ms: now,
            heartbeat_ms: now,
        });
        Outcome::Granted(id)
    }

    fn stop_play(
        &self,
        state: &mut QueueState,
        now: u64,
        config: &Config,
        tool: &str,
    ) -> Outcome<()> {
        if state.holder.is_none() || self.lease(state).is_some() {
            self.leave_line(state);
            return Outcome::Granted(());
        }
        let seq = self.join_line(state, now, tool, None);
        Outcome::Busy(busy(state, seq, now, config))
    }

    fn heartbeat(&self, state: &mut QueueState, now: u64) {
        for edit in &mut state.active_edits {
            if self.is(&edit.owner_id, edit.pid) {
                edit.heartbeat_ms = now;
            }
        }
        for op in &mut state.active_ops {
            if self.is(&op.owner_id, op.pid) {
                op.heartbeat_ms = now;
            }
        }
        self.touch(state, now);
    }

    fn is_idle(&self, state: &mut QueueState, now: u64, config: &Config) -> bool {
        let mut waiters = state.waiters.iter();
        let wanted = waiters.any(|waiter| waiter.is_waiting() && !self.is_waiter(waiter));
        wanted
            && self.lease(state).is_some_and(|lease| {
                lease.kind == HoldKind::ManualPlay
                    && now.saturating_sub(lease.last_activity_ms) >= config.idle_hold_ms
            })
    }

    fn leave(&self, state: &mut QueueState, stopped: bool) {
        self.settle(state, stopped);
        self.leave_line(state);
        state
            .active_edits
            .retain(|edit| !self.is(&edit.owner_id, edit.pid));
        state.active_ops.retain(|op| !self.is(&op.owner_id, op.pid));
    }
}

fn is_first(state: &QueueState, seq: u64) -> bool {
    !(state.waiters.iter()).any(|waiter| waiter.is_waiting() && waiter.seq < seq)
}

/// Describes the queue to a caller that must wait, and hands it any duty that is due.
fn busy(state: &mut QueueState, seq: u64, now: u64, config: &Config) -> Busy {
    let waiting = || state.waiters.iter().filter(|waiter| waiter.is_waiting());
    let position = 1 + waiting().filter(|waiter| waiter.seq < seq).count();
    let queue_len = waiting().count().max(1);
    let duty =
        (state.holder.as_mut()).and_then(|holder| duty_for(holder, position == 1, now, config));
    Busy {
        holder: state.holder.clone(),
        position,
        queue_len,
        duty,
    }
}

fn duty_for(holder: &mut Holder, first: bool, now: u64, config: &Config) -> Option<Duty> {
    let interval = config.probe_interval_ms;
    let may_stop = first && is_due(holder.last_recovery_ms, now, interval.clamp(100, 2_000));
    if holder.needs_recovery {
        if !may_stop {
            return None;
        }
        holder.last_recovery_ms = Some(now);
        return Some(Duty::Recover);
    }
    if holder.kind != HoldKind::ManualPlay {
        return None;
    }
    let idle_ms = now.saturating_sub(holder.last_activity_ms);
    // Its own proxy goes first, and this is for when that doesn't.
    let limit = config.idle_hold_ms + config.idle_hold_ms.min(10_000);
    if may_stop && idle_ms >= limit {
        holder.last_recovery_ms = Some(now);
        return Some(Duty::ForceStop);
    }
    let started =
        holder.play_active || now.saturating_sub(holder.since_ms) >= PLAY_STARTUP_GRACE_MS;
    if started && idle_ms >= interval && is_due(holder.last_probe_ms, now, interval) {
        holder.last_probe_ms = Some(now);
        return Some(Duty::Probe);
    }
    None
}

impl Queue {
    pub(crate) fn new(config: Config, owner: String, wake_port: Option<u16>) -> Self {
        let pid = std::process::id();
        Self {
            config,
            me: Me {
                owner,
                pid,
                wake_port,
            },
            next_id: 0,
        }
    }

    /// A queue for looking at others' state. It never holds or waits for anything itself.
    pub(crate) fn outside() -> Self {
        Self::new(Config::from_env(), String::new(), None)
    }

    /// Runs `change` on the state of `studio` without what is outdated in it, and keeps the result.
    fn update<R>(
        &self,
        studio: &str,
        change: impl FnOnce(&Me, &mut QueueState, u64) -> R,
    ) -> io::Result<R> {
        let files = Locked::open(&self.config.dir, studio)?;
        let before = files.load()?;
        let mut state = before.clone().unwrap_or_else(|| QueueState::empty(studio));
        let now = now_ms();
        prune(&mut state, now, &self.config);
        let result = change(&self.me, &mut state, now);
        if before.as_ref() != Some(&state) {
            files.save(&state)?;
        }
        // Whoever wakes up needs the lock.
        drop(files);
        if before.is_some_and(|before| frees_a_place(&before, &state)) {
            let waiting = state.waiters.iter().filter(|waiter| waiter.is_waiting());
            wake::ring(
                &waiting
                    .filter_map(|waiter| waiter.wake_port)
                    .collect::<Vec<_>>(),
            );
        }
        Ok(result)
    }

    fn new_id(&mut self, kind: &str) -> String {
        self.next_id += 1;
        format!("{}-{}-{kind}{}", self.me.owner, self.me.pid, self.next_id)
    }

    /// Asks for Play. Granted, it comes with the recent edits of others.
    pub(crate) fn acquire_play(
        &self,
        studio: &str,
        kind: HoldKind,
        tool: &str,
        wait_for_settle: bool,
    ) -> io::Result<Outcome<Vec<EditRecord>>> {
        self.update(studio, |me, state, now| {
            me.acquire_play(state, now, &self.config, kind, tool, wait_for_settle)
        })
    }

    /// Admits a call that must not overlap another agent's Play, and keeps Play from starting until
    /// [`Queue::end_op`] with the id that this grants.
    pub(crate) fn begin_op(&mut self, studio: &str, tool: &str) -> io::Result<Outcome<String>> {
        let id = self.new_id("op-");
        self.update(studio, |me, state, now| {
            me.begin_op(state, now, &self.config, id, tool)
        })
    }

    pub(crate) fn end_op(&self, studio: &str, id: &str) -> io::Result<()> {
        self.update(studio, |_, state, _| {
            state.active_ops.retain(|op| op.id != id);
        })
    }

    pub(crate) fn begin_edit(
        &mut self,
        studio: &str,
        tool: &str,
        scope: EditScope,
        target: &str,
    ) -> io::Result<Outcome<String>> {
        let id = self.new_id("");
        self.update(studio, |me, state, now| {
            me.begin_edit(state, now, &self.config, id, tool, (scope, target))
        })
    }

    /// Ends an edit. One that is `recorded` makes the next Play of others wait until it settled.
    pub(crate) fn end_edit(&self, studio: &str, id: &str, recorded: bool) -> io::Result<()> {
        self.update(studio, |_, state, now| {
            let ended = state.active_edits.extract_if(.., |edit| edit.id == id);
            let records = ended.map(|edit| EditRecord {
                owner_id: edit.owner_id,
                tool: edit.tool,
                target: edit.target,
                finished_ms: now,
            });
            if recorded {
                state.recent_edits.extend(records);
            } else {
                records.for_each(drop);
            }
        })
    }

    /// Stopping Play is allowed at once unless another agent has it.
    pub(crate) fn stop_play(&self, studio: &str, tool: &str) -> io::Result<Outcome<()>> {
        self.update(studio, |me, state, now| {
            me.stop_play(state, now, &self.config, tool)
        })
    }

    /// Refreshes this proxy's lease; `false` if it no longer has one.
    pub(crate) fn touch_holder(&self, studio: &str) -> io::Result<bool> {
        self.update(studio, Me::touch)
    }

    /// Studio confirmed that Play started; `false` if this proxy lost its lease meanwhile.
    pub(crate) fn mark_play_active(&self, studio: &str) -> io::Result<bool> {
        self.update(studio, |me, state, now| {
            let lease = me.lease(state);
            let has_one = lease.is_some();
            if let Some(lease) = lease {
                lease.last_activity_ms = now;
                lease.play_active = true;
            }
            has_one
        })
    }

    /// Ends this proxy's lease: freed when Studio is known to be in Edit mode, and otherwise kept
    /// for the next agent to recover.
    pub(crate) fn end_hold(&self, studio: &str, stopped: bool) -> io::Result<()> {
        self.update(studio, |me, state, _| me.settle(state, stopped))
    }

    /// Frees a lease after its Play was seen to be stopped, unless another one has replaced it.
    pub(crate) fn clear_if_matches(&self, studio: &str, lease: &Lease) -> io::Result<()> {
        self.update(studio, |_, state, _| {
            state.holder.take_if(|holder| Lease::of(holder) == *lease);
        })
    }

    pub(crate) fn mark_timed_out(&self, studio: &str) -> io::Result<()> {
        self.update(studio, |me, state, now| {
            for waiter in &mut state.waiters {
                if me.is_waiter(waiter) {
                    waiter.timed_out_at_ms = Some(now);
                }
            }
        })
    }

    pub(crate) fn leave_line(&self, studio: &str) -> io::Result<()> {
        self.update(studio, |me, state, _| me.leave_line(state))
    }

    /// Keeps this proxy's running calls and its lease from going stale.
    pub(crate) fn heartbeat(&self, studio: &str) -> io::Result<()> {
        self.update(studio, Me::heartbeat)
    }

    /// Whether this proxy sits idle in a manual Play while another agent waits.
    pub(crate) fn should_evict_idle(&self, studio: &str) -> io::Result<bool> {
        self.update(studio, |me, state, now| {
            me.is_idle(state, now, &self.config)
        })
    }

    /// Removes everything that this proxy left in any queue. Studios in `unstopped` keep their
    /// holder, for the next agent to recover.
    pub(crate) fn clean_up_on_exit(&self, unstopped: &BTreeSet<String>) -> io::Result<()> {
        for (_, state) in state::all(&self.config.dir)? {
            let Some(QueueState { studio_id, .. }) = state else {
                continue;
            };
            let stopped = !unstopped.contains(&studio_id);
            self.update(&studio_id, |me, state, _| me.leave(state, stopped))?;
        }
        Ok(())
    }

    /// The state of `studio`, which is empty for one that never queued.
    pub(crate) fn inspect(&self, studio: &str) -> io::Result<QueueState> {
        if !state::exists(&self.config.dir, studio)? {
            return Ok(QueueState::empty(studio));
        }
        self.update(studio, |_, state, _| state.clone())
    }

    /// Every Studio with a state file, by id. One that cannot be read right now is left out.
    pub(crate) fn list_studios(&self) -> io::Result<Vec<QueueState>> {
        let mut ids = BTreeSet::new();
        for (path, state) in state::all(&self.config.dir)? {
            // A damaged file still names its Studio.
            let named = || path.file_stem().map(|name| name.to_string_lossy().into());
            ids.extend(state.map(|state| state.studio_id).or_else(named));
        }
        Ok(ids.iter().filter_map(|id| self.inspect(id).ok()).collect())
    }

    /// Frees `studio` whoever holds it, returning the holder it had. Does not stop Play in Studio.
    pub(crate) fn force_clear_holder(&self, studio: &str) -> io::Result<Option<Holder>> {
        if !state::exists(&self.config.dir, studio)? {
            return Ok(None);
        }
        self.update(studio, |_, state, _| state.holder.take())
    }
}

/// Which lease a proxy saw, to tell it from one that comes later.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lease {
    owner: String,
    since_ms: u64,
}

impl Lease {
    pub(crate) fn of(holder: &Holder) -> Self {
        Self {
            owner: holder.owner_id.clone(),
            since_ms: holder.since_ms,
        }
    }
}

/// Names the last five things that others edited.
pub(crate) fn recent_edits_notice(edits: &[EditRecord]) -> Option<String> {
    let mut named = Vec::new();
    for edit in edits.iter().rev() {
        let name = format!("{} ({})", edit.target, edit.tool);
        if !named.contains(&name) {
            named.push(name);
        }
        if named.len() == 5 {
            break;
        }
    }
    if named.is_empty() {
        return None;
    }
    named.reverse();
    let named = named.join(", ");
    Some(format!(
        "[studio-queue] Recent edits by other agents: {named}"
    ))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn me(owner: &str) -> Me {
        Me {
            owner: owner.to_owned(),
            pid: std::process::id(),
            wake_port: None,
        }
    }

    fn play(
        who: &Me,
        state: &mut QueueState,
        now: u64,
        config: &Config,
    ) -> Outcome<Vec<EditRecord>> {
        who.acquire_play(
            state,
            now,
            config,
            HoldKind::ManualPlay,
            "start_stop_play",
            true,
        )
    }

    fn position<T: std::fmt::Debug>(outcome: Outcome<T>) -> usize {
        match outcome {
            Outcome::Busy(busy) => busy.position,
            other => panic!("not in line: {other:?}"),
        }
    }

    #[test]
    fn a_place_in_line_is_kept_for_a_retry() {
        let config = Config::new("unused".into());
        let (a, b, c) = (me("a"), me("b"), me("c"));
        let mut state = QueueState::empty("s1");
        assert!(matches!(
            play(&a, &mut state, 1, &config),
            Outcome::Granted(_)
        ));
        assert_eq!(position(play(&b, &mut state, 2, &config)), 1);
        state.waiters[0].timed_out_at_ms = Some(3);
        // C is next until B asks again.
        assert_eq!(position(play(&c, &mut state, 4, &config)), 1);
        let new_b = Me { pid: 1, ..me("b") };
        assert_eq!(position(play(&new_b, &mut state, 5, &config)), 1);
        assert_eq!(position(play(&c, &mut state, 6, &config)), 2);
    }

    #[test]
    fn a_playtest_does_not_share_play_with_its_own_agent() {
        let config = Config::new("unused".into());
        let a = me("a");
        let mut state = QueueState::empty("s1");
        assert!(matches!(
            play(&a, &mut state, 1, &config),
            Outcome::Granted(_)
        ));
        // A manual Play can become a playtest, but nothing gets in beside that.
        let playtest = a.acquire_play(&mut state, 2, &config, HoldKind::Playtest, "playtest", true);
        assert!(matches!(playtest, Outcome::Granted(_)));
        assert_eq!(position(play(&a, &mut state, 3, &config)), 1);
    }

    #[test]
    fn a_new_edit_may_pass_play_but_not_a_conflicting_edit() {
        let config = Config::new("unused".into());
        let (a, b, c) = (me("a"), me("b"), me("c"));
        let mut state = QueueState::empty("s1");
        let edit = |who: &Me, state: &mut QueueState, script| {
            let id = format!("{}-{script}", who.owner);
            who.begin_edit(
                state,
                1,
                &config,
                id,
                "multi_edit",
                (EditScope::Script, script),
            )
        };
        assert!(matches!(edit(&a, &mut state, "Main"), Outcome::Granted(_)));
        let waits = play(&b, &mut state, 1, &config);
        let active_work =
            matches!(waits, Outcome::WaitingForEdits { active_work, .. } if active_work);
        assert!(active_work);
        assert!(matches!(edit(&c, &mut state, "Shop"), Outcome::Granted(_)));
        assert_eq!(position(edit(&c, &mut state, "game/Main")), 2);
    }

    #[test]
    fn a_manual_play_is_probed_only_once_it_has_started() {
        let mut config = Config::new("unused".into());
        config.probe_interval_ms = 0;
        let (a, b) = (me("a"), me("b"));
        let mut state = QueueState::empty("s1");
        assert!(matches!(
            play(&a, &mut state, 1_000, &config),
            Outcome::Granted(_)
        ));
        let duty = |state: &mut QueueState| match play(&b, state, 1_000, &config) {
            Outcome::Busy(busy) => busy.duty,
            other => panic!("not in line: {other:?}"),
        };
        assert_eq!(duty(&mut state), None);
        a.lease(&mut state).unwrap().play_active = true;
        assert_eq!(duty(&mut state), Some(Duty::Probe));
    }

    #[test]
    fn a_dead_or_idle_holder_is_kept_for_recovery_and_a_busy_one_keeps_its_lease() {
        let mut config = Config::new("unused".into());
        config.max_hold_ms = 500;
        let own = std::process::id();
        for (pid, last_activity_ms, lost) in [
            (own, 10_000, false),
            (own, 9_000, true),
            (999_999_999, 10_000, true),
        ] {
            let mut state = QueueState::empty("s1");
            play(&me("a"), &mut state, last_activity_ms, &config);
            state.holder.as_mut().unwrap().pid = pid;
            prune(&mut state, 10_000, &config);
            assert_eq!(state.holder.unwrap().needs_recovery, lost);
        }
    }

    #[test]
    fn a_studio_is_listed_inspected_and_cleared_by_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::new(Config::new(dir.path().into()), "me".to_owned(), None);
        assert_eq!(queue.list_studios().unwrap(), []);
        assert!(queue.inspect("a/b").unwrap().holder.is_none());
        assert_eq!(queue.list_studios().unwrap(), []);
        let kind = HoldKind::ManualPlay;
        queue
            .acquire_play("a/b", kind, "start_stop_play", false)
            .unwrap();
        fs::write(dir.path().join("damaged.json"), "{").unwrap();
        let all = queue.list_studios().unwrap();
        let ids: Vec<&str> = all.iter().map(|state| &*state.studio_id).collect();
        assert_eq!(ids, ["a/b", "damaged"]);
        assert!(queue.force_clear_holder("a/b").unwrap().is_some());
        assert!(queue.force_clear_holder("a/b").unwrap().is_none());
    }

    #[test]
    fn a_notice_names_the_last_five_edits_once_each() {
        assert_eq!(recent_edits_notice(&[]), None);
        let edits = ["a", "b", "c", "c", "d", "e", "f"].map(|target| EditRecord {
            owner_id: "x".to_owned(),
            tool: "t".to_owned(),
            target: target.to_owned(),
            finished_ms: 0,
        });
        let notice = recent_edits_notice(&edits).unwrap();
        assert!(notice.ends_with(": b (t), c (t), d (t), e (t), f (t)"));
    }
}
