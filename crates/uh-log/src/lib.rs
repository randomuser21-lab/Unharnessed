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
//!   the operation being logged is unaffected.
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

use std::fmt::Debug;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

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

/// `UNHARNESSED_LOG_MAX_ARCHIVES`: how many archives a rotation reads back
/// before resuming the live file (the retention is `ENV_LOG_KEEP`).
const ENV_LOG_MAX_ARCHIVES: &str = "UNHARNESSED_LOG_MAX_ARCHIVES";

/// The rotation cap (the TS `AGENT_LOG_MAX_BYTES`).
const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// How many archives a rotation keeps (`.1` .. `.keep`, oldest first).
const KEEP: u32 = 5;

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
    install(Arc::new(HarnessSubscriber {
        filter,
        writer: Arc::new(Writer::new(dir.join(LOG_FILE))),
        spans: Mutex::new(HashMap::new()),
        next_span_id: AtomicU64::new(0),
    }))
}

/// Install the sink with an explicit rotation cap and archive count: the seam
/// the E2E rotation check drives without writing 20 MiB.
#[must_use]
pub fn init_in_with(dir: &Path, max_bytes: u64, keep: u32) -> Option<PathBuf> {
    let filter = Filter::parse(&std::env::var(ENV_LOG).unwrap_or_else(|_| "info".to_string()));
    if filter.is_off() {
        return None;
    }
    install(Arc::new(HarnessSubscriber {
        filter,
        writer: Arc::new(Writer::with_limits(dir.join(LOG_FILE), max_bytes, keep)),
        spans: Mutex::new(HashMap::new()),
        next_span_id: AtomicU64::new(0),
    }))
}

/// Publish the subscriber, unless one is already installed. A second global
/// default is impossible; keep the first sink and report its path so the
/// caller's diagnostics stay truthful.
fn install(subscriber: Arc<HarnessSubscriber>) -> Option<PathBuf> {
    if SUBSCRIBER.set(Arc::clone(&subscriber)).is_err() {
        return SUBSCRIBER
            .get()
            .map(|installed| installed.writer.path.clone());
    }
    // A test harness that installed its own subscriber keeps it: the global
    // default is a one-shot slot and must never panic here.
    let _ = tracing::subscriber::set_global_default(subscriber);
    SUBSCRIBER
        .get()
        .map(|installed| installed.writer.path.clone())
}

/// The log file the process writes to, once the sink is installed.
#[must_use]
pub fn log_path() -> Option<PathBuf> {
    SUBSCRIBER
        .get()
        .map(|installed| installed.writer.path.clone())
}

// ---------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------

/// The parsed `UNHARNESSED_LOG` value: a default level plus per-target
/// overrides.
#[derive(Debug)]
struct Filter {
    default: LevelFilter,
    directives: Vec<(String, LevelFilter)>,
}

impl Filter {
    fn parse(spec: &str) -> Self {
        let mut default = None;
        let mut directives = Vec::new();
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((target, level)) = part.split_once('=') {
                if let Some(level) = parse_level(level.trim()) {
                    directives.push((target.trim().to_string(), level));
                }
            } else if let Some(level) = parse_level(part) {
                default = Some(level);
            }
        }
        Self {
            default: default.unwrap_or(LevelFilter::INFO),
            directives,
        }
    }

    fn is_off(&self) -> bool {
        self.default == LevelFilter::OFF && self.directives.is_empty()
    }

    /// The most verbose level any entry can produce, the `max_level_hint` the
    /// callsites use to skip work. `off` is the most restrictive filter, not
    /// the most verbose one, so an `off` directive never raises the hint.
    fn max_level(&self) -> LevelFilter {
        let mut max = self.default;
        for (_, level) in &self.directives {
            if *level != LevelFilter::OFF && *level > max {
                max = *level;
            }
        }
        max
    }

    /// The longest matching target prefix wins, so
    /// `info,uh_core::mcp=debug` is `debug` under `uh_core::mcp` and `info`
    /// everywhere else.
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.level_enabled(*metadata.level(), metadata.target())
    }

    /// The same decision on the level and target alone, so the precedence
    /// rules are testable without building a callsite.
    fn level_enabled(&self, level: tracing::Level, target: &str) -> bool {
        let mut best: Option<(usize, LevelFilter)> = None;
        for (prefix, max) in &self.directives {
            let matches = target == prefix
                || (target.len() > prefix.len()
                    && target.starts_with(prefix.as_str())
                    && target.as_bytes()[prefix.len()] == b':');
            if matches && best.is_none_or(|(len, _)| prefix.len() > len) {
                best = Some((prefix.len(), *max));
            }
        }
        level_filter(level) <= best.map_or(self.default, |(_, max)| max)
    }
}

