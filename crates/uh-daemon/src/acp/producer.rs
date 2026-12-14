//! The sole producer of ACP `session/update` notifications for one session.
//!
//! ACP notifications are asynchronous, so assigning an id at each call site
//! is insufficient: detached calls can be observed out of order. This
//! producer serializes publication and stamps the *delivered* order:
//! a strictly increasing `eventSequence` per connection, the
//! `promptTurnId` allocated at prompt admission, and a phase
//! (ordinary work / response boundary / terminal quiescence). Updates
//! published before the `session/new` response is queued are held in a
//! buffer and released after it, so no session-scoped update can precede
//! the admission response.
//!
//! # Backpressure policy
//!
//! The write queue is **bounded** ([`FRAME_QUEUE_CAPACITY`]). Every send
//! is a non-blocking `try_send` performed while the producer's state lock
//! is held: a client that stops reading must never freeze every publisher,
//! so a full queue drops the frame explicitly in O(1) and reports `false`
//! rather than awaiting capacity under the lock. The trade-off is a gap in
//! the stream instead of a stalled turn; a `false` return on a
//! response-boundary / terminal-quiescence frame fails the prompt (callers
//! bail), which is preferable to an unbounded freeze. Stamping and delivery
//! stay in one critical section, so the strictly increasing sequence is
//! also the *delivered* order and the startup handshake (held updates
//! behind the admission response) is preserved. The short admission buffer
//! has its own bound
//! ([`HELD_FRAME_LIMIT`]); if it is ever exceeded, the oldest ordinary
//! held frame is discarded rather than letting admission grow without
//! limit — boundary/terminal frames are never discarded.
//!
//! # Connection-scoped counters
//!
//! [`ConnectionCounters`] is owned by the connection, not by a session.
//! `session/close` fences the producer and a replacement `session/new`
//! builds a new producer, so reusing the counters keeps both
//! `eventSequence` and `promptTurnId` strictly increasing for the whole
//! connection (see [`UpdateProducer::with_counters`]).

use std::collections::HashMap;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};

use super::events::{acp_updates_for_event, AcpEngineEvent, MappingState};
use super::jsonrpc;
use super::meta::{
    unharnessed_meta, UnharnessedEventPhase, UnharnessedOutcome, UnharnessedSessionMeta,
    UNHARNESSED_META_NAMESPACE, UNREADABLE_META_FIELD,
};
use super::types::AcpSessionUpdate;
use serde_json::{json, Value};

/// Maximum number of frames waiting in the shared write queue. A full
/// queue drops the frame for a steady-state publisher (see the module
/// docs); only [`UpdateProducer::publish_replay_many`] waits for capacity.
pub const FRAME_QUEUE_CAPACITY: usize = 256;

/// Maximum number of updates held before the `session/new` response is
/// queued. Admission normally holds only a handful; this bound keeps a
/// pathological pre-admission burst from growing without limit.
pub const HELD_FRAME_LIMIT: usize = 64;

// How updates leave the producer: a **bounded**, ordered write queue
// shared with the response writer, so responses and notifications
// interleave in publication order. A full queue blocks the sender. See
// [`FrameSink`].

/// The reading half of the shared write queue.
pub type FrameStream = tokio::sync::mpsc::Receiver<Value>;

/// The write half of the shared queue, as every handler sees it.
///
/// A plain `Value` frame is a notification (or any other server-initiated
/// frame); a response frame built by `jsonrpc::response` /
/// `jsonrpc::error_response` also carries the response value the SDK
/// connection needs to answer the request. [`FrameSink::send_response`]
/// parks that value so the connection's writer can hand it to the SDK's
/// responder when the frame reaches the head of the queue, keeping
/// responses and `session/update` notifications in publication order.
#[derive(Clone)]
pub struct FrameSink {
    inner: tokio::sync::mpsc::Sender<Value>,
    pending: Option<Arc<tokio::sync::Mutex<HashMap<String, Value>>>>,
}

impl FrameSink {
    /// A sink that only queues frames (tests and beds that answer nothing).
    pub fn new(inner: tokio::sync::mpsc::Sender<Value>) -> Self {
        Self {
            inner,
            pending: None,
        }
    }

    /// The sink the SDK connection serves: response values are parked here.
    pub fn with_pending(
        inner: FrameSink,
        pending: Arc<tokio::sync::Mutex<HashMap<String, Value>>>,
    ) -> Self {
        Self {
            inner: inner.inner,
            pending: Some(pending),
        }
    }

