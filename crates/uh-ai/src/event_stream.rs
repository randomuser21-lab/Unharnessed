//! Assistant message event stream.
//!
//! Ported from `packages/ai/src/utils/event-stream.ts`. The stream carries the
//! provider event protocol: `start` first, then partial updates, terminating
//! with exactly one of `done` (success) or `error` (failure/abort). Producers
//! push events through [`AssistantMessageEventWriter`]; consumers iterate the
//! [`AssistantMessageEventStream`] and can await
//! [`AssistantMessageEventStream::result`].
//!
//! The event type itself is the shared [`AssistantMessageEvent`] from
//! `uh-types` (the wire shape); the helpers below are an extension trait
//! because the type is owned by `uh-types`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwapOption;
use tokio_util::sync::CancellationToken;
use std::task::{Context as TaskContext, Poll, Waker};

use crate::types::{AssistantMessage, AssistantMessageEvent, StopReason};
use serde_json::Map;

/// Provider-side helpers over the shared [`AssistantMessageEvent`] wire enum.
pub trait AssistantMessageEventExt {
    /// Stable event-type name, matching the TS wire `type` tag.
    fn event_type(&self) -> &'static str;
    /// True for the two terminal event kinds.
    fn is_terminal(&self) -> bool;
    /// The final message carried by a terminal event, if any.
    fn terminal_message(&self) -> Option<AssistantMessage>;
}

impl AssistantMessageEventExt for AssistantMessageEvent {
    fn event_type(&self) -> &'static str {
        match self {
            AssistantMessageEvent::Start { .. } => "start",
            AssistantMessageEvent::TextStart { .. } => "text_start",
            AssistantMessageEvent::TextDelta { .. } => "text_delta",
            AssistantMessageEvent::TextEnd { .. } => "text_end",
            AssistantMessageEvent::ThinkingStart { .. } => "thinking_start",
            AssistantMessageEvent::ThinkingDelta { .. } => "thinking_delta",
            AssistantMessageEvent::ThinkingEnd { .. } => "thinking_end",
            AssistantMessageEvent::ToolcallStart { .. } => "toolcall_start",
            AssistantMessageEvent::ToolcallDelta { .. } => "toolcall_delta",
            AssistantMessageEvent::ToolcallEnd { .. } => "toolcall_end",
            AssistantMessageEvent::Done { .. } => "done",
            AssistantMessageEvent::Error { .. } => "error",
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self,
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
        )
    }

    fn terminal_message(&self) -> Option<AssistantMessage> {
        match self {
            AssistantMessageEvent::Done { message, .. } => Some(message.clone()),
            AssistantMessageEvent::Error { error, .. } => Some(error.clone()),
            _ => None,
        }
    }
}

// -- Shared state ------------------------------------------------------------

/// Maximum number of events buffered between the producer and the consumer.
/// A full queue drops the oldest queued delta (see [`Shared::push`]) so
/// memory stays O(capacity) instead of O(events produced); terminal events
/// always pass, preserving termination.
const MAX_QUEUED_EVENTS: usize = 10_000;

/// Maximum approximate snapshot bytes retained across queued events'
/// partials. A [`PartialAssistantMessage`](crate::types::PartialAssistantMessage)
/// snapshot is the whole message so far, so retaining one per unconsumed
/// delta makes a slow consumer hold O(n^2) bytes of one growing output.
/// Past this budget, unconsumed consecutive deltas for a block coalesce
/// into the queued tail (their text concatenates; the tail carries the
/// newest snapshot), bounding retained snapshots to roughly one budget
/// plus the latest snapshot.
const MAX_QUEUED_BYTES: usize = 1024 * 1024;

