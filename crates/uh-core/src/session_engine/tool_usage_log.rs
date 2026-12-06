//! Append-only JSONL log of tool executions, for debugging the tools.
//!
//! One line per executed tool call: tool, session, timing, arguments, status,
//! error and a short excerpt of the output. The file lives in the agent dir
//! and is rotated once at [`MAX_BYTES`] (the previous file is kept as
//! `tool-usage.jsonl.1`, overwritten by the next rotation), so it cannot grow
//! without bound. A failure to write the log is deliberately ignored:
//! logging must never break a tool call.

use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// Rotation cap: past this size `new` moves the log to `tool-usage.jsonl.1`.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// fsync cadence: `sync_data` runs at most once every this many records, not
/// on every call. A per-call fsync blocks the async runtime thread on disk for
/// a debug log whose durability across a crash is not worth that cost; a crash
/// can lose at most `SYNC_EVERY` trailing lines. `flush` still runs per record
/// (cheap, pushes bytes to the kernel), so the OS sees every line promptly.
const SYNC_EVERY: u64 = 32;

pub struct ToolUsageLog {
    path: PathBuf,
    /// The append handle, opened once on first use and reused for every record
    /// so we don't pay an open/close (and the parent `create_dir_all`) per
    /// line. `None` until the first successful open; a failed open is not
    /// cached, so a later record can retry. The same mutex serializes the
    /// writes of this process (held across the inline write in `record`), so
    /// one lock covers both the cache and the in-process append order; the OS
    /// file lock below still guards the many-agents (cross-process) case.
    file: Mutex<Option<Arc<File>>>,
    /// Count of records that could not be written (serialize, lock, open or
    /// write/flush failure). Persistent for this process and exposed via
    /// [`ToolUsageLog::lost_lines`] so a degraded log is observable instead of
    /// silently dropping lines.
    lost: AtomicU64,
    /// Records appended since the last `sync_data`. Reset to 0 after each
    /// successful fsync, so the durable sync happens once every [`SYNC_EVERY`]
    /// records instead of on every call.
    since_sync: AtomicU64,
}

/// One tool call's log fields (the [`ToolUsageLog::entry`] builder's input).
pub struct Entry<'a> {
    pub tool: &'a str,
    pub session_id: &'a str,
    pub tool_call_id: &'a str,
    pub params: &'a Value,
    pub duration_ms: u64,
    pub ok: bool,
    pub error: Option<&'a str>,
    pub output_excerpt: &'a str,
}

impl ToolUsageLog {
    #[must_use]
    pub fn new(agent_dir: &std::path::Path) -> Self {
        let path = agent_dir.join("tool-usage.jsonl");
        // Hoisted out of `record`: create the parent once here instead of on
        // every append. Errors are ignored on purpose (see module docs).
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        rotate_if_needed(&path);
        Self {
            path,
            file: Mutex::new(None),
            lost: AtomicU64::new(0),
            since_sync: AtomicU64::new(0),
        }
    }

    /// Append one JSON object. Errors are swallowed on purpose (logging must
    /// never break a tool call) but each one bumps the persistent `lost` counter
    /// so a degraded log is observable via [`ToolUsageLog::lost_lines`].
    ///
    /// # Panics
    ///
    /// Panics only if the cached file handle is `None` immediately after it was
    /// set above, which cannot happen; the `expect` documents that invariant.
    pub fn record(&self, entry: &Value) {
        let lost = || {
            self.lost.fetch_add(1, Ordering::Relaxed);
        };
        let Ok(line) = serde_json::to_string(entry) else {
            lost();
            return;
        };
        let mut buf = line;
        buf.push('\n');
        // One lock for the whole append: it serializes this process's callers
        // in call order AND guards the cached handle, so a dropped task can't
        // lose a line at shutdown and threads can't interleave. A single
        // `write_all` of line + newline under an exclusive OS file lock keeps a
        // second process from interleaving its own record between two writes.
        let Ok(mut guard) = self.file.lock() else {
            lost();
            return;
        };
        if guard.is_none() {
            let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
            else {
                lost();
                return;
            };
            *guard = Some(Arc::new(file));
        }
        let file = guard.as_ref().expect("just opened");
        if file.lock().is_err() {
            lost();
            return;
        }
        let mut handle = &**file;
        // `write_all` + `flush` push the bytes to the kernel on every record
        // (cheap). `sync_data` (fsync) is the expensive part that used to block
        // the async runtime thread on disk for every call; it now runs at most
        // once every `SYNC_EVERY` records, so a crash can lose at most
        // `SYNC_EVERY` trailing lines of a debug log.
        let written = handle
            .write_all(buf.as_bytes())
            .and_then(|()| handle.flush());
        if written.is_ok() {
            let since = self.since_sync.fetch_add(1, Ordering::Relaxed) + 1;
            if since >= SYNC_EVERY {
                self.since_sync.store(0, Ordering::Relaxed);
                if let Err(error) = handle.sync_data() {
                    lost();
                    tracing::debug!(event = "tool_usage_write", outcome = "sync_error", error = %error);
                }
            }
        }
        let _ = file.unlock();
        if let Err(error) = written {
            // The file keeps its own record; the shared log only notes the
            // degraded write.
            lost();
            tracing::debug!(event = "tool_usage_write", outcome = "error", error = %error);
        }
    }

    /// Number of records dropped since this log was created (serialize, lock,
    /// open or write/flush failure). Exposed so a degraded log is observable.
    #[must_use]
    pub fn lost_lines(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Build the entry for one tool call; kept here so the bridge stays thin.
    #[must_use]
    #[allow(clippy::needless_pass_by_value)]
    pub fn entry(entry: Entry<'_>) -> Value {
        let (excerpt, truncated) = truncate_utf8(entry.output_excerpt, 2 * 1024);
        json!({
            "tool": entry.tool,
            "sessionId": entry.session_id,
            "toolCallId": entry.tool_call_id,
            "timestamp": crate::session_engine::messages::now_millis(),
            "durationMs": entry.duration_ms,
            "ok": entry.ok,
            "error": entry.error,
            "outputTruncated": truncated,
            "output": excerpt,
            "arguments": entry.params,
        })
    }
}

/// Move the log aside when it has outgrown [`MAX_BYTES`], keeping one previous
/// file as `tool-usage.jsonl.1`.
///
/// Called from `new`, i.e. once per process, so the size check costs one
/// `metadata` per process start. Two processes starting together can both
/// rotate (the second rename then fails, harmlessly) or interleave a rename
/// with an append: the worst case is one line landing in the previous file
/// instead of the current one, which is the documented cost of keeping this
/// lock-free. Every error is swallowed: logging must never break a tool call.
fn rotate_if_needed(path: &std::path::Path) {
    let size = match std::fs::metadata(path) {
        Ok(meta) => meta.len(),
        Err(_) => return,
    };
    if size <= MAX_BYTES {
        return;
    }
    // The rename fails when the destination exists on Windows, so drop the
    // previous `.1` first (only one generation is kept).
    let rotated = path.with_extension("jsonl.1");
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(path, &rotated);
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpt_stops_on_a_utf8_boundary() {
        let text = "é".repeat(2000);
        let (head, truncated) = truncate_utf8(&text, 1024);
        assert!(truncated);
        assert!(head.len() <= 1024);
        assert!(std::str::from_utf8(head.as_bytes()).is_ok());
    }
}
