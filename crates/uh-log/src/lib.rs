//! The harness diagnostic log: one process-wide JSONL sink every crate
//! writes to through `tracing`.
//!
//! The Rust side had no process-wide sink: the `tracing` calls sprinkled
//! across the crates went nowhere, and the only durable diagnostics were two
//! ad-hoc files (the request-timing entries in `logs/agent.jsonl` and
//! `tool-usage.jsonl`). This crate installs a [`tracing::Subscriber`] that
//! appends one JSON object per event to `<agentDir>/logs/harness.jsonl`,
//! rotating to `harness.jsonl.1` .. `harness.jsonl.5` at 20 MiB (the cap and
//! the archive count are `UNHARNESSED_LOG_MAX_BYTES` / `UNHARNESSED_LOG_KEEP`).
//!
//! Contract:
//!
//! - **File only.** The terminal UI owns the terminal; a log line on stderr
//!   would corrupt the screen. Errors never surface to the user through this
//!   sink.
//! - **Never fatal.** A read-only or missing log directory disables the sink;
//!   the operation being logged is unaffected. The lines the sink dropped are
//!   counted ([`lost_lines`]), so a silent log is distinguishable from a dead
//!   one.
//! - **Never log from a panic hook.** A panic hook that calls `tracing` from
//!   the thread that panicked deadlocks: the sink mutex is held for the whole
//!   append, a `std` mutex is not reentrant, and no unwinding starts while the
//!   hook waits on itself. Log the panic outside the sink's critical section
//!   (`uh_cli::main_with_runtime` does it with `catch_unwind`) or not at all.
//! - **Best-effort durability.** Every line is one unbuffered write: a normal
//!   return or a panic loses nothing already accepted, but nothing is
//!   `fsync`ed and there is no flush at exit, so a power loss can drop the
//!   tail of the file and the last rename.
//! - **Zero cost when off.** `UNHARNESSED_LOG=off` installs no subscriber at
//!   all, and a filtered-out event allocates nothing.
//! - **Reserved keys.** `ts`, `level`, `target`, `msg`, `pid`, `file`,
//!   `line` are the sink's; a caller field of the same name is dropped so an
//!   entry can never be misclassified. `msg` is present only when the event
//!   carries a message.
//!
//! Configuration (environment, read once at [`init_with_agent_dir`]):
//!
//! - `UNHARNESSED_LOG`: `off`, `error`, `warn`, `info` (default), `debug`,
//!   `trace`, or a comma-separated directive list
//!   (`info,uh_core::mcp=debug`); a bare level sets the default, `target=level`
//!   overrides one target subtree (longest prefix wins).
//! - `UNHARNESSED_LOG_DIR`: the log directory instead of
//!   `<agentDir>/logs` (tests, isolated runs).
//! - `UNHARNESSED_LOG_MAX_BYTES`: the rotation cap in bytes (default 20 MiB).
//! - `UNHARNESSED_LOG_KEEP`: the number of numbered archives kept (default 5).
//!
//! Event naming: the `event` field is the stable, lowercase, snake-case
//! handle (`session_created`, `request_end`, `tool_end`, ...); the `target`
//! is the module path. Per-token and per-frame events are forbidden: the log
//! is for the harness's lifecycle, not for the stream's contents.

mod filter;
mod subscriber;
mod timestamp;
mod writer;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use filter::Filter;
use subscriber::HarnessSubscriber;
use writer::Writer;

#[cfg(test)]
mod tests;

/// `UNHARNESSED_LOG`: the level (or directive list) the sink filters on.
pub const ENV_LOG: &str = "UNHARNESSED_LOG";

/// `UNHARNESSED_LOG_DIR`: the log directory, instead of `<agentDir>/logs`.
pub const ENV_LOG_DIR: &str = "UNHARNESSED_LOG_DIR";

/// The sink's file name inside the log directory.
pub const LOG_FILE: &str = "harness.jsonl";

