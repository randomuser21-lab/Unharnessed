//! The agent turn loop (TS `runLoop`): assistant turns, tool-call batches,
//! steering/follow-up/continuation message polling, and stop-hook
//! evaluation. Section of the port of `packages/agent/src/agent-loop.ts`.

use std::sync::Arc;

use crate::abort::AbortSignal;
use crate::stream::StreamFn;
use crate::types::{
    AgentContext, AgentEvent, AgentMessage, AssistantContent, AssistantMessage,
    ShouldStopAfterTurnContext, StopReason, ToolResultMessage,
};

use super::abort::{
    poll_messages_unless_aborted, race_with_abort, settle_post_turn, PostTurnResult,
};
use super::response::stream_assistant_response;
use super::tools::execute_tool_calls;
use super::{AgentEventSink, AgentLoopConfig};

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

/// How many responses in a row the provider may cut at the output limit
/// before the run ends on the cut one.
const MAX_OUTPUT_LIMIT_CONTINUATIONS: u32 = 3;

/// Port of `runLoop`.
// Direct port of the TS turn loop; refactoring is out of scope for this
// zero-behavior-change sweep.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run_loop(
    current_context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
    stream_fn: Option<&StreamFn>,
) -> anyhow::Result<()> {
    let mut first_turn = true;
    let mut last_turn: Option<(AssistantMessage, Vec<ToolResultMessage>)> = None;
    let mut cut_in_a_row = 0;
    // Correlates the loop's turns with the provider's `request_start`/
    // `request_end` pairs; the entry point's own turn is seq 0.
    let mut request_seq: u64 = 0;
    let mut pending_messages =
        poll_messages_unless_aborted(config.get_steering_messages.as_ref(), signal).await?;

    macro_rules! should_stop_before_turn {
        () => {
            !first_turn
                && config
                    .should_stop_before_turn
                    .as_ref()
                    .map(|hook| hook())
                    .unwrap_or(false)
        };
    }

    // Emit `AgentEnd` by moving the run's messages into the event instead of
    // deep-cloning the whole transcript. After the listeners run, the buffer
    // is reclaimed for the caller's return value; the clone only happens if a
    // listener kept the event alive (rare), so the common path copies nothing.
    macro_rules! finish_run {
        () => {{
            let messages = Arc::new(std::mem::take(new_messages));
            emit(AgentEvent::AgentEnd {
                messages: Arc::clone(&messages),
            })
            .await?;
            *new_messages = match Arc::try_unwrap(messages) {
                Ok(messages) => messages,
                Err(held) => (*held).clone(),
            };
        }};
    }

    loop {
        crate::abort::throw_if_aborted_signal(signal)?;
        let mut has_more_tool_calls = true;

        while has_more_tool_calls || !pending_messages.is_empty() {
            crate::abort::throw_if_aborted_signal(signal)?;
            let turn_started = std::time::Instant::now();
            if first_turn {
                first_turn = false;
            } else {
                emit(AgentEvent::TurnStart).await?;
            }
            tracing::info!(
                event = "agent_turn_start",
                request_seq,
                provider = %config.model.provider,
                model = %config.model.id,
            );

            if !pending_messages.is_empty() {
                for message in pending_messages.drain(..) {
                    emit(AgentEvent::MessageStart {
                        message: message.clone(),
                    })
                    .await?;
                    emit(AgentEvent::MessageEnd {
                        message: message.clone(),
                    })
                    .await?;
                    Arc::make_mut(&mut current_context.messages).push(message.clone());
                    new_messages.push(message);
                }
            }

            // A rebuild that landed during the previous tool batch (an in-run
            // `compress` fold, a `decompress` expansion, the base compaction)
            // replaced the agent transcript, not this run's private copy.
            // Re-read it here, at the turn boundary, so the very next request
            // serves what the session already serves — and so a receipt that
            // promises "the next turn serves one line" is true in-run. The
            // drain above emitted its rows, so the snapshot carries them too.
            if let Some(refresh) = config.refresh_context.as_ref() {
                if let Some(fresh) = refresh().await {
                    if !Arc::ptr_eq(&fresh, &current_context.messages) {
                        current_context.messages = fresh;
                    }
                }
            }

            let message =
                stream_assistant_response(current_context, config, signal, emit, stream_fn).await?;
            new_messages.push(AgentMessage::from(message.clone()));

            if message.stop_reason == StopReason::Error
                || message.stop_reason == StopReason::Aborted
            {
                emit(AgentEvent::TurnEnd {
                    message: AgentMessage::from(message.clone()),
                    tool_results: Vec::new(),
                })
                .await?;
                tracing::info!(
                    event = "agent_turn_end",
                    request_seq,
                    provider = %message.provider,
                    model = %message.model,
                    stop_reason = ?message.stop_reason,
                    duration_ms = u64::try_from(turn_started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                    input_tokens = message.usage.input,
                    output_tokens = message.usage.output,
                    cache_read_tokens = message.usage.cache_read,
                    cache_write_tokens = message.usage.cache_write,
                    total_tokens = message.usage.total_tokens,
                );
                finish_run!();
                return Ok(());
            }

            // Only emptiness is needed here; `execute_tool_calls` derives its
            // own owned snapshot, so avoid a full deep clone of the batch.
            let has_tool_calls = message
                .content
                .iter()
                .any(|content| matches!(content, AssistantContent::ToolCall(_)));

            // The provider cut the response at the output limit before the
            // model ended its turn: it goes on from there. A response cut
            // before it said anything is a context overflow, the host's.
            let cut = message.stop_reason == StopReason::Length
                && !has_tool_calls
                && message.usage.output > 0;
            cut_in_a_row = if cut { cut_in_a_row + 1 } else { 0 };
            let go_on = config
                .output_limit_message
                .as_ref()
                .filter(|_| cut && cut_in_a_row <= MAX_OUTPUT_LIMIT_CONTINUATIONS)
                .and_then(|row| row());

            let mut tool_results: Vec<ToolResultMessage> = Vec::new();
            has_more_tool_calls = false;
            if has_tool_calls {
                // One cheap shared snapshot for every hook in this batch: the
                // context shares the transcript buffer (Arc) instead of each
                // hook deep-cloning the full message list. The snapshot is
                // dropped before the tool results are appended so the append
                // mutates the buffer in place (copy-on-write stays O(1)).
                let executed_tool_batch = {
                    let shared_context = clone_context(current_context);
                    execute_tool_calls(&shared_context, &message, config, signal, emit).await?
                };
                tool_results.extend(executed_tool_batch.messages);
                has_more_tool_calls = !executed_tool_batch.terminate;

                for result in &tool_results {
                    Arc::make_mut(&mut current_context.messages)
                        .push(AgentMessage::from(result.clone()));
                    new_messages.push(AgentMessage::from(result.clone()));
                }
            }

            emit(AgentEvent::TurnEnd {
                message: AgentMessage::from(message.clone()),
                tool_results: tool_results.clone(),
            })
            .await?;
            tracing::info!(
                event = "agent_turn_end",
                request_seq,
                provider = %message.provider,
                model = %message.model,
                stop_reason = ?message.stop_reason,
                duration_ms = u64::try_from(turn_started.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                input_tokens = message.usage.input,
                output_tokens = message.usage.output,
                cache_read_tokens = message.usage.cache_read,
                cache_write_tokens = message.usage.cache_write,
                total_tokens = message.usage.total_tokens,
            );
            request_seq += 1;
            if signal.is_some_and(AbortSignal::is_aborted) {
                finish_run!();
                return Ok(());
            }
            // Keep only the raw pieces for the post-turn hooks; the full
            // transcript clone is built lazily inside the hook arms below, so
            // a run with no such hook (production) never clones the context.
            last_turn = Some((message, tool_results));

            let should_stop_result = settle_post_turn(
                race_with_abort(
                    async {
                        match config.should_stop_after_turn.as_ref() {
                            Some(hook) => {
                                let (message, tool_results) = last_turn.as_ref().unwrap();
                                hook(ShouldStopAfterTurnContext {
                                    message: message.clone(),
                                    tool_results: tool_results.clone(),
                                    context: clone_context(current_context),
                                })
                                .await
                            }
                            None => Ok(false),
                        }
                    },
                    signal,
                ),
                signal,
            )
            .await?;
            match should_stop_result {
                PostTurnResult::Aborted | PostTurnResult::Completed(true) => {
                    finish_run!();
                    return Ok(());
                }
                PostTurnResult::Completed(false) => {}
            }
            if should_stop_before_turn!() {
                finish_run!();
                return Ok(());
            }

            let steering_messages_result = settle_post_turn(
                poll_messages_unless_aborted(config.get_steering_messages.as_ref(), signal),
                signal,
            )
            .await?;
            match steering_messages_result {
                PostTurnResult::Aborted => {
                    finish_run!();
                    return Ok(());
                }
                PostTurnResult::Completed(messages) => {
                    pending_messages = go_on.into_iter().chain(messages).collect();
                    // Steering drained by this poll owns the turn boundary;
                    // stop only when it was empty.
                    if pending_messages.is_empty() && should_stop_before_turn!() {
                        finish_run!();
                        return Ok(());
                    }
                }
            }
        }

        if should_stop_before_turn!() {
            break;
        }
        let follow_up_messages_result = settle_post_turn(
            poll_messages_unless_aborted(config.get_follow_up_messages.as_ref(), signal),
            signal,
        )
        .await?;
        let follow_up_messages = match follow_up_messages_result {
            PostTurnResult::Aborted => {
                finish_run!();
                return Ok(());
            }
            PostTurnResult::Completed(messages) => messages,
        };
        if !follow_up_messages.is_empty() {
            pending_messages = follow_up_messages;
            continue;
        }

        if should_stop_before_turn!() {
            break;
        }
        let continuation_messages_result = match last_turn.take() {
            Some((message, tool_results)) => {
                let continuation_op: crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>> =
                    match config.get_continuation_messages.as_ref() {
                        Some(hook) => hook(
                            ShouldStopAfterTurnContext {
                                message,
                                tool_results,
                                context: clone_context(current_context),
                            },
                            signal.cloned().unwrap_or_default(),
                        ),
                        None => Box::pin(async { Ok(Vec::new()) }),
                    };
                settle_post_turn(race_with_abort(continuation_op, signal), signal).await?
            }
            None => PostTurnResult::Completed(Vec::new()),
        };
        let continuation_messages = match continuation_messages_result {
            PostTurnResult::Aborted => {
                finish_run!();
                return Ok(());
            }
            PostTurnResult::Completed(messages) => messages,
        };
        if !continuation_messages.is_empty() {
            pending_messages = continuation_messages;
            continue;
        }

        break;
    }

    finish_run!();
    Ok(())
}

pub(crate) fn clone_context(context: &AgentContext) -> Arc<AgentContext> {
    Arc::new(AgentContext {
        system_prompt: context.system_prompt.clone(),
        messages: context.messages.clone(),
        tools: context.tools.clone(),
    })
}
