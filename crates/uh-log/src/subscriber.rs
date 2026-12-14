//! The process-wide [`tracing::Subscriber`]: filter the event, serialize its
//! fields, and time the spans it opens.

use std::collections::HashMap;
use std::fmt::Debug;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

use crate::filter::Filter;
use crate::timestamp::timestamp;
use crate::writer::Writer;

/// How many spans the sink keeps open at once. An open span holds its name
/// and its fields in the process-wide map until `try_close`; a handle that is
/// never dropped (forgotten, parked in a static, leaked by a future that is
/// dropped mid-flight) would otherwise pin that memory for the life of the
/// process. Past the cap the oldest open span is forgotten: it loses its
/// `span_end` instead of growing the sink without bound.
const MAX_OPEN_SPANS: usize = 4096;

/// A span the sink is timing: its name, its fields, and when it opened.
struct SpanData {
    name: String,
    fields: Map<String, Value>,
    start: Instant,
    /// How many live handles `tracing` holds on this span. `new_span` opens
    /// it with one, `clone_span` adds one per clone, `try_close` drops one:
    /// only the last drop emits the `span_end`.
    refs: u64,
}

/// The process-wide subscriber: filter the event, serialize its fields.
pub(crate) struct HarnessSubscriber {
    filter: Filter,
    writer: Arc<Writer>,
    /// Open spans, keyed by the id handed to `tracing`, for the close event.
    spans: Mutex<HashMap<u64, SpanData>>,
    /// Source of unique span ids (the sink mints them; `tracing` echoes them).
    next_span_id: AtomicU64,
}

impl HarnessSubscriber {
    /// The sink over a filter and its file.
    pub(crate) fn new(filter: Filter, writer: Arc<Writer>) -> Self {
        Self {
            filter,
            writer,
            spans: Mutex::new(HashMap::new()),
            next_span_id: AtomicU64::new(0),
        }
    }

    /// The log file this sink writes to.
    pub(crate) fn path(&self) -> PathBuf {
        self.writer.path.clone()
    }

    /// The lines the file sink dropped.
    pub(crate) fn lost_lines(&self) -> u64 {
        self.writer.lost_lines()
    }

    /// Report the directives the filter could not parse, as one warning line.
    /// The sink writes to a file only and is installed before anything else
    /// can report it, so the log itself is the only channel for a mistyped
    /// `UNHARNESSED_LOG`.
    pub(crate) fn report_rejected(&self, rejected: &[String]) {
        let mut entry = Map::new();
        entry.insert("ts".to_string(), Value::String(timestamp()));
        entry.insert("level".to_string(), Value::String("warn".to_string()));
        entry.insert("target".to_string(), Value::String("uh_log".to_string()));
        entry.insert(
            "event".to_string(),
            Value::String("log_config_rejected".to_string()),
        );
        entry.insert(
            "rejected".to_string(),
            Value::Array(rejected.iter().cloned().map(Value::String).collect()),
        );
        let Ok(mut line) = serde_json::to_string(&Value::Object(entry)) else {
            return;
        };
        line.push('\n');
        self.writer.append(&line);
    }

