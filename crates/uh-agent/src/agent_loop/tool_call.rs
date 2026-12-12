//! Single tool-call pipeline (TS `prepareToolCall` / `executePreparedToolCall`
//! / `finalizeExecutedToolCall`): argument preparation and schema validation,
//! the `beforeToolCall` hook, abort racing, streamed `tool_execution_update`
//! emission, and the resulting tool outcome.
//! Section of the port of `packages/agent/src/agent-loop.ts`.

use std::sync::Arc;

use crate::abort::{is_abort_error, AbortSignal};
use crate::types::{
    AgentContext, AgentEvent, AgentMessage, AgentTool, AgentToolResult, AgentToolUpdateCallback,
    AssistantMessage, BeforeToolCallContext, ToolCall, ToolResultMessage,
};

use super::abort::race_with_abort;
use super::tools::{FinalizedToolCallOutcome, Preparation, PreparedToolCall};
use super::{AgentEventSink, AgentLoopConfig};

/// Port of `prepareToolCall`: tool lookup, `prepareArguments`, schema
/// validation, and the `beforeToolCall` hook. Never fails; errors become
/// immediate error tool results exactly like the TS catch-all.
pub(crate) async fn prepare_tool_call(
    current_context: &Arc<AgentContext>,
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
) -> Preparation {
    let Some(tool) = current_context
        .tools
        .iter()
        .find(|t| t.name() == tool_call.name)
    else {
        return Preparation::Immediate {
            result: AgentToolResult::error(format!("Tool {} not found", tool_call.name)),
            is_error: true,
        };
    };

    let result = prepare_tool_call_inner(
        tool,
        assistant_message,
        tool_call,
        current_context,
        config,
        signal,
    )
    .await;
    match result {
        Ok(preparation) => preparation,
        Err(error) => Preparation::Immediate {
            result: AgentToolResult::error(format!("{error:#}")),
            is_error: true,
        },
    }
}

async fn prepare_tool_call_inner(
    tool: &Arc<dyn AgentTool>,
    assistant_message: &AssistantMessage,
    tool_call: &ToolCall,
    current_context: &Arc<AgentContext>,
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
) -> anyhow::Result<Preparation> {
    let prepared_tool_call = match tool.prepare_arguments(&tool_call.arguments) {
        Some(prepared) => ToolCall {
            arguments: prepared,
            ..tool_call.clone()
        },
        None => tool_call.clone(),
    };
    // tool-call arguments cross to the wire only as a JSON object; a
    // non-object value rejected here becomes an immediate error tool result
    // via the `prepare_tool_call` catch-all instead of silently reaching
    // the tool (or the wire conversion) as `{}`.
    if !prepared_tool_call.arguments.is_object() {
        return Err(anyhow::Error::new(
            crate::ai_convert::ConversionError::NonObjectToolArguments {
                tool_name: tool_call.name.clone(),
                arguments: prepared_tool_call.arguments.clone(),
            },
        ));
    }
    let validated_args = crate::validation::validate_tool_arguments(
        tool_call.name.as_str(),
        tool.parameters(),
        &prepared_tool_call.arguments,
    )
    .map_err(anyhow::Error::msg)?;

    if let Some(before_tool_call) = config.before_tool_call.as_ref() {
        let before_result = race_with_abort(
            before_tool_call(
                BeforeToolCallContext {
                    assistant_message: assistant_message.clone(),
                    tool_call: tool_call.clone(),
                    args: validated_args.clone(),
                    context: Arc::clone(current_context),
                },
                signal.cloned().unwrap_or_default(),
            ),
            signal,
        )
        .await?;
        if before_result.as_ref().is_some_and(|r| r.block) {
            let reason = before_result
                .and_then(|r| r.reason)
                .unwrap_or_else(|| "Tool execution was blocked".to_string());
            return Ok(Preparation::Immediate {
                result: AgentToolResult::error(reason),
                is_error: true,
            });
        }
    }

    Ok(Preparation::Prepared(PreparedToolCall {
        // Carry the prepared arguments so streamed updates describe the call
        // the tool actually ran, not the raw model arguments.
        tool_call: prepared_tool_call,
        tool: Arc::clone(tool),
        args: validated_args,
    }))
}

