//! Disposable, generation-certified session window snapshots.
use super::window::{WindowReadStats, WindowStats};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Generation {
    len: u64,
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl Generation {
    #[cfg(unix)]
    pub(super) fn of(meta: &Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
            mtime_ns: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_ns: meta.ctime_nsec(),
        }
    }
    #[cfg(not(unix))]
    pub(super) fn of(meta: &Metadata) -> Self {
        Self {
            len: meta.len(),
            dev: 0,
            ino: 0,
            mtime: 0,
            mtime_ns: 0,
            ctime: 0,
            ctime_ns: 0,
        }
    }
    pub(super) fn valid(&self, file: &File, path: &Path) -> io::Result<bool> {
        Ok(cfg!(unix)
            && *self == Self::of(&file.metadata()?)
            && *self == Self::of(&std::fs::metadata(path)?))
    }
}
/// The snapshot format version: a sidecar serves only at exactly this
/// version (any other version is rebuilt by the full walk). A served
/// snapshot's older-path `WindowStats` already folds the child usage
/// attributions — each targeted assistant row counts its cumulative
/// aggregate — so the window's prefix totals match a full read. The
/// sidecar is plain serde JSON without `deny_unknown_fields`: keys this
/// format does not read are ignored on load.
pub(super) const SNAPSHOT_VERSION: u32 = 9;

#[derive(Clone, Serialize, Deserialize)]
// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
pub(super) struct Snapshot {
    pub version: u32,
    pub generation: Generation,
    pub header: String,
    pub start: u64,
    pub leaf: String,
    pub thinking: String,
    pub thinking_present: bool,
    pub tier: Option<uh_types::ai::ServiceTier>,
    pub tier_present: bool,
    pub model: Option<(String, String)>,
    pub metadata: Vec<String>,
    pub message_count: usize,
    pub compaction_count: usize,
    pub stats: WindowStats,
    pub first_user: Option<serde_json::Value>,
    pub goal: Option<crate::goals::GoalState>,
    /// The latest `thread_todo_state` row on the older path (hydrated like
    /// `goal`, so a compacted session resumes with its plan intact).
    /// Absent in a v7 sidecar; the version bump forces a re-walk rather than
    /// serving a snapshot built before this field existed.
    #[serde(default)]
    pub todo: Option<crate::todos::TodoState>,
    /// The latest `thread_ledger_state` row on the older path (hydrated like
    /// `todo`, so a compacted session resumes with its decisions intact).
    #[serde(default)]
    pub ledger: Option<crate::ledger::LedgerState>,
    /// Whether the active branch already carries an
    /// [`crate::session::ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE`] row: the
    /// subscription warning's once-per-session-lifecycle gate, hydrated
    /// from the walk like `goal`. Older sidecars deserialize this as
    /// `false` (the conservative default: the warning shows again rather
    /// than being suppressed by a cache that predates the flag).
    #[serde(default)]
    pub anthropic_warning_shown: bool,
    pub non_bootstrap: bool,
}
fn cache_path(path: &Path) -> PathBuf {
    path.with_extension("window-cache.json")
}

/// Constant bound on the in-process certified-snapshot cache. A long-lived
/// process that walks many distinct sessions would otherwise accumulate one
/// live `Snapshot` per path forever; the LRU evicts the least-recently-used
/// entry past this capacity bound, keeping memory O(cap) instead of
/// O(snapshots).
const LIVE_SNAPSHOT_CAP: usize = 128;

struct LiveSnapshots {
    map: HashMap<PathBuf, Snapshot>,
    /// Recency order, front = most-recently-used. A path appears at most once.
    lru: std::collections::VecDeque<PathBuf>,
}