/// Approximate bytes an event retains in the queue: its delta text plus
/// the text/thinking/tool identity carried by its partial snapshot (or
/// terminal message). String lengths only -- no serialization walk.
fn event_retained_bytes(event: &AssistantMessageEvent) -> usize {
    fn message_bytes(message: &crate::types::AssistantMessage) -> usize {
        message.content.iter().fold(0usize, |acc, block| {
            let len = match block {
                crate::types::AssistantContent::Text(text) => text.text.len(),
                crate::types::AssistantContent::Thinking(thinking) => thinking.thinking.len(),
                crate::types::AssistantContent::ToolCall(tool) => {
                    tool.id.len().saturating_add(tool.name.len())
                }
                crate::types::AssistantContent::Raw(value) => value.to_string().len(),
            };
            acc.saturating_add(len)
        })
    }
    match event {
        AssistantMessageEvent::Start { partial } => message_bytes(partial),
        AssistantMessageEvent::TextStart { partial, .. } => message_bytes(partial),
        AssistantMessageEvent::TextDelta {
            delta, partial, ..
        } => delta.len().saturating_add(message_bytes(partial)),
        AssistantMessageEvent::TextEnd {
            content, partial, ..
        } => content.len().saturating_add(message_bytes(partial)),
        AssistantMessageEvent::ThinkingStart { partial, .. } => message_bytes(partial),
        AssistantMessageEvent::ThinkingDelta {
            delta, partial, ..
        } => delta.len().saturating_add(message_bytes(partial)),
        AssistantMessageEvent::ThinkingEnd {
            content, partial, ..
        } => content.len().saturating_add(message_bytes(partial)),
        AssistantMessageEvent::ToolcallStart { partial, .. } => message_bytes(partial),
        AssistantMessageEvent::ToolcallDelta {
            delta, partial, ..
        } => delta.len().saturating_add(message_bytes(partial)),
        AssistantMessageEvent::ToolcallEnd { partial, .. } => message_bytes(partial),
        AssistantMessageEvent::Done { message, .. } => message_bytes(message),
        AssistantMessageEvent::Error { error, .. } => message_bytes(error),
    }
}

/// The coalescing identity of a delta event: (kind, content index).
/// `None` for non-delta events, which never coalesce.
fn delta_key(event: &AssistantMessageEvent) -> Option<(u8, u64)> {
    match event {
        AssistantMessageEvent::TextDelta {
            content_index, ..
        } => Some((0, *content_index)),
        AssistantMessageEvent::ThinkingDelta {
            content_index, ..
        } => Some((1, *content_index)),
        AssistantMessageEvent::ToolcallDelta {
            content_index, ..
        } => Some((2, *content_index)),
        _ => None,
    }
}

#[derive(Default)]
struct SharedState {
    done: bool,
    queue: VecDeque<AssistantMessageEvent>,
    /// Sum of [`event_retained_bytes`] over the queue (kept in step on
    /// every enqueue, pop, eviction, and coalesce).
    queued_bytes: usize,
    waker: Option<Waker>,
    waiters: Vec<tokio::sync::oneshot::Sender<AssistantMessage>>,
}

struct Shared {
    /// Cancelled when the reader ([`AssistantMessageEventStream`]) is
    /// dropped: a producer racing this token stops its request instead of
    /// running to completion for a consumer that has gone away.
    reader_gone: CancellationToken,
    state: Mutex<SharedState>,
    /// Lock-free final-result slot: readers `load()` without taking the state
    /// mutex; the first writer `store()`s once (serialized by the state lock).
    resolved: ArcSwapOption<AssistantMessage>,
    started_at: std::time::Instant,
}

impl Shared {
    /// Lock the shared state, recovering from poisoning: a producer that
    /// panicked while holding the lock (or while pushing) must not poison
    /// every later lock into a panic that hangs the reader forever -- the
    /// recovered guard is the only way a panicking producer can still
    /// terminate the stream through the error path.
    fn lock_state(&self) -> std::sync::MutexGuard<'_, SharedState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Push a terminal event's message as the final result. First writer wins.
    /// The caller holds the state lock, which serializes writers.
    fn resolve(&self, state: &mut SharedState, message: AssistantMessage) {
        if self.resolved.load().is_none() {
            self.resolved.store(Some(Arc::new(message)));
            let waiters = std::mem::take(&mut state.waiters);
            for sender in waiters {
                if let Some(message) = self.resolved.load().as_deref() {
                    let _ = sender.send(message.clone());
                }
            }
        }
    }
}