/// `off`/`none`/`0` disable the sink; the level names are case-insensitive.
fn parse_level(value: &str) -> Option<LevelFilter> {
    match value.to_ascii_lowercase().as_str() {
        "off" | "none" | "0" => Some(LevelFilter::OFF),
        "error" | "1" => Some(LevelFilter::ERROR),
        "warn" | "2" => Some(LevelFilter::WARN),
        "info" | "3" => Some(LevelFilter::INFO),
        "debug" | "4" => Some(LevelFilter::DEBUG),
        "trace" | "5" => Some(LevelFilter::TRACE),
        _ => None,
    }
}

fn level_filter(level: tracing::Level) -> LevelFilter {
    match level {
        tracing::Level::ERROR => LevelFilter::ERROR,
        tracing::Level::WARN => LevelFilter::WARN,
        tracing::Level::INFO => LevelFilter::INFO,
        tracing::Level::DEBUG => LevelFilter::DEBUG,
        tracing::Level::TRACE => LevelFilter::TRACE,
    }
}

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// The append-only file: opened on the first record, rotated by the byte
/// counter, one `write_all` per line.
struct Writer {
    path: PathBuf,
    file: Mutex<Option<Arc<File>>>,
    bytes: AtomicU64,
    max_bytes: u64,
    keep: u32,
}

impl Writer {
    /// The sink with the env-configured cap and archive count.
    fn new(path: PathBuf) -> Self {
        let keep = u32::try_from(env_u64(ENV_LOG_KEEP, u64::from(KEEP))).unwrap_or(u32::MAX);
        Self::with_limits(path, env_u64(ENV_LOG_MAX_BYTES, MAX_BYTES), keep)
    }

    /// The sink with an explicit cap and archive count (tests, E2E seam).
    fn with_limits(path: PathBuf, max_bytes: u64, keep: u32) -> Self {
        Self {
            path,
            file: Mutex::new(None),
            bytes: AtomicU64::new(0),
            max_bytes,
            keep,
        }
    }

    /// Append one line. Every failure is swallowed: a broken log must never
    /// break the operation being logged.
    fn append(&self, line: &str) {
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        let len = line.len() as u64;
        if self.bytes.fetch_add(len, Ordering::Relaxed) + len > self.max_bytes {
            self.rotate(&mut guard);
        }
        if guard.is_none() && !self.open(&mut guard) {
            return;
        }
        let Some(file) = guard.as_ref() else {
            return;
        };
        let mut handle = &**file;
        let _ = handle.write_all(line.as_bytes());
    }