pub(crate) struct ExecutedToolCallOutcome {
    result: AgentToolResult,
    is_error: bool,
}

/// Wrap an already-executed tool result in the shape the batch finalizer uses.
pub(crate) fn outcome_from_result(result: AgentToolResult) -> ExecutedToolCallOutcome {
    let is_error = result.is_error;
    ExecutedToolCallOutcome { result, is_error }
}

// Outcome of the spawned tool task: a panic is kept apart from an ordinary
// tool error so the caller can tear the update emitter down instead of
// draining it on that path.
enum ToolTaskOutcome {
    Completed(anyhow::Result<AgentToolResult>),
    Panicked(anyhow::Error),
}

fn tool_task_outcome(
    tool_name: &str,
    join_result: Result<anyhow::Result<AgentToolResult>, tokio::task::JoinError>,
) -> ToolTaskOutcome {
    match join_result {
        Ok(result) => ToolTaskOutcome::Completed(result),
        Err(error) if error.is_panic() => {
            let payload = error.into_panic();
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .map(str::to_owned)
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| String::from("unknown panic payload"));
            ToolTaskOutcome::Panicked(anyhow::anyhow!("Tool {tool_name} panicked: {message}"))
        }
        Err(error) => ToolTaskOutcome::Completed(Err(anyhow::anyhow!(
            "Tool {tool_name} execution task failed: {error}"
        ))),
    }
}

