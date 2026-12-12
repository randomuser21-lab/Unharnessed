//! The print run's json event surface: the `session_action_update` phase
//! frames and the durable-row `message_start`/`message_end` pairs the
//! print driver streams for session commands (the TS wire-event surface).

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use uh_types::session::CustomMessage;

/// Where the run's json events go: stdout in json mode, nowhere in text mode
/// (text mode's surface is the durable rows), a captured buffer in tests.
pub(crate) type EventSink = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;

/// The sink for a run in `json_mode`: the product's stdout, or the no-op that
/// keeps text mode quiet. The output mode is decided here, once, so the
/// emitters stream their events instead of each re-testing the flag.
pub(crate) fn event_sink(json_mode: bool) -> EventSink {
    if json_mode {
        Arc::new(|event: &Value| {
            crate::stdout_line(&event.to_string());
        })
    } else {
        Arc::new(|_: &Value| {})
    }
}

/// The print run's event surface: the action-phase frames and the durable
/// row pairs the session-command path streams.
pub(crate) struct PrintSurface {
    sink: EventSink,
    /// The last `session_action_update` snapshot emitted (TS `_emitQueueUpdate`
    /// stays silent on an unchanged projection).
    last_action_snapshot: Mutex<Value>,
}

impl PrintSurface {
    pub(crate) fn new(json_mode: bool) -> Self {
        Self {
            sink: event_sink(json_mode),
            last_action_snapshot: Mutex::new(Value::Null),
        }
    }

    /// A surface with an explicit event sink (json-mode verifiers; the
    /// product path always uses [`PrintSurface::new`]).
    #[cfg(test)]
    pub(crate) fn with_sink(sink: EventSink) -> Self {
        Self {
            sink,
            last_action_snapshot: Mutex::new(Value::Null),
        }
    }

    /// One JSON event, to the sink (which decides whether it is written).
    pub(crate) fn emit(&self, event: &Value) {
        (self.sink)(event);
    }

    /// The queue snapshot frame (TS `getSessionActionSnapshot` ->
    /// `_emitQueueUpdate`): an unchanged projection stays silent.
    async fn emit_action_snapshot(&self, snapshot: Value) {
        let mut last = self.last_action_snapshot.lock().await;
        if *last == snapshot {
            return;
        }
        *last = snapshot.clone();
        drop(last);
        self.emit(&json!({ "type": "session_action_update", "actions": snapshot }));
    }

    /// The `session_command` action's phase frame (TS
    /// `_executeSelectedSessionCommand`'s `preparing`/`running`
    /// transitions: the snapshot's `active` entry, kind `session_command`).
    pub(crate) async fn emit_command_phase(&self, phase: &str, label: &str) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "session_command", "phase": phase, "label": label },
        }))
        .await;
    }

    /// The empty-projection idle frame (a settled command that scheduled
    /// nothing; TS `_emitQueueUpdate` with the empty queue).
    pub(crate) async fn emit_queue_idle(&self) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
        }))
        .await;
    }

    /// One durable row's `message_start`/`message_end` pair on the stream
    /// (rows appended outside the agent loop — the session-command echo,
    /// result, and status rows).
    pub(crate) fn emit_row_pair(&self, row: &CustomMessage) {
        let value = crate::print_rows::custom_row_wire_value(row);
        for event_type in ["message_start", "message_end"] {
            self.emit(&json!({ "type": event_type, "message": value }));
        }
    }
}
