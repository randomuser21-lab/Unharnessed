//! The prompt turn's body: the engine admission, the autonomous continuation /
//! compaction settle loop, and the session-command / goal-continuation segments
//! that run inside it.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use uh_core::autonomous::{AgentAutonomousStatus, AutonomousFollowUp};
use uh_core::session_engine::session_commands::execute_session_command;
use uh_core::session_engine::session_commands::SessionCommandParams;
use uh_core::session_engine::{PromptOptions, PromptOutcome, StreamingBehavior};

use super::super::compaction_arms::{CompactionCheckRun, ThresholdGoalQueue};
use super::super::goal_continuation;
use super::super::meta::{self, UnharnessedEventPhase, UnharnessedOutcome};
use super::super::session::{self, AcpSession, TurnBoundary};
use super::super::types::AcpSessionUpdate;
use super::super::ConnectionState;
use super::super::{events, internal_error, producer, AcpModeState};
use super::settle::{cancelled_before_start, clear_prompt_slot, settle_turn};
use super::turn::{admit_wake, retry_failed_turn, TurnStart};

/// Hard ceiling on the settle loop's continuations: a backstop against a
/// driver that re-mints a goal/autonomous continuation without the
/// transcript advancing. The non-progression guard below settles the
/// common case (a continuation that appended nothing) on the next turn;
/// this bound stops the pathological case where each re-mint still appends
/// a fresh row, so the loop can never spin forever.
const MAX_SETTLE_CONTINUATIONS: u64 = 1024;

