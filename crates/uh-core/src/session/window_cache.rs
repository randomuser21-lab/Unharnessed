//! Disposable, generation-certified session window snapshots.
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use uh_types::session::FileEntry;

/// Whole-branch accounting older than the retained suffix.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct WindowStats {
    pub total_messages: u64,
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_results: u64,
    pub tool_calls: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(with = "float_bits")]
    pub cost: f64,
}

/// Actual source read ranges and sidecar bytes for this open.
#[derive(Default, Clone, Debug)]
pub struct WindowReadStats {
    pub jsonl_bytes: u64,
    pub jsonl_ranges: Vec<(u64, u64)>,
    pub cache_bytes: u64,
    pub cache_hit: bool,
}

/// Live-append folding of one durable row into the retained snapshot: the
/// same fold a full walk performs, applied as rows land.
pub(in crate::session) fn update_snapshot(snapshot: &mut Snapshot, entry: &FileEntry) {
    if !matches!(
        entry,
        FileEntry::Header { .. }
            | FileEntry::ModelChange { .. }
            | FileEntry::ThinkingLevelChange { .. }
            | FileEntry::ServiceTierChange { .. }
    ) {
        snapshot.non_bootstrap = true;
    }
    if let Some(todo) = crate::todos::persisted_todo_state(entry) {
        snapshot.todo = Some(todo);
    }
    match entry {
        FileEntry::ThinkingLevelChange { payload, .. } => {
            snapshot.thinking.clone_from(&payload.thinking_level);
            snapshot.thinking_present = true;
        }
        FileEntry::ServiceTierChange { payload, .. } => {
            snapshot.tier = payload.service_tier;
            snapshot.tier_present = true;
        }
        FileEntry::ModelChange { payload, .. } => {
            snapshot.model = Some((payload.provider.clone(), payload.model_id.clone()));
        }
        FileEntry::Message { message, .. } => {
            snapshot.message_count += 1;
            if let uh_types::session::AgentMessage::Assistant(message) = message {
                snapshot.model = Some((message.provider.clone(), message.model.clone()));
            }
            if snapshot.first_user.is_none()
                && matches!(message, uh_types::session::AgentMessage::User(_))
            {
                snapshot.first_user = serde_json::to_value(message).ok();
            }
        }
        _ => {}
    }
}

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
    /// The unix inode identity the certificate rests on (this tree is
    /// Unix-only; `std::os::unix` is already used unconditionally elsewhere
    /// in this crate, e.g. `platform/perms.rs`).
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

    pub(super) fn valid(&self, file: &File, path: &Path) -> io::Result<bool> {
        Ok(*self == Self::of(&file.metadata()?) && *self == Self::of(&std::fs::metadata(path)?))
    }
}
/// The snapshot format version: a sidecar serves only at exactly this
/// version (any other version is rebuilt by the full walk). A served
/// snapshot's older-path `WindowStats` already folds the child usage
/// attributions — each targeted assistant row counts its cumulative
/// aggregate — so the window's prefix totals match a full read. The
/// sidecar is plain serde JSON without `deny_unknown_fields`: keys this
/// format does not read are ignored on load.
pub(super) const SNAPSHOT_VERSION: u32 = 10;

/// Upper bound on a sidecar this build will read into memory. A snapshot
/// over the cap is declined (the cold walk rebuilds it), so a crafted or
/// runaway sidecar cannot OOM the opener with one `fs::read`.
const MAX_SIDECAR_BYTES: u64 = 16 * 1024 * 1024;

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
    /// The latest `thread_todo_state` row on the older path (hydrated on the
    /// walk, so a compacted session resumes with its plan intact).
    /// Absent in a v7 sidecar; the version bump forces a re-walk rather than
    /// serving a snapshot built before this field existed.
    #[serde(default)]
    pub todo: Option<crate::todos::TodoState>,
    pub non_bootstrap: bool,
}
fn cache_path(path: &Path) -> PathBuf {
    path.with_extension("window-cache.json")
}

/// How many certified snapshots are kept in memory before the least recently
/// used is evicted: each holds a session window's strings, so a long-lived
/// process that walks many sessions must not keep them all. A session still
/// being appended to is touched on every row, so it stays hot; the sidecar
/// on disk is the fallback for anything evicted.
const LIVE_LIMIT: usize = 32;

fn live_snapshots() -> &'static Mutex<LiveSnapshots> {
    static SNAPSHOTS: OnceLock<Mutex<LiveSnapshots>> = OnceLock::new();
    SNAPSHOTS.get_or_init(|| Mutex::new(LiveSnapshots::default()))
}

