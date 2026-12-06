//! The official ACP transport: the `agent-client-protocol` SDK owns the
//! stdio JSON-RPC connection, and this module adapts it to the mode's
//! bounded write queue.
//!
//! The SDK's [`Lines`] transport is built from two halves this module
//! supplies: an outgoing [`Sink`] of already-serialized JSON lines that
//! feeds the connection's bounded write queue (so responses and
//! `session/update` notifications interleave in publication order, exactly
//! like the hand-rolled writer did), and an incoming [`Stream`] of the
//! client's lines. The SDK parses, dispatches and answers; the mode keeps
//! its queue, its backpressure policy and its frame shapes.
//!
//! Ported/adapted from the hand-rolled `jsonrpc.rs` framing this replaces;
//! the framing itself now comes from
//! <https://github.com/agentclientprotocol/rust-sdk> (MIT).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

use agent_client_protocol::{ConnectTo, Lines, Role, UntypedRole};
use futures::{Sink, Stream};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};

use super::producer::FrameSink;

/// A line-oriented sink that forwards each serialized frame into the
/// connection's bounded write queue.
///
/// A slot is reserved before the line is accepted and the reserved slot is
/// what carries the frame, so a client that stops reading blocks the SDK's
/// writer instead of growing memory, and no placeholder frame is ever
/// queued. The queue is the same one the session producers write to, so
/// responses and `session/update` notifications never reorder.
struct QueueSink {
    tx: FrameSink,
    /// The slot `poll_ready` reserved, filled by `start_send`.
    reserved: Option<mpsc::OwnedPermit<Value>>,
}

impl Sink<String> for QueueSink {
    type Error = io::Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        if self.reserved.is_some() {
            return Poll::Ready(Ok(()));
        }
        // `Sender::poll_reserve` is absent from this tokio version, so the
        // slot is taken with `try_reserve_owned` and readiness is re-armed
        // by the channel's own wakeup when capacity frees.
        match self.tx.sender().clone().try_reserve_owned() {
            Ok(permit) => {
                self.reserved = Some(permit);
                Poll::Ready(Ok(()))
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => Poll::Ready(Err(
                io::Error::new(io::ErrorKind::BrokenPipe, "acp write queue closed"),
            )),
        }
    }

    fn start_send(mut self: Pin<&mut Self>, item: String) -> Result<(), io::Error> {
        let permit = self
            .reserved
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "start_send before poll_ready"))?;
        // The SDK hands us one serialized JSON-RPC frame per line. Parsing
        // it back into a `Value` keeps the queue's item type (and every
        // producer call site) unchanged.
        let value: Value = serde_json::from_str(&item)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        permit.send(value);
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        self.reserved = None;
        Poll::Ready(Ok(()))
    }
}

/// The client's stdin as a stream of lines, without the trailing newline.
fn stdin_lines() -> impl Stream<Item = io::Result<String>> + Send + 'static {
    futures::stream::unfold(
        BufReader::new(tokio::io::stdin()),
        |mut reader| async move {
            let mut line = String::new();
            match reader.read_line(&mut line).await {
                Ok(0) => None,
                Ok(_) => {
                    while line.ends_with('\n') || line.ends_with('\r') {
                        line.pop();
                    }
                    Some((Ok(line), reader))
                }
                Err(error) => Some((Err(error), reader)),
            }
        },
    )
}

/// The transport the SDK connection runs on: the mode's bounded queue
/// outward, the client's lines inward.
pub(super) struct QueueTransport {
    outgoing: FrameSink,
}

impl QueueTransport {
    pub(super) fn new(outgoing: FrameSink) -> Self {
        Self { outgoing }
    }
}

impl ConnectTo<UntypedRole> for QueueTransport {
    async fn connect_to(
        self,
        client: impl ConnectTo<<UntypedRole as Role>::Counterpart>,
    ) -> Result<(), agent_client_protocol::Error> {
        let lines = Lines::new(
            QueueSink {
                tx: self.outgoing,
                reserved: None,
            },
            stdin_lines(),
        );
        ConnectTo::<UntypedRole>::connect_to(lines, client).await
    }
}

/// The SDK connection context the handlers share, so a spawned turn can
/// still answer requests and publish notifications.
pub(super) type ClientConnection =
    agent_client_protocol::ConnectionTo<<UntypedRole as Role>::Counterpart>;
