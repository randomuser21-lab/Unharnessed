//! A test-only tracing sink: what a test needs to assert that a loss was
//! *logged*, not only returned.
//!
//! P1-A is about silence: a row skipped at load or a dead `parent_id` must be
//! named in the log, so the assertion has to be on the event, not on a count.
//!
//! This is a plain [`tracing::Subscriber`] (no extra dependency) installed ONCE
//! as the process-global default by [`capture`], which then reports the events
//! logged during its body.
//!
//! It is global rather than scope-local on purpose. `dispatcher::with_default`
//! does not rebuild the callsite interest cache, and that cache is what decides
//! whether an event is even built: a callsite first reached while no subscriber
//! was installed is cached `Interest::never` for the whole process, so a scoped
//! capture sees nothing unless it forces a rebuild — and concurrent scoped
//! rebuilds from the other test threads then undo each other. One global
//! subscriber makes the decision stable, and `capture` only has to mark a
//! sequence number. Events from tests running in parallel can land in the
//! window; every assertion on this sink looks for a specific event name plus a
//! specific id, so a stray line cannot make one pass.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

#[derive(Default)]
struct Sink {
    /// `(sequence, one line per event)`; bounded so a long test run cannot
    /// grow it without limit.
    events: Mutex<Vec<(u64, String)>>,
    next: AtomicU64,
}

const KEPT_EVENTS: usize = 512;

#[derive(Default)]
struct Fields {
    pairs: Vec<String>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.pairs.push(format!("{}={value:?}", field.name()));
    }
}

impl Subscriber for Sink {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut line = event.metadata().target().to_string();
        for pair in fields.pairs {
            line.push(' ');
            line.push_str(&pair);
        }
        let sequence = self.next.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut events) = self.events.lock() {
            events.push((sequence, line));
            if events.len() > KEPT_EVENTS {
                events.remove(0);
            }
        }
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

fn sink() -> &'static Arc<Sink> {
    static SINK: OnceLock<Arc<Sink>> = OnceLock::new();
    SINK.get_or_init(|| {
        let sink = Arc::new(Sink::default());
        // A second library test setting the global default would win here; none
        // does, and a failure only means the assertion below sees no events.
        if tracing::subscriber::set_global_default(Arc::clone(&sink)).is_ok() {
            tracing::callsite::rebuild_interest_cache();
        }
        sink
    })
}

/// Run `body` and return its result with every event logged while it ran, one
/// `target field=value ...` line per event.
pub(crate) fn capture<R>(body: impl FnOnce() -> R) -> (R, Vec<String>) {
    let sink = sink();
    let mark = sink.next.load(Ordering::SeqCst);
    let result = body();
    let events = sink.events.lock().map_or_else(
        |_| Vec::new(),
        |events| {
            events
                .iter()
                .filter(|(sequence, _)| *sequence >= mark)
                .map(|(_, line)| line.clone())
                .collect()
        },
    );
    (result, events)
}
