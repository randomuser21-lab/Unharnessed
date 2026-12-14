//! Minimal model-facing streaming surface for the agent loop.
//!
//! This is a *local* trait for the `uh-agent` loop, deliberately narrow and
//! documented for later unification with the `uh-ai` provider layer. It
//! mirrors the parts of the TS provider layer (packages/ai) the loop consumes:
//!
//! - `AssistantMessageEvent` protocol: `start`, content deltas/ends, then a
//!   terminal `done` or `error` event carrying the final [`types::AssistantMessage`].
//! - `AssistantMessageEventStream`: push events from a producer, iterate them
//!   as a consumer, and resolve a final result once a terminal event arrives
//!   (the TS `EventStream` shape).
//!
//! Contract identical to the TS `StreamFn`: the provider must not throw for
//! request/model/runtime failures - failures are encoded in the returned stream
//! as a terminal `error` event with `stopReason` "error" or "aborted" and an
//! `errorMessage`. A `StreamFn` in Rust may still return `Err`, which the loop
//! treats as a run failure (TS ends the stream with an empty result there).

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::{mpsc, Notify};

use crate::types::{AssistantMessage, Model, StopReason, ThinkingLevel, ToolCall};

/// Event protocol for a model stream (the TS `AssistantMessageEvent` shape).
///
/// Streams emit `Start` before partial updates, then terminate with either
/// `Done` carrying the final successful message or `Error` carrying the final
/// message with `stop_reason` `Error` or `Aborted`.
#[derive(Debug, Clone)]
pub enum AssistantMessageEvent {
    Start {
        partial: AssistantMessage,
    },
    TextStart {
        content_index: usize,
        partial: AssistantMessage,
    },
    TextDelta {
        content_index: usize,
        delta: String,
        partial: AssistantMessage,
    },
    TextEnd {
        content_index: usize,
        content: String,
        partial: AssistantMessage,
    },
    ThinkingStart {
        content_index: usize,
        partial: AssistantMessage,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
        partial: AssistantMessage,
    },
    ThinkingEnd {
        content_index: usize,
        partial: AssistantMessage,
    },
    ToolCallStart {
        content_index: usize,
        partial: AssistantMessage,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,
        partial: AssistantMessage,
    },
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,
        partial: AssistantMessage,
    },
    Done {
        reason: StopReason,
        message: AssistantMessage,
    },
    Error {
        reason: StopReason,
        error: AssistantMessage,
    },
}

impl AssistantMessageEvent {
    /// Terminal message for a `Done`/`Error` event (TS `getTerminalMessage`).
    #[must_use]
    pub fn terminal_message(&self) -> Option<&AssistantMessage> {
        match self {
            AssistantMessageEvent::Done { message, .. } => Some(message),
            AssistantMessageEvent::Error { error, .. } => Some(error),
            _ => None,
        }
    }

    /// True for the partial-update events the loop applies to the streaming
    /// message (`text_*`, `thinking_*`, `toolcall_*`).
    #[must_use]
    pub fn is_delta(&self) -> bool {
        matches!(
            self,
            AssistantMessageEvent::TextStart { .. }
                | AssistantMessageEvent::TextDelta { .. }
                | AssistantMessageEvent::TextEnd { .. }
                | AssistantMessageEvent::ThinkingStart { .. }
                | AssistantMessageEvent::ThinkingDelta { .. }
                | AssistantMessageEvent::ThinkingEnd { .. }
                | AssistantMessageEvent::ToolCallStart { .. }
                | AssistantMessageEvent::ToolCallDelta { .. }
                | AssistantMessageEvent::ToolCallEnd { .. }
        )
    }
}

/// Tool definition sent to the model in the LLM context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    /// JSON Schema for the parameters.
    pub parameters: serde_json::Value,
}

/// LLM-bound context (the TS `Context` shape).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LlmContext {
    pub system_prompt: Option<String>,
    /// Already-converted wire messages (the output of `convert_to_llm`). The
    /// provider moves this array straight into the request without another
    /// per-message conversion pass.
    pub messages: Vec<uh_types::ai::Message>,
    pub tools: Vec<ToolDefinition>,
}

