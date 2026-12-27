//! What the proxies share about one Studio: a JSON file, only changed under its lock file.

use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HoldKind {
    ManualPlay,
    Playtest,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EditScope {
    /// One script.
    Script,
    /// Anything in the place.
    #[default]
    Exclusive,
}

/// Who has Play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Holder {
    pub(crate) owner_id: String,
    pub(crate) pid: u32,
    pub(crate) kind: HoldKind,
    pub(crate) since_ms: u64,
    pub(crate) last_activity_ms: u64,
    #[serde(default)]
    pub(crate) last_probe_ms: Option<u64>,
    #[serde(default = "yes")]
    pub(crate) play_active: bool,
    /// Its proxy is gone or could not stop Play, so somebody else has to.
    #[serde(default)]
    pub(crate) needs_recovery: bool,
    #[serde(default)]
    pub(crate) last_recovery_ms: Option<u64>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Waiter {
    pub(crate) owner_id: String,
    pub(crate) pid: u32,
    pub(crate) seq: u64,
    pub(crate) enqueued_ms: u64,
    pub(crate) heartbeat_ms: u64,
    /// It gave up its turn then, and only its place in line is kept.
    #[serde(default)]
    pub(crate) timed_out_at_ms: Option<u64>,
    pub(crate) tool: String,
    #[serde(default)]
    pub(crate) edit_scope: Option<EditScope>,
    #[serde(default)]
    pub(crate) edit_target: Option<String>,
    /// Where to tell its proxy that a place is free. See [`crate::wake`].
    #[serde(default)]
    pub(crate) wake_port: Option<u16>,
}

impl Waiter {
    pub(crate) fn is_waiting(&self) -> bool {
        self.timed_out_at_ms.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActiveEdit {
    pub(crate) id: String,
    pub(crate) owner_id: String,
    pub(crate) pid: u32,
    pub(crate) tool: String,
    pub(crate) target: String,
    #[serde(default)]
    pub(crate) scope: EditScope,
    pub(crate) started_ms: u64,
    #[serde(default)]
    pub(crate) heartbeat_ms: u64,
}

/// A call that Play must not start during.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ActiveOp {
    pub(crate) id: String,
    pub(crate) owner_id: String,
    pub(crate) pid: u32,
    pub(crate) tool: String,
    pub(crate) started_ms: u64,
    #[serde(default)]
    pub(crate) heartbeat_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EditRecord {
    pub(crate) owner_id: String,
    pub(crate) tool: String,
    pub(crate) target: String,
    pub(crate) finished_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct QueueState {
    pub(crate) studio_id: String,
    #[serde(default)]
    pub(crate) holder: Option<Holder>,
    #[serde(default)]
    pub(crate) waiters: Vec<Waiter>,
    #[serde(default)]
    pub(crate) active_edits: Vec<ActiveEdit>,
    #[serde(default)]
    pub(crate) active_ops: Vec<ActiveOp>,
    #[serde(default)]
    pub(crate) recent_edits: Vec<EditRecord>,
    #[serde(default = "first_seq")]
    pub(crate) next_seq: u64,
}

fn first_seq() -> u64 {
    1
}

impl QueueState {
    pub(crate) fn empty(studio: &str) -> Self {
        Self {
            studio_id: studio.to_owned(),
            holder: None,
            waiters: Vec::new(),
            active_edits: Vec::new(),
            active_ops: Vec::new(),
            recent_edits: Vec::new(),
            next_seq: first_seq(),
        }
    }
}

/// The files of one Studio, locked until this is dropped.
#[derive(Debug)]
pub(crate) struct Locked {
    path: PathBuf,
    _lock: File,
}

impl Locked {
    /// Waits for the lock.
    pub(crate) fn open(dir: &Path, studio: &str) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let name = file_name(studio);
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{name}.lock")))?;
        lock.lock()?;
        Ok(Self {
            path: dir.join(format!("{name}.json")),
            _lock: lock,
        })
    }

    /// `None` if there is no state yet, or only a damaged one.
    pub(crate) fn load(&self) -> io::Result<Option<QueueState>> {
        match fs::read(&self.path) {
            Ok(raw) => Ok(serde_json::from_slice(&raw).ok()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn save(&self, state: &QueueState) -> io::Result<()> {
        // The lock lets only one process write it at a time.
        let new = self.path.with_extension("json.tmp");
        fs::write(&new, serde_json::to_vec_pretty(state)?)?;
        let mut pauses = [5, 10, 15, 20].into_iter();
        loop {
            match fs::rename(&new, &self.path) {
                // A reader without the lock can briefly hold the old file open. This waits 50 ms at
                // the most, and nobody may see the state before it is written.
                Err(error) if error.kind() == ErrorKind::PermissionDenied => match pauses.next() {
                    Some(ms) => thread::sleep(Duration::from_millis(ms)),
                    None => return Err(error),
                },
                done => return done,
            }
        }
    }
}

pub(crate) fn exists(dir: &Path, studio: &str) -> io::Result<bool> {
    dir.join(format!("{}.json", file_name(studio))).try_exists()
}

/// Every state file, and what is in it unless it is damaged.
pub(crate) fn all(dir: &Path) -> io::Result<Vec<(PathBuf, Option<QueueState>)>> {
    let entries = match fs::read_dir(dir) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ending| ending == "json") {
            let state = fs::read(&path).ok();
            let state = state.and_then(|raw| serde_json::from_slice(&raw).ok());
            found.push((path, state));
        }
    }
    Ok(found)
}

/// A safe file name for a Studio, different for each id. It must stay the same forever, or proxies
/// of different versions would queue separately.
fn file_name(studio: &str) -> String {
    if studio.is_empty() {
        return "default".to_owned();
    }
    let is_safe = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut name = studio.replace(|c| !is_safe(c), "_");
    if name != studio || name.len() > 64 {
        name.truncate(48);
        name = format!("{name}_{:016x}", fnv1a64(studio));
    }
    if is_reserved(&name) {
        name.insert(0, '_');
    }
    name
}

/// Whether Windows keeps this name for a device.
fn is_reserved(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    match name.as_bytes() {
        b"con" | b"prn" | b"aux" | b"nul" => true,
        [b'c', b'o', b'm', digit] | [b'l', b'p', b't', digit] => matches!(digit, b'1'..=b'9'),
        _ => false,
    }
}

fn fnv1a64(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_ids_become_safe_and_distinct_file_names() {
        assert_eq!(file_name("s1"), "s1");
        assert_eq!(file_name("con"), "_con");
        assert_eq!(file_name("NUL"), "_NUL");
        assert_eq!(file_name("com5"), "_com5");
        assert_eq!(file_name("com0"), "com0");
        assert_ne!(file_name("a/b"), file_name("a:b"));
        // What every version so far calls it.
        assert_eq!(file_name("a/b"), "a_b_e620c3190468cf61");
        assert_eq!(file_name(&"x".repeat(65)).len(), 48 + 17);
    }

    #[test]
    fn a_state_of_the_blood_version_can_be_read() {
        let raw = r#"{"studio_id":"s1","holder":{"owner_id":"a","pid":1,"kind":"manual_play","since_ms":1,
            "last_activity_ms":2},"waiters":[{"owner_id":"b","pid":2,"seq":1,"enqueued_ms":1,"heartbeat_ms":1,"tool":"t"}]}"#;
        let state: QueueState = serde_json::from_str(raw).unwrap();
        let holder = state.holder.unwrap();
        assert!(holder.play_active && !holder.needs_recovery);
        assert_eq!(state.waiters[0].wake_port, None);
        assert_eq!(state.next_seq, 1);
    }
}