    /// The underlying bounded sender, for the SDK's writer to reserve slots.
    pub fn sender(&self) -> &mpsc::Sender<Value> {
        &self.inner
    }

    /// Queue a server-initiated frame (a notification).
    pub async fn send(
        &self,
        frame: Value,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<Value>> {
        self.inner.send(frame).await
    }

    /// Queue a response frame and park its value for the SDK responder.
    /// A sink without a pending registry (tests) just queues the frame.
    ///
    /// A response is parked *before* the frame is queued, so the writer that
    /// drains the frame always finds the value. A frame the writer already
    /// drained (a handler that answered after the queue moved on) is
    /// delivered immediately instead of being queued twice.
    pub async fn send_response(
        &self,
        frame: Value,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<Value>> {
        let Some(pending) = &self.pending else {
            return self.inner.send(frame).await;
        };
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let value = frame
            .get("result")
            .or_else(|| frame.get("error"))
            .cloned()
            .unwrap_or(Value::Null);
        let key = super::jsonrpc::id_key(&id);
        // A response is queued once: the frame carries the value, and the
        // parked entry is what tells the writer to answer the SDK request.
        if pending.lock().await.insert(key.clone(), value).is_some() {
            return Ok(());
        }
        match self.inner.send(frame).await {
            Ok(()) => Ok(()),
            // The frame never reaches the writer, so its parked value
            // would leak for the connection's life (and a later reuse of
            // the id would be mistaken for a duplicate response).
            Err(error) => {
                pending.lock().await.remove(&key);
                Err(error)
            }
        }
    }
}

/// Build the connection's bounded write queue. The writer task and every
/// response handler share the returned [`FrameSink`]; only the writer owns
/// the returned [`FrameStream`].
pub fn frame_channel() -> (FrameSink, FrameStream) {
    let (inner, rx) = tokio::sync::mpsc::channel(FRAME_QUEUE_CAPACITY);
    (FrameSink::new(inner), rx)
}

/// The connection's publication counters, shared by every session on the
/// connection. Plain atomics are enough: the producer's state mutex
/// serializes the increments that matter for delivery order, and the
/// atomics only keep the values alive across producer replacement.
#[derive(Debug, Default)]
pub struct ConnectionCounters {
    event_sequence: AtomicU64,
    next_prompt_turn_id: AtomicU64,
}

impl ConnectionCounters {
    /// Counters for one connection, both starting at zero (the first
    /// published update is sequence 1, the first prompt is turn 1).
    pub fn new() -> Self {
        Self::default()
    }

    fn next_event_sequence(&self) -> u64 {
        self.event_sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn next_prompt_turn_id(&self) -> u64 {
        self.next_prompt_turn_id.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// Per-session update producer.
pub struct UpdateProducer {
    session_id: String,
    sink: FrameSink,
    /// Shared with the replacement producer on the same connection.
    counters: Arc<ConnectionCounters>,
    /// Streaming correlation state for adapter events published through
    /// [`Self::publish_engine_event`]. One state per session: a fresh
    /// `MappingState` per event would re-allocate assistant message ids
    /// and lose open thinking blocks. The event subscription must use
    /// [`Self::map_event`] so it shares this same state.
    mapping: Mutex<MappingState>,
    state: Mutex<ProducerState>,
}

#[derive(Debug, Default)]
struct ProducerState {
    active_prompt_turn_id: u64,
    admission: AdmissionState,
}

#[derive(Debug, Default)]
struct AdmissionState {
    mode: AdmissionMode,
    /// Updates held while `session/new` has not yet replied. The flag
    /// marks a boundary/terminal frame that must survive the
    /// [`HELD_FRAME_LIMIT`] eviction policy.
    held: Vec<(Value, bool)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum AdmissionMode {
    #[default]
    Buffering,
    Open,
    Closed,
}

/// Stamp the correlation fields onto an update's `_meta.unharnessed` payload.
///
/// The payload is merged, never rebuilt: a producer's own keys (ipython rich
/// output, a command's source) survive a frame, and a payload this daemon
/// cannot read — a corrupt or foreign `_meta.unharnessed`, most plausibly
/// replayed from a session file — is fenced instead of being replaced by a
/// default at every published frame. Only a non-object payload, which has no
/// room for keys, is moved under [`UNREADABLE_META_FIELD`] so the value is
/// still delivered rather than dropped.
fn stamp_correlation(namespace: &mut Value, correlation: &UnharnessedSessionMeta) {
    // `UnharnessedSessionMeta` always serializes to an object (it has no
    // custom serializer); a failure would mean nothing to stamp.
    let Ok(Value::Object(fields)) = serde_json::to_value(correlation) else {
        return;
    };
    if let Value::Object(payload) = namespace {
        payload.extend(fields);
        return;
    }
    let existing = std::mem::replace(namespace, Value::Null);
    let mut payload = serde_json::Map::new();
    if !existing.is_null() {
        tracing::warn!(
            "the _meta.unharnessed payload of a published frame is not an object; \
             it is delivered under {}",
            UNREADABLE_META_FIELD
        );
        payload.insert(UNREADABLE_META_FIELD.to_string(), existing);
    }
    payload.extend(fields);
    *namespace = Value::Object(payload);
}

impl UpdateProducer {
    /// A producer with fresh connection counters. Tests and callers that
    /// own a whole connection can use this; admission on a real
    /// connection must use [`Self::with_counters`] so a replacement
    /// session continues the previous session's sequence and turn ids.
    #[cfg(test)]
    pub fn new(session_id: impl Into<String>, sink: FrameSink) -> Arc<Self> {
        Self::with_counters(session_id, sink, Arc::new(ConnectionCounters::new()))
    }

    /// Build a producer that shares the connection's counters with every
    /// previous and later session on that connection.
    pub fn with_counters(
        session_id: impl Into<String>,
        sink: FrameSink,
        counters: Arc<ConnectionCounters>,
    ) -> Arc<Self> {
        Arc::new(UpdateProducer {
            session_id: session_id.into(),
            sink,
            counters,
            mapping: Mutex::new(MappingState::default()),
            state: Mutex::new(ProducerState::default()),
        })
    }

    /// Allocate the causal turn for an accepted prompt. Called before the
    /// first await of the prompt handler so late events cannot relabel an
    /// update onto the next turn. The counter lives on the connection, so
    /// a replacement session does not restart at turn 1.
    pub async fn begin_prompt(&self) -> u64 {
        // Take the counter *under* the state lock: the last allocation to
        // take the lock must also be the one that becomes the active turn.
        let mut state = self.state.lock().await;
        let turn_id = self.counters.next_prompt_turn_id();
        state.active_prompt_turn_id = turn_id;
        turn_id
    }

    /// The turn every non-child update currently belongs to.
    pub async fn active_prompt_turn(&self) -> u64 {
        self.state.lock().await.active_prompt_turn_id
    }

    /// End the prompt turn: after this, connection-scoped updates resume
    /// turn id `0`.
    pub async fn finish_prompt(&self, turn_id: u64) {
        let mut state = self.state.lock().await;
        if state.active_prompt_turn_id == turn_id {
            state.active_prompt_turn_id = 0;
        }
    }

    /// Open admission: the `session/new` response has been queued on the
    /// sink, so held updates may now flow behind it. Returns `false` if
    /// the sink closed while flushing; the gate is still opened so a
    /// later close/fence stays consistent.
    pub async fn commit_session_new_response(&self) -> bool {
        let mut state = self.state.lock().await;
        if state.admission.mode != AdmissionMode::Buffering {
            return true;
        }
        state.admission.mode = AdmissionMode::Open;
        // Flush while still holding the lock that opened admission: the
        // bounded channel preserves FIFO order, so no later publish can
        // slip a higher-sequence frame ahead of a held one. A full queue
        // drops the frame explicitly (O(1)) rather than blocking every
        // publisher behind a client that stopped reading.
        let mut delivered = true;
        for (frame, _) in std::mem::take(&mut state.admission.held) {
            delivered &= self.send(frame);
        }
        delivered
    }

    /// Fence the producer: no further updates are admitted, matching a
    /// closed session until a replacement `session/new` is admitted.
    pub async fn close(&self) {
        let mut state = self.state.lock().await;
        state.admission.mode = AdmissionMode::Closed;
        state.admission.held.clear();
    }

    /// Publish one update with its correlation fields. Returns `false`
    /// when the producer is fenced or the sink is gone; a false boundary
    /// publication fails the prompt (TS reports the same failure).
    /// Buffering returns `true`: the frame is retained, not lost.
    pub async fn publish(
        &self,
        update: &AcpSessionUpdate,
        turn_id: u64,
        phase: UnharnessedEventPhase,
        outcome: Option<UnharnessedOutcome>,
    ) -> bool {
        self.publish_many(std::slice::from_ref(update), turn_id, phase, outcome)
            .await
    }

    /// Publish a whole batch under a single lock hold. Used when a caller
    /// must make a compare-and-set and its publication one critical
    /// section and when an adapter event fans
    /// out to several updates: no other publisher can interleave frames
    /// between them. Returns `false` only if the producer is fenced or
    /// the sink is gone; `true` with all frames held pre-admission.
    pub async fn publish_many(
        &self,
        updates: &[AcpSessionUpdate],
        turn_id: u64,
        phase: UnharnessedEventPhase,
        outcome: Option<UnharnessedOutcome>,
    ) -> bool {
        self.publish_many_inner(updates, turn_id, phase, outcome, false)
            .await
    }

    /// Publish a whole batch under a single lock hold, **awaiting** capacity
    /// instead of dropping on a full queue.
    ///
    /// For `session/load`'s replay only: it reconstructs a whole
    /// conversation in one pass — thousands of frames in milliseconds,
    /// before the client has settled — so the steady-state policy would
    /// leave the loaded conversation truncated. The wait is safe there
    /// because the replay runs before any turn is admitted: no other
    /// publisher can be frozen behind it, and a client that never reads
    /// stalls `session/load` exactly as it already stalls the response that
    /// follows.
    pub async fn publish_replay_many(&self, updates: &[AcpSessionUpdate], turn_id: u64) -> bool {
        self.publish_many_inner(updates, turn_id, UnharnessedEventPhase::Event, None, true)
            .await
    }

    async fn publish_many_inner(
        &self,
        updates: &[AcpSessionUpdate],
        turn_id: u64,
        phase: UnharnessedEventPhase,
        outcome: Option<UnharnessedOutcome>,
        replay: bool,
    ) -> bool {
        let mut state = self.state.lock().await;
        if state.admission.mode == AdmissionMode::Closed {
            return false;
        }
        let mut delivered = true;
        for update in updates {
            let frame = self.correlate(update, turn_id, phase, outcome);
            match state.admission.mode {
                AdmissionMode::Buffering => Self::hold(&mut state, frame, phase),
                AdmissionMode::Open if replay => delivered &= self.send_awaiting(frame).await,
                AdmissionMode::Open => delivered &= self.send(frame),
                AdmissionMode::Closed => unreachable!("checked above; lock is held"),
            }
        }
        delivered
    }

    /// Map one adapter event through the session's persistent streaming
    /// state. The engine subscription and [`Self::publish_engine_event`]
    /// must both call this — never `MappingState::default()` per event.
    pub async fn map_event(&self, event: &AcpEngineEvent) -> Vec<AcpSessionUpdate> {
        let mut mapping = self.mapping.lock().await;
        acp_updates_for_event(event, &mut mapping)
    }

    /// Map and publish one adapter event at a turn, reusing the shared
    /// mapping state and stamping the whole fan-out in one lock hold.
    pub async fn publish_engine_event(&self, event: &AcpEngineEvent, turn_id: u64) -> bool {
        let updates = self.map_event(event).await;
        // One debug line per event, never per streamed delta.
        if !matches!(event, AcpEngineEvent::AssistantDelta { .. }) {
            tracing::debug!(
                event = "acp_event",
                kind = event.kind(),
                count = updates.len()
            );
        }
        self.publish_many(&updates, turn_id, UnharnessedEventPhase::Event, None)
            .await
    }

    /// Retain a frame until admission opens, enforcing
    /// [`HELD_FRAME_LIMIT`]. Ordinary frames are evicted oldest-first;
    /// boundary/terminal frames are never evicted.
    fn hold(state: &mut ProducerState, frame: Value, phase: UnharnessedEventPhase) {
        let critical = !matches!(phase, UnharnessedEventPhase::Event);
        if state.admission.held.len() >= HELD_FRAME_LIMIT {
            let victim = state
                .admission
                .held
                .iter()
                .position(|(_, must_deliver)| !*must_deliver);
            // All held frames are critical: the documented invariant wins
            // over the bound (admission is a startup handshake, not a
            // steady state), so nothing is evicted.
            if let Some(victim) = victim {
                state.admission.held.remove(victim);
            }
        }
        state.admission.held.push((frame, critical));
    }

    /// Stamp the update with its `eventSequence` and namespace payload.
    /// Called with `state` locked so the stamp cannot be reordered against
    /// the send that follows in [`Self::publish`] / [`Self::publish_many`].
    fn correlate(
        &self,
        update: &AcpSessionUpdate,
        turn_id: u64,
        phase: UnharnessedEventPhase,
        outcome: Option<UnharnessedOutcome>,
    ) -> Value {
        let mut value = update.to_bare_value();
        let event_sequence = self.counters.next_event_sequence();
        let correlation = UnharnessedSessionMeta {
            prompt_turn_id: Some(turn_id),
            event_sequence: Some(event_sequence),
            phase: Some(phase),
            outcome,
            ..Default::default()
        };
        // Merge with any namespace payload the update already carries
        // (e.g. ipython rich output): correlation fields are stamped onto
        // the delivered frame, never dropped.
        // Fence instead of panicking: a future passthrough update whose
        // `_meta` is not a namespaced object still ships, just unstamped
        // (or under a fresh namespace), rather than panicking the
        // publisher under the producer lock.
        let Some(object) = value.as_object_mut() else {
            tracing::warn!("session update is not an object; delivering unstamped");
            return jsonrpc::notification(
                "session/update",
                &json!({ "sessionId": self.session_id, "update": value }),
            );
        };
        let meta = object
            .entry("_meta".to_string())
            .or_insert_with(|| unharnessed_meta(&UnharnessedSessionMeta::default()));
        if !meta.is_object() {
            *meta = json!({});
        }
        let namespace = meta
            .as_object_mut()
            .expect("_meta was just made an object")
            .entry(UNHARNESSED_META_NAMESPACE.to_string())
            .or_insert_with(|| json!({}));
        stamp_correlation(namespace, &correlation);
        jsonrpc::notification(
            "session/update",
            &json!({ "sessionId": self.session_id, "update": value }),
        )
    }

    /// Send one frame without ever blocking the producer's state lock.
    ///
    /// The shared write queue is bounded ([`FRAME_QUEUE_CAPACITY`]). A
    /// client that stops reading must never freeze every publisher: a full
    /// queue drops this frame explicitly in O(1) and reports `false`
    /// instead of awaiting capacity while the state lock is held. FIFO
    /// order for the frames that *are* enqueued is preserved, so the
    /// delivered `eventSequence` stays strictly increasing; a dropped frame
    /// only leaves a gap. A `false` return on a response-boundary / terminal
    /// frame fails the prompt (callers bail), which is preferable to an
    /// unbounded freeze.
    fn send(&self, frame: Value) -> bool {
        match self.sink.inner.try_send(frame) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(
                    session = %self.session_id,
                    capacity = FRAME_QUEUE_CAPACITY,
                    "acp write queue full; dropping session/update frame"
                );
                false
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Send one frame, awaiting capacity. Only the `session/load` replay
    /// uses this (see [`Self::publish_replay_many`]); every steady-state
    /// publisher keeps the non-blocking [`Self::send`].
    async fn send_awaiting(&self, frame: Value) -> bool {
        self.sink.inner.send(frame).await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn correlation() -> UnharnessedSessionMeta {
        UnharnessedSessionMeta {
            prompt_turn_id: Some(7),
            event_sequence: Some(11),
            phase: Some(UnharnessedEventPhase::ResponseBoundary),
            outcome: Some(UnharnessedOutcome::Result),
            ..Default::default()
        }
    }

    /// The stamp merges: a producer's own payload keys (ipython rich output,
    /// a command's source) stay on the delivered frame next to the
    /// correlation fields, and the payload is never rebuilt from the typed
    /// struct.
    #[test]
    fn stamping_keeps_the_other_payload_keys() {
        let mut namespace = json!({ "ipython": { "diffs": 2 }, "kind": "tool" });
        stamp_correlation(&mut namespace, &correlation());
        assert_eq!(
            namespace,
            json!({
                "ipython": { "diffs": 2 },
                "kind": "tool",
                "promptTurnId": 7,
                "eventSequence": 11,
                "phase": "responseBoundary",
                "outcome": "result"
            })
        );
    }

    /// A payload the typed shape cannot read (a known key with the wrong
    /// type) used to be replaced by a default at every published frame. It is
    /// fenced: the original value is still delivered, with the correlation
    /// fields stamped beside it.
    #[test]
    fn an_unreadable_payload_is_not_replaced() {
        let mut namespace = json!({ "usage": "not a usage object", "saved": { "sessionId": "s" } });
        stamp_correlation(&mut namespace, &correlation());
        assert_eq!(namespace["usage"], json!("not a usage object"));
        assert_eq!(namespace["saved"], json!({ "sessionId": "s" }));
        assert_eq!(namespace["eventSequence"], json!(11));
    }

    /// A non-object payload has no room for keys: it is delivered under the
    /// fence key instead of being dropped.
    #[test]
    fn a_non_object_payload_is_fenced() {
        let mut namespace = json!("a bare string");
        stamp_correlation(&mut namespace, &correlation());
        assert_eq!(namespace[UNREADABLE_META_FIELD], json!("a bare string"));
        assert_eq!(namespace["promptTurnId"], json!(7));
    }
}
