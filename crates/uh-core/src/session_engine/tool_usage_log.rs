#![allow(clippy::must_use_candidate, clippy::needless_pass_by_value)]

//! Append-only JSONL log of tool executions, for debugging the tools.
//!
//! One line per executed tool call: tool, session, timing, arguments, status,
//! error and a short excerpt of the output. The file lives in the agent dir
//! and grows without rotation (the operator can prune it). A failure to write
//! the log is deliberately ignored: logging must never break a tool call.

use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

pub struct ToolUsageLog {
    path: PathBuf,
    /// The append handle, opened once on first use and reused for every record
    /// so we don't pay an open/close (and the parent `create_dir_all`) per
    /// line. `None` until the first successful open; a failed open is not
    /// cached, so a later record can retry.
    file: Mutex<Option<Arc<File>>>,
    /// Serializes the blocking writes of this process. Held only inside the
    /// blocking task (see `record`), never across an await.
    write_lock: Arc<Mutex<()>>,
}

impl ToolUsageLog {
    pub fn new(agent_dir: &std::path::Path) -> Self {
        let path = agent_dir.join("tool-usage.jsonl");
        // Hoisted out of `record`: create the parent once here instead of on
        // every append. Errors are ignored on purpose (see module docs).
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        Self {
            path,
            file: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Append one JSON object. Errors are swallowed on purpose.
    pub fn record(&self, entry: Value) {
        let Ok(line) = serde_json::to_string(&entry) else {
            return;
        };
        let Some(file) = self.cached_file() else {
            return;
        };
        let mut buf = line;
        buf.push('\n');
        // One record = one atomic append. A single `write_all` of line + newline
        // under an exclusive OS file lock keeps a second process from
        // interleaving its own record between two writes. The in-process
        // `write_lock` only serializes threads of this process, so the OS lock
        // is still required for the many-agents case.
        let write_lock = Arc::clone(&self.write_lock);
        let write = move || {
            let Ok(_guard) = write_lock.lock() else {
                return;
            };
            if file.lock().is_err() {
                return;
            }
            let mut handle = &*file;
            let written = handle.write_all(buf.as_bytes());
            let _ = file.unlock();
            if let Err(error) = written {
                tracing::warn!(?error, "could not append tool usage log entry");
            }
        };
        // Move the blocking write off the async worker when a runtime is
        // available; fall back to an inline write (e.g. in unit tests) when it
        // is not.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            std::mem::drop(handle.spawn_blocking(write));
        } else {
            write();
        }
    }

    /// Return the shared append handle, opening it on first use.
    fn cached_file(&self) -> Option<Arc<File>> {
        if let Ok(guard) = self.file.lock() {
            if let Some(file) = guard.as_ref() {
                return Some(Arc::clone(file));
            }
        }
        let file = Arc::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .ok()?,
        );
        if let Ok(mut guard) = self.file.lock() {
            *guard = Some(Arc::clone(&file));
        }
        Some(file)
    }

    /// Build the entry for one tool call; kept here so the bridge stays thin.
    #[allow(clippy::too_many_arguments)]
    pub fn entry(
        tool: &str,
        session_id: &str,
        tool_call_id: &str,
        params: &Value,
        duration_ms: u64,
        ok: bool,
        error: Option<&str>,
        output_excerpt: &str,
    ) -> Value {
        let (excerpt, truncated) = truncate_utf8(output_excerpt, 2 * 1024);
        json!({
            "tool": tool,
            "sessionId": session_id,
            "toolCallId": tool_call_id,
            "timestamp": crate::session_engine::messages::now_millis(),
            "durationMs": duration_ms,
            "ok": ok,
            "error": error,
            "outputTruncated": truncated,
            "output": excerpt,
            "arguments": params,
        })
    }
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