    /// Open the log, creating its directory. `false` when it stays closed.
    fn open(&self, guard: &mut Option<Arc<File>>) -> bool {
        if let Some(parent) = self.path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(file) => {
                let size = file.metadata().map_or(0, |meta| meta.len());
                *guard = Some(Arc::new(file));
                // A restart must not re-rotate the archives it inherits: the
                // counter resumes at the size the archives already occupy,
                // capped so a huge history cannot delay the first rotation
                // forever.
                let archives = env_u64(ENV_LOG_MAX_ARCHIVES, u64::from(self.keep));
                let mut inherited: u64 = 0;
                for index in 1..=archives {
                    let Some(slot) = u32::try_from(index).ok() else {
                        break;
                    };
                    inherited = inherited.saturating_add(
                        std::fs::metadata(self.archive(slot)).map_or(0, |meta| meta.len()),
                    );
                }
                self.bytes.store(
                    size.saturating_add(inherited).min(self.max_bytes),
                    Ordering::Relaxed,
                );
                true
            }
            Err(_) => false,
        }
    }

    /// Move the full log to the next numbered archive (`.1` newest, `.keep`
    /// oldest) and drop the one past the retention. A failed rotation keeps
    /// appending: the log is never lost, only capped.
    fn rotate(&self, guard: &mut Option<Arc<File>>) {
        *guard = None;
        for index in (1..=self.keep).rev() {
            let from = self.archive(index - 1);
            let to = self.archive(index);
            if index == self.keep {
                // The oldest slot is dropped, not renamed onto: the rename
                // fails on Windows when the destination exists.
                let _ = std::fs::remove_file(&to);
            }
            if from.exists() && std::fs::rename(&from, &to).is_err() {
                break;
            }
        }
        self.bytes.store(0, Ordering::Relaxed);
    }

    /// The archive path for a generation: `harness.jsonl.1` .. `.keep`, and
    /// `harness.jsonl.0` for the live file.
    fn archive(&self, index: u32) -> PathBuf {
        if index == 0 {
            return self.path.clone();
        }
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
}

/// A non-negative `u64` env override, or the default when unset or bogus.
fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

/// A span the sink is timing: its name, its fields, and when it opened.
struct SpanData {
    name: String,
    fields: Map<String, Value>,
    start: Instant,
}

/// The process-wide subscriber: filter the event, serialize its fields.
struct HarnessSubscriber {
    filter: Filter,
    writer: Arc<Writer>,
    /// Open spans, keyed by the id handed to `tracing`, for the close event.
    spans: Mutex<HashMap<u64, SpanData>>,
    /// Source of unique span ids (the sink mints them; `tracing` echoes them).
    next_span_id: AtomicU64,
}

impl Subscriber for HarnessSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.filter.enabled(metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.filter.max_level())
    }

    fn new_span(&self, span: &Attributes<'_>) -> Id {
        // Mint a unique id and remember the span so `try_close` can emit its
        // latency: the `#[tracing::instrument]` sites are otherwise lost.
        let id = self.next_span_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut fields = Map::new();
        span.record(&mut Visitor(&mut fields));
        self.spans.lock().unwrap().insert(
            id,
            SpanData {
                name: span.metadata().name().to_string(),
                fields,
                start: Instant::now(),
            },
        );
        Id::from_u64(id)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        // Parameter values arrive here after `new_span`; fold them in.
        let mut spans = self.spans.lock().unwrap();
        let Some(data) = spans.get_mut(&span.into_u64()) else {
            return;
        };
        values.record(&mut Visitor(&mut data.fields));
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn try_close(&self, id: Id) -> bool {
        // The span's last reference is gone: emit one `span_end` line with
        // its duration, then report the span as closed.
        let Some(data) = self.spans.lock().unwrap().remove(&id.into_u64()) else {
            return false;
        };
        let mut entry = Map::new();
        entry.insert("ts".to_string(), Value::String(timestamp()));
        entry.insert("event".to_string(), Value::String("span_end".to_string()));
        entry.insert("name".to_string(), Value::String(data.name));
        entry.insert(
            "duration_ms".to_string(),
            Value::from(data.start.elapsed().as_secs_f64() * 1000.0),
        );
        for (key, value) in data.fields {
            if !is_reserved(&key) {
                entry.insert(key, value);
            }
        }
        if let Ok(mut line) = serde_json::to_string(&Value::Object(entry)) {
            line.push('\n');
            self.writer.append(&line);
        }
        true
    }

    fn event(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        if !self.filter.enabled(metadata) {
            return;
        }
        let mut fields = Map::new();
        event.record(&mut Visitor(&mut fields));
        let mut entry = Map::new();
        entry.insert("ts".to_string(), Value::String(timestamp()));
        entry.insert(
            "level".to_string(),
            Value::String(metadata.level().as_str().to_ascii_lowercase()),
        );
        entry.insert(
            "target".to_string(),
            Value::String(metadata.target().to_string()),
        );
        if let Some(message) = fields.get("message") {
            entry.insert("msg".to_string(), Value::String(render(message)));
        }
        entry.insert("pid".to_string(), Value::from(std::process::id()));
        entry.insert(
            "file".to_string(),
            Value::String(metadata.file().unwrap_or("<unknown>").to_string()),
        );
        entry.insert(
            "line".to_string(),
            Value::from(metadata.line().unwrap_or(0)),
        );
        for (key, value) in fields {
            if is_reserved(&key) {
                continue;
            }
            entry.insert(key, value);
        }
        let Ok(mut line) = serde_json::to_string(&Value::Object(entry)) else {
            return;
        };
        line.push('\n');
        self.writer.append(&line);
    }
}