    /// The open spans. A panic under the lock (a caller's `Debug` that
    /// panicked while its fields were being recorded) poisons the mutex; the
    /// map is still consistent — only the entry being filled is partial — so
    /// the poison is recovered instead of turning every later span operation
    /// into a panic of its own.
    fn spans(&self) -> MutexGuard<'_, HashMap<u64, SpanData>> {
        self.spans.lock().unwrap_or_else(PoisonError::into_inner)
    }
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
        // Ids start at 1 and only ever grow. The wrap is unreachable in
        // practice (2^64 spans), but the sink must not be the one place that
        // panics inside the code it is logging: arithmetic wraps, and the 0
        // that `Id::from_u64` rejects is skipped.
        let id = self
            .next_span_id
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
            .max(1);
        let fields = visit(|visitor| span.record(visitor));
        let mut spans = self.spans();
        if spans.len() >= MAX_OPEN_SPANS {
            // The ids are monotonic, so the smallest one is the span that has
            // been open the longest: the best candidate for a leaked handle.
            if let Some(oldest) = spans.keys().copied().min() {
                spans.remove(&oldest);
            }
        }
        spans.insert(
            id,
            SpanData {
                name: span.metadata().name().to_string(),
                fields,
                start: Instant::now(),
                refs: 1,
            },
        );
        Id::from_u64(id)
    }

    fn record(&self, span: &Id, values: &Record<'_>) {
        // Parameter values arrive here after `new_span`; fold them in. The
        // caller's `Debug` impls run before the lock is taken: they are
        // arbitrary code (slow, re-entrant, panicking) and the sink is shared
        // by the whole process.
        let recorded = visit(|visitor| values.record(visitor));
        let mut spans = self.spans();
        if let Some(data) = spans.get_mut(&span.into_u64()) {
            data.fields.extend(recorded);
        }
    }

    fn clone_span(&self, id: &Id) -> Id {
        // A cloned handle (`Span::clone`, a span carried into another task)
        // outlives the handle it came from: the sink must not close the span
        // on the first drop, or the remaining clone loses its fields and the
        // `span_end` reports a truncated duration.
        if let Some(data) = self.spans().get_mut(&id.into_u64()) {
            data.refs = data.refs.saturating_add(1);
        }
        id.clone()
    }

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}

    fn try_close(&self, id: Id) -> bool {
        // One handle was dropped. Until the last one goes the span stays open:
        // report it as still alive so `tracing` does not treat the span as
        // closed while a clone can still record into it.
        let data = {
            let mut spans = self.spans();
            let Some(data) = spans.get_mut(&id.into_u64()) else {
                return false;
            };
            data.refs = data.refs.saturating_sub(1);
            if data.refs > 0 {
                return false;
            }
            let Some(data) = spans.remove(&id.into_u64()) else {
                return false;
            };
            data
        };
        // The span's last reference is gone: emit one `span_end` line with
        // its duration, then report the span as closed.
        // The span's own fields go in first and the sink's keys last:
        // `serde_json::Map::insert` replaces, so a span field named `event`,
        // `name` or `duration_ms` would otherwise rewrite the line's own
        // discriminator, its span name or its duration.
        let mut entry = Map::new();
        for (key, value) in data.fields {
            if !is_reserved(&key) {
                entry.insert(key, value);
            }
        }
        entry.insert("ts".to_string(), Value::String(timestamp()));
        entry.insert("event".to_string(), Value::String("span_end".to_string()));
        entry.insert("name".to_string(), Value::String(data.name));
        entry.insert(
            "duration_ms".to_string(),
            Value::from(data.start.elapsed().as_secs_f64() * 1000.0),
        );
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
        let fields = visit(|visitor| event.record(visitor));
        let mut entry = Map::new();
        entry.insert("ts".to_string(), Value::String(timestamp()));
        entry.insert(
            "level".to_string(),
            Value::String(level_name(*metadata.level()).to_string()),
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
            if is_event_reserved(&key) {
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

/// The event line's `level`, lowercase. `Level::as_str` is upper case and
/// lowercasing it allocated a `String` on every event written by the emitting
/// thread.
fn level_name(level: tracing::Level) -> &'static str {
    match level {
        tracing::Level::ERROR => "error",
        tracing::Level::WARN => "warn",
        tracing::Level::INFO => "info",
        tracing::Level::DEBUG => "debug",
        tracing::Level::TRACE => "trace",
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

/// The event line's keys, plus the `message` field the sink already folded
/// into `msg`: keeping it too would put the same text in every line twice.
fn is_event_reserved(key: &str) -> bool {
    key == "message" || is_reserved(key)
}

/// Record one set of fields under a panic guard. Every value goes through the
/// caller's `Debug` impl, so a debug that panics must not take the emitting
/// thread (or the rest of the record) down with it: the fields visited before
/// the panic are kept and the rest are dropped. The mutex is not held here, so
/// no poison reaches the sink from this path.
///
/// The panic message itself still reaches stderr through the default hook; the
/// sink cannot suppress another thread's hook without a global, racy swap.
fn visit(record: impl FnOnce(&mut Visitor<'_>)) -> Map<String, Value> {
    let mut fields = Map::new();
    let _ = catch_unwind(AssertUnwindSafe(|| record(&mut Visitor(&mut fields))));
    fields
}

fn render(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The longest field value the sink keeps, in bytes. A value is whatever the
/// caller passed (`#[instrument]` fields carry whole payloads — an ipython
/// tool's source, a prompt), it is held for the span's lifetime and written on
/// a single line, so past this bound it is cut and marked.
const MAX_FIELD_BYTES: usize = 4096;

/// Cut a formatted value to [`MAX_FIELD_BYTES`] on a character boundary.
fn bounded(mut text: String) -> String {
    if text.len() <= MAX_FIELD_BYTES {
        return text;
    }
    let mut end = MAX_FIELD_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("...(truncated)");
    text
}

/// The event's fields. `record_debug` covers the `message` field (recorded as
/// `format_args!`) and every non-primitive value.
struct Visitor<'a>(&'a mut Map<String, Value>);

/// Whether a field name looks like it carries a secret. The sink is
/// defense-in-depth: current callsites log no credential values, but a
/// future `#[instrument]` field (or a `?value` Debug dump) named like a
/// secret must not land in the on-disk log verbatim. Counts keep their
/// names (`input_tokens`, `token_count`) and are not redacted; a bare
/// `token` or `*_token` is a credential until proven otherwise.
fn is_secret_field(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "token" || lower.ends_with("_token") || lower.ends_with("-token") {
        return true;
    }
    [
        "secret",
        "password",
        "passwd",
        "apikey",
        "api_key",
        "api-key",
        "authorization",
        "credential",
        "private_key",
        "access_key",
        "bearer",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// The redacted stand-in stored for a secret-looking field.
const REDACTED: &str = "<redacted>";

impl Visitor<'_> {
    /// Record a redaction for `field` when its name looks secret-bearing.
    /// Returns `true` when the real value was suppressed (for `record_debug`
    /// this also skips running the caller's `Debug` impl at all).
    fn redact(&mut self, field: &Field) -> bool {
        if is_secret_field(field.name()) {
            self.0
                .insert(field.name().to_string(), Value::String(REDACTED.to_string()));
            return true;
        }
        false
    }
}

impl Visit for Visitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if self.redact(field) {
            return;
        }
        self.0.insert(
            field.name().to_string(),
            Value::String(bounded(format!("{value:?}"))),
        );
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if self.redact(field) {
            return;
        }
        self.0.insert(
            field.name().to_string(),
            Value::String(bounded(value.to_string())),
        );
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if self.redact(field) {
            return;
        }
        self.0.insert(field.name().to_string(), Value::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if self.redact(field) {
            return;
        }
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        if self.redact(field) {
            return;
        }
        self.0.insert(field.name().to_string(), Value::from(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if self.redact(field) {
            return;
        }
        // `Value::from(f64)` turns NaN and ±infinity into `null`, which a
        // reader cannot tell from a field that was never recorded.
        let value = if value.is_finite() {
            Value::from(value)
        } else {
            Value::String(value.to_string())
        };
        self.0.insert(field.name().to_string(), value);
    }
}

#[cfg(test)]
mod tests {
    use super::is_secret_field;

    #[test]
    fn secret_field_names_are_redacted_but_counts_are_not() {
        for name in [
            "api_key",
            "apiKey",
            "API_KEY",
            "client_secret",
            "password",
            "passwd",
            "authorization",
            "auth_token",
            "access-token",
            "token",
            "credential",
            "private_key",
            "bearer",
        ] {
            assert!(is_secret_field(name), "{name} should look secret-bearing");
        }
        for name in [
            "input_tokens",
            "output_tokens",
            "token_count",
            "total_tokens",
            "provider",
            "model",
            "message",
            "duration_ms",
        ] {
            assert!(!is_secret_field(name), "{name} is a count/metadata name");
        }
    }
}