impl Shared {
    fn push(&self, event: AssistantMessageEvent) {
        // Captured before the lock: the log must never run under it. The
        // terminal event's message is the request's final state.
        let terminal = event.terminal_message();
        let end = terminal.as_ref().map(|message| {
            (
                message.provider.clone(),
                message.model.clone(),
                message.stop_reason,
                message.usage,
            )
        });
        let started_at = self.started_at;
        let dropped_type = {
            let mut state = self.lock_state();
            if state.done {
                return;
            }
            if event.is_terminal() {
                state.done = true;
                if let Some(message) = terminal {
                    self.resolve(&mut state, message);
                }
            }
            // Bound the queue so a producer that outruns its consumer cannot
            // grow memory without limit (O(events produced) -> O(capacity),
            // and O(n^2) retained snapshot bytes for one growing output).
            //
            // Under pressure, coalesce first: an unconsumed tail delta for
            // the same block absorbs the incoming delta (text concatenates,
            // newest snapshot wins), so no new snapshot is retained.
            // Otherwise evict the oldest queued *delta* -- never a
            // structural event (Start/*Start/*End carry the block lifecycle
            // a consumer needs) -- and only as a last resort, when a
            // terminal event must pass a queue of nothing but structural
            // events, drop the front. A non-terminal incoming event that
            // still cannot fit is itself dropped. Terminal events always
            // pass, preserving termination; a consumer still recovers the
            // dropped delta text from the next partial snapshot / *End.
            let event_bytes = event_retained_bytes(&event);
            let incoming_terminal = event.is_terminal();
            let mut dropped = None;
            let mut coalesced = false;
            let pressure = state.queue.len() >= MAX_QUEUED_EVENTS
                || state.queued_bytes >= MAX_QUEUED_BYTES;
            if pressure {
                if let (Some(key), Some(back)) =
                    (delta_key(&event), state.queue.back_mut())
                {
                    if delta_key(back) == Some(key) {
                        let old_bytes = event_retained_bytes(back);
                        match (&mut *back, &event) {
                            (
                                AssistantMessageEvent::TextDelta {
                                    delta: queued_delta,
                                    partial: queued_partial,
                                    ..
                                },
                                AssistantMessageEvent::TextDelta {
                                    delta: new_delta,
                                    partial: new_partial,
                                    ..
                                },
                            )
                            | (
                                AssistantMessageEvent::ThinkingDelta {
                                    delta: queued_delta,
                                    partial: queued_partial,
                                    ..
                                },
                                AssistantMessageEvent::ThinkingDelta {
                                    delta: new_delta,
                                    partial: new_partial,
                                    ..
                                },
                            )
                            | (
                                AssistantMessageEvent::ToolcallDelta {
                                    delta: queued_delta,
                                    partial: queued_partial,
                                    ..
                                },
                                AssistantMessageEvent::ToolcallDelta {
                                    delta: new_delta,
                                    partial: new_partial,
                                    ..
                                },
                            ) => {
                                queued_delta.push_str(new_delta);
                                *queued_partial = new_partial.clone();
                            }
                            _ => {}
                        }
                        let new_bytes = event_retained_bytes(back);
                        state.queued_bytes = state
                            .queued_bytes
                            .saturating_sub(old_bytes)
                            .saturating_add(new_bytes);
                        coalesced = true;
                    }
                }
            }
            if coalesced {
                if let Some(waker) = state.waker.take() {
                    waker.wake();
                }
                return;
            }
            // Evict oldest queued deltas until the queue fits again.
            while state.queue.len() >= MAX_QUEUED_EVENTS
                || state.queued_bytes > MAX_QUEUED_BYTES
            {
                let Some(pos) = state.queue.iter().position(|queued| delta_key(queued).is_some())
                else {
                    break;
                };
                if let Some(evicted) = state.queue.remove(pos) {
                    state.queued_bytes = state
                        .queued_bytes
                        .saturating_sub(event_retained_bytes(&evicted));
                    dropped = Some(evicted.event_type());
                } else {
                    break;
                }
            }
            let mut drop_incoming = false;
            if state.queue.len() >= MAX_QUEUED_EVENTS {
                if incoming_terminal {
                    if let Some(front) = state.queue.pop_front() {
                        state.queued_bytes = state
                            .queued_bytes
                            .saturating_sub(event_retained_bytes(&front));
                        dropped = Some(front.event_type());
                    }
                } else {
                    drop_incoming = true;
                    dropped = Some(event.event_type());
                }
            }
            if !drop_incoming {
                state.queued_bytes = state.queued_bytes.saturating_add(event_bytes);
                state.queue.push_back(event);
            }
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
            dropped
        };
        if let Some(dropped) = dropped_type {
            tracing::warn!(
                event = "event_stream_drop",
                dropped = dropped,
                capacity = MAX_QUEUED_EVENTS,
                "event queue full; dropped oldest non-terminal event to bound memory"
            );
        }
        if let Some((provider, model, stop_reason, usage)) = end {
            tracing::info!(
                event = "request_end",
                provider = %provider,
                model = %model,
                stop_reason = ?stop_reason,
                duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                input_tokens = usage.input,
                output_tokens = usage.output,
                cache_read_tokens = usage.cache_read,
                cache_write_tokens = usage.cache_write,
                total_tokens = usage.total_tokens
            );
        }
    }

