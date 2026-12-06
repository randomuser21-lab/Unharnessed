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
/// A full queue drops the oldest non-terminal event (see [`Shared::push`]) so
/// memory stays O(capacity) instead of O(events produced); terminal events
/// always pass, preserving termination.
const MAX_QUEUED_EVENTS: usize = 10_000;

#[derive(Default)]
struct SharedState {
    done: bool,
    queue: VecDeque<AssistantMessageEvent>,
    waker: Option<Waker>,
    waiters: Vec<tokio::sync::oneshot::Sender<AssistantMessage>>,
}

struct Shared {
    state: Mutex<SharedState>,
    /// Lock-free final-result slot: readers `load()` without taking the state
    /// mutex; the first writer `store()`s once (serialized by the state lock).
    resolved: ArcSwapOption<AssistantMessage>,
    started_at: std::time::Instant,
}

impl Shared {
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
            let mut state = self.state.lock().unwrap();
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
            // grow memory without limit (O(events produced) -> O(capacity)).
            // When full, drop the oldest queued event; it is always
            // non-terminal because a terminal event sets `done` above and no
            // later event is admitted. The incoming event is still enqueued,
            // so a terminal (Done/Error) always passes and the stream still
            // terminates -- only the oldest non-terminal delta is lost.
            let mut dropped = None;
            if state.queue.len() >= MAX_QUEUED_EVENTS {
                if let Some(front) = state.queue.pop_front() {
                    dropped = Some(front.event_type());
                }
            }
            state.queue.push_back(event);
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
        let mut state = self.state.lock().unwrap();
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
        self.shared.state.lock().unwrap().done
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
        let mut state = self.shared.state.lock().unwrap();
        if let Some(event) = state.queue.pop_front() {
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
            let mut state = self.shared.state.lock().unwrap();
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
