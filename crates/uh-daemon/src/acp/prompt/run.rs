//! The prompt turn's body: the engine admission, the compaction settle loop,
//! and the session-command segments that run inside it.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use uh_core::session_engine::session_commands::execute_session_command;
use uh_core::session_engine::session_commands::SessionCommandParams;
use uh_core::session_engine::{PromptOptions, PromptOutcome, StreamingBehavior};

use super::super::compaction_arms::CompactionCheckRun;
use super::super::context_events;
use super::super::meta::{self, UnharnessedEventPhase, UnharnessedOutcome};
use super::super::session::{self, AcpSession, TurnBoundary};
use super::super::types::AcpSessionUpdate;
use super::super::ConnectionState;
use super::super::{events, internal_error, producer, AcpModeState};
use super::settle::{cancelled_before_start, clear_prompt_slot, settle_turn, PromptAnswer};
use super::turn::{admit_wake, retry_failed_turn, TurnStart};

/// Hard ceiling on the settle loop's boundary re-issues: a backstop against
/// a compaction arm that re-issues the turn without the transcript
/// advancing. The non-progression guard below settles the common case (a
/// boundary that appended nothing) on the next turn; this bound stops the
/// pathological case where each re-issue still appends a fresh row, so the
/// loop can never spin forever.
const MAX_SETTLE_CONTINUATIONS: u64 = 1024;

