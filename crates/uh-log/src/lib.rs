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
//!   carries a message, and the raw `message` key is folded into it. A
//!   `span_end` line carries `ts`, `event`, `name`, `duration_ms` and the
//!   span's fields, and those four always win over a field of the same name.
//! - **Bounded.** No field value is kept beyond 4 KiB (it is cut and marked),
//!   and at most 4096 spans stay open; past that the oldest is forgotten.
//! - **Synchronous.** Records are written with one `write_all` on the calling
//!   thread and never buffered, so there is nothing to flush at exit and no
//!   guard to keep alive. A `process::abort`, a `SIGKILL` or an unwinding
//!   panic still loses what was never written, including the `span_end` of
//!   every span still open at that moment.
//! - **No span context.** `enter`/`exit`, `follows_from` and the parent of a
//!   span are not tracked: `Span::current()` is always empty, and neither an
//!   event nor a `span_end` carries a span id to correlate them by.
//!
//! Configuration (environment, read once at [`init_with_agent_dir`]):
//!
//! - `UNHARNESSED_LOG`: `off` (or `none`), `error`, `warn`, `info` (default),
//!   `debug`, `trace`, the numbers `0`..`5`, or a comma-separated directive
//!   list (`info,uh_core::kernel=debug`); a bare level sets the default, the
//!   last one in the list winning, and `target=level` overrides one target
//!   subtree (longest prefix wins). A directive target is a `module_path`, so
//!   it uses underscores, not the crate's Cargo name (`uh_core`, never
//!   `uh-core`), and it covers a subtree on a `::` segment boundary
//!   (`uh_core::kernel` covers `uh_core::kernel::manager`, not
//!   `uh_core::kernel2`). Unlike `EnvFilter`, a list made only of directives
//!   still logs `info` everywhere else, a bare target (`uh_core::kernel`) and
//!   an empty level (`uh_core::kernel=`) are not accepted,
//!   and there is no span/field syntax. Anything the parser cannot use is
//!   reported in the log itself as a `log_config_rejected` warning; a value
//!   that is not valid UTF-8 falls back to `info` like an unset one.
//! - `UNHARNESSED_LOG_DIR`: the log directory instead of `<agentDir>/logs`
//!   (tests, isolated runs); a blank value counts as unset, and a relative one
//!   is resolved against the directory the process started in.
//! - `UNHARNESSED_LOG_MAX_BYTES`: the rotation cap in bytes (default 20 MiB).
//! - `UNHARNESSED_LOG_KEEP`: the number of numbered archives kept (default 5).
//! - `UNHARNESSED_LOG_MAX_ARCHIVES`: how many archives a restart reads back to
//!   resume the byte counter (default: `UNHARNESSED_LOG_KEEP`).
//!
//! Event naming: the `event` field is the stable, lowercase, snake-case
//! handle (`session_created`, `request_end`, `tool_end`, ...); the `target`
//! is the module path. Per-token and per-frame events are forbidden: the log
//! is for the harness's lifecycle, not for the stream's contents.
//!
//! Only primitives keep their JSON type: a `str`, `bool`, `i64`, `u64` or
//! finite `f64` lands as itself, everything else (a `?value`, an error, a
//! non-finite float) lands as its `Debug` text in a string.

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

/// The sink slot: the first `init_*` call claims it, `off` included, so a
/// second call neither installs (the environment is read once) nor reports a
/// path that does not write.
enum Installed {
    /// Logging was off at the first call: no subscriber is ever installed.
    Off,
    /// The installed sink.
    On(Arc<HarnessSubscriber>),
}

impl Installed {
    /// The log file this slot writes to, if it has one.
    fn path(&self) -> Option<PathBuf> {
        match self {
            Self::Off => None,
            Self::On(subscriber) => Some(subscriber.path()),
        }
    }
}

/// The claimed slot, kept so a second `init` is a no-op that still reports the
/// path.
static INSTALLED: OnceLock<Installed> = OnceLock::new();

