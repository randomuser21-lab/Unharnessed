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
        let base = if session_dir.as_os_str().is_empty() {
            std::env::temp_dir().join("unharnessed-scratchpad")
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

    /// Store `content` under `key`, replacing any prior blob for the key, and
    /// return the record (the tombstone is built from it).
    ///
    /// # Errors
    ///
    /// Returns an error when `key` is empty or the store file cannot be
    /// written.
    pub fn put(&self, key: &str, content: &str) -> anyhow::Result<StoredContext> {
        if key.is_empty() {
            anyhow::bail!("scratchpad key must be a non-empty string");
        }
        let record = StoredContext {
            key: key.to_string(),
            content: content.to_string(),
            chars: content.chars().count(),
            created_at_millis: now_millis(),
        };
        std::fs::create_dir_all(&self.dir)?;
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
            let raw = std::fs::read_to_string(&path)?;
            let record: StoredContext = serde_json::from_str(&raw)?;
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

    /// The highest `b<n>` block index currently stored, or 0 when none. Seeds
    /// the agent-driven compaction monotonic block counter so a fresh runtime
    /// (e.g. after a restart) never reuses a key the disk-backed store holds.
    #[must_use]
    pub fn max_block_index(&self) -> u64 {
        let mut max = 0u64;
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(record) = serde_json::from_str::<StoredContext>(&raw) else {
                continue;
            };
            if let Some(rest) = record.key.strip_prefix('b') {
                if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = rest.parse::<u64>() {
                        max = max.max(n);
                    }
                }
            }
        }
        max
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

/// Write `record` as JSON to `file`, replacing it atomically via a temp file.
fn write_record_atomic(file: &Path, record: &StoredContext) -> anyhow::Result<()> {
    let json = serde_json::to_string(record)?;
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, file)?;
    Ok(())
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
    let scratchpad = Scratchpad::under_session(session.get_session_dir());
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
