//! The turn's correlated settlement: the response boundary, the completion
//! envelope and the stop reason in front of the response, plus the slot
//! bookkeeping that hands the session back.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use super::super::meta::UnharnessedOutcome;
use super::super::session::{self, AcpSession};
use super::super::ConnectionState;
use super::super::{internal_error, jsonrpc, producer, stop_reason_response, AcpStopReason};

/// Upper bound on the settle path's wait for fire-and-forget config refreshes.
/// A refresh that never finishes cannot park a detached turn (or its close)
/// forever; a cancel escapes the wait earlier through `cancel_watcher`.
const SETTLE_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// The in-flight `session/prompt` request, answered exactly once.
///
/// A bounded `session/close` aborts the turn task when the teardown times
/// out; a plain abort drops the future before it settles, and no frame ever
/// reaches the writer, so the request's SDK responder would stay parked
/// forever. This guard answers it with the protocol's `cancelled` stop
/// reason if it is dropped un-answered, and is disarmed the moment a
/// response is queued ([`Self::answer_with`]): `abort()` only drops the
/// future at an await point, and no await sits between the queued frame
/// and the disarm, so an abort after the answer cannot queue a second one.
pub(super) struct PromptAnswer {
    id: Option<Value>,
    tx: producer::FrameSink,
}

impl PromptAnswer {
    pub(super) fn new(id: Option<Value>, tx: producer::FrameSink) -> Self {
        Self { id, tx }
    }

    /// Queue the response `build` makes for the prompt id, then disarm.
    pub(super) async fn answer_with(&mut self, build: impl FnOnce(&Value) -> Value) {
        let Some(id) = self.id.as_ref() else {
            return;
        };
        let _ = self.tx.send_response(build(id)).await;
        self.id = None;
    }
}

impl Drop for PromptAnswer {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let frame = jsonrpc::response(&id, &stop_reason_response(AcpStopReason::Cancelled));
        // The writer answers the responder from the frame's own payload when
        // nothing was parked for it, so a plain frame is enough here.
        match self.tx.sender().try_send(frame) {
            Err(tokio::sync::mpsc::error::TrySendError::Full(frame)) => {
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(frame).await;
                });
            }
            // Queued, or the connection is gone: nothing left to answer.
            Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

/// A stop that landed before the turn got going (the admission saw the
/// aborted agent): the turn is cancelled, not failed.
#[allow(clippy::too_many_arguments)]
pub(super) async fn cancelled_before_start(
    state: &Arc<Mutex<ConnectionState>>,
    session: &Arc<AcpSession>,
    answer: PromptAnswer,
    session_id: &str,
    turn_id: u64,
    generation: u64,
    config_refresh_pending: &std::sync::Arc<tokio::sync::watch::Sender<u64>>,
) {
    settle_turn(
        state,
        session,
        answer,
        session_id,
        turn_id,
        generation,
        config_refresh_pending,
        None,
    )
    .await;
}