/// Install the sink for the agent directory, unless `UNHARNESSED_LOG_DIR`
/// redirects it. Returns the log file path, or `None` when logging is off (or
/// a subscriber installed by someone else already owns the global default).
/// Idempotent: the first call wins.
#[must_use]
pub fn init_with_agent_dir(agent_dir: &Path) -> Option<PathBuf> {
    let dir = std::env::var(ENV_LOG_DIR)
        .ok()
        // A blank value is not a directory: trimming keeps " " from becoming
        // a literal subdirectory of the working directory.
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| agent_dir.join("logs"), PathBuf::from);
    init_in(&dir)
}

/// Install the sink for an explicit log directory. Returns the log file path,
/// or `None` when logging is off. The file itself is created by the first
/// event, so a returned path does not promise the file exists yet.
/// Idempotent: the first call wins.
#[must_use]
pub fn init_in(dir: &Path) -> Option<PathBuf> {
    install(env_filter(), Arc::new(Writer::new(log_file(dir))))
}

/// Install the sink with an explicit rotation cap and archive count: the seam
/// the E2E rotation check drives without writing 20 MiB.
#[must_use]
pub fn init_in_with(dir: &Path, max_bytes: u64, keep: u32) -> Option<PathBuf> {
    install(
        env_filter(),
        Arc::new(Writer::with_limits(log_file(dir), max_bytes, keep)),
    )
}

/// `UNHARNESSED_LOG`, parsed. Each `init_*` call reads it, but only the first
/// call's verdict is kept: a later call reads the environment again and then
/// throws its own sink away instead of installing a second one, so changing the
/// variable after the first `init_*` has no effect.
fn env_filter() -> Filter {
    Filter::parse(&std::env::var(ENV_LOG).unwrap_or_else(|_| "info".to_string()))
}

/// Install the global default, then publish the sink. A second global default
/// is impossible, so the first call wins; the path is only reported once the
/// subscriber `tracing` dispatches to is the one it names.
fn install(filter: Filter, writer: Arc<Writer>) -> Option<PathBuf> {
    // The slot is claimed on the first call, whatever the verdict: reading the
    // environment twice must not let a second call install a sink the first
    // one refused, and a second call still learns what the first installed.
    if let Some(installed) = INSTALLED.get() {
        return installed.path();
    }
    if filter.is_off() {
        return claim(Installed::Off);
    }
    let rejected = filter.rejected.clone();
    let subscriber = Arc::new(HarnessSubscriber::new(filter, writer));
    // The global default is a one-shot slot owned by `tracing`: when another
    // subscriber already holds it (an embedding host, a test harness), ours
    // is unreachable through the API and no path may be reported for it — a
    // `log = <path>` diagnostic for a file nobody writes is worse than none.
    if tracing::subscriber::set_global_default(Arc::clone(&subscriber)).is_err() {
        return None;
    }
    let installed = claim(Installed::On(subscriber));
    if !rejected.is_empty() {
        // A directive the filter could not parse would otherwise disappear in
        // silence, leaving the process logging something other than what the
        // environment asked for.
        if let Some(Installed::On(subscriber)) = INSTALLED.get() {
            subscriber.report_rejected(&rejected);
        }
    }
    installed
}

/// The log file's path, resolved against the working directory the process
/// started in. The writer opens its file lazily, on whatever directory the
/// emitting thread has at that moment, and `uh-cli` changes it mid-run: a
/// relative directory would land the file, and every rotation of it, somewhere
/// other than the path reported to the caller.
fn log_file(dir: &Path) -> PathBuf {
    std::path::absolute(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .join(LOG_FILE)
}

/// Claim the slot; on a lost race, report what the winner installed.
fn claim(state: Installed) -> Option<PathBuf> {
    let _ = INSTALLED.set(state);
    INSTALLED.get().and_then(Installed::path)
}

/// The log file the process writes to, once the sink is installed.
#[must_use]
pub fn log_path() -> Option<PathBuf> {
    INSTALLED.get().and_then(Installed::path)
}

/// The lines the sink dropped so far (an unwritable log directory, a full
/// disk, a failed rotation), so a caller can tell an empty-looking log from a
/// dead one. Zero until the sink is installed.
#[must_use]
pub fn lost_lines() -> u64 {
    match INSTALLED.get() {
        Some(Installed::On(subscriber)) => subscriber.lost_lines(),
        _ => 0,
    }
}
