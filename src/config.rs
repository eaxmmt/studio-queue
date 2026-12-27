//! What the `STUDIO_QUEUE_*` variables say.

use std::env;
use std::path::PathBuf;
use std::time::Duration;

/// A week. More could not be added to the time of day everywhere.
const MOST_MS: u64 = 604_800_000;

#[derive(Debug, Clone)]
pub(crate) struct Config {
    pub(crate) dir: PathBuf,
    /// How long a call waits for its turn.
    pub(crate) wait_ms: u64,
    /// After this long without a sign of life, a holder is taken for gone.
    pub(crate) max_hold_ms: u64,
    /// After this long without a call, a manual Play makes way for others.
    pub(crate) idle_hold_ms: u64,
    /// How long Play waits after another agent's last edit.
    pub(crate) edit_settle_ms: u64,
    pub(crate) max_edit_wait_ms: u64,
    /// How long a call that timed out keeps its place in line.
    pub(crate) retry_grace_ms: u64,
    pub(crate) probe_interval_ms: u64,
    pub(crate) waiter_stale_ms: u64,
}

impl Config {
    /// The defaults, with the queues in `dir`.
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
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

    pub(crate) fn from_env() -> Self {
        let dir = text("STUDIO_QUEUE_DIR").map_or_else(
            || local_app_data().join("Roblox").join("studio-queue"),
            PathBuf::from,
        );
        let mut config = Self::new(dir);
        for (names, value) in [
            (
                &["STUDIO_LOCK_WAIT_MS", "STUDIO_QUEUE_WAIT_MS"][..],
                &mut config.wait_ms,
            ),
            (
                &["STUDIO_LOCK_MAX_HOLD_MS", "STUDIO_QUEUE_MAX_HOLD_MS"],
                &mut config.max_hold_ms,
            ),
            (&["STUDIO_QUEUE_IDLE_HOLD_MS"], &mut config.idle_hold_ms),
            (&["STUDIO_QUEUE_EDIT_SETTLE_MS"], &mut config.edit_settle_ms),
            (
                &["STUDIO_QUEUE_MAX_EDIT_WAIT_MS"],
                &mut config.max_edit_wait_ms,
            ),
            (&["STUDIO_QUEUE_RETRY_GRACE_MS"], &mut config.retry_grace_ms),
            (
                &["STUDIO_QUEUE_PROBE_INTERVAL_MS"],
                &mut config.probe_interval_ms,
            ),
            (
                &["STUDIO_QUEUE_WAITER_STALE_MS"],
                &mut config.waiter_stale_ms,
            ),
        ] {
            // The last name that is set wins.
            for name in names {
                if let Some(ms) = text(name).and_then(|text| text.parse::<u64>().ok()) {
                    *value = ms.min(MOST_MS);
                }
            }
        }
        config
    }

    pub(crate) fn wait(&self) -> Duration {
        Duration::from_millis(self.wait_ms)
    }

    pub(crate) fn max_edit_wait(&self) -> Duration {
        Duration::from_millis(self.max_edit_wait_ms)
    }
}

/// A variable that is set and not blank, trimmed.
pub(crate) fn text(name: &str) -> Option<String> {
    let text = env::var(name).ok()?.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

pub(crate) fn local_app_data() -> PathBuf {
    text("LOCALAPPDATA").map_or_else(env::temp_dir, PathBuf::from)
}