    fn end(&self, result: Option<AssistantMessage>) {
        let mut state = self.lock_state();
        state.done = true;
        if let Some(result) = result {
            self.resolve(&mut state, result);
        }
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }
}

// -- Writer ------------------------------------------------------------------

/// Producer handle for an assistant message event stream.
#[derive(Clone)]
pub struct AssistantMessageEventWriter {
    shared: Arc<Shared>,
}

impl AssistantMessageEventWriter {
    /// Queue an event. Events pushed after the stream terminated are dropped,
    /// matching the TS reference.
    pub fn push(&self, event: AssistantMessageEvent) {
        self.shared.push(event);
    }

    /// Terminate the stream. `result` becomes the final result when provided.
    pub fn end(&self, result: Option<AssistantMessage>) {
        self.shared.end(result);
    }

    pub fn is_done(&self) -> bool {
        self.shared.lock_state().done
    }

    /// Token cancelled when the reader side is dropped. Producers race
    /// their request/reads against it (directly or through
    /// [`Self::linked_signal`]) so dropping the stream stops the work
    /// instead of letting it run to completion unseen.
    #[must_use]
    pub fn cancellation_token(&self) -> CancellationToken {
        self.shared.reader_gone.clone()
    }

    /// True once the reader was dropped (or the stream reader finished):
    /// no consumer will read further events.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.shared.reader_gone.is_cancelled()
    }
}

// -- Reader ------------------------------------------------------------------

/// Async iterable stream of [`AssistantMessageEvent`] with a final-result future.
pub struct AssistantMessageEventStream {
    shared: Arc<Shared>,
}

impl AssistantMessageEventStream {
    /// Create a linked writer/stream pair.
    #[must_use]
    pub fn new() -> (AssistantMessageEventWriter, Self) {
        let shared = Arc::new(Shared {
            reader_gone: CancellationToken::new(),
            state: Mutex::new(SharedState::default()),
            resolved: ArcSwapOption::empty(),
            started_at: std::time::Instant::now(),
        });
        (
            AssistantMessageEventWriter {
                shared: shared.clone(),
            },
            Self { shared },
        )
    }