/// `UNHARNESSED_LOG_MAX_BYTES`: the rotation cap, in bytes.
pub const ENV_LOG_MAX_BYTES: &str = "UNHARNESSED_LOG_MAX_BYTES";

/// `UNHARNESSED_LOG_KEEP`: how many numbered archives survive a rotation.
pub const ENV_LOG_KEEP: &str = "UNHARNESSED_LOG_KEEP";

/// The rotation cap (the TS `AGENT_LOG_MAX_BYTES`).
const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// How many archives a rotation keeps (`.1` .. `.keep`, oldest first).
const KEEP: u32 = 5;

/// The most archives `UNHARNESSED_LOG_KEEP` may ask for. A rotation walks one
/// `stat` and one `rename` per archive inside the sink lock, so an absurd
/// value (a typo, a 32-bit overflow) would freeze the process on its first
/// event.
const MAX_KEEP: u32 = 1024;

/// The installed subscriber, kept so a second `init` is a no-op that still
/// reports the path.
static SUBSCRIBER: OnceLock<Arc<HarnessSubscriber>> = OnceLock::new();

/// Install the sink for the agent directory, unless `UNHARNESSED_LOG_DIR`
/// redirects it. Returns the log file path, or `None` when logging is off or
/// no directory resolves. Idempotent: the first call wins.
#[must_use]
pub fn init_with_agent_dir(agent_dir: &Path) -> Option<PathBuf> {
    let dir = std::env::var(ENV_LOG_DIR)
        .ok()
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| agent_dir.join("logs"), PathBuf::from);
    init_in(&dir)
}

/// Install the sink for an explicit log directory. Returns the log file path,
/// or `None` when logging is off. Idempotent: the first call wins.
#[must_use]
pub fn init_in(dir: &Path) -> Option<PathBuf> {
    let filter = Filter::parse(&std::env::var(ENV_LOG).unwrap_or_else(|_| "info".to_string()));
    if filter.is_off() {
        return None;
    }
    install(Arc::new(HarnessSubscriber::new(
        filter,
        Arc::new(Writer::new(dir.join(LOG_FILE))),
    )))
}

/// Install the sink with an explicit rotation cap and archive count: the seam
/// the E2E rotation check drives without writing 20 MiB.
#[must_use]
pub fn init_in_with(dir: &Path, max_bytes: u64, keep: u32) -> Option<PathBuf> {
    let filter = Filter::parse(&std::env::var(ENV_LOG).unwrap_or_else(|_| "info".to_string()));
    if filter.is_off() {
        return None;
    }
    install(Arc::new(HarnessSubscriber::new(
        filter,
        Arc::new(Writer::with_limits(dir.join(LOG_FILE), max_bytes, keep)),
    )))
}

/// Publish the subscriber, unless one is already installed. A second global
/// default is impossible; keep the first sink and report its path so the
/// caller's diagnostics stay truthful.
fn install(subscriber: Arc<HarnessSubscriber>) -> Option<PathBuf> {
    if SUBSCRIBER.set(Arc::clone(&subscriber)).is_err() {
        return SUBSCRIBER.get().map(|installed| installed.path());
    }
    // A test harness that installed its own subscriber keeps it: the global
    // default is a one-shot slot and must never panic here.
    let _ = tracing::subscriber::set_global_default(subscriber);
    SUBSCRIBER.get().map(|installed| installed.path())
}

/// The log file the process writes to, once the sink is installed.
#[must_use]
pub fn log_path() -> Option<PathBuf> {
    SUBSCRIBER.get().map(|installed| installed.path())
}

/// The lines the sink dropped so far (an unwritable log directory, a full
/// disk, a failed rotation), so a caller can tell an empty-looking log from a
/// dead one. Zero until the sink is installed.
#[must_use]
pub fn lost_lines() -> u64 {
    SUBSCRIBER.get().map_or(0, |installed| installed.lost_lines())
}
