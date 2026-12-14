//! The prompt turn's admission: a client `session/prompt` and the agent's own
//! wake turns, plus the per-turn provider retry/failover helper. The turn body
//! itself lives in [`super::run`].

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use uh_core::session_engine::turn_retry::{RetriedTurn, TurnRetryHost};
use uh_core::session_engine::wakes::Wake;
use uh_core::session_engine::{PromptOptions, PromptOutcome};

use super::super::session::{self, AcpSession};
use super::super::types::PromptParams;
use super::super::{internal_error, jsonrpc, producer, stop_reason_response, AcpModeState};
use super::super::{AcpStopReason, ConnectionState};
use super::images::image_refusal_async;
use super::run::run_prompt_turn;
use crate::acp::faux_script_active;

pub(crate) async fn handle_session_prompt(
    id: Value,
    raw_params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    if admit_session_prompt(&id, &raw_params, &state, &mode, &tx).await {
        return;
    }
    // A wake turn the agent started holds the session: the prompt waits
    // for it on its own task (the reader keeps serving session/cancel),
    // then is admitted again.
    tokio::spawn(async move {
        // A wake turn holds the session. Wait for its task to end instead of
        // polling: the slot clear below wakes this waiter once per turn, so an
        // idle session parked here does zero wake-ups per second (the previous
        // 50 ms sleep polled ~20 times a second for as long as the wake ran).
        loop {
            // Register for the wake BEFORE deciding to park, under the
            // same state lock that clears the slot: a `notify_waiters`
            // landing between the state read and `notified().await`
            // used to be lost, parking this prompt forever.
            let (signal, wake_running) = {
                let guard = state.lock().await;
                let Some(entry) = guard.session.as_ref() else {
                    // The session closed while we waited: nothing to admit into.
                    return;
                };
                let signal = Arc::clone(&entry.prompt_task_signal);
                let mut notified = Box::pin(signal.notified_owned());
                notified.as_mut().enable();
                let wake_running = entry.prompt_task.is_some() && entry.prompt_is_wake;
                (notified, wake_running)
            };
            if !wake_running && admit_session_prompt(&id, &raw_params, &state, &mode, &tx).await {
                break;
            }
            signal.await;
        }
    });
}

/// Admit one `session/prompt`. `false` when a wake turn holds the session:
/// nothing was answered, the caller admits again once it settles. The slot
/// is taken under one state lock, so a wake turn cannot start in between.
async fn admit_session_prompt(
    id: &Value,
    raw_params: &Value,
    state: &Arc<Mutex<ConnectionState>>,
    mode: &AcpModeState,
    tx: &producer::FrameSink,
) -> bool {
    let params = PromptParams::parse(raw_params);
    // The image refusal reads settings files: take it (on the blocking
    // pool) BEFORE the state lock, so the lock is never held across
    // file IO. Parse failure here is the in-lock parse's business.
    let precomputed_refusal = match session::AdmittedPrompt::parse(&params.prompt) {
        Ok(prompt) => image_refusal_async(mode, &prompt.images).await,
        Err(_) => None,
    };
    // Admission: one prompt turn at a time, behind any started cancellation.
    let mut guard = state.lock().await;
    let closing = guard.session_close_in_flight;
    let Some(entry) = guard.session.as_mut() else {
        drop(guard);
        let _ = tx
            .send_response(internal_error(
                id,
                &format!("Unknown ACP session: {}", params.session_id),
            ))
            .await;
        return true;
    };
    // One connection hosts one session, but the id still has to name it:
    // without this check a prompt addressed to a stale/typo'd id would run
    // on whichever session happens to be open (and stream under that id).
    // `session/close` and `session/cancel` apply the same admission rule.
    if entry.session.id != params.session_id {
        drop(guard);
        let _ = tx
            .send_response(internal_error(
                id,
                &format!("Unknown ACP session: {}", params.session_id),
            ))
            .await;
        return true;
    }
    if closing {
        drop(guard);
        let _ = tx
            .send_response(internal_error(
                id,
                &format!("ACP session is closing: {}", params.session_id),
            ))
            .await;
        return true;
    }
    if entry.prompt_task.is_some() {
        if entry.prompt_is_wake {
            return false;
        }
        drop(guard);
        let _ = tx
            .send_response(internal_error(
                id,
                "A prompt turn is already running for this ACP session",
            ))
            .await;
        return true;
    }
    let session = entry.session.clone();
    // Claim the turn against the cancel epoch under this lock. A cancel that
    // lands while `begin_prompt` takes the producer's lock is seen by the
    // second read, so admission and cancel cannot both answer this prompt.
    // A cancel after the claim is owned by the turn itself (see the check
    // before `prompt_with_images`).
    let epoch = session.cancel_epoch();
    let generation = session.next_turn_generation();
    session.unseal_turn();
    let turn_id = session.producer().begin_prompt().await;
    if session.cancel_requested() || session.cancel_epoch() != epoch {
        // A cancel raced the previous turn's settlement and reached an idle
        // session. Consume it here with the same slot bookkeeping as a
        // settlement: leaving it set would answer the next real turn
        // `cancelled` without running it (a second answer for one cancel).
        session.seal_turn();
        session.producer().finish_prompt(turn_id).await;
        session.drop_steers();
        session.clear_cancel();
        session.poke_wakes();
        drop(guard);
        let _ = tx
            .send_response(jsonrpc::response(
                id,
                &stop_reason_response(AcpStopReason::Cancelled),
            ))
            .await;
        return true;
    }

    let admitted_prompt = match session::AdmittedPrompt::parse(&params.prompt) {
        Ok(prompt) => prompt,
        Err(error) => {
            session.producer().finish_prompt(turn_id).await;
            drop(guard);
            let _ = tx.send(session::prompt_block_error(id, &error)).await;
            return true;
        }
    };
    if let Some(refusal) = precomputed_refusal {
        session.producer().finish_prompt(turn_id).await;
        drop(guard);
        let _ = tx
            .send_response(jsonrpc::error_response(
                id,
                jsonrpc::INVALID_PARAMS,
                "Invalid params",
                Some(&serde_json::json!({ "details": refusal })),
            ))
            .await;
        return true;
    }

    // The turn runs as its own task so the reader loop can keep serving
    // session/cancel and session/close while it settles.
    entry.prompt_task_signal.notify_waiters();
    entry.prompt_task = Some(tokio::spawn(run_prompt_turn(
        TurnStart::Prompt {
            id: id.clone(),
            prompt: admitted_prompt,
            side: params.side,
        },
        params.session_id.clone(),
        turn_id,
        generation,
        session,
        state.clone(),
        mode.clone(),
        tx.clone(),
    )));
    entry.prompt_is_wake = false;
    true
}