    /// Collect all remaining events (draining, for tests and tooling).
    pub async fn collect(mut self) -> Vec<AssistantMessageEvent> {
        let mut events = Vec::new();
        while let Some(event) = self.next_event().await {
            events.push(event);
        }
        events
    }

    /// Await the next event, or None once the stream terminated.
    pub async fn next_event(&mut self) -> Option<AssistantMessageEvent> {
        futures::future::poll_fn(|cx| self.poll_next_event(cx)).await
    }

    /// Poll for the next queued event: `Ready` with one when queued, `None`
    /// once the stream terminated, or `Pending` (after registering the waker)
    /// until an event arrives.
    ///
    /// # Panics
    ///
    /// Panics if the shared-state `Mutex` is poisoned (a thread panicked
    /// while holding the lock).
    pub fn poll_next_event(
        &mut self,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<AssistantMessageEvent>> {
        let mut state = self.shared.lock_state();
        if let Some(event) = state.queue.pop_front() {
            state.queued_bytes = state
                .queued_bytes
                .saturating_sub(event_retained_bytes(&event));
            return Poll::Ready(Some(event));
        }
        if state.done {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// Await the final assistant message carried by the terminal event.
    ///
    /// # Panics
    ///
    /// Panics if the shared-state `Mutex` is poisoned (a thread panicked
    /// while holding the lock).
    ///
    /// A stream terminated without a resolved message (for example
    /// `end(None)`) resolves on [`unresolved_terminal_message`] instead of
    /// hanging: the terminal event is already queued, so no later writer
    /// can fill the slot.
    pub async fn result(self) -> AssistantMessage {
        if let Some(message) = self.try_result() {
            return message;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        {
            let mut state = self.shared.lock_state();
            if let Some(message) = self.shared.resolved.load().as_deref() {
                return message.clone();
            }
            if state.done {
                let message = unresolved_terminal_message();
                self.shared.resolve(&mut state, message.clone());
                return message;
            }
            state.waiters.push(tx);
        }
        match rx.await {
            Ok(message) => message,
            Err(_) => {
                // Sender dropped without send: re-check the resolved slot.
                self.try_result()
                    .expect("event stream resolved without a final message")
            }
        }
    }

    fn try_result(&self) -> Option<AssistantMessage> {
        self.shared.resolved.load().as_deref().cloned()
    }
}

/// The result of a stream that terminated without a message
/// (`writer.end(None)`): a synthetic error message, so
/// [`AssistantMessageEventStream::result`] never hangs on a slot no writer
/// will fill.
fn unresolved_terminal_message() -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: crate::types::Usage::default(),
        stop_reason: StopReason::Error,
        stop_reason_raw: None,
        error_message: Some("stream ended without a final message".to_string()),
        timestamp: crate::utils_inner::diagnostics::now_ms(),
        rest: Map::default(),
    }
}

impl Drop for AssistantMessageEventStream {
    /// Dropping the consumer cancels the shared token: a producer still
    /// running discovers it at its next checkpoint / raced read and stops
    /// the request, instead of burning tokens and a connection to finish
    /// a stream nobody reads.
    fn drop(&mut self) {
        self.shared.reader_gone.cancel();
    }
}

impl Default for AssistantMessageEventStream {
    fn default() -> Self {
        Self::new().1
    }
}

/// Convenience constructor matching the TS `createAssistantMessageEventStream()`.
pub(crate) fn create_assistant_message_event_stream(
) -> (AssistantMessageEventWriter, AssistantMessageEventStream) {
    AssistantMessageEventStream::new()
}

/// A token cancelled when either `primary` or `secondary` is cancelled.
///
/// Providers accept one caller signal; the reader-drop token from the
/// writer is the other cancellation source, so the producer races the
/// linked token. Each forwarder also exits when the linked token is
/// cancelled (the producer cancels it on completion), so no forwarder
/// outlives its stream. Must be called inside a tokio runtime (it spawns
/// the forwarders), like the `tokio::spawn` producer sites that use it.
pub(crate) fn linked_cancellation(
    primary: Option<CancellationToken>,
    secondary: Option<CancellationToken>,
) -> CancellationToken {
    let linked = CancellationToken::new();
    for source in [primary, secondary].into_iter().flatten() {
        let linked_for_source = linked.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = source.cancelled() => linked_for_source.cancel(),
                () = linked_for_source.cancelled() => {},
            }
        });
    }
    linked
}

