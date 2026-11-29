#![allow(clippy::must_use_candidate, clippy::needless_pass_by_value)]

//! Append-only JSONL log of tool executions, for debugging the tools.
//!
//! One line per executed tool call: tool, session, timing, arguments, status,
//! error and a short excerpt of the output. The file lives in the agent dir
//! and grows without rotation (the operator can prune it). A failure to write
//! the log is deliberately ignored: logging must never break a tool call.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};

pub struct ToolUsageLog {
    path: PathBuf,
    lock: Mutex<()>,
}

impl ToolUsageLog {
    pub fn new(agent_dir: &std::path::Path) -> Self {
        Self {
            path: agent_dir.join("tool-usage.jsonl"),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Append one JSON object. Errors are swallowed on purpose.
    pub fn record(&self, entry: Value) {
        let Ok(_guard) = self.lock.lock() else {
            return;
        };
        if let Some(parent) = self.path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return;
            }
        }
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        else {
            return;
        };
        let Ok(line) = serde_json::to_string(&entry) else {
            return;
        };
        // One record = one atomic append. Two `write_all` calls (line, then
        // newline) let a second process interleave its own record between them,
        // producing lines with two concatenated JSON objects. The in-process
        // Mutex above only serializes threads of this process, so hold an
        // exclusive OS file lock as well for the many-agents case.
        if file.lock().is_err() {
            return;
        }
        let mut buf = line;
        buf.push('\n');
        let written = file.write_all(buf.as_bytes());
        let _ = file.unlock();
        if let Err(error) = written {
            tracing::warn!(?error, "could not append tool usage log entry");
        }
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