impl LiveSnapshots {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            lru: std::collections::VecDeque::new(),
        }
    }
    /// Mark `path` as most-recently-used, if present.
    fn touch(&mut self, path: &Path) {
        if let Some(pos) = self.lru.iter().position(|p| p == path) {
            self.lru.remove(pos);
            self.lru.push_front(path.to_owned());
        }
    }
    /// Insert or replace a snapshot, marking it most-recently-used and
    /// evicting the least-recently-used entry past the capacity bound.
    fn insert(&mut self, path: PathBuf, snapshot: Snapshot) {
        if self.map.insert(path.clone(), snapshot).is_none() {
            self.lru.push_front(path);
        } else {
            self.touch(&path);
        }
        while self.map.len() > LIVE_SNAPSHOT_CAP {
            if let Some(old) = self.lru.pop_back() {
                self.map.remove(&old);
            } else {
                break;
            }
        }
    }
    fn get(&self, path: &Path) -> Option<&Snapshot> {
        self.map.get(path)
    }
    /// Mutable access that also refreshes recency (an in-place update is a use).
    fn get_mut(&mut self, path: &Path) -> Option<&mut Snapshot> {
        self.touch(path);
        self.map.get_mut(path)
    }
    fn remove(&mut self, path: &Path) {
        if self.map.remove(path).is_some() {
            if let Some(pos) = self.lru.iter().position(|p| p == path) {
                self.lru.remove(pos);
            }
        }
    }
}

fn live_snapshots() -> &'static Mutex<LiveSnapshots> {
    static SNAPSHOTS: OnceLock<Mutex<LiveSnapshots>> = OnceLock::new();
    SNAPSHOTS.get_or_init(|| Mutex::new(LiveSnapshots::new()))
}

pub(super) fn load(path: &Path, file: &File, stats: &mut WindowReadStats) -> Option<Snapshot> {
    // Clone out of the guard before the staleness check: the `if let`
    // scrutinee guard would live through the block and self-deadlock on
    // the eviction re-lock.
    let live = live_snapshots().lock().ok()?.get(path).cloned();
    // A live hit reads no sidecar bytes, so `cache_bytes` stays untouched.
    if let Some(snapshot) = live {
        if snapshot.version == SNAPSHOT_VERSION && snapshot.generation.valid(file, path).ok()? {
            // Refresh recency so a repeatedly-read session is not evicted.
            live_snapshots().lock().ok()?.touch(path);
            return Some(snapshot);
        }
        live_snapshots().lock().ok()?.remove(path);
    }
    let data = std::fs::read(cache_path(path)).ok()?;
    stats.cache_bytes += data.len() as u64;
    let snapshot: Snapshot = serde_json::from_slice(&data).ok()?;
    if snapshot.version != SNAPSHOT_VERSION || !snapshot.generation.valid(file, path).ok()? {
        return None;
    }
    live_snapshots()
        .lock()
        .ok()?
        .insert(path.to_owned(), snapshot.clone());
    Some(snapshot)
}
/// Drop the in-process snapshot so a test exercises the on-disk sidecar.
#[cfg(test)]
pub(super) fn evict_live_snapshot(path: &Path) {
    if let Ok(mut snapshots) = live_snapshots().lock() {
        snapshots.remove(path);
    }
}

