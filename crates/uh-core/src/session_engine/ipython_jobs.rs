#![allow(
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::type_complexity
)]

//! Session-owned registry of detached `ipython` jobs.
//!
//! Single owner of handles, their state machine, the permits that bound
//! concurrency, the notice a wake delivers, and the child provisioners/tasks
//! that must be killed when the session ends.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::tools::ipython::IpythonKernelProvisioner;

pub const DEFAULT_MAX_PARALLEL_CELLS: usize = 4;
pub const MAX_PARALLEL_CELLS: usize = 16;
pub const MAX_WAIT_FOR_HANDLES: usize = 64;
/// A barrier is bounded so a stuck cell can never wedge a turn forever.
pub const DEFAULT_WAIT_FOR_TIMEOUT_MS: u64 = 300_000;

/// Max characters of a single tool output kept inline before head/tail
/// truncation kicks in. Beyond this the middle is dropped and a note points
/// at the full capture, so a long cell result cannot flood the model context.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 20_000;

/// A single-quoted Python string literal for `value` (the read-back hint
/// in a truncation note): backslashes, apostrophes and control characters
/// are escaped so a path containing `'` or `\` cannot break out of the
/// literal and inject Python when a model copies the snippet into a cell.
/// Ordinary paths render byte-for-byte as before (`'/tmp/x.out'`).
#[must_use]
pub fn python_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Truncate a tool's captured output for the model context.
///
/// Up to [`MAX_TOOL_OUTPUT_CHARS`] characters pass through unchanged. Beyond
/// that the head and tail are kept (split evenly) and the middle is replaced
/// by a note reporting the full capture path and the total size, so the model
/// knows how much it is missing and where to read the rest. Truncation always
/// lands on a `char` boundary, never mid-UTF8.
pub fn truncate_tool_output(
    text: &str,
    full_path: Option<&std::path::Path>,
    total_bytes: u64,
) -> String {
    let total_chars = text.chars().count();
    if total_chars <= MAX_TOOL_OUTPUT_CHARS {
        return text.to_string();
    }
    let keep = MAX_TOOL_OUTPUT_CHARS / 2;
    // Head: the first `keep` chars (byte index of the (keep+1)-th char).
    let head_end = text
        .char_indices()
        .nth(keep)
        .map_or(text.len(), |(idx, _)| idx);
    // Tail: the last `keep` chars (byte index of the (keep+1)-th char back).
    let tail_start = text
        .char_indices()
        .rev()
        .nth(keep)
        .map_or(0, |(idx, _)| idx);
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let omitted_chars = total_chars - head.chars().count() - tail.chars().count();
    let mut out = String::with_capacity(MAX_TOOL_OUTPUT_CHARS + 512);
    out.push_str(head);
    match full_path {
        Some(path) => {
            let _ = write!(
                out,
                "

[... {omitted_chars} chars omitted (total {total_bytes} bytes); full output at: {} — read it with: print(open({}, encoding='utf-8').read()) ...]

",
                path.display(),
                python_string_literal(&path.display().to_string()),
            );
        }
        None => {
            let _ = write!(
                out,
                "

[... {omitted_chars} chars omitted (total {total_bytes} bytes) ...]

",
            );
        }
    }
    out.push_str(tail);
    out
}

pub fn resolve_max_parallel_cells(configured: Option<usize>) -> usize {
    configured
        .unwrap_or(DEFAULT_MAX_PARALLEL_CELLS)
        .clamp(1, MAX_PARALLEL_CELLS)
}

/// High-water mark (bytes) for a session's background-output directory.
///
/// The capture layer (`tools::ipython`) caps the whole session at
/// `16 * DEFAULT_MAX_OUTPUT_CHARS` (1 MiB) and *silently drops* any append
/// that would cross it. Once the directory grows past half that budget we
/// delete the oldest settled `.out` files, so finished cells never starve the
/// headroom a still-running cell needs to keep capturing.
const OUTPUT_SESSION_HIGH_WATER: u64 = 8 * crate::kernel::shared::DEFAULT_MAX_OUTPUT_CHARS as u64;

