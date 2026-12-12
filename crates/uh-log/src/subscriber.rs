//! The process-wide [`tracing::Subscriber`]: filter the event, serialize its
//! fields, and time the spans it opens.

use std::collections::HashMap;
use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

use crate::filter::Filter;
use crate::timestamp::timestamp;
use crate::writer::Writer;

/// A span the sink is timing: its name, its fields, and when it opened.
struct SpanData {
    name: String,
    fields: Map<String, Value>,
    start: Instant,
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
        self.spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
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
        let mut spans = self.spans.lock().unwrap_or_else(PoisonError::into_inner);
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
        let Some(data) = self
            .spans
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id.into_u64())
        else {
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