/// One prompt turn: admission into the engine (a model turn or a session
/// command), the compaction settle loop, and the correlated boundary /
/// completion envelope in front of the response (a wake turn answers no
/// request).
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_prompt_turn(
    start: TurnStart,
    session_id: String,
    turn_id: u64,
    generation: u64,
    session: Arc<AcpSession>,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    // The request this turn answers (a wake answers none): owned by a guard
    // so a bounded close that aborts this task still answers it with the
    // cancelled stop reason instead of leaving its responder parked.
    let mut answer = PromptAnswer::new(
        match &start {
            TurnStart::Prompt { id, .. } => Some(id.clone()),
            TurnStart::Wake(_) => None,
        },
        tx,
    );
    // Where the conversation stands before the prompt: going back there
    // sends it again, changed.
    let rewind_to = match &start {
        // A side question (`/btw`) is not a rewind point: it leaves no turn.
        TurnStart::Prompt { side: true, .. } | TurnStart::Wake(_) => None,
        TurnStart::Prompt { .. } => {
            let persistence = mode.engine.session.shared_persistence();
            let session = persistence.lock().await;
            session.get_leaf_id().map(str::to_string)
        }
    };
    // Snapshot the kernel namespace as of this point (the turn-start leaf), so
    // a rewind back to before this prompt restores the REPL to match the
    // rewound context. Best-effort: a stopped kernel or ephemeral session is a
    // no-op. Only a real prompt is a rewind point (not a side question / wake).
    if let Some(entry_id) = rewind_to.as_deref() {
        mode.engine.capture_rewind_point(entry_id).await;
    }
    // What started the turn comes first in it: a client tells its own
    // prompt from a wake by it.
    let turn_start = meta::UnharnessedTurnStartMeta {
        origin: match &start {
            TurnStart::Prompt { side: true, .. } => uh_types::acp::meta::turn_origin::SIDE,
            TurnStart::Prompt { .. } => uh_types::acp::meta::turn_origin::PROMPT,
            TurnStart::Wake(_) => uh_types::acp::meta::turn_origin::WAKE,
        }
        .to_string(),
        wake: match &start {
            TurnStart::Prompt { .. } => None,
            TurnStart::Wake(wake) => Some(wake.kind().to_string()),
        },
        rewind_to,
    };
    session
        .producer()
        .publish(
            &AcpSessionUpdate::SessionInfoUpdate {
                meta: meta::unharnessed_meta(&meta::UnharnessedSessionMeta {
                    turn_start: Some(turn_start),
                    ..Default::default()
                }),
            },
            turn_id,
            UnharnessedEventPhase::Event,
            None,
        )
        .await;
    let boundary = TurnBoundary::capture(mode.engine.session.agent()).await;
    // The pre-turn compaction arms (TS `_runPreTurnCompaction`,
    // `beforeModelSelection`): a stale overflow from the previous run
    // recovers on the newly admitted prompt, then a threshold crossing
    // compacts before the turn runs. Session commands never reach the
    // prompt commit in TS, so they never fire the arms; a busy agent
    // queues the prompt below without a session-level boundary (the
    // settled-turn check after the drain covers the turn).
    let session_command = match &start {
        TurnStart::Prompt { prompt, side, .. } => {
            // A side question never compacts or classifies as a command.
            !*side
                && mode
                    .engine
                    .session
                    .classify_session_command(&prompt.text)
                    .is_some()
        }
        TurnStart::Wake(_) => false,
    };
    if !session_command {
        let busy = mode.engine.session.agent().is_streaming().await;
        if !busy {
            session.run_pre_turn_compaction(&mode).await;
            // The pre-turn boundary can arm a nudge (and open the window the
            // `compress` tool is legitimate in): publish it before the turn's
            // first request goes out.
            context_events::publish_context_notifications(
                &mode.engine,
                session.producer(),
                turn_id,
            )
            .await;
        }
    }
    // A cancel that landed while compaction ran has already aborted any
    // active run, but the model turn has not started yet. Do not admit it:
    // otherwise the agent would stream and persist a full turn after the
    // client was told it was cancelled.
    if session.cancel_requested() {
        cancelled_before_start(
            &state,
            &session,
            answer,
            &session_id,
            turn_id,
            generation,
            &mode.config_refresh_pending,
        )
        .await;
        return;
    }
    // Narrow window guard: a cancel can land after the check above but
    // before the admission call registers the agent run. The notification's
    // `abort()` finds no run then, so watch the cancel signal here and abort
    // as soon as the run appears. Without this the agent completes (and the
    // engine persists) a full model turn after the client was cancelled.
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    let cancel_guard = {
        let session = session.clone();
        let mut cancelled = session.cancel_watcher();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut done_rx => return,
                    changed = cancelled.changed() => {
                        if changed.is_err() {
                            // Sender parti : la session est fermée, on arrête
                            // de tourner (sinon `changed()` rend `Err` sans
                            // suspension et la boucle spin à 100 % CPU).
                            return;
                        }
                        if !session.cancel_requested() {
                            continue;
                        }
                        // The run may still be registering; wait for it
                        // (bounded by the admission call's completion). The
                        // agent's idle watch flips the moment the run
                        // registers or settles, so this parks instead of
                        // polling: the previous 1 ms sleep woke ~1000 times a
                        // second for the whole admission window.
                        let mut idle = session.agent().run_started_watcher();
                        loop {
                            if session.agent().is_streaming().await {
                                session.abort_turn();
                                return;
                            }
                            tokio::select! {
                                _ = &mut done_rx => return,
                                changed = idle.changed() => {
                                    if changed.is_err() {
                                        // Watch fermée : aucun run n'est enregistré et
                                        // plus aucun événement ne viendra. Ne pas
                                        // reboucler (sinon `changed()` rend Err sans
                                        // suspension et la boucle spin à 100 % sur un
                                        // worker runtime pendant toute la fenêtre
                                        // d'admission) : parker sur `done_rx` seul.
                                        let _ = &mut done_rx.await;
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        })
    };
    let admission = match start {
        TurnStart::Prompt { prompt, side, .. } => {
            let images = prompt
                .images
                .into_iter()
                .map(|image| uh_agent::types::ImageContent {
                    data: image.data,
                    mime_type: image.mime_type,
                    rest: uh_types::JsonMap::new(),
                })
                .collect();
            let options = PromptOptions {
                streaming_behavior: Some(StreamingBehavior::FollowUp),
                queue_if_busy: true,
            };
            // A side question (`/btw`) runs without touching the session.
            let admission = if side {
                mode.engine
                    .session
                    .side_prompt(&prompt.text, images, options)
                    .await
            } else {
                mode.engine
                    .session
                    .prompt_with_images(&prompt.text, images, options)
                    .await
            };
            admission
        }
        TurnStart::Wake(wake) => admit_wake(&mode, wake).await,
    };
    let _ = done_tx.send(());
    cancel_guard.abort();

    // A cancel that landed while `prompt_with_images` was admitting can no
    // longer be stopped by the notification's `abort()` (the run may have
    // registered after it fired). Catch it here: drop the admitted outcome,
    // clear any queued follow-up, and settle as cancelled. This is the check
    // that keeps a cancel from streaming/persisting a whole model turn.
    if session.cancel_requested() {
        if matches!(&admission, Ok(PromptOutcome::Prompt)) {
            session.abort_turn();
            mode.engine.session.agent().wait_for_idle().await;
        }
        cancelled_before_start(
            &state,
            &session,
            answer,
            &session_id,
            turn_id,
            generation,
            &mode.config_refresh_pending,
        )
        .await;
        return;
    }

    // The settled-turn outcome: the failure text (a failed turn errors the
    // request) and whether the turn ran at all.
    let mut turn_failure: Option<String> = None;
    let ran_model_turn;

    match admission {
        // Session commands (`/compact`) never admit a
        // model turn: the durable echo row replaces the user row. Execute
        // them and publish their namespaced events.
        Ok(PromptOutcome::SessionCommand(command)) => {
            match run_session_command_segment(&mode, &session, &command).await {
                Ok(ran) => ran_model_turn = ran,
                Err(_) if session.cancel_requested() => {
                    cancelled_before_start(
                        &state,
                        &session,
                        answer,
                        &session_id,
                        turn_id,
                        generation,
                        &mode.config_refresh_pending,
                    )
                    .await;
                    return;
                }
                Err(error) => {
                    // Command execution could not start (no resolved model):
                    // an admission-style error boundary, never an invented
                    // terminal-quiescence update.
                    let failure = format!("{error:#}");
                    let _ = session::publish_response_boundary(
                        &session,
                        turn_id,
                        false,
                        UnharnessedOutcome::Error,
                        Some(&failure),
                    )
                    .await;
                    session.producer().finish_prompt(turn_id).await;
                    answer
                        .answer_with(|id| internal_error(id, &failure))
                        .await;
                    clear_prompt_slot(&state, &session, &session_id, generation).await;
                    return;
                }
            }
        }
        Ok(PromptOutcome::Prompt) => {
            ran_model_turn = true;
        }
        Err(_) if session.cancel_requested() => {
            cancelled_before_start(
                &state,
                &session,
                answer,
                &session_id,
                turn_id,
                generation,
                &mode.config_refresh_pending,
            )
            .await;
            return;
        }
        Err(error) => {
            // Failed prompt admission gets one correlated error boundary; it
            // never gets an invented terminal-quiescence update.
            let failure = format!("{error:#}");
            let _ = session::publish_response_boundary(
                &session,
                turn_id,
                false,
                UnharnessedOutcome::Error,
                Some(&failure),
            )
            .await;
            session.producer().finish_prompt(turn_id).await;
            answer
                .answer_with(|id| internal_error(id, &failure))
                .await;
            clear_prompt_slot(&state, &session, &session_id, generation).await;
            return;
        }
    }

    if ran_model_turn {
        mode.engine.session.agent().wait_for_idle().await;
    }

    // The turn-settlement loop: classify each settled turn and run the
    // automatic compaction arms at its boundary (TS `_checkCompaction` at
    // `agent_end`). A boundary that re-issues the turn (the overflow arm's
    // compact-and-retry, the threshold stop) runs as the next turn of the
    // same prompt, so every boundary in the run hosts its arms.
    // Two O(1) guards keep a re-issuing arm from spinning the loop forever:
    // a re-issue ceiling, and a non-progression check that settles as soon
    // as a re-issue leaves the latest assistant message unchanged (nothing
    // was appended to classify).
    let mut continuations: u64 = 0;
    let mut last_progress_len: Option<usize> = None;
    loop {
        continuations += 1;
        if continuations > MAX_SETTLE_CONTINUATIONS {
            turn_failure = Some(format!(
                "the turn did not settle after {MAX_SETTLE_CONTINUATIONS} continuations"
            ));
            break;
        }
        if session.cancel_requested() || !ran_model_turn {
            break;
        }
        let Some(final_message) =
            session::latest_assistant_message(mode.engine.session.agent()).await
        else {
            break;
        };
        // The newest assistant predates the turn: the turn appended
        // none, so there is nothing to classify.
        if boundary.contains_wire(&final_message) {
            break;
        }
        // Non-progression guard: the transcript did not grow since the
        // previous iteration, so the boundary re-issued the turn without
        // appending one (the latest assistant is unchanged). Settle
        // instead of re-issuing again. The agent message count is a
        // monotonic O(1) progress signal: every re-issued turn appended
        // rows and moved it.
        let progress_len = mode.engine.session.agent().state().await.messages.len();
        if last_progress_len == Some(progress_len) {
            break;
        }
        last_progress_len = Some(progress_len);
        // An aborted turn resets the overflow machine and settles (TS
        // `_checkCompaction`'s abort arm).
        if final_message.stop_reason == uh_types::ai::StopReason::Aborted {
            session.reset_overflow_recovery();
            break;
        }
        // A failed turn first goes through the provider retry/failover
        // chain (TS `_handleRetryableError` precedes `_checkCompaction` at
        // `agent_end`): the retried turn is the one the boundary classifies,
        // and a quota park settles the prompt until its wake resumes it.
        let final_message = if final_message.stop_reason == uh_types::ai::StopReason::Error {
            match retry_failed_turn(&mode, &session, &final_message).await {
                Ok(retried) if retried.parked => break,
                Ok(retried) => match uh_types::ai::AssistantMessage::try_from(&retried.message) {
                    Ok(message) => message,
                    Err(error) => {
                        turn_failure = Some(format!("{error:#}"));
                        break;
                    }
                },
                Err(error) => {
                    turn_failure = Some(format!("{error:#}"));
                    break;
                }
            }
        } else {
            final_message
        };
        // A settled non-error assistant message resets the overflow
        // machine (TS resets `_overflowRecovery` at every non-error
        // assistant `message_end`), then the boundary check runs.
        if final_message.stop_reason != uh_types::ai::StopReason::Error {
            session.reset_overflow_recovery();
        }
        // TS `_checkCompaction` at `agent_end`: the overflow arm (Case 1,
        // with its compact-and-retry), then the threshold arm (which, under
        // the settled boundary's queue policy).
        tracing::info!(event = "compaction_start", acp_session_id = %session.id);
        let check = session.check_compaction(&mode, &final_message).await;
        tracing::info!(
            event = "compaction_end",
            acp_session_id = %session.id,
            outcome = ?check
        );
        // The settled-turn boundary runs the same nudge decision: a crossing
        // here is published (and its window opened) with this turn.
        context_events::publish_context_notifications(&mode.engine, session.producer(), turn_id)
            .await;
        if session.cancel_requested() {
            break;
        }
        // The overflow arm compacted, or the threshold stopped the run
        // mid tool chain: the compacted context re-issues the turn without
        // a new user message (TS `agent.continue()`); the settled run
        // re-enters this loop through its own boundary.
        if check == CompactionCheckRun::OverflowRetry
            || mode.engine.session.take_threshold_stop().await
        {
            if let Err(error) = mode.engine.session.agent().continue_run().await {
                turn_failure = Some(format!("{error:#}"));
                break;
            }
            mode.engine.session.agent().wait_for_idle().await;
            continue;
        }
        // A failed turn ends the run with its error once the boundary
        // check could not save it (an overflow recovery that re-issued
        // handled it above).
        if final_message.stop_reason == uh_types::ai::StopReason::Error {
            turn_failure = Some(
                final_message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "the model request failed".to_string()),
            );
            break;
        }
        // The settled turn ends the run: a wake that came due during it (a
        // detached `bash()` completion, a quota reset) waits for this turn
        // to answer, and the wake watcher then runs it as a turn of its
        // own, as a reload shows it.
        break;
    }

    // THE TURN'S OWN EXIT DRAIN (errors C2). The seams above drain as they
    // run, so a fold journaled in a turn that ends normally is published
    // while the turn is live. A turn that ends EARLY — the abort arm above, a
    // cancel that landed mid-turn, a failed admission after a tool ran —
    // leaves the fold in the sink: every loop exit below skips the settled
    // seam, and the ACP event handler drops its own drain the moment
    // `cancel_requested` is set. The queued fold then surfaced in the NEXT
    // turn's pre-admission drain, stamped with the new turn's `promptTurnId`
    // (or never, if the session closed), while `_meta.unharnessed.context`
    // had already announced the block: the two surfaces diverged, and the
    // module's "each event reaches the client exactly once" held for every
    // turn except the one that produced it.
    //
    // One drain after the loop, before the terminal frame, closes that: the
    // queue is a take, so a settled turn (already drained at its seam)
    // publishes nothing here, and an early exit publishes what it produced
    // under the turn that produced it.
    context_events::publish_context_notifications(&mode.engine, session.producer(), turn_id).await;
    settle_turn(
        &state,
        &session,
        answer,
        &session_id,
        turn_id,
        generation,
        &mode.config_refresh_pending,
        turn_failure,
    )
    .await;
}

/// Execute one session command and publish its namespaced events:
/// compaction outcomes.
async fn run_session_command_segment(
    mode: &AcpModeState,
    session: &Arc<AcpSession>,
    command: &uh_core::session_engine::slash_commands::SessionSlashCommand,
) -> anyhow::Result<bool> {
    // The command executor runs on one model/key pair read through the
    // config queue: a concurrent picker switch cannot hand `/compact`
    // the pre-switch model with the switched provider's key.
    let (model, api_key) = mode.model_and_api_key().await;
    let Some(model) = model else {
        // Unreachable in practice (the engine assembly requires a model);
        // fail as a request error instead of a turn failure.
        anyhow::bail!("No model available to run the session command");
    };
    let compacts = command.name == "compact";
    if compacts {
        session.usage.compacting(true).await;
    }
    let execution = {
        let mut params = SessionCommandParams {
            model: &model,
            api_key,
        };
        execute_session_command(&mode.engine, &mut params, command).await
    };
    if compacts {
        session.usage.compacting(false).await;
    }

    // A compaction publishes its namespaced event whether it ran (result
    // fields present, `outcome: ran`) or skipped (`outcome: skipped` with the
    // command's own reason): the skip is observable AND its reason reaches the
    // client, not only the command's text row.
    let compaction_event = if command.name == "compact" {
        Some(match &execution.compaction {
            Some(compaction) => events::AcpEngineEvent::CompactionEnd {
                tokens_before: Some(compaction.result.tokens_before),
                summary: Some(compaction.result.summary.clone()),
                outcome: events::CompactionEndOutcome::Ran,
                error: None,
            },
            None => events::AcpEngineEvent::CompactionEnd {
                tokens_before: None,
                summary: None,
                outcome: events::CompactionEndOutcome::Skipped,
                error: execution.compaction_skipped.map(str::to_string),
            },
        })
    } else {
        None
    };
    if let Some(event) = compaction_event {
        session.publish_engine_event(&event).await;
    }
    publish_command_output(session, command.name, &execution).await;
    Ok(false)
}

/// Publish what a session command answered: its shown result rows (the
/// a refusal), then a skipped compaction's reason.
async fn publish_command_output(
    session: &Arc<AcpSession>,
    name: &str,
    execution: &uh_core::session_engine::session_commands::SessionCommandExecution,
) {
    let rows = execution
        .messages
        .iter()
        .filter(|row| {
            row.display
                && row.custom_type
                    == uh_types::slash_commands::SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE
        })
        .map(|row| {
            let severity = row
                .details
                .as_ref()
                .and_then(|details| details.get("severity"))
                .and_then(Value::as_str)
                .unwrap_or("info");
            (row.content.text(), severity)
        });
    let skipped = execution
        .compaction_skipped
        .map(|reason| (reason.to_string(), "warning"));
    let turn_id = session.producer().active_prompt_turn().await;
    for (text, severity) in rows.chain(skipped) {
        let update = AcpSessionUpdate::SessionInfoUpdate {
            meta: meta::unharnessed_meta(&meta::UnharnessedSessionMeta {
                command: Some(meta::UnharnessedCommandMeta {
                    name: name.to_string(),
                    text,
                    severity: severity.to_string(),
                }),
                ..Default::default()
            }),
        };
        session
            .producer()
            .publish(&update, turn_id, UnharnessedEventPhase::Event, None)
            .await;
    }
}