/// Initial assistant message shape shared by every provider (the stream
/// bench builds its parity fixture with it).
#[cfg(test)]
pub(crate) fn initial_assistant_message(
    api: &str,
    provider: &str,
    model_id: &str,
) -> AssistantMessage {
    // Epoch millis fit u64 for ~584 million years; the u128 duration's millis are the wire's u64 convention.
    #[allow(clippy::cast_possible_truncation)]
    let timestamp_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    AssistantMessage {
        content: Vec::new(),
        api: api.to_string(),
        provider: provider.to_string(),
        model: model_id.to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: crate::types::Usage::default(),
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: timestamp_ms,
        rest: Map::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        AssistantContent, DoneStopReason, ErrorStopReason, PartialAssistantMessage, TextContent,
        Usage,
    };

    fn sample_message(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
                rest: Map::default(),
            })],
            api: "test".into(),
            provider: "test".into(),
            model: "test-model".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        }
    }

    #[tokio::test]
    async fn streams_events_in_order_and_resolves_result() {
        let (writer, mut stream) = AssistantMessageEventStream::new();
        let final_message = sample_message("hi");
        let start_message = sample_message("");
        writer.push(AssistantMessageEvent::Start {
            partial: PartialAssistantMessage::new(start_message.clone()),
        });
        writer.push(AssistantMessageEvent::TextDelta {
            content_index: 0,
            delta: "hi".into(),
            partial: PartialAssistantMessage::new(start_message),
        });
        writer.push(AssistantMessageEvent::Done {
            reason: DoneStopReason::Stop,
            message: final_message.clone(),
        });

        let mut types = Vec::new();
        while let Some(event) = stream.next_event().await {
            types.push(event.event_type().to_string());
        }
        assert_eq!(types, vec!["start", "text_delta", "done"]);
        assert_eq!(final_message.content.len(), 1);
    }

    #[tokio::test]
    async fn result_resolves_from_terminal_event() {
        let (writer, stream) = AssistantMessageEventStream::new();
        let mut message = sample_message("done");
        message.stop_reason = StopReason::Error;
        writer.push(AssistantMessageEvent::Error {
            reason: ErrorStopReason::Error,
            error: message.clone(),
        });
        let resolved = stream.result().await;
        assert_eq!(resolved.stop_reason, StopReason::Error);
        assert_eq!(resolved.content, message.content);
    }

    #[tokio::test]
    async fn result_resolves_when_end_had_no_message() {
        // A producer that terminates without a terminal event (`end(None)`)
        // leaves the result slot empty forever: `result()` must not hang.
        let (writer, stream) = AssistantMessageEventStream::new();
        writer.end(None);
        let resolved = stream.result().await;
        assert_eq!(resolved.stop_reason, StopReason::Error);
        assert!(resolved.error_message.is_some());
    }

    #[tokio::test]
    async fn drops_events_after_done() {
        let (writer, mut stream) = AssistantMessageEventStream::new();
        writer.push(AssistantMessageEvent::Done {
            reason: DoneStopReason::Stop,
            message: sample_message("done"),
        });
        assert!(writer.is_done());
        writer.push(AssistantMessageEvent::Start {
            partial: PartialAssistantMessage::new(sample_message("")),
        });
        let first = stream.next_event().await.unwrap();
        assert_eq!(first.event_type(), "done");
        assert!(stream.next_event().await.is_none());
    }
}