/// Provider response as the response hook sees it (the TS `ProviderResponse`
/// `{ status, headers }` shape; the uh-ai mirror lives in `uh-types`).
#[derive(Debug, Clone)]
pub struct ProviderResponse {
    pub status: u16,
    /// Ordered (`BTreeMap`): response metadata can serialize into failure
    /// diagnostics on the wire; unordered iteration would leak random key
    /// order into the bytes.
    pub headers: std::collections::BTreeMap<String, String>,
}

/// Hook invoked with the outbound provider payload before sending; return
/// `Some` to replace the payload (TS `onPayload`). The payload crosses in
/// its wire shape (JSON), not as a provider-crate type.
pub type OnPayloadHook =
    std::sync::Arc<dyn Fn(serde_json::Value, &Model) -> Option<serde_json::Value> + Send + Sync>;

/// Hook invoked after the HTTP response is received and before the body is
/// read (TS `onResponse`).
pub type OnResponseHook = std::sync::Arc<dyn Fn(ProviderResponse, &Model) + Send + Sync>;

/// Stream request options (subset of the TS `SimpleStreamOptions` the loop
/// uses, plus the request hooks the TS options carry). Every option is
/// either serialized into the proxy request (`temperature`, `max_tokens`,
/// `reasoning`, `session_id`, `service_tier`) or
/// client-local (`api_key`, `signal`); TS `PROXY_SERIALIZED_OPTIONS` marks
/// the same classification so a new shared option cannot be silently
/// dropped by the proxy transport.
#[derive(Clone)]
pub struct StreamRequestOptions {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub reasoning: ThinkingLevel,
    pub session_id: Option<String>,
    /// TS `SimpleStreamOptions.serviceTier`: the requested provider
    /// service tier for the request. `None` (the TS `null`) means no tier
    /// request.
    pub service_tier: Option<crate::types::ServiceTier>,
    pub api_key: Option<String>,
    pub signal: crate::abort::AbortSignal,
    /// Outbound-payload hook (TS `SimpleStreamOptions.onPayload`). `None`
    /// leaves the payload untouched; the provider client invokes it once
    /// per request before the body is sent.
    pub on_payload: Option<OnPayloadHook>,
    /// Response-headers hook (TS `SimpleStreamOptions.onResponse`). Invoked
    /// once per request after the response headers arrive.
    pub on_response: Option<OnResponseHook>,
}

impl std::fmt::Debug for StreamRequestOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamRequestOptions")
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("reasoning", &self.reasoning)
            .field("session_id", &self.session_id)
            .field("service_tier", &self.service_tier)
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("signal", &self.signal)
            .field("on_payload", &self.on_payload.is_some())
            .field("on_response", &self.on_response.is_some())
            .finish()
    }
}

impl Default for StreamRequestOptions {
    fn default() -> Self {
        StreamRequestOptions {
            temperature: None,
            max_tokens: None,
            reasoning: ThinkingLevel::Off,
            session_id: None,
            service_tier: None,
            api_key: None,
            signal: crate::abort::AbortSignal::never(),
            on_payload: None,
            on_response: None,
        }
    }
}

/// The streaming surface the agent loop consumes.
///
/// The TS reference iterates an `AssistantMessageEventStream` and awaits
/// `result()`; this trait is the Rust equivalent. `next_event` returns `None`
/// when the event sequence is exhausted. `result` must resolve after a
/// terminal event; a stream that ends without one returns an error (the TS
/// version would hang forever - that deadlock is converted into an `Err`).
pub trait ModelStream: Send {
    fn next_event(&mut self) -> crate::BoxFut<'_, Option<AssistantMessageEvent>>;
    /// Final assistant message; resolves after a terminal `done`/`error` event
    /// or an explicit `end(result)`.
    fn result(&mut self) -> crate::BoxFut<'_, anyhow::Result<AssistantMessage>>;
    /// Close/cancel the underlying stream (TS `iterator.return()`), used when
    /// the agent aborts mid-stream. Must be idempotent.
    fn close(&mut self) {}
}

/// Stream function used by the agent loop (TS `StreamFn`).
///
/// Receives the model, the LLM-bound context, and the request options, and
/// returns a [`ModelStream`] asynchronously.
pub type StreamFn = Arc<
    dyn Fn(
            Model,
            LlmContext,
            StreamRequestOptions,
        ) -> crate::BoxFut<'static, anyhow::Result<Box<dyn ModelStream>>>
        + Send
        + Sync,