/// One prompt turn: admission into the engine (a model turn or a session
/// command), the autonomous continuation loop, and the correlated boundary /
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
    // Where the conversation stands before the prompt: going back there
    // sends it again, changed.
    let rewind_to = match &start {
        TurnStart::Prompt { .. } => {
            let persistence = mode.engine.session.shared_persistence();
            let session = persistence.lock().await;
            session.get_leaf_id().map(str::to_string)
        }
        TurnStart::Wake(_) => None,
    };
    // What started the turn comes first in it: a client tells its own
    // prompt from a wake by it.
    let turn_start = meta::UnharnessedTurnStartMeta {
        origin: match &start {
            TurnStart::Prompt { .. } => "prompt",
            TurnStart::Wake(_) => "wake",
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
        TurnStart::Prompt { prompt, .. } => mode
            .engine
            .session
            .classify_session_command(&prompt.text)
            .is_some(),
        TurnStart::Wake(_) => false,
    };
    if !session_command {
        let busy = mode.engine.session.agent().is_streaming().await;
        if !busy {
            session.run_pre_turn_compaction(&mode).await;
        }
    }
    // A cancel that landed while compaction ran has already aborted any
    // active run, but the model turn has not started yet. Do not admit it:
    // otherwise the agent would stream and persist a full turn after the
    // client was told it was cancelled.
    if session.cancel_requested() {
        let prompt_id = match &start {
            TurnStart::Prompt { id, .. } => Some(id.clone()),
            TurnStart::Wake(_) => None,
        };
        cancelled_before_start(
            &state,
            &session,
            prompt_id.as_ref(),
            &session_id,
            turn_id,
            generation,
            &mode.config_refresh_pending,
            tx,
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
    let (id, admission) = match start {
        TurnStart::Prompt { id, prompt } => {
            let admission = mode
                .engine
                .session
                .prompt_with_images(
                    &prompt.text,
                    prompt
                        .images
                        .into_iter()
                        .map(|image| uh_agent::types::ImageContent {
                            data: image.data,
                            mime_type: image.mime_type,
                        })
                        .collect(),
                    PromptOptions {
                        streaming_behavior: Some(StreamingBehavior::FollowUp),
                        queue_if_busy: true,
                    },
                )
                .await;
            (Some(id), admission)
        }
        TurnStart::Wake(wake) => (None, admit_wake(&mode, wake).await),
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
            id.as_ref(),
            &session_id,
            turn_id,
            generation,
            &mode.config_refresh_pending,
            tx,
        )
        .await;
        return;
    }

    // The settled-turn outcome: the failure text (a failed turn errors the
    // request), the autonomous stop, and whether the turn ran at all.
    let mut turn_failure: Option<String> = None;
    let mut autonomous_stop: Option<(
        uh_core::autonomous::AutonomousStopReason,
        Box<AgentAutonomousStatus>,
    )> = None;
    let ran_model_turn;

    match admission {
        // Session commands (compact/goal/autonomous) never admit a
        // model turn: the durable echo row replaces the user row. Execute
        // them and publish their namespaced events.
        Ok(PromptOutcome::SessionCommand(command)) => {
            match run_session_command_segment(&mode, &session, &command, &mut turn_failure).await {
                Ok(ran) => ran_model_turn = ran,
                Err(_) if session.cancel_requested() => {
                    cancelled_before_start(
                        &state,
                        &session,
                        id.as_ref(),
                        &session_id,
                        turn_id,
                        generation,
                        &mode.config_refresh_pending,
                        tx,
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
                    if let Some(id) = &id {
                        let _ = tx
                            .send_response(internal_error(id, &failure))
                            .await;
                    }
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
                id.as_ref(),
                &session_id,
                turn_id,
                generation,
                &mode.config_refresh_pending,
                tx,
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
            if let Some(id) = &id {
                let _ = tx
                    .send_response(internal_error(id, &failure))
                    .await;
            }
            clear_prompt_slot(&state, &session, &session_id, generation).await;
            return;
        }
    }

    if ran_model_turn {
        mode.engine.session.agent().wait_for_idle().await;
    }

    // The turn-settlement loop: classify each settled turn, run the
    // automatic compaction arms at its boundary (TS `_checkCompaction` at
    // `agent_end`), then ask the autonomous driver what follows. A continuation runs as the next turn of the same
    // prompt, so every boundary in the run hosts its arms.
    // Two O(1) guards keep a re-minting driver from spinning the loop
    // forever: a continuation ceiling, and a non-progression check that
    // settles as soon as a continuation leaves the latest assistant
    // message unchanged (the re-mint appended nothing to classify).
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
        // previous iteration, so the continuation re-minted without
        // appending a turn (the latest assistant is unchanged). Settle
        // instead of asking the driver again. The agent message count is
        // a monotonic O(1) progress signal: every continuation that ran a
        // turn appended rows and moved it.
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
                Ok(retried) => uh_types::ai::AssistantMessage::from(&retried.message),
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
        // the settled boundary's queue policy, mints the goal continuation
        // before it compacts — the held turn runs after the boundary like
        // the TS post-compaction continue).
        tracing::info!(event = "compaction_start", acp_session_id = %session.id);
        let (check, threshold_continuation) = session
            .check_compaction(&mode, &final_message, ThresholdGoalQueue::Queue)
            .await;
        tracing::info!(
            event = "compaction_end",
            acp_session_id = %session.id,
            outcome = ?check
        );
        if session.cancel_requested() {
            if threshold_continuation.is_some() {
                // A cancellation between the mint and the run withdraws
                // the queued continuation (the TS cancel clears the
                // queue and rolls the slot back).
                goal_continuation::rollback_goal_mint(&mode).await;
            }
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
            // TS `_finishGoalForTerminalAssistantMessage` at `agent_end`:
            // the failed turn fails an active goal (the state change
            // publishes before the response settles).
            goal_continuation::fail_goal_for_terminal_error(
                &mode,
                &session,
                final_message.error_message.as_deref(),
            )
            .await;
            turn_failure = Some(
                final_message
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "the model request failed".to_string()),
            );
            break;
        }
        // The threshold arm's held goal continuation runs as the
        // post-compaction turn (TS `_schedulePostCompactionContinue` over
        // the queued follow-up): the pre-turn compaction arms run before
        // it like any admitted prompt, and its own settled boundary
        // re-enters this loop.
        if let Some(message) = threshold_continuation {
            session.run_pre_turn_compaction(&mode).await;
            if let Err(error) = mode.engine.session.prompt_injected_message(&message).await {
                turn_failure = Some(format!("{error:#}"));
                break;
            }
            mode.engine.session.agent().wait_for_idle().await;
            continue;
        }
        if session.cancel_requested() {
            break;
        }
        // TS `_getContinuationMessages` at the agent loop's natural turn
        // end: the goal arm runs before the autonomous arm with exclusive
        // priority — the budget-limit wrap-up steer first (the turn that
        // crossed the goal budget), then the natural continuation mint
        // (an active goal mints one continuation per settled boundary).
        // A minted turn runs as the next turn of the same prompt (the
        // pre-turn compaction arms run before it like any admitted
        // prompt); no active goal falls through to the autonomous arm.
        match goal_continuation::goal_follow_up(&mode, &session).await {
            goal_continuation::GoalFollowUp::Turn(message) => {
                let message = *message;
                session.run_pre_turn_compaction(&mode).await;
                if let Err(error) = mode.engine.session.prompt_injected_message(&message).await {
                    turn_failure = Some(format!("{error:#}"));
                    break;
                }
                mode.engine.session.agent().wait_for_idle().await;
            }
            // A blocked goal hands the session back to the user: no
            // autonomous turn, no wake runs behind it.
            goal_continuation::GoalFollowUp::None
                if mode.engine.goal_state().await.status == uh_types::goal::GoalStatus::Blocked =>
            {
                break;
            }
            goal_continuation::GoalFollowUp::None => {
                // A goal that just completed stops the commands it left
                // running: none of them wakes a session whose work is done.
                mode.engine.stop_after_completed_goal().await;
                match session.autonomous_follow_up(&final_message).await {
                    // A wake that came due during the run (a detached
                    // `bash()` completion, a goal backoff, a quota reset)
                    // waits for this turn to answer: the wake watcher then
                    // runs it as a turn of its own, as a reload shows it.
                    AutonomousFollowUp::Inactive => break,
                    AutonomousFollowUp::Continue { text } => {
                        // An injected continuation runs as the next turn
                        // of the same prompt (a fresh user row: the
                        // pre-turn compaction arms run before it, like
                        // any admitted prompt); its failure settles the
                        // prompt.
                        session.run_pre_turn_compaction(&mode).await;
                        if let Err(error) = mode
                            .engine
                            .session
                            .prompt(
                                &text,
                                PromptOptions {
                                    streaming_behavior: Some(StreamingBehavior::FollowUp),
                                    queue_if_busy: true,
                                },
                            )
                            .await
                        {
                            turn_failure = Some(format!("{error:#}"));
                            break;
                        }
                        mode.engine.session.agent().wait_for_idle().await;
                    }
                    AutonomousFollowUp::Stop { reason, status } => {
                        // The stop writes no row (the TS shape): the stop
                        // reason and status ride the completion update and
                        // the response's stop reason.
                        autonomous_stop = Some((reason, status));
                        break;
                    }
                }
            }
        }
    }

    settle_turn(
        &state,
        &session,
        id.as_ref(),
        &session_id,
        turn_id,
        generation,
        &mode.config_refresh_pending,
        turn_failure,
        autonomous_stop,
        tx,
    )
    .await;
}

/// Execute one session command and publish its namespaced events:
/// compaction outcomes, plus any goal state change. A goal
/// start/resume schedules its continuation context as the turn's model
/// segment after the command settles.
async fn run_session_command_segment(
    mode: &AcpModeState,
    session: &Arc<AcpSession>,
    command: &uh_core::session_engine::slash_commands::SessionSlashCommand,
    turn_failure: &mut Option<String>,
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
    // The autonomous guard scopes tightly around the executor call: a
    // scheduled continuation prompts the model below, and the event
    // listener's per-message accounting must be able to take the same
    // mutex while that turn runs.
    let compacts = command.name == "compact";
    if compacts {
        session.usage.compacting(true).await;
    }
    let execution = {
        let mut autonomous = session.autonomous.lock().await;
        let mut params = SessionCommandParams {
            model: &model,
            api_key,
            autonomous: &mut autonomous,
        };
        execute_session_command(&mode.engine, &mut params, command).await
    };
    if compacts {
        session.usage.compacting(false).await;
    }

    // A compaction publishes its namespaced event whether it ran (result
    // fields present) or skipped (the TS compaction_end with an undefined
    // result): the skip is observable, not silent.
    let compaction_event = if command.name == "compact" {
        Some(match &execution.compaction {
            Some(compaction) => events::AcpEngineEvent::CompactionEnd {
                tokens_before: Some(compaction.result.tokens_before),
                summary: Some(compaction.result.summary.clone()),
            },
            None => events::AcpEngineEvent::CompactionEnd {
                tokens_before: None,
                summary: None,
            },
        })
    } else {
        None
    };
    if let Some(event) = compaction_event {
        session.publish_engine_event(&event).await;
    }
    publish_command_output(session, command.name, &execution).await;
    if command.name == "compact" && execution.compaction.is_some() {
        // TS `compact()`'s `didCompact` + active-goal finally arm: a
        // successful manual compact with an active goal mints the owed
        // continuation (the `||= !hasQueuedMessages()` arm — the direct
        // ACP never queues work behind a session command) and the
        // continuation runs as the turn's model segment, the scheduled
        // continue over the queued follow-up.
        if let Some(message) = goal_continuation::mint_goal_continuation(mode, session).await {
            return run_goal_continuation_segment(mode, session, message, turn_failure).await;
        }
    }

    // Any goal state change (start/status/clear/pause/resume) publishes.
    session.publish_goal_update().await;

    // A scheduled goal continuation runs as the turn's model segment; its
    // settled turn participates in the settle loop like any model turn.
    if let Some(message) = execution.continuation_message {
        return run_goal_continuation_segment(mode, session, message, turn_failure).await;
    }
    Ok(false)
}

/// Run one goal-continuation segment (a goal-context row minted by the
/// goal commands or the compact-with-active-goal continue) as the turn's
/// model segment: the pre-turn compaction arms run before it like any
/// admitted prompt (TS `_runPreTurnCompaction`), the injected custom row
/// is the turn's one representation (TS's prepared-turn primary record),
/// and the settled turn's boundary re-enters the settle loop.
async fn run_goal_continuation_segment(
    mode: &AcpModeState,
    session: &Arc<AcpSession>,
    message: uh_types::session::CustomMessage,
    turn_failure: &mut Option<String>,
) -> anyhow::Result<bool> {
    session.run_pre_turn_compaction(mode).await;
    if let Err(error) = mode.engine.session.prompt_injected_message(&message).await {
        *turn_failure = Some(format!("{error:#}"));
        return Ok(false);
    }
    mode.engine.session.agent().wait_for_idle().await;
    Ok(true)
}

/// Publish what a session command answered: its shown result rows (the
/// `/goal` status, a refusal), then a skipped compaction's reason.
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
