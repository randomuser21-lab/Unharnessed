//! Bounded-channel backpressure shared by the producer/consumer seams.
//!
//! Two seams in this crate feed an async consumer from a *synchronous*
//! producer: the per-tool update emitter ([`crate::agent_loop::tool_call`]) and
//! the model event stream ([`crate::stream`]). With an unbounded channel a fast
//! producer and a slow (or absent) consumer retain every queued item, so memory
//! grows O(events). A bounded channel caps retention at O(capacity): once it is
//! full the producer waits, which is exactly the backpressure we want. Order and
//! termination are preserved — the channel stays FIFO and each item is delivered (or
//! the send errors on a closed channel) exactly once, except on a current-thread
//! runtime where a full channel drops the overflow value instead of panicking.

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// Items a bounded seam buffers before the producer waits. Large enough to smooth
/// normal bursts, small enough that retained memory stays O(1) in the event count.
pub(crate) const CHANNEL_CAPACITY: usize = 1024;

/// Send `value` on a bounded channel, blocking the producer only while it is full.
///
/// The fast path is a non-blocking `try_send`, so the common case never blocks.
/// Only when the channel is full does the producer wait for capacity — the
/// backpressure. The producer is synchronous but runs either inside the tokio
/// runtime (the stream forwarder and the tool `on_update` callback are invoked
/// from spawned tasks) or from a plain thread (scripted providers, tests). The
/// runtime flavor decides how a full channel is handled:
///
/// * **multi-thread** — `block_in_place` frees the worker to drain the consumer
///   while we wait, preserving order and exactly-once delivery.
/// * **current-thread** — `block_in_place` panics and `Handle::block_on` /
///   `blocking_send` would deadlock (the drain task shares this single thread and
///   cannot run while we block). A synchronous producer that emits more than
///   `CHANNEL_CAPACITY` updates without yielding must not panic, so the overflow
///   value is dropped: the buffered items are kept and the seam stays live.
/// * **no runtime** — `blocking_send` waits for capacity from a plain thread.
///
/// A closed channel drops the value and returns without waiting.
///
/// Returns the delivery outcome so callers can count the current-thread
/// overflow drops (the only lossy path) instead of losing them silently;
/// each call site aggregates and logs them once per call/turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockSendOutcome {
    /// The value was queued (possibly after waiting for capacity).
    Delivered,
    /// The channel was full on a current-thread runtime; the value was
    /// dropped to stay non-blocking (see the module docs).
    DroppedOverflow,
    /// The channel is closed; the value was dropped without waiting.
    Closed,
}

pub(crate) fn block_send<T>(tx: &mpsc::Sender<T>, value: T) -> BlockSendOutcome {
    match tx.try_send(value) {
        Ok(()) => BlockSendOutcome::Delivered,
        Err(TrySendError::Closed(_)) => BlockSendOutcome::Closed,
        Err(TrySendError::Full(value)) => match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                let send_result = tokio::task::block_in_place(|| handle.block_on(tx.send(value)));
                match send_result {
                    Ok(()) => BlockSendOutcome::Delivered,
                    Err(_) => BlockSendOutcome::Closed,
                }
            }
            // current-thread runtime: never block or `block_in_place` (both panic
            // or deadlock); drop the overflow value to stay non-blocking.
            Ok(_) => {
                drop(value);
                BlockSendOutcome::DroppedOverflow
            }
            Err(_) => match tx.blocking_send(value) {
                Ok(()) => BlockSendOutcome::Delivered,
                Err(_) => BlockSendOutcome::Closed,
            },
        },
    }
}