/// The sink owns these keys; a caller field of the same name never shadows
/// them.
fn is_reserved(key: &str) -> bool {
    matches!(
        key,
        "ts" | "level" | "target" | "msg" | "pid" | "file" | "line"
    )
}

fn render(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The event's fields. `record_debug` covers the `message` field (recorded as
/// `format_args!`) and every non-primitive value.
struct Visitor<'a>(&'a mut Map<String, Value>);

impl Visit for Visitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0.insert(
            field.name().to_string(),
            Value::String(format!("{value:?}")),
        );
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0
            .insert(field.name().to_string(), Value::String(value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), Value::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }
}

// ---------------------------------------------------------------------------
// Timestamp
// ---------------------------------------------------------------------------

/// The ISO-8601 UTC millisecond stamp the TS sink writes
/// (`new Date().toISOString()`): `YYYY-MM-DDTHH:MM:SS.mmmZ`.
fn timestamp() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    format_iso(millis)
}

fn format_iso(millis: u128) -> String {
    let total_seconds = millis / 1000;
    let days = total_seconds / 86_400;
    let seconds_of_day = total_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let millis_part = millis % 1000;
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis_part:03}Z",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(days: u128) -> (u128, u128, u128) {
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let (month, year_delta) = if month_prime < 10 {
        (month_prime + 3, 0)
    } else {
        (month_prime - 9, 1)
    };
    (year + year_delta, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_defaults_to_info_and_honours_off() {
        assert_eq!(Filter::parse("").default, LevelFilter::INFO);
        assert_eq!(Filter::parse("trace").default, LevelFilter::TRACE);
        assert!(Filter::parse("off").is_off());
        assert!(!Filter::parse("bogus").is_off());
    }

    #[test]
    fn filter_longest_target_prefix_wins() {
        let filter = Filter::parse("info,uh_core::mcp=debug");
        assert!(filter.level_enabled(tracing::Level::DEBUG, "uh_core::mcp"));
        assert!(filter.level_enabled(tracing::Level::DEBUG, "uh_core::mcp::manager"));
        assert!(!filter.level_enabled(tracing::Level::DEBUG, "uh_core::session"));
        assert!(filter.level_enabled(tracing::Level::INFO, "uh_core::session"));
    }

    #[test]
    fn max_level_ignores_off_directives() {
        assert_eq!(
            Filter::parse("info,uh_core=off").max_level(),
            LevelFilter::INFO
        );
        assert_eq!(
            Filter::parse("info,uh_core=debug").max_level(),
            LevelFilter::DEBUG
        );
        assert_eq!(
            Filter::parse("off,uh_core=debug").max_level(),
            LevelFilter::DEBUG
        );
    }

    #[test]
    fn iso_stamp_is_utc_epoch() {
        assert_eq!(format_iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
    }
}
