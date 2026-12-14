//! A generic byte scratchpad for the REPL: a disk-backed key -> content map
//! the agent can stash bulk text in and read back, exposed as three host
//! requests (`scratchpad.put` / `scratchpad.get` / `scratchpad.find`).
//!
//! This is NOT the compaction mechanism. Dynamic compaction lives on the
//! session journal (`compress` / `decompress` / `search_context` /
//! `acp_status` model tools, see `super::acp`): a block masks its coverage at
//! rebuild time and `decompress` unmasks it, with no side store involved.
//! What is left here is a plain scratchpad - the caller picks a key, stores
//! content under it, reads it back, greps it - because a 3 000-line log the
//! model needs twice is cheaper to park on disk than to carry in context
//! (objective decision D10: the handlers survive as a byte utility, and the
//! prompt presents them that way).
//!
//! The store is keyed by an arbitrary caller string (hashed into the file
//! name, so it can never escape the directory) and lives under the session
//! directory, so a new cell or a restored kernel reads the same blobs. The
//! logic is host-side and disk-backed; each REPL coroutine is a thin
//! `rlm.host_request` over the `scratchpad.*` handlers in
//! [`handle_scratchpad_host_request`].
//!
//! The names are `put`/`get`/`find` on purpose: the byte utility used to be
//! called `compress`/`decompress`/`search_context`, i.e. three of the four ACP
//! tool names, so `rlm.compress(key, content)` looked like the compaction
//! tool, succeeded, returned a tombstone and folded NOTHING. A silent false
//! success is the worst failure a tool name can cause, so the scratchpad is
//! not reachable under a compaction name any more — on the wire
//! (`scratchpad.*`) or in Python (`rlm.stash.*`).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::session::manager::SessionManager;
use serde::{Deserialize, Serialize};
use sha2::Digest;

/// Directory name, under the session directory, that holds the scratchpad.
pub const SCRATCHPAD_DIR: &str = "scratchpad";

/// One stored blob's on-disk record (one JSON file per key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredContext {
    /// The caller-chosen compaction id the blob is keyed by.
    pub key: String,
    /// The removed content, stored verbatim.
    pub content: String,
    /// `content.chars().count()` at compress time (the tombstone's size note).
    pub chars: usize,
    /// When the blob was stored (Unix epoch milliseconds).
    pub created_at_millis: u64,
}

/// One [`Scratchpad::find`] hit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub key: String,
    pub chars: usize,
    /// A window of the content around the first (case-insensitive) match.
    pub snippet: String,
}

/// The scratchpad rooted at one directory (one JSON file per key).
#[derive(Debug, Clone)]
pub struct Scratchpad {
    dir: PathBuf,
}

impl Scratchpad {
    /// A store rooted at `dir` (created lazily on first write).
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The session's store: `scratchpad/` under `session_dir`. An in-memory
    /// session (empty dir) falls back to a process-temp location so the
    /// operations still work within the run.
    #[must_use]
    pub fn under_session(session_dir: &Path) -> Self {
        Self::under_session_for(session_dir, "")
    }

    /// [`Self::under_session`] with the session id: an empty `session_dir`
    /// (in-memory session) falls back to a per-process, per-session temp
    /// store (`<temp>/unharnessed-scratchpad/<pid>-<session digest>/`)
    /// instead of ONE shared temp directory every in-memory session in
    /// every process wrote the same keys (`b1`, `b2`, ...) into — cross-
    /// session collisions served one session's bytes to another.
    #[must_use]
    pub fn under_session_for(session_dir: &Path, session_id: &str) -> Self {
        let base = if session_dir.as_os_str().is_empty() {
            let mut name = std::process::id().to_string();
            if !session_id.is_empty() {
                let digest = sha2::Sha256::digest(session_id.as_bytes());
                let mut hex = String::with_capacity(16);
                for byte in digest.iter().take(8) {
                    let _ = write!(hex, "{byte:02x}");
                }
                name.push('-');
                name.push_str(&hex);
            }
            std::env::temp_dir().join("unharnessed-scratchpad").join(name)
        } else {
            session_dir.to_path_buf()
        };
        Self::new(base.join(SCRATCHPAD_DIR))
    }