>;

struct SharedStreamState {
    result: std::sync::Mutex<Option<AssistantMessage>>,
    notify: Notify,
    closed: std::sync::Mutex<bool>,
    /// Live producer handles (`AssistantMessageEventStreamHandle` clones).
    /// Dropping the last one without `end()` closes the stream, so a
    /// consumer awaiting `result()` gets the documented error instead of
    /// hanging forever on a `Notify` nobody will ever fire.
    producers: std::sync::atomic::AtomicUsize,
    /// Current-thread overflow drops from `block_send`, aggregated and
    /// logged once when the stream ends/closes (see `log_dropped_overflow`).
    dropped_overflow: std::sync::atomic::AtomicUsize,
}

impl SharedStreamState {
    /// Log (once) and reset the aggregated overflow-drop count.
    fn log_dropped_overflow(&self) {
        let dropped = self
            .dropped_overflow
            .swap(0, std::sync::atomic::Ordering::SeqCst);
        if dropped > 0 {
            tracing::warn!(
                event = "stream_overflow_dropped",
                dropped_overflow = dropped,
                "model stream events dropped on current-thread runtime overflow"
            );
        }
    }
}

/// Producer handle of an [`AssistantMessageEventStream`] (the TS
/// `EventStream<AssistantMessageEvent, AssistantMessage>` shape).
pub struct AssistantMessageEventStreamHandle {
    tx: mpsc::Sender<AssistantMessageEvent>,
    shared: Arc<SharedStreamState>,
}

/// Consumer side of the event stream; implements [`ModelStream`].
pub struct AssistantMessageEventStream {
    rx: mpsc::Receiver<AssistantMessageEvent>,
    shared: Arc<SharedStreamState>,
}

/// Create a connected event stream pair.
#[must_use]
pub fn event_stream() -> (
    AssistantMessageEventStreamHandle,
    AssistantMessageEventStream,
) {
    // Bounded: a producer that outruns the consumer blocks instead of growing
    // memory without limit (see `crate::bounded`).
    let (tx, rx) = mpsc::channel(crate::bounded::CHANNEL_CAPACITY);
    let shared = Arc::new(SharedStreamState {
        result: std::sync::Mutex::new(None),
        notify: Notify::new(),
        closed: std::sync::Mutex::new(false),
        producers: std::sync::atomic::AtomicUsize::new(1),
        dropped_overflow: std::sync::atomic::AtomicUsize::new(0),
    });
    (
        AssistantMessageEventStreamHandle {
            tx,
            shared: shared.clone(),
        },
        AssistantMessageEventStream { rx, shared },
    )
}

impl Clone for AssistantMessageEventStreamHandle {
    fn clone(&self) -> Self {
        self.shared
            .producers
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self {
            tx: self.tx.clone(),
            shared: Arc::clone(&self.shared),
        }
    }
}

impl Drop for AssistantMessageEventStreamHandle {
    fn drop(&mut self) {
        // The last producer going away without `end()` (or a terminal push)
        // must still settle the stream: mark it closed and wake any
        // `result()`/`next_event()` waiter, which then surfaces the
        // documented "ended without a terminal event" error. Poison is
        // recovered here because `Drop` must never panic (a drop during
        // unwinding would abort instead).
        let last = self
            .shared
            .producers
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1;
        if last {
            *self.shared.closed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                true;
            self.shared.notify.notify_waiters();
            self.shared.log_dropped_overflow();
        }
    }
}