/// Settle one finished turn: the correlated boundary envelope, the response,
/// and the slot bookkeeping.
#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_turn(
    state: &Arc<Mutex<ConnectionState>>,
    session: &Arc<AcpSession>,
    mut answer: PromptAnswer,
    session_id: &str,
    turn_id: u64,
    generation: u64,
    config_refresh_pending: &std::sync::Arc<tokio::sync::watch::Sender<u64>>,
    turn_failure: Option<String>,
) {
    // The agent_end picker refresh is fire-and-forget. Wait for every
    // refresh the run spawned before the turn's boundary/completion: a
    // refresh landing after terminal quiescence would put a
    // `config_option_update` after the turn's terminal frame. The wait is
    // bounded and has a cancel escape: a cancel/close arriving here must not
    // hold the cancelled response behind a slow discovery or spawn_blocking
    // refresh. Counting the tasks (rather than locking the config queue)
    // covers a task spawned but not yet holding the mutex.
    if !session.cancel_requested() {
        let mut refreshes = config_refresh_pending.subscribe();
        let mut cancelled = session.cancel_watcher();
        let _ = tokio::time::timeout(SETTLE_REFRESH_TIMEOUT, async {
            tokio::select! {
                _ = refreshes.wait_for(|pending| *pending == 0) => {}
                _ = cancelled.changed() => {}
            }
        })
        .await;
    }
    if session.cancel_requested() {
        // A cancellation before the response boundary resolves the request
        // with the protocol stop reason and no boundary frames. Hold the
        // publication gate and seal the turn first: any engine event still
        // queued behind the agent's event lock either already published
        // (before this frame) or is dropped by the subscription, never
        // published after the cancelled response as a turn-0 frame.
        let gate = session.publish_gate().lock().await;
        session.seal_turn();
        session.producer().finish_prompt(turn_id).await;
        answer
            .answer_with(|id| {
                jsonrpc::response(id, &stop_reason_response(AcpStopReason::Cancelled))
            })
            .await;
        drop(gate);
        clear_prompt_slot(state, session, session_id, generation).await;
        return;
    }

    // Seal the turn before any terminal frame and hold the gate until the
    // response is queued. An engine event that starts after the seal is
    // dropped, so the client never sees a `session/update` for a turn it
    // has already resolved.
    let gate = session.publish_gate().lock().await;
    session.seal_turn();
    let outcome = if turn_failure.is_some() {
        UnharnessedOutcome::Error
    } else {
        UnharnessedOutcome::Result
    };
    // The response boundary precedes the correlated response; the completion
    // event and terminal quiescence envelope follow it in publication order.
    if session::publish_response_boundary(session, turn_id, true, outcome, turn_failure.as_deref())
        .await
        .is_err()
    {
        session.producer().finish_prompt(turn_id).await;
        answer
            .answer_with(|id| internal_error(id, "Failed to publish ACP response boundary"))
            .await;
        drop(gate);
        clear_prompt_slot(state, session, session_id, generation).await;
        return;
    }

    if session::publish_completion_envelope(session, turn_id, outcome)
        .await
        .is_err()
    {
        session.producer().finish_prompt(turn_id).await;
        answer
            .answer_with(|id| internal_error(id, "Failed to publish ACP completion update"))
            .await;
        drop(gate);
        clear_prompt_slot(state, session, session_id, generation).await;
        return;
    }

    session.producer().finish_prompt(turn_id).await;
    answer
        .answer_with(|id| match &turn_failure {
            Some(failure) => internal_error(id, &format!("unharnessed turn failed: {failure}")),
            None => jsonrpc::response(id, &stop_reason_response(AcpStopReason::EndTurn)),
        })
        .await;
    drop(gate);
    clear_prompt_slot(state, session, session_id, generation).await;
}

/// The turn that owns the slot releases it; close/EOF no longer awaits it,
/// and the wake watcher may start the next wake turn.
///
/// A timed-out close leaves the detached turn still running while a
/// replacement session can be admitted. Ownership is therefore checked
/// twice: the entry must be this very `AcpSession` (not an id-only match on
/// a replacement), and its turn generation must still be the one this task
/// was admitted with (not a newer prompt on the same session). A stale task
/// then cannot clear a newer prompt's slot, clear its cancel, or poke its
/// wakes.
pub(super) async fn clear_prompt_slot(
    state: &Arc<Mutex<ConnectionState>>,
    session: &Arc<AcpSession>,
    session_id: &str,
    generation: u64,
) {
    let mut state = state.lock().await;
    let Some(entry) = state.session.as_mut() else {
        return;
    };
    if entry.session.id != session_id
        || !Arc::ptr_eq(&entry.session, session)
        || entry.session.turn_generation() != generation
    {
        // A stale turn must not clear a newer slot, but a parked waiter
        // must never be left asleep on a signal nobody will fire again:
        // wake the current entry's waiters so they re-read the slot.
        entry.prompt_task_signal.notify_waiters();
        return;
    }
    entry.prompt_task = None;
    entry.prompt_is_wake = false;
    entry.prompt_task_signal.notify_waiters();
    entry.session.drop_steers();
    // A cancel stops the turn it was sent during, not the next.
    entry.session.clear_cancel();
    entry.session.poke_wakes();
}