    /// The file a key lives in. The key is hashed for the file name so an
    /// arbitrary caller string (path separators, dots, unicode) can never
    /// escape the store directory or collide with another key; the real key is
    /// kept inside the record for listing and display.
    fn file_for(&self, key: &str) -> PathBuf {
        let digest = sha2::Sha256::digest(key.as_bytes());
        let mut name = String::with_capacity(digest.len() * 2);
        for byte in digest {
            let _ = write!(name, "{byte:02x}");
        }
        self.dir.join(format!("{name}.json"))
    }

    /// Store `content` under `key` and return the record (the tombstone is
    /// built from it).
    ///
    /// A key that is already stored is REFUSED, never overwritten. Failure
    /// list (written before the fix): (1) the agent stashes a log under `b7`,
    /// the tombstone for `b7` is served and survives the turn; (2) a fresh
    /// runtime re-derives `b7` from its own counter and puts a DIFFERENT
    /// result under it; (3) the model replays the tombstone and receives the
    /// other result's bytes presented as its own — a silent lie about the
    /// past, in the one place the history is supposed to be immutable. There
    /// is no legitimate overwrite: the key names a historical position, so a
    /// caller that wants different bytes picks a fresh key (the
    /// [`Self::next_free_block_index`] answers which one is free).
    ///
    /// # Errors
    ///
    /// Returns an error when `key` is empty or already stored (the refusal
    /// names the key), or when the store file cannot be written.
    pub fn put(&self, key: &str, content: &str) -> anyhow::Result<StoredContext> {
        if key.is_empty() {
            anyhow::bail!("scratchpad key must be a non-empty string");
        }
        if self.file_for(key).exists() {
            anyhow::bail!(
                "scratchpad key {key:?} is already stored: a tombstone in the transcript points \
                 at it, so it cannot be replaced. Pick an unused key, e.g. the next free block \
                 key {:?}",
                format!("b{}", self.next_free_block_index())
            );
        }
        let record = StoredContext {
            key: key.to_string(),
            content: content.to_string(),
            chars: content.chars().count(),
            created_at_millis: now_millis(),
        };
        crate::platform::perms::create_dir_all_private(&self.dir)?;
        // mkdir semantics leave an existing directory at the mode it was made
        // with, so a store created by an older build stays `0755` and every
        // later blob is readable through it. Tighten it on every write.
        crate::platform::perms::restrict_dir(&self.dir)?;
        let file = self.file_for(key);
        write_record_atomic(&file, &record)?;
        Ok(record)
    }

    /// Restore the blob stored under `key`, or `None` when nothing is stored.
    ///
    /// # Errors
    ///
    /// Returns an error when the store file exists but cannot be read or
    /// parsed.
    pub fn get(&self, key: &str) -> anyhow::Result<Option<StoredContext>> {
        if key.is_empty() {
            anyhow::bail!("decompress key must be a non-empty string");
        }
        let file = self.file_for(key);
        let raw = match std::fs::read_to_string(&file) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let record: StoredContext = serde_json::from_str(&raw)?;
        Ok(Some(record))
    }