pub(super) fn save(path: &Path, snapshot: &Snapshot) -> io::Result<()> {
    let temp = path.with_extension(format!("window-cache-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        serde_json::to_writer(&mut file, snapshot)?;
        file.flush()?;
        std::fs::rename(&temp, cache_path(path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    } else if let Ok(mut snapshots) = live_snapshots().lock() {
        snapshots.insert(path.to_owned(), snapshot.clone());
    }
    result
}

/// Persist the live certified snapshot for `path` to the sidecar cache.
///
/// # Errors
///
/// Returns the sidecar write error when a live snapshot exists and saving
/// it fails; a path without a live snapshot succeeds without touching the
/// disk.
pub fn flush(path: &Path) -> io::Result<()> {
    let snapshot = live_snapshots()
        .lock()
        .ok()
        .and_then(|snapshots| snapshots.get(path).cloned());
    match snapshot {
        Some(snapshot) => save(path, &snapshot),
        None => Ok(()),
    }
}
/// Ownership required before extending a certified session snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendOwnership {
    /// Caller retains the canonical session's exclusive runtime lease through
    /// this entire call. Noncooperative external writes are unsupported.
    SessionLeaseHeld,
    /// No runtime lease: append without publishing an incremental snapshot.
    Unleased,
}
/// Session files whose rows are on disk (visible to every reader, so the
/// generation check stays valid) but not yet synced. `sync_pending` folds
/// all of a turn's rows into one `sync_data` at the turn boundary.
fn unsynced() -> &'static Mutex<std::collections::HashSet<PathBuf>> {
    static UNSYNCED: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    UNSYNCED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

#[cfg(test)]
fn sync_counts() -> &'static Mutex<std::collections::HashMap<PathBuf, u64>> {
    static COUNTS: OnceLock<Mutex<std::collections::HashMap<PathBuf, u64>>> = OnceLock::new();
    COUNTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
pub(crate) fn sync_call_count(path: &Path) -> u64 {
    sync_counts()
        .lock()
        .unwrap()
        .get(path)
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
fn note_sync(path: &Path) {
    *sync_counts()
        .lock()
        .unwrap()
        .entry(path.to_owned())
        .or_insert(0) += 1;
}

#[cfg(not(test))]
fn note_sync(_path: &Path) {}

/// Make every row appended to `path` durable with one `sync_data` call.
/// A path with no pending rows is a no-op, so turn boundaries can call this
/// unconditionally.
///
/// # Errors
///
/// Returns the open/sync error when the session file cannot be synced; the
/// pending marker is cleared only after a successful sync.
pub fn sync_pending(path: &Path) -> io::Result<()> {
    if !unsynced()
        .lock()
        .map_err(|_| io::Error::other("unsynced session lock poisoned"))?
        .contains(path)
    {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new().append(true).open(path)?;
    note_sync(path);
    file.sync_data()?;
    unsynced()
        .lock()
        .map_err(|_| io::Error::other("unsynced session lock poisoned"))?
        .remove(path);
    Ok(())
}

/// Append authoritative JSONL bytes. Only a caller holding the existing session
/// lease may incrementally certify the cache. Rows must have fresh writer IDs.
/// Cache failures never fail a successful durable append. The row is written
/// immediately (readers see it) but its fsync is folded into the turn boundary.
///
/// # Errors
///
/// Returns the underlying I/O error while performing the durable append
/// itself (open, write, flush); a failed incremental cache certification is
/// dropped, not surfaced.
pub fn append_cached(path: &Path, bytes: &[u8], ownership: AppendOwnership) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    // Durability is batched: the row is readable now, the single fsync for
    // this turn happens at its boundary (see `sync_pending`).
    if let Ok(mut pending) = unsynced().lock() {
        pending.insert(path.to_owned());
    }
    if ownership != AppendOwnership::SessionLeaseHeld || !bytes.ends_with(b"\n") {
        if let Ok(mut snapshots) = live_snapshots().lock() {
            snapshots.remove(path);
        }
        return Ok(());
    }
    let generation = Generation::of(&file.metadata()?);
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(());
    };
    let Ok(mut snapshots) = live_snapshots().lock() else {
        return Ok(());
    };
    let Some(snapshot) = snapshots.get_mut(path) else {
        return Ok(());
    };
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<uh_types::session::FileEntry>(line) else {
            snapshots.remove(path);
            return Ok(());
        };
        if entry.parent_id() != Some(snapshot.leaf.as_str())
            || matches!(
                entry,
                uh_types::session::FileEntry::Compaction { .. }
                    | uh_types::session::FileEntry::ChildUsageAttributed { .. }
            )
        {
            snapshots.remove(path);
            return Ok(());
        }
        let Some(id) = entry.id() else {
            snapshots.remove(path);
            return Ok(());
        };
        if id == snapshot.leaf {
            snapshots.remove(path);
            return Ok(());
        }
        id.clone_into(&mut snapshot.leaf);
        super::window::update_snapshot(snapshot, &entry);
    }
    snapshot.generation = generation;
    Ok(())
}

// JSON decimal parsing need not round-trip every IEEE value. The subtotal must
// retain its bits so continuing chronological additions matches the full reader.
pub(super) mod float_bits {
    use serde::{Deserialize, Deserializer, Serializer};
    // serde's `serialize_with` contract pins `&T` - the lint's by-value
    // form would not be callable as a serde attribute helper.
    #[allow(clippy::trivially_copy_pass_by_ref)]
    pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.to_bits())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        u64::deserialize(deserializer).map(f64::from_bits)
    }
}