/// The certified snapshots held in memory, in least-recently-used order: the
/// front is the oldest, the back the newest.
#[derive(Default)]
struct LiveSnapshots {
    order: std::collections::VecDeque<PathBuf>,
    map: HashMap<PathBuf, Snapshot>,
}

impl LiveSnapshots {
    fn get(&self, path: &Path) -> Option<&Snapshot> {
        self.map.get(path)
    }

    fn insert(&mut self, path: &Path, snapshot: Snapshot) {
        self.map.insert(path.to_owned(), snapshot);
        self.touch(path);
        while self.map.len() > LIVE_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
    }

    fn remove(&mut self, path: &Path) {
        self.map.remove(path);
        if let Some(at) = self.order.iter().position(|seen| seen == path) {
            self.order.remove(at);
        }
    }

    fn get_mut(&mut self, path: &Path) -> Option<&mut Snapshot> {
        // Touch only on a hit: a miss must not leave a phantom order entry
        // for a path the cache does not hold (it would grow the order
        // without bound and evict real snapshots).
        if self.map.contains_key(path) {
            self.touch(path);
        }
        self.map.get_mut(path)
    }

    /// Mark `path` the newest, dropping the place it had. A path the cache
    /// does not hold is ignored, so a miss can never mint a phantom entry.
    fn touch(&mut self, path: &Path) {
        if !self.map.contains_key(path) {
            return;
        }
        if let Some(at) = self.order.iter().position(|seen| seen == path) {
            self.order.remove(at);
        }
        self.order.push_back(path.to_owned());
    }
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
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(cache_path(path))
        .ok()?
        .take(MAX_SIDECAR_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX_SIDECAR_BYTES {
        return None;
    }
    stats.cache_bytes += data.len() as u64;
    let snapshot: Snapshot = serde_json::from_slice(&data).ok()?;
    if snapshot.version != SNAPSHOT_VERSION || !snapshot.generation.valid(file, path).ok()? {
        return None;
    }
    live_snapshots().lock().ok()?.insert(path, snapshot.clone());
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
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        // The snapshot carries the first user message and todo state: the
        // temp must be owner-only from creation (0600 before the rename),
        // never world-readable under a permissive umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        serde_json::to_writer(&mut file, snapshot)?;
        file.flush()?;
        std::fs::rename(&temp, cache_path(path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    } else if let Ok(mut snapshots) = live_snapshots().lock() {
        snapshots.insert(path, snapshot.clone());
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
    let snapshot = live_snapshots().lock().ok().and_then(|mut snapshots| {
        let snapshot = snapshots.get(path).cloned();
        snapshots.touch(path);
        snapshot
    });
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
fn unsynced() -> &'static Mutex<std::collections::HashMap<PathBuf, u64>> {
    static UNSYNCED: OnceLock<Mutex<std::collections::HashMap<PathBuf, u64>>> = OnceLock::new();
    UNSYNCED.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn poisoned_unsynced() -> io::Error {
    io::Error::other("unsynced session lock poisoned")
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

/// Record one `sync_data` for the test-only call counter.
#[cfg(test)]
fn note_sync(path: &Path) {
    *sync_counts()
        .lock()
        .unwrap()
        .entry(path.to_owned())
        .or_insert(0) += 1;
}

/// Make every row appended to `path` durable with one `sync_data` call.
/// A path with no pending rows is a no-op, so turn boundaries can call this
/// unconditionally.
///
/// # Errors
///
/// Returns the open/sync error when the session file cannot be synced; the
/// pending marker is cleared only after a successful sync.
pub fn sync_pending(path: &Path) -> io::Result<()> {
    // Snapshot the pending count, sync, then decrement ONLY that count: an
    // append landing between the sync and the remove increments the count,
    // and its marker must survive for the next sync instead of being
    // cleared by a sync that never saw its row.
    let synced = {
        let pending = unsynced().lock().map_err(|_| poisoned_unsynced())?;
        pending.get(path).copied().unwrap_or(0)
    };
    if synced == 0 {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new().append(true).open(path)?;
    #[cfg(test)]
    note_sync(path);
    file.sync_data()?;
    let mut pending = unsynced().lock().map_err(|_| poisoned_unsynced())?;
    match pending.get_mut(path) {
        Some(count) => {
            *count = count.saturating_sub(synced);
            if *count == 0 {
                pending.remove(path);
            }
        }
        None => {}
    }
    Ok(())
}

/// Re-terminate a file whose last byte is not `\n`, so the next row starts on
/// its own line. A file that already ends in a newline (or is empty) is left
/// untouched — one `read` of the final byte, no write.
///
/// Returns whether a torn tail was re-terminated. The caller warns when it was:
/// the fragment is now a terminated, unparseable row that only the open-time
/// repair can remove, and the suspicion window it scans is the last 1 MiB — a
/// large row appended right behind the fragment pushes it out of that window,
/// so the loss would otherwise become invisible. Naming it here, at the moment
/// it is made invisible, is the only chance to.
///
/// # Errors
///
/// Returns the seek/read/write error when the tail cannot be inspected or
/// re-terminated.
fn terminate_torn_tail(file: &mut File) -> io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(false);
    }
    // `O_APPEND` puts the write at the end; the read offset is irrelevant.
    file.write_all(b"\n")?;
    Ok(true)
}

/// Cut the file back to `offset`, dropping the fragment of a row whose write
/// stopped part-way. `offset` is the length measured just before the write, so
/// nothing that was already on disk is touched.
///
/// # Errors
///
/// Returns the `truncate` error.
fn truncate_partial_append(file: &File, offset: u64) -> io::Result<()> {
    file.set_len(offset)
}

/// Append authoritative JSONL bytes. Only a caller holding the existing session
/// lease may incrementally certify the cache. Rows must have fresh writer IDs.
/// Cache failures never fail a successful durable append. The row is written
/// immediately (readers see it) but its fsync is folded into the turn boundary.
///
/// The file is never appended to blind (failure list, written before the fix):
/// (a) a previous write died mid-row (`ENOSPC`, a killed process), so the file
///     does not end in `\n`: appending here would merge our row into the torn
///     bytes, the open-time repair would drop the merged line whole, and the
///     VALID row we just wrote would vanish with it — the next row's parent is
///     then missing and the served context restarts at the tail;
/// (b) our own write fails part-way for the same reason, leaving the same torn
///     tail behind for whoever appends next;
/// (c) the file already ends in `\n` (or is empty): no terminator, no blank row.
/// (a) is closed by [`terminate_torn_tail`], (b) by [`truncate_partial_append`].
///
/// The terminator is written, not the tail truncated, on purpose: a row whose
/// bytes are all on disk and only lost its `\n` is legitimate, and the
/// open-time repair keeps exactly that shape (`manager::repair::repair_jsonl_damage` keeps
/// an unterminated tail that parses). Appending the newline hands the tail to that
/// one parser instead of guessing here.
///
/// # Errors
///
/// Returns the underlying I/O error while performing the durable append
/// itself (open, tail repair, write, truncate, flush); a failed incremental
/// cache certification is dropped, not surfaced.
pub fn append_cached(path: &Path, bytes: &[u8], ownership: AppendOwnership) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .open(path)?;
    if terminate_torn_tail(&mut file)? {
        tracing::warn!(
            event = "session_torn_tail_terminated",
            path = %path.display(),
            "a torn row was re-terminated before this append: the row it held is unreadable \
             and only the open-time repair drops it (past the 1 MiB suspicion window it is just \
             skipped at load, and the rows above it lose their parent link)"
        );
    }
    // Surface a poisoned pending lock BEFORE any byte is written, so the
    // caller can refuse an append it will not be able to make durable
    // instead of silently dropping the pending marker after the write.
    {
        drop(unsynced().lock().map_err(|_| poisoned_unsynced())?);
    }
    // Never default this to 0 on a failed `metadata`: `offset` is what a failed
    // write truncates back to, and 0 would throw the whole journal away.
    let offset = file.metadata()?.len();
    if let Err(error) = file.write_all(bytes).and_then(|()| file.flush()) {
        // (b) The write stopped part-way: everything past our offset is a
        // fragment of OUR row, and leaving it would tear the next append.
        let _ = truncate_partial_append(&file, offset);
        return Err(error);
    }
    // Durability is batched: the row is readable now, the single fsync for
    // this turn happens at its boundary (see `sync_pending`).
    // Count this row (recovering a lock poisoned by a panic in another
    // thread's critical section, whose own increment may have been lost):
    // the marker is what makes the turn-boundary sync happen, so it must
    // never be dropped silently.
    {
        let mut pending = unsynced()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending.entry(path.to_owned()).or_insert(0) += 1;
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
            || matches!(entry, uh_types::session::FileEntry::Compaction { .. })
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
        update_snapshot(snapshot, &entry);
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