    /// Every stored blob whose content contains `query` (case-insensitive),
    /// each with a snippet around the first match. An empty query matches
    /// nothing (it would otherwise return the whole store).
    ///
    /// # Errors
    ///
    /// Returns an error when a store file cannot be read or parsed.
    pub fn find(&self, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let needle = query.to_lowercase();
        let mut hits = Vec::new();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(hits),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            // One unreadable or torn blob (a crash mid-replace, a
            // hand-truncated file) must not fail the WHOLE search: the other
            // keys are still findable, and a blob that does not parse has no
            // content to match anyway.
            let Ok(raw) = std::fs::read_to_string(&path) else {
                tracing::warn!(
                    event = "scratchpad_blob_unreadable",
                    path = %path.display(),
                    "skipping an unreadable scratchpad blob"
                );
                continue;
            };
            let Ok(record) = serde_json::from_str::<StoredContext>(&raw) else {
                tracing::warn!(
                    event = "scratchpad_blob_unparsable",
                    path = %path.display(),
                    "skipping an unparsable scratchpad blob"
                );
                continue;
            };
            if let Some(snippet) = snippet_around(&record.content, &needle) {
                hits.push(SearchHit {
                    key: record.key,
                    chars: record.chars,
                    snippet,
                });
            }
        }
        // Stable order for a replayable result: by key.
        hits.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(hits)
    }

    /// The smallest `b<n>` block index the store does not hold (`b1` for an
    /// empty store): the key an agent should pick next.
    ///
    /// This is the allocator [`Self::put`]'s refusal points at. A fresh
    /// runtime that re-derives `b<n>` from its own counter would otherwise
    /// overwrite a blob a tombstone in the transcript still names — the model
    /// would replay that tombstone and receive another result's bytes. Keys
    /// that are not `b<n>` are ignored: the caller names them.
    #[must_use]
    pub fn next_free_block_index(&self) -> u64 {
        let mut highest = 0u64;
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 1;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            // The file name is the key's hash, so the key itself can only come
            // from the record. A blob that does not parse cannot claim an
            // index here; `get` reports it, and the refusal in `put` still
            // keeps the key it names.
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<StoredContext>(&raw) else {
                continue;
            };
            if let Some(rest) = record.key.strip_prefix('b') {
                if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = rest.parse::<u64>() {
                        highest = highest.max(n);
                    }
                }
            }
        }
        highest + 1
    }
}

/// The tombstone the agent keeps in place of a compressed result: a one-line
/// note naming the key and how to get the bytes back.
#[must_use]
pub fn tombstone(record: &StoredContext) -> String {
    format!(
        "[stashed {:?}: {} chars stored on disk, out of context. await rlm.stash.get({:?}) to \\\nrestore, await rlm.stash.find({:?}) to find it]",
        record.key, record.chars, record.key, record.key
    )
}

/// A window of `content` around the first match of `needle` (already
/// lowercased), bounded to keep the snippet short.
fn snippet_around(content: &str, needle: &str) -> Option<String> {
    const RADIUS: usize = 80;
    let lower = content.to_lowercase();
    let at = lower.find(needle)?;
    // Lowercasing can change byte lengths, so the offset is mapped back to a
    // char boundary of the original on a best-effort basis (exact for ASCII).
    let start = char_boundary_at(content, at.saturating_sub(RADIUS));
    let end = char_boundary_at(content, (at + needle.len() + RADIUS).min(content.len()));
    let mut snippet = content[start..end].to_string();
    if start > 0 {
        snippet.insert_str(0, "...");
    }
    if end < content.len() {
        snippet.push_str("...");
    }
    Some(snippet)
}

/// The nearest char boundary at or before `index`.
fn char_boundary_at(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or_default(|duration| duration.as_millis() as u64)
}