/// What starts a prompt turn.
pub(super) enum TurnStart {
    /// A client `session/prompt`; its JSON-RPC id answers the turn.
    Prompt {
        id: Value,
        prompt: session::AdmittedPrompt,
        /// A side question (`/btw`): answered without touching the session.
        side: bool,
    },
    /// A wake the agent runs on its own: no request waits for it.
    Wake(Wake),
}

/// Start a wake turn when the session is open and idle. The wake comes
/// back when a prompt turn holds the session (it runs once that turn has
/// answered), the session is closing or cancelled, or none is open.
pub(crate) async fn start_wake_turn(
    wake: Wake,
    state: &Arc<Mutex<ConnectionState>>,
    mode: &AcpModeState,
    tx: &producer::FrameSink,
) -> Result<(), Wake> {
    let mut guard = state.lock().await;
    let closing = guard.session_close_in_flight;
    let Some(entry) = guard.session.as_mut() else {
        return Err(wake);
    };
    if closing || entry.prompt_task.is_some() || entry.session.cancel_requested() {
        return Err(wake);
    }
    let epoch = entry.session.cancel_epoch();
    let generation = entry.session.next_turn_generation();
    entry.session.unseal_turn();
    let turn_id = entry.session.producer().begin_prompt().await;
    if entry.session.cancel_requested() || entry.session.cancel_epoch() != epoch {
        // A cancel landed during admission: drop the wake without running
        // it and consume the flag so it cannot cancel a later prompt.
        entry.session.seal_turn();
        entry.session.producer().finish_prompt(turn_id).await;
        entry.session.drop_steers();
        entry.session.clear_cancel();
        entry.session.poke_wakes();
        return Err(wake);
    }
    // The slot is set under the same lock the turn's settlement takes to
    // clear it, so a quick turn can never leave a finished task behind.
    entry.prompt_task_signal.notify_waiters();
    entry.prompt_task = Some(tokio::spawn(run_prompt_turn(
        TurnStart::Wake(wake),
        entry.session.id.clone(),
        turn_id,
        generation,
        entry.session.clone(),
        state.clone(),
        mode.clone(),
        tx.clone(),
    )));
    entry.prompt_is_wake = true;
    Ok(())
}

/// Admit a wake's turn: a `bash()` completion runs on its injected row, a
/// timed wake on its marker prompt.
pub(super) async fn admit_wake(mode: &AcpModeState, wake: Wake) -> anyhow::Result<PromptOutcome> {
    match wake {
        Wake::BashDone(messages) | Wake::IpythonDone(messages) => {
            mode.engine
                .session
                .prompt_injected_messages(&messages)
                .await
        }
        Wake::Marker(text) => {
            mode.engine
                .session
                .prompt(text, PromptOptions::default())
                .await
        }
    }
}

/// Re-issue a failed turn under the provider retry/failover policy. The
/// chain's future is not `Send` (its quota-park seam), so it runs on a
/// blocking thread; the session's cancel stops its backoff waits.
pub(super) async fn retry_failed_turn(
    mode: &AcpModeState,
    session: &Arc<AcpSession>,
    failed: &uh_types::ai::AssistantMessage,
) -> anyhow::Result<RetriedTurn> {
    // Typed field-by-field conversion replaces the wire round-trip.
    let failed = uh_agent::types::AssistantMessage::from(failed.clone());
    let engine = Arc::clone(&mode.engine);
    let cwd = std::path::PathBuf::clone(&mode.actual_cwd);
    let agent_dir = std::path::PathBuf::clone(&mode.agent_dir);
    let provider_target = Arc::clone(&mode.provider_target);
    let session = Arc::clone(session);
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(async {
            let host = TurnRetryHost {
                cwd: &cwd,
                agent_dir: &agent_dir,
                provider_target: &provider_target,
                failover: !faux_script_active(),
                max_park: None,
            };
            // ACP has no retry update; the outcome row persists.
            engine
                .retry_failed_turn(&host, failed, &|| session.cancel_requested(), &mut |_| {})
                .await
        })
    })
    .await
    .map_err(|error| anyhow::anyhow!("the provider retry task failed: {error}"))?
}