impl AssistantMessageEventStreamHandle {
    /// Push an event. Ignored after the stream was ended or closed, and after a
    /// terminal event resolved the result (TS `EventStream.push` after `done`).
    ///
    /// # Panics
    ///
    /// Panics if the `closed` mutex is poisoned, or if the `result` mutex
    /// is poisoned while storing a terminal event's message (another
    /// thread panicked while holding one of them).
    pub fn push(&self, event: AssistantMessageEvent) {
        if *self.shared.closed.lock().unwrap() {
            return;
        }
        if let Some(message) = event.terminal_message() {
            let mut result = self.shared.result.lock().unwrap();
            if result.is_none() {
                *result = Some(message.clone());
                self.shared.notify.notify_waiters();
            }
            // Exactly one `stream_done` per request: the terminal event.
            tracing::debug!(
                event = "stream_done",
                reason = ?message.stop_reason,
                input_tokens = message.usage.input,
                output_tokens = message.usage.output,
            );
        }
        if crate::bounded::block_send(&self.tx, event)
            == crate::bounded::BlockSendOutcome::DroppedOverflow
        {
            self.shared
                .dropped_overflow
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// End the stream, optionally resolving `result()`.
    ///
    /// Like the TS `EventStream.end`, already-queued events are still yielded
    /// by the consumer before iteration finishes; further pushes are ignored.
    ///
    /// # Panics
    ///
    /// Panics if the `closed` mutex is poisoned, or if the `result` mutex
    /// is poisoned while storing a supplied result (another thread
    /// panicked while holding one of them).
    pub fn end(&self, result: Option<AssistantMessage>) {
        *self.shared.closed.lock().unwrap() = true;
        if let Some(message) = result {
            let mut result_slot = self.shared.result.lock().unwrap();
            if result_slot.is_none() {
                *result_slot = Some(message);
            }
        }
        self.shared.notify.notify_waiters();
        self.shared.log_dropped_overflow();
    }
}

impl ModelStream for AssistantMessageEventStream {
    fn next_event(&mut self) -> crate::BoxFut<'_, Option<AssistantMessageEvent>> {
        Box::pin(async {
            loop {
                // Register interest *before* testing `closed`: `end()` uses
                // `notify_waiters`, which stores no permit, so a notification
                // landing between the test and the wait would be lost and
                // `next_event` would never return.
                let closed = {
                    let notified = self.shared.notify.notified();
                    tokio::pin!(notified);
                    let _ = notified.as_mut().enable();
                    if *self.shared.closed.lock().unwrap() {
                        true
                    } else {
                        tokio::select! {
                            event = self.rx.recv() => return event,
                            () = notified => *self.shared.closed.lock().unwrap(),
                        }
                    }
                };
                if closed {
                    // Already-queued events still drain before iteration ends.
                    return self.rx.try_recv().ok();
                }
                // A terminal event resolved `result()` early (its push notifies
                // waiters); keep waiting for channel events.
            }
        })
    }

    fn result(&mut self) -> crate::BoxFut<'_, anyhow::Result<AssistantMessage>> {
        Box::pin(async {
            loop {
                // Register interest *before* testing result/closed, mirroring
                // `next_event`: `end()` uses `notify_waiters`, which stores
                // no permit, so an `end(None)` landing between the closed
                // test and the wait would be lost and `result()` would hang.
                let notified = self.shared.notify.notified();
                tokio::pin!(notified);
                let _ = notified.as_mut().enable();
                if let Some(message) = self.shared.result.lock().unwrap().clone() {
                    return Ok(message);
                }
                if *self.shared.closed.lock().unwrap() {
                    // Stream ended without a terminal event; unlike TS (which
                    // hangs forever), surface an error.
                    self.shared.log_dropped_overflow();
                    return Err(anyhow::anyhow!(
                        "Assistant message event stream ended without a terminal done/error event"
                    ));
                }
                notified.await;
            }
        })
    }

    fn close(&mut self) {
        self.rx.close();
        *self.shared.closed.lock().unwrap() = true;
        self.shared.notify.notify_waiters();
        self.shared.log_dropped_overflow();
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn result_errors_when_last_producer_drops_without_end() {
        // Failure list: result() hung forever when the producer handle was
        // dropped without end()/a terminal event (the channel closed but
        // the Notify never fired).
        let (handle, mut consumer) = event_stream();
        drop(handle);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            consumer.result(),
        )
        .await
        .expect("result() must settle once the last producer is gone");
        let error = outcome.expect_err("no terminal event was ever pushed");
        assert!(
            error.to_string().contains("without a terminal"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn result_waits_while_a_producer_clone_survives() {
        // Clones count as producers: only the last drop closes the stream.
        let (handle, mut consumer) = event_stream();
        let surviving_clone = handle.clone();
        drop(handle);
        let pending = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            consumer.result(),
        )
        .await;
        assert!(pending.is_err(), "result() must wait on a live producer");
        drop(surviving_clone);
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            consumer.result(),
        )
        .await
        .expect("result() must settle after the last clone drops");
        assert!(outcome.is_err(), "stream ended without a terminal event");
    }
}