/// Port of `executePreparedToolCall`: race the tool against abort, stream
/// `tool_execution_update` events through a background emitter task, and
/// return an error tool result when the tool fails, panics, or aborts (with
/// the TS message "Tool execution aborted").
#[allow(clippy::too_many_lines)] // Long by design: a 1:1 port of `executePreparedToolCall`; the borrow/drop order is load-bearing.
pub(crate) async fn execute_prepared_tool_call(
    prepared: &PreparedToolCall,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
) -> ExecutedToolCallOutcome {
    let accepting_updates = Arc::new(std::sync::atomic::AtomicBool::new(true));
    // Bounded so a tool that emits updates faster than the emitter drains them
    // cannot grow memory without limit; a full channel makes the (synchronous)
    // `on_update` producer wait (backpressure), preserving order and termination.
    let (update_tx, mut update_rx) =
        tokio::sync::mpsc::channel::<AgentToolResult>(crate::bounded::CHANNEL_CAPACITY);
    let update_tx_for_callback = update_tx.clone();

    // A tool may clone `on_update` into a detached task that outlives its
    // execute future. Close the emitter deterministically when the call
    // settles instead of waiting forever for every sender to drop.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

    let tool_call_id = prepared.tool_call.id.clone();
    let tool_name = prepared.tool.name().to_string();
    let args = prepared.tool_call.arguments.clone();
    let sink = Arc::clone(emit);
    let signal_for_updates = signal.cloned().unwrap_or_default();
    let mut emit_updates = tokio::spawn(async move {
        let mut stop_rx = stop_rx;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => {
                    // Flush updates already buffered before the call settled,
                    // so a successful call emits exactly the same previews.
                    while let Ok(partial_result) = update_rx.try_recv() {
                        sink(AgentEvent::ToolExecutionUpdate {
                            tool_call_id: tool_call_id.clone(),
                            tool_name: tool_name.clone(),
                            args: args.clone(),
                            partial_result,
                        })
                        .await?;
                    }
                    break;
                }
                maybe_update = update_rx.recv() => {
                    let Some(partial_result) = maybe_update else { break };
                    sink(AgentEvent::ToolExecutionUpdate {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        args: args.clone(),
                        partial_result,
                    })
                    .await?;
                }
            }
        }
        Ok(())
    });
    // Held outside the drain future: dropping a `race_with_abort` future must
    // stop the emitter, not detach it (which could emit after tool_end).
    let emitter_abort = emit_updates.abort_handle();

    // Overflow drops from the bounded update channel (current-thread
    // runtimes only), aggregated and logged once after the call settles.
    let dropped_updates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped_updates_for_callback = Arc::clone(&dropped_updates);
    let on_update: AgentToolUpdateCallback = {
        let accepting_updates = Arc::clone(&accepting_updates);
        Arc::new(move |partial_result: AgentToolResult| {
            if !accepting_updates.load(std::sync::atomic::Ordering::SeqCst)
                || signal_for_updates.is_aborted()
            {
                return;
            }
            if crate::bounded::block_send(&update_tx_for_callback, partial_result)
                == crate::bounded::BlockSendOutcome::DroppedOverflow
            {
                dropped_updates_for_callback
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        })
    };

    let tool_started = std::time::Instant::now();
    // Spawn the tool so a panic surfaces as a `JoinError` instead of
    // unwinding through the caller (and the whole sequential batch).
    // Calling `execute` inside the spawned task also captures a panic from
    // its synchronous prologue, not just from polling the returned future.
    let tool = Arc::clone(&prepared.tool);
    let tool_call_id_for_task = prepared.tool_call.id.clone();
    let args_for_task = prepared.args.clone();
    let signal_for_task = signal.cloned().unwrap_or_default();
    let mut execute_task = tokio::spawn(async move {
        tool.execute(
            tool_call_id_for_task,
            args_for_task,
            signal_for_task,
            on_update,
        )
        .await
    });
    // Held outside the raced future: when the abort wins, dropping that
    // future must not detach the tool task — it is aborted and joined below.
    let execute_abort = execute_task.abort_handle();
    let panicking_tool_name = prepared.tool.name().to_string();
    // Borrow the handle rather than moving it, mirroring the emitter drain
    // below, so an abort that drops this future leaves the handle usable.
    let execute_future = async {
        Ok::<ToolTaskOutcome, anyhow::Error>(tool_task_outcome(
            &panicking_tool_name,
            (&mut execute_task).await,
        ))
    };
    let raced = race_with_abort(execute_future, signal).await;
    let (execute_result, panicked) = match raced {
        Ok(ToolTaskOutcome::Completed(result)) => (result, false),
        Ok(ToolTaskOutcome::Panicked(error)) => (Err(error), true),
        Err(error) => {
            // The abort won and dropped the raced future, but not the tool
            // task: abort and join it so it cannot outlive this call.
            accepting_updates.store(false, std::sync::atomic::Ordering::SeqCst);
            execute_abort.abort();
            let _ = (&mut execute_task).await;
            (Err(error), false)
        }
    };
    // One line per call: the tool, its duration, and whether it succeeded.
    tracing::debug!(
        event = "tool_call",
        tool = %prepared.tool.name(),
        duration_ms = u64::try_from(tool_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        ok = matches!(&execute_result, Ok(result) if !result.is_error),
    );

    accepting_updates.store(false, std::sync::atomic::Ordering::SeqCst);
    drop(update_tx);
    let dropped_updates = dropped_updates.load(std::sync::atomic::Ordering::SeqCst);
    if dropped_updates > 0 {
        tracing::warn!(
            event = "tool_update_overflow_dropped",
            tool = %prepared.tool.name(),
            dropped_updates,
            "tool execution updates dropped on current-thread runtime overflow"
        );
    }
    if !panicked {
        let _ = stop_tx.send(());
    }

    match execute_result {
        Ok(result) => {
            // Borrow the handle rather than moving it: an abort during the
            // drain then drops only the borrow, leaving us able to stop the
            // emitter before the caller emits `tool_execution_end`.
            let drain = async {
                (&mut emit_updates)
                    .await
                    .map_err(|error| anyhow::anyhow!("Tool update emitter task failed: {error}"))
            };
            // Bind first: a `match` scrutinee temporary would keep the
            // `&mut emit_updates` borrow alive across the arms.
            let drain_result = race_with_abort(drain, signal).await;
            match drain_result {
                Ok(update_result) => {
                    if let Err(error) = update_result {
                        // Success path: a failing update emitter mirrors a
                        // rejecting updateEvents promise in TS.
                        return ExecutedToolCallOutcome {
                            result: error_tool_result(signal, &error),
                            is_error: true,
                        };
                    }
                }
                Err(error) => {
                    if signal.is_some_and(AbortSignal::is_aborted) && is_abort_error(&error) {
                        // The abort dropped the drain future but not the task;
                        // abort it and join so no late update can escape.
                        emitter_abort.abort();
                        let _ = emit_updates.await;
                    } else {
                        return ExecutedToolCallOutcome {
                            result: error_tool_result(signal, &error),
                            is_error: true,
                        };
                    }
                }
            }
            ExecutedToolCallOutcome {
                is_error: result.is_error,
                result,
            }
        }
        Err(error) if panicked => {
            // The tool task already died with the panic; abort and join the
            // emitter (as the abort-drain paths below do) so no late update
            // can escape after this error result, then report the panic.
            emitter_abort.abort();
            let _ = emit_updates.await;
            ExecutedToolCallOutcome {
                result: error_tool_result(signal, &error),
                is_error: true,
            }
        }
        Err(error) => {
            // TS drains the pending update emissions on the error path,
            // swallowing every failure (`Promise.all(...).catch(() => undefined)`).
            let drain = async {
                (&mut emit_updates)
                    .await
                    .map_err(anyhow::Error::from)
                    .and_then(|drained| drained)
            };
            let drain_result = race_with_abort(drain, signal).await;
            if let Err(drain_error) = drain_result {
                if signal.is_some_and(AbortSignal::is_aborted) && is_abort_error(&drain_error) {
                    emitter_abort.abort();
                    let _ = emit_updates.await;
                }
                // Otherwise the drain failed; TS swallows every error here.
            }
            ExecutedToolCallOutcome {
                result: error_tool_result(signal, &error),
                is_error: true,
            }
        }
    }
}

fn error_tool_result(signal: Option<&AbortSignal>, error: &anyhow::Error) -> AgentToolResult {
    // Only an actual abort error becomes the generic TS abort message; a
    // genuine tool failure that races with an abort must keep its own text.
    if signal.is_some_and(AbortSignal::is_aborted) && is_abort_error(error) {
        AgentToolResult::error("Tool execution aborted")
    } else {
        AgentToolResult::error(format!("{error:#}"))
    }
}

/// Port of `finalizeExecutedToolCall` without the TS `afterToolCall` override
/// hook: the executed result is carried through unchanged.
pub(crate) fn finalize_executed_tool_call(
    prepared: &PreparedToolCall,
    executed: ExecutedToolCallOutcome,
) -> FinalizedToolCallOutcome {
    FinalizedToolCallOutcome {
        tool_call: prepared.tool_call.clone(),
        result: executed.result,
        is_error: executed.is_error,
    }
}

pub(crate) async fn emit_tool_execution_end(
    finalized: &FinalizedToolCallOutcome,
    emit: &AgentEventSink,
) -> anyhow::Result<()> {
    emit(AgentEvent::ToolExecutionEnd {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        result: finalized.result.clone(),
        is_error: finalized.is_error,
    })
    .await
}

/// Port of `createToolResultMessage`.
pub(crate) fn create_tool_result_message(
    finalized: &FinalizedToolCallOutcome,
) -> ToolResultMessage {
    ToolResultMessage {
        tool_call_id: finalized.tool_call.id.clone(),
        tool_name: finalized.tool_call.name.clone(),
        content: finalized.result.content.clone(),
        details: if finalized.result.details.is_null() {
            None
        } else {
            Some(finalized.result.details.clone())
        },
        is_error: finalized.is_error,
        timestamp: crate::now_ms(),
        rest: uh_types::JsonMap::new(),
    }
}

pub(crate) async fn emit_tool_result_message(
    tool_result_message: &ToolResultMessage,
    emit: &AgentEventSink,
) -> anyhow::Result<()> {
    emit(AgentEvent::MessageStart {
        message: AgentMessage::from(tool_result_message.clone()),
    })
    .await?;
    emit(AgentEvent::MessageEnd {
        message: AgentMessage::from(tool_result_message.clone()),
    })
    .await
}