/// Write `record` as JSON to `file`, replacing it atomically.
///
/// Two failure modes decide the shape (the list was written before the fix):
/// (1) `std::fs::write` + `rename` claims "the bytes are on disk" while
///     neither is synced: a power cut can leave the rename visible and the
///     file empty, so the tombstone in the transcript points at nothing — the
///     session JSONL is fsynced per turn but the blob behind it was not;
/// (2) the temp was created with the umask (`0644`), so the verbatim
///     conversation text set aside here was readable by every local account
///     while the same text in the `0600` session file was not.
///
/// `platform::atomic_write` (private temp + `restrict_file` + `sync_all` +
/// parent-directory sync) answers both. The record is re-parsed on read, so a
/// file torn by anything else is still refused there, not served.
fn write_record_atomic(file: &Path, record: &StoredContext) -> anyhow::Result<()> {
    // Publish-without-overwrite, NOT rename-replace: `atomic_write` renames
    // onto the destination, so two concurrent puts of the same key both
    // passed `put`'s exists() check and the SECOND rename silently replaced
    // the bytes a tombstone already pointed at. Here the record is written
    // to a private temp in the same directory, fsynced, then published with
    // `hard_link`, which FAILS with AlreadyExists when the destination
    // landed first — exactly one concurrent put wins, the loser is refused.
    use std::io::Write as _;
    let json = serde_json::to_string(record)?;
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut temp_name = file.as_os_str().to_os_string();
    temp_name.push(format!(
        ".{}-{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let temp = PathBuf::from(temp_name);
    let publish = |temp: &Path| -> anyhow::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut handle = options.open(temp)?;
        handle.write_all(json.as_bytes())?;
        handle.sync_all()?;
        drop(handle);
        crate::platform::perms::restrict_file(temp)?;
        match std::fs::hard_link(temp, file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                anyhow::bail!(
                    "scratchpad key {:?} is already stored: a tombstone in the transcript                      points at it, so it cannot be replaced",
                    record.key
                );
            }
            Err(error) => return Err(error.into()),
        }
        // The destination is durable by name now; sync the directory entry
        // (a failed sync after the link is reported, like `atomic_write`).
        #[cfg(unix)]
        {
            let parent = file.parent().unwrap_or_else(|| Path::new("."));
            if let Err(error) = std::fs::File::open(parent).and_then(|dir| dir.sync_all()) {
                return Err(error.into());
            }
        }
        Ok(())
    };
    let result = publish(&temp);
    // The temp name is ours alone: on success it is a second name for the
    // published inode, on failure it holds unpublished bytes. Either way it
    // never stays behind.
    let _ = std::fs::remove_file(&temp);
    result
}

