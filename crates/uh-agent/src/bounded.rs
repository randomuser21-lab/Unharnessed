//! Bounded-channel backpressure shared by the producer/consumer seams.
//!
//! Two seams in this crate feed an async consumer from a *synchronous*
//! producer: the per-tool update emitter ([`crate::agent_loop::tool_call`]) and
//! the model event stream ([`crate::stream`]). With an unbounded channel a fast
//! producer and a slow (or absent) consumer retain every queued item, so memory
//! grows O(events). A bounded channel caps retention at O(capacity): once it is
//! full the producer waits, which is exactly the backpressure we want. Order and
//! termination are preserved — the channel stays FIFO and each item is still
//! delivered (or the send errors on a closed channel) exactly once.

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// Items a bounded seam buffers before the producer waits. Large enough to smooth
/// normal bursts, small enough that retained memory stays O(1) in the event count.
pub(crate) const CHANNEL_CAPACITY: usize = 1024;

/// Send `value` on a bounded channel, blocking the producer only while it is full.
///
/// The fast path is a non-blocking `try_send`, so the common case (and every
/// current-thread runtime, which never fills the channel) never blocks. Only when
/// the channel is full does the producer wait for capacity — the backpressure.
/// The producer is synchronous but runs either inside the tokio runtime (the
/// stream forwarder and the tool `on_update` callback are invoked from spawned
/// tasks) or from a plain thread (scripted providers, tests). Inside a
/// multi-thread runtime we `block_in_place` so the worker is freed to drain the
/// consumer while we wait; outside a runtime we use `blocking_send`. A closed
/// channel drops the value and returns without waiting, which every caller
/// already ignores.
pub(crate) fn block_send<T>(tx: &mpsc::Sender<T>, value: T) {
    match tx.try_send(value) {
        Ok(()) => {}
        Err(TrySendError::Closed(_)) => {}
        Err(TrySendError::Full(value)) => {
            if tokio::runtime::Handle::try_current().is_ok() {
                let handle = tokio::runtime::Handle::current();
                tokio::task::block_in_place(|| {
                    let _ = handle.block_on(tx.send(value));
                });
            } else {
                let _ = tx.blocking_send(value);
            }
        }
    }
}