/// Total size in bytes of the regular files directly inside `dir`.
fn dir_size(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries.flatten().fold(0u64, |total, entry| {
            total + std::fs::metadata(entry.path()).map_or(0, |m| m.len())
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Ok,
    Error,
    Aborted,
    Killed,
    Lost,
    Consumed,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Ok | Self::Error | Self::Aborted | Self::Killed | Self::Lost
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Aborted => "aborted",
            Self::Killed => "killed",
            Self::Lost => "lost",
            Self::Consumed => "consumed",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "ok" => Self::Ok,
            "error" => Self::Error,
            "aborted" => Self::Aborted,
            "killed" => Self::Killed,
            "consumed" => Self::Consumed,
            _ => Self::Lost,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub state: JobState,
    pub summary: String,
    pub output_path: Option<PathBuf>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct JobNotice {
    pub handle: String,
    pub outcome: JobOutcome,
}

#[derive(Debug, Clone)]
pub struct JobView {
    pub handle: String,
    pub state: JobState,
    pub source_index: usize,
    pub duration_ms: u64,
}

struct JobRecord {
    state: JobState,
    source_index: usize,
    cancel: CancellationToken,
    provisioner: Option<Arc<dyn IpythonKernelProvisioner>>,
    task: Option<JoinHandle<()>>,
    output_path: Option<PathBuf>,
    outcome: Option<JobOutcome>,
    started_at: Option<Instant>,
}

#[derive(Default)]
struct RegistryState {
    jobs: HashMap<String, JobRecord>,
    notices: Vec<JobNotice>,
}

pub struct IpythonJobRegistry {
    state: Mutex<RegistryState>,
    changed: Notify,
    pub semaphore: Arc<Semaphore>,
    next_id: AtomicU64,
    journal_path: Option<PathBuf>,
    on_settled: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_consume: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

mod registry;

/// Register the `ipython.bg` host request the REPL's `bg` manager calls.
///
/// One request type carries every operation in its `op` field so the
/// model-facing surface stays a single documented token:
///   - `{"op": "list"}`                       -> `{"jobs": [...]}`
///   - `{"op": "output", "handle": "bg:n"}`  -> `{"handle", "state", "output", "outputPath"}`
///   - `{"op": "join",   "handle": "bg:n"}`  -> `{"handle", "state", "summary", "durationMs", "outputPath"}`
///   - `{"op": "kill",   "handle": "bg:n"}`  -> `{"handle", "killed": true}`
pub fn register_bg_handlers(
    jobs: &Arc<IpythonJobRegistry>,
    handlers: &mut crate::kernel::shared::HostRequestHandlers,
) {
    let jobs = Arc::clone(jobs);
    handlers.register(
        "ipython.bg",
        crate::kernel::shared::host_handler(move |payload| {
            let jobs = Arc::clone(&jobs);
            async move {
                let op = payload.data.get("op").and_then(serde_json::Value::as_str).unwrap_or("");
                let handle = || -> anyhow::Result<String> {
                    payload
                        .data
                        .get("handle")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .ok_or_else(|| anyhow::anyhow!("ipython.bg requires a string `handle`"))
                };
                match op {
                    "list" => {
                        let jobs = jobs
                            .list()
                            .into_iter()
                            .map(|view| {
                                serde_json::json!({
                                    "handle": view.handle,
                                    "state": view.state.as_str(),
                                    "sourceIndex": view.source_index,
                                    "durationMs": view.duration_ms,
                                })
                            })
                            .collect::<Vec<_>>();
                        Ok(serde_json::json!({ "jobs": jobs }))
                    }
                    "output" => {
                        let handle = handle()?;
                        let state = jobs
                            .state(&handle)
                            .ok_or_else(|| anyhow::anyhow!("unknown bg handle {handle:?}"))?;
                        let path = jobs.output_path(&handle);
                        let output = path
                            .as_ref()
                            .and_then(|path| std::fs::read_to_string(path).ok())
                            .unwrap_or_default();
                        Ok(serde_json::json!({
                            "handle": handle,
                            "state": state.as_str(),
                            "output": output,
                            "outputPath": path.map(|path| path.display().to_string()),
                        }))
                    }
                    "join" => {
                        let handle = handle()?;
                        let mut outcomes = jobs
                            .wait_for(
                                std::slice::from_ref(&handle),
                                None,
                                Duration::from_millis(DEFAULT_WAIT_FOR_TIMEOUT_MS),
                            )
                            .await
                            .map_err(|error| anyhow::anyhow!(error))?;
                        let outcome = outcomes.remove(0);
                        Ok(serde_json::json!({
                            "handle": handle,
                            "state": outcome.state.as_str(),
                            "summary": outcome.summary,
                            "durationMs": outcome.duration_ms,
                            "outputPath": outcome.output_path.map(|path| path.display().to_string()),
                        }))
                    }
                    "kill" => {
                        let handle = handle()?;
                        jobs.kill(&handle).await;
                        Ok(serde_json::json!({ "handle": handle, "killed": true }))
                    }
                    other => Err(anyhow::anyhow!("unknown ipython.bg op {other:?}")),
                }
            }
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn resolve_max_parallel_cells_clamps_and_defaults() {
        assert_eq!(resolve_max_parallel_cells(None), 4);
        assert_eq!(resolve_max_parallel_cells(Some(0)), 1);
        assert_eq!(resolve_max_parallel_cells(Some(2)), 2);
        assert_eq!(resolve_max_parallel_cells(Some(16)), 16);
        assert_eq!(resolve_max_parallel_cells(Some(99)), 16);
    }

    #[test]
    fn wait_for_rejects_unknown_malformed_and_duplicate_handles() {
        let registry = IpythonJobRegistry::new(4, None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            assert!(registry
                .wait_for(&[], None, Duration::from_secs(1))
                .await
                .is_err());
            assert!(registry
                .wait_for(&["1".to_string()], None, Duration::from_secs(1))
                .await
                .is_err());
            assert!(registry
                .wait_for(&["bg:abc".to_string()], None, Duration::from_secs(1))
                .await
                .is_err());
            assert!(registry
                .wait_for(&["bg:1".to_string()], None, Duration::from_secs(1))
                .await
                .is_err());
            // The duplicate guard: the same handle twice must be refused.
            assert!(registry
                .wait_for(
                    &["bg:1".to_string(), "bg:1".to_string()],
                    None,
                    Duration::from_secs(1)
                )
                .await
                .is_err());
        });
    }

    #[test]
    fn finish_is_idempotent_and_notices_are_drained_once() {
        let registry = IpythonJobRegistry::new(4, None);
        registry.lock_state().jobs.insert(
            "bg:1".to_string(),
            JobRecord {
                state: JobState::Queued,
                source_index: 0,
                cancel: CancellationToken::new(),
                provisioner: None,
                task: None,
                output_path: None,
                outcome: None,
                started_at: None,
            },
        );
        registry.mark_running("bg:1");
        assert!(registry.any_running());
        let outcome = JobOutcome {
            state: JobState::Ok,
            summary: "done".to_string(),
            output_path: None,
            duration_ms: 1,
        };
        registry.finish("bg:1", outcome.clone());
        registry.finish("bg:1", outcome);
        assert!(!registry.any_running());
        assert_eq!(registry.take_notices().len(), 1);
        assert!(registry.take_notices().is_empty());
    }
}

#[cfg(test)]
mod python_literal_tests {
    use super::python_string_literal;

    #[test]
    fn python_literal_escapes_apostrophe_backslash_and_controls() {
        // Failure list: "injection python via chemin non echappe dans
        // print(open('{path}'))" \u{2014} an apostrophe/backslash in the
        // path must not break the literal or inject Python.
        assert_eq!(python_string_literal("/tmp/plain.out"), "'/tmp/plain.out'");
        assert_eq!(python_string_literal("/tmp/it's.out"), "'/tmp/it\\'s.out'");
        assert_eq!(python_string_literal("/tmp/a\\b.out"), "'/tmp/a\\\\b.out'");
        assert_eq!(python_string_literal("a\nb"), "'a\\nb'");
        assert_eq!(python_string_literal("a\u{1}b"), "'a\\x01b'");
    }

    #[test]
    fn truncation_note_keeps_python_snippet_valid_for_apostrophe_path() {
        let text = "x".repeat(25_000);
        let out =
            super::truncate_tool_output(&text, Some(std::path::Path::new("/tmp/it's.out")), 25_000);
        assert!(
            out.contains("print(open('/tmp/it\\'s.out', encoding='utf-8').read())"),
            "{out}"
        );
    }
}