/// Handle a `scratchpad.*` host request from the kernel REPL.
///
/// # Errors
///
/// Returns an error on an unknown request type, a malformed payload, or a store
/// IO/parse failure.
pub fn handle_scratchpad_host_request(
    request_type: &str,
    payload: &serde_json::Value,
    session: &SessionManager,
) -> anyhow::Result<serde_json::Value> {
    let scratchpad =
        Scratchpad::under_session_for(session.get_session_dir(), session.get_session_id());
    let record = payload.as_object().cloned().unwrap_or_default();
    match request_type {
        "scratchpad.put" => {
            let key = record
                .get("key")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let content = record
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let stored = scratchpad.put(key, content)?;
            Ok(serde_json::json!({
                "key": stored.key,
                "chars": stored.chars,
                "tokens": stored.chars / 4,
                "placeholder": tombstone(&stored),
            }))
        }
        "scratchpad.get" => {
            let key = record
                .get("key")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            match scratchpad.get(key)? {
                Some(stored) => Ok(serde_json::json!({
                    "found": true,
                    "key": stored.key,
                    "chars": stored.chars,
                    "content": stored.content,
                })),
                None => Ok(serde_json::json!({ "found": false, "key": key })),
            }
        }
        "scratchpad.find" => {
            let query = record
                .get("query")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let hits = scratchpad.find(query)?;
            Ok(serde_json::json!({ "hits": hits }))
        }
        _ => anyhow::bail!("unknown scratchpad request type \"{request_type}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Failure list for the scratchpad blob, written before the fix:
    /// (1) the blob lands at `0644` although the session it paraphrases is
    ///     `0600` -- any local account can read the verbatim conversation text;
    /// (2) a torn blob (crash mid-replace, `truncate -s 0`) makes `find` fail
    ///     for the WHOLE store, so every other key becomes unfindable;
    /// (3) `put` on an already-stored key silently replaces the bytes a
    ///     tombstone in the transcript still points at;
    /// (4) a store directory created by an older build is `0755` and mkdir
    ///     semantics leave it that way on every later write.
    #[cfg(unix)]
    #[test]
    fn a_blob_is_owner_only_and_the_directory_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pad = Scratchpad::new(dir.path().join("scratchpad"));
        pad.put("b1", "verbatim conversation text").unwrap();
        let blob = pad.file_for("b1");
        let mode = std::fs::metadata(&blob).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the blob holds verbatim session text");
        let dir_mode = std::fs::metadata(&pad.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "the store directory must be owner-only");
        // No temp left behind next to the blob.
        let leftovers: Vec<_> = std::fs::read_dir(&pad.dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn a_torn_blob_does_not_fail_the_whole_search() {
        let dir = tempfile::tempdir().unwrap();
        let pad = Scratchpad::new(dir.path().join("scratchpad"));
        pad.put("b1", "the needle is here").unwrap();
        pad.put("b2", "another blob").unwrap();
        // (2) The disk died mid-replace: the file is there and empty.
        std::fs::write(pad.file_for("b2"), "").unwrap();
        let hits = pad
            .find("needle")
            .expect("one torn blob must not fail find");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "b1");
        // Reading the torn blob itself still reports the parse error rather
        // than pretending the key is absent: the tombstone needs the truth.
        assert!(pad.get("b2").is_err());
    }

    /// (4) A store an older build made world-readable is tightened by the next
    /// write, instead of staying readable through the directory forever.
    #[cfg(unix)]
    #[test]
    fn an_older_loose_store_directory_is_tightened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("scratchpad");
        let pad = Scratchpad::new(root.clone());
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        pad.put("b1", "verbatim conversation text").unwrap();
        let dir_mode = std::fs::metadata(&pad.dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "an existing loose store must be tightened");
    }

    /// Two concurrent puts of one key: exactly one wins. The old
    /// exists()-then-rename-replace published BOTH (the second rename
    /// replaced the first), serving one put's bytes for the other's
    /// tombstone.
    #[test]
    fn concurrent_puts_of_one_key_publish_exactly_once() {
        let dir = tempfile::tempdir().unwrap();
        let pad = Scratchpad::new(dir.path().join("scratchpad"));
        let mut handles = Vec::new();
        for content in ["writer A's bytes", "writer B's bytes"] {
            let pad = pad.clone();
            handles.push(std::thread::spawn(move || pad.put("b1", content)));
        }
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winners: Vec<_> = results.iter().filter(|r| r.is_ok()).collect();
        assert_eq!(winners.len(), 1, "exactly one concurrent put may win: {results:?}");
        let loser = results.iter().find(|r| r.is_err()).unwrap();
        assert!(loser.as_ref().unwrap_err().to_string().contains("already stored"));
        let served = pad.get("b1").unwrap().unwrap();
        assert!(
            ["writer A's bytes", "writer B's bytes"].contains(&served.content.as_str()),
            "the stored bytes are the winner's, never a torn mix: {:?}",
            served.content
        );
    }

    /// An in-memory session's fallback store is isolated per session id:
    /// two sessions writing `b1` into the shared temp fallback used to
    /// collide (and leak each other's bytes).
    #[test]
    fn empty_session_dir_fallback_is_per_session() {
        let uniqueness = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let one = Scratchpad::under_session_for(
            Path::new(""),
            &format!("session-one-{uniqueness}"),
        );
        let two = Scratchpad::under_session_for(
            Path::new(""),
            &format!("session-two-{uniqueness}"),
        );
        assert_ne!(one.dir, two.dir);
        one.put("b1", "session one's bytes").unwrap();
        assert!(two.get("b1").unwrap().is_none());
        let served = one.get("b1").unwrap().unwrap();
        assert_eq!(served.content, "session one's bytes");
    }

    #[test]
    fn a_stored_key_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let pad = Scratchpad::new(dir.path().join("scratchpad"));
        let first = pad.put("b7", "the original bytes").unwrap();
        assert_eq!(first.chars, "the original bytes".chars().count());
        let error = pad.put("b7", "someone else's bytes").unwrap_err();
        assert!(error.to_string().contains("already stored"), "{error}");
        let served = pad.get("b7").unwrap().unwrap();
        assert_eq!(served.content, "the original bytes");
        assert_eq!(pad.next_free_block_index(), 8);
    }
}
