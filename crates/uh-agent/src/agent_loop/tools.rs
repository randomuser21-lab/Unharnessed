//! Tool-call batch execution (TS `executeToolCalls`): sequential and parallel
//! dispatch, per-tool preparation outcomes, batch termination, and tool-result
//! message emission. Section of the port of
//! `packages/agent/src/agent-loop.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::abort::{is_abort_error, AbortSignal};
use crate::types::AgentToolUpdateCallback;
use crate::types::{
    AgentContext, AgentEvent, AgentTool, AgentToolResult, AssistantMessage, ToolCall,
    ToolExecutionMode, ToolResultMessage,
};

use super::tool_call::{
    create_tool_result_message, emit_tool_execution_end, emit_tool_result_message,
    execute_prepared_tool_call, finalize_executed_tool_call, outcome_from_result,
    prepare_tool_call,
};
use super::{AgentEventSink, AgentLoopConfig};

// ---------------------------------------------------------------------------
// Tool execution
// ---------------------------------------------------------------------------

pub(crate) struct ExecutedToolCallBatch {
    pub(crate) messages: Vec<ToolResultMessage>,
    pub(crate) terminate: bool,
}

/// Max tool executions running at once in parallel dispatch. A single
/// assistant message can carry arbitrarily many model-emitted calls; without
/// a cap the dispatcher spawned one live execution per call.
const MAX_CONCURRENT_TOOL_EXECUTIONS: usize = 8;

pub(crate) struct FinalizedToolCallOutcome {
    pub(crate) tool_call: ToolCall,
    pub(crate) result: AgentToolResult,
    pub(crate) is_error: bool,
}

/// Port of `executeToolCalls`.
pub(crate) async fn execute_tool_calls(
    current_context: &Arc<AgentContext>,
    assistant_message: &AssistantMessage,
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
) -> anyhow::Result<ExecutedToolCallBatch> {
    let tool_calls = assistant_message
        .tool_calls()
        .into_iter()
        .cloned()
        .collect::<Vec<ToolCall>>();
    // Duplicate tool-call ids corrupt id-keyed bookkeeping on both paths
    // (the parallel batch map and the agent's `pending_tool_calls` set), so
    // reject the batch before any start event in sequential mode too, not
    // only in parallel dispatch.
    {
        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(tool_calls.len());
        for tool_call in &tool_calls {
            if !seen_ids.insert(tool_call.id.as_str()) {
                return Err(anyhow::anyhow!("duplicate tool call id {}", tool_call.id));
            }
        }
    }
    let has_sequential_tool_call = tool_calls.iter().any(|tc| {
        current_context
            .tools
            .iter()
            .find(|t| t.name() == tc.name)
            .and_then(|tool| tool.execution_mode())
            == Some(ToolExecutionMode::Sequential)
    });
    if config.tool_execution == ToolExecutionMode::Sequential || has_sequential_tool_call {
        execute_tool_calls_sequential(
            current_context,
            assistant_message,
            &tool_calls,
            config,
            signal,
            emit,
        )
        .await
    } else {
        execute_tool_calls_parallel(
            current_context,
            assistant_message,
            &tool_calls,
            config,
            signal,
            emit,
        )
        .await
    }
}

/// Port of `executeToolCallsSequential`.
async fn execute_tool_calls_sequential(
    current_context: &Arc<AgentContext>,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
) -> anyhow::Result<ExecutedToolCallBatch> {
    let mut finalized_calls: Vec<FinalizedToolCallOutcome> = Vec::new();
    let mut messages: Vec<ToolResultMessage> = Vec::new();

    for tool_call in tool_calls {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: tool_call.arguments.clone(),
        })
        .await?;

        // On abort, synthesize an immediate aborted outcome for this and
        // every remaining call instead of breaking: the assistant message is
        // already in context, so each dangling call needs its own result
        // (emitted below in source order) before the batch returns.
        let preparation = if signal.is_some_and(AbortSignal::is_aborted) {
            Preparation::Immediate {
                result: AgentToolResult::error("Tool execution aborted"),
                is_error: true,
            }
        } else {
            prepare_tool_call(
                current_context,
                assistant_message,
                tool_call,
                config,
                signal,
            )
            .await
        };
        let finalized = match preparation {
            Preparation::Immediate { result, is_error } => FinalizedToolCallOutcome {
                tool_call: tool_call.clone(),
                result,
                is_error,
            },
            Preparation::Prepared(prepared) => {
                let executed = execute_prepared_tool_call(&prepared, signal, emit).await;
                finalize_executed_tool_call(&prepared, executed)
            }
        };

        emit_tool_execution_end(&finalized, emit).await?;
        let tool_result_message = create_tool_result_message(&finalized);
        emit_tool_result_message(&tool_result_message, emit).await?;
        messages.push(tool_result_message);
        finalized_calls.push(finalized);
        // No abort break here: the next iteration synthesizes aborted
        // outcomes for any remaining calls (see above).
    }

    Ok(ExecutedToolCallBatch {
        messages,
        terminate: should_terminate_tool_batch(&finalized_calls),
    })
}

/// Port of `executeToolCallsParallel`.
///
/// `tool_execution_end` is emitted in completion order (from inside the
/// concurrent tasks), while tool-result message events are emitted afterwards
/// in assistant source order, matching the TS reference.
///
/// A tool failure, panic, or abort in one spawned task becomes that call's
/// error outcome (exactly like the single-call path in `tool_call.rs`):
/// collection races every handle against the abort signal, aborts and joins
/// the task when the abort wins, and synthesizes the missing tool-result
/// message instead of propagating an `Err` that would drop every result in
/// the batch and leave the assistant message's calls dangling.
#[allow(clippy::too_many_lines)]
async fn execute_tool_calls_parallel(
    current_context: &Arc<AgentContext>,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
) -> anyhow::Result<ExecutedToolCallBatch> {
    enum TaskOrOutcome {
        Task {
            handle: tokio::task::JoinHandle<FinalizedToolCallOutcome>,
            prepared: PreparedToolCall,
        },
        // Boxed: the finalized outcome holds the tool call's ordered
        // argument map (insertion-ordered for wire parity), which dwarfs
        // the join handle and would trip `large_enum_variant`.
        Outcome(Box<FinalizedToolCallOutcome>),
        /// One coalesced batch returning finalized outcomes with their source
        /// indexes (several tool calls share one physical execution). The
        /// prepared calls ride along so a panic/abort in the batch task can
        /// synthesize one error outcome per call.
        Batch {
            handle: tokio::task::JoinHandle<Vec<(usize, FinalizedToolCallOutcome)>>,
            prepared: Vec<(usize, PreparedToolCall)>,
        },
    }

    // Duplicate-id rejection happens in `execute_tool_calls`, before either
    // dispatch mode runs, so id-keyed batch mapping stays sound here.

    let mut entries: Vec<Option<TaskOrOutcome>> = (0..tool_calls.len()).map(|_| None).collect();
    let mut pending: Vec<(usize, PreparedToolCall)> = Vec::new();

    for (index, tool_call) in tool_calls.iter().enumerate() {
        emit(AgentEvent::ToolExecutionStart {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: tool_call.arguments.clone(),
        })
        .await?;

        let preparation = prepare_tool_call(
            current_context,
            assistant_message,
            tool_call,
            config,
            signal,
        )
        .await;
        match preparation {
            Preparation::Immediate { result, is_error } => {
                let finalized = FinalizedToolCallOutcome {
                    tool_call: tool_call.clone(),
                    result,
                    is_error,
                };
                emit_tool_execution_end(&finalized, emit).await?;
                entries[index] = Some(TaskOrOutcome::Outcome(Box::new(finalized)));
            }
            Preparation::Prepared(prepared) => {
                pending.push((
                    index,
                    PreparedToolCall {
                        tool_call: prepared.tool_call.clone(),
                        tool: Arc::clone(&prepared.tool),
                        args: prepared.args.clone(),
                    },
                ));
            }
        }
    }

    // Bound live executions: every spawned task acquires a permit before it
    // runs its tool, so at most `MAX_CONCURRENT_TOOL_EXECUTIONS` executions
    // (single or coalesced batch) are in flight at once regardless of how
    // many calls the model emitted. Permits are released as soon as the
    // execution returns; completion-order end events and source-order
    // results are unaffected.
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TOOL_EXECUTIONS));

    // Coalesce contiguous calls of a batchable tool into one physical
    // execution (e.g. several ipython calls share one REPL request).
    let mut cursor = 0;
    while cursor < pending.len() {
        let tool = Arc::clone(&pending[cursor].1.tool);
        let batchable = tool.supports_batch();
        let mut end = cursor + 1;
        if batchable {
            while end < pending.len() && pending[end].1.tool.name() == tool.name() {
                end += 1;
            }
        }
        if batchable && end - cursor > 1 {
            let group = pending[cursor..end].to_vec();
            let sink = Arc::clone(emit);
            let signal = signal.cloned().unwrap_or_default();
            let calls = group
                .iter()
                .map(|(_, prepared)| (prepared.tool_call.id.clone(), prepared.args.clone()))
                .collect::<Vec<_>>();
            let semaphore = Arc::clone(&semaphore);
            let group_for_task = group.clone();
            let handle = tokio::spawn(async move {
                let no_updates: AgentToolUpdateCallback = Arc::new(|_| {});
                let batch_outcome = match semaphore.acquire().await {
                    Ok(_permit) => {
                        tool.execute_batch(calls, signal.clone(), no_updates).await
                    }
                    Err(error) => Err(anyhow::anyhow!(
                        "Parallel tool batch semaphore closed: {error}"
                    )),
                };
                // Per-call coverage, like the single-call path: a batch
                // `Err`, a missing result, a repeated id, or an unknown id
                // becomes a missing-call error outcome instead of failing
                // the whole batch (and every other call with it). The first
                // result for an id wins; results for unknown ids are
                // dropped (their call is not in this group).
                let mut results_by_id: HashMap<String, AgentToolResult> = HashMap::new();
                if let Ok(results) = &batch_outcome {
                    for (id, result) in results {
                        results_by_id.entry(id.clone()).or_insert_with(|| result.clone());
                    }
                }
                let mut finalizeds = Vec::with_capacity(group_for_task.len());
                for (index, prepared) in &group_for_task {
                    let result = results_by_id
                        .remove(&prepared.tool_call.id)
                        .unwrap_or_else(|| match &batch_outcome {
                            Ok(_) => AgentToolResult::error(format!(
                                "Batch tool returned no result for call {}",
                                prepared.tool_call.id
                            )),
                            Err(error) => AgentToolResult::error(batch_error_text(
                                &signal,
                                error,
                            )),
                        });
                    let finalized =
                        finalize_executed_tool_call(prepared, outcome_from_result(result));
                    // Best effort inside the task: the collector still
                    // builds the tool-result messages, and a dead sink
                    // surfaces there instead of losing the outcomes here.
                    let _ = emit_tool_execution_end(&finalized, &sink).await;
                    finalizeds.push((*index, finalized));
                }
                finalizeds
            });
            let first_index = group[0].0;
            entries[first_index] = Some(TaskOrOutcome::Batch {
                handle,
                prepared: group,
            });
            cursor = end;
            continue;
        }

        let (index, prepared) = pending[cursor].clone();
        let sink = Arc::clone(emit);
        let signal = signal.cloned().unwrap_or_default();
        let semaphore = Arc::clone(&semaphore);
        let prepared_for_task = prepared.clone();
        let handle = tokio::spawn(async move {
            let executed = match semaphore.acquire().await {
                Ok(_permit) => {
                    execute_prepared_tool_call(&prepared, Some(&signal), &sink).await
                }
                Err(error) => outcome_from_result(AgentToolResult::error(format!(
                    "Parallel tool execution semaphore closed: {error}"
                ))),
            };
            let finalized = finalize_executed_tool_call(&prepared, executed);
            let _ = emit_tool_execution_end(&finalized, &sink).await;
            finalized
        });
        entries[index] = Some(TaskOrOutcome::Task {
            handle,
            prepared: prepared_for_task,
        });
        cursor += 1;
    }

    // Await every entry in source order; results stay in source order.
    // Every handle is raced against the abort signal (mirroring the
    // single-call path): when the abort wins, the task is aborted and
    // joined so it cannot hang collection or outlive the batch, and the
    // call gets an aborted error outcome. A panicked task likewise becomes
    // a per-call error outcome. Tool failures never propagate out of here:
    // they are tool results the model must see, not a lost batch.
    let mut by_index: Vec<Option<FinalizedToolCallOutcome>> =
        (0..tool_calls.len()).map(|_| None).collect();
    for (index, entry) in entries.into_iter().enumerate() {
        match entry {
            None => {}
            Some(TaskOrOutcome::Outcome(finalized)) => {
                by_index[index] = Some(*finalized);
            }
            Some(TaskOrOutcome::Task {
                mut handle,
                prepared,
            }) => {
                let abort_handle = handle.abort_handle();
                match wait_for_handle(&mut handle, signal).await {
                    Ok(Ok(finalized)) => by_index[index] = Some(finalized),
                    Ok(Err(join_error)) => {
                        let finalized = finalize_executed_tool_call(
                            &prepared,
                            outcome_from_result(AgentToolResult::error(format!(
                                "Parallel tool execution task failed: {}",
                                join_error_text(join_error)
                            ))),
                        );
                        emit_tool_execution_end(&finalized, emit).await?;
                        by_index[index] = Some(finalized);
                    }
                    Err(_aborted) => {
                        abort_handle.abort();
                        let _ = (&mut handle).await;
                        let finalized = finalize_executed_tool_call(
                            &prepared,
                            outcome_from_result(AgentToolResult::error(
                                "Tool execution aborted",
                            )),
                        );
                        emit_tool_execution_end(&finalized, emit).await?;
                        by_index[index] = Some(finalized);
                    }
                }
            }
            Some(TaskOrOutcome::Batch { mut handle, prepared }) => {
                let abort_handle = handle.abort_handle();
                match wait_for_handle(&mut handle, signal).await {
                    Ok(Ok(batch)) => {
                        for (batch_index, finalized) in batch {
                            if batch_index >= by_index.len() {
                                tracing::warn!(
                                    event = "tool_batch_outcome_out_of_range",
                                    batch_index,
                                    "parallel tool batch returned an out-of-range outcome index"
                                );
                            } else if by_index[batch_index].is_some() {
                                tracing::warn!(
                                    event = "tool_batch_duplicate_outcome",
                                    batch_index,
                                    "parallel tool batch returned a duplicate outcome index"
                                );
                            } else {
                                by_index[batch_index] = Some(finalized);
                            }
                        }
                    }
                    Ok(Err(join_error)) => {
                        let text = format!(
                            "Parallel tool batch failed: {}",
                            join_error_text(join_error)
                        );
                        for (batch_index, prepared_call) in &prepared {
                            let finalized = finalize_executed_tool_call(
                                prepared_call,
                                outcome_from_result(AgentToolResult::error(text.clone())),
                            );
                            emit_tool_execution_end(&finalized, emit).await?;
                            by_index[*batch_index] = Some(finalized);
                        }
                    }
                    Err(_aborted) => {
                        abort_handle.abort();
                        let _ = (&mut handle).await;
                        for (batch_index, prepared_call) in &prepared {
                            let finalized = finalize_executed_tool_call(
                                prepared_call,
                                outcome_from_result(AgentToolResult::error(
                                    "Tool execution aborted",
                                )),
                            );
                            emit_tool_execution_end(&finalized, emit).await?;
                            by_index[*batch_index] = Some(finalized);
                        }
                    }
                }
            }
        }
    }

    // Coverage: every source index must yield exactly one outcome. A batch
    // entry occupies only its first index in `entries`, so empty slots can
    // be legitimate until collection fills them; any index still empty now
    // is a missing result. Synthesize an aborted error outcome for it (plus
    // the end event its task never emitted) instead of silently dropping
    // the call.
    let mut ordered_finalized_calls: Vec<FinalizedToolCallOutcome> =
        Vec::with_capacity(tool_calls.len());
    for (index, outcome) in by_index.into_iter().enumerate() {
        if let Some(finalized) = outcome {
            ordered_finalized_calls.push(finalized);
        } else {
            let finalized = FinalizedToolCallOutcome {
                tool_call: tool_calls[index].clone(),
                result: AgentToolResult::error("Tool execution aborted"),
                is_error: true,
            };
            emit_tool_execution_end(&finalized, emit).await?;
            ordered_finalized_calls.push(finalized);
        }
    }

    let mut messages: Vec<ToolResultMessage> = Vec::new();
    for finalized in &ordered_finalized_calls {
        let tool_result_message = create_tool_result_message(finalized);
        emit_tool_result_message(&tool_result_message, emit).await?;
        messages.push(tool_result_message);
    }

    Ok(ExecutedToolCallBatch {
        messages,
        terminate: should_terminate_tool_batch(&ordered_finalized_calls),
    })
}

/// Await a spawned tool task, racing the abort signal like the single-call
/// path. `Ok(Ok(value))` is the task's return, `Ok(Err(join_error))` is a
/// panic/cancellation, and `Err(_)` is the abort winning — the caller then
/// aborts the handle and joins it, so no task outlives the batch and no
/// tool that ignores its signal can hang collection forever.
async fn wait_for_handle<T>(
    handle: &mut tokio::task::JoinHandle<T>,
    signal: Option<&AbortSignal>,
) -> anyhow::Result<Result<T, tokio::task::JoinError>> {
    match signal {
        Some(signal) => crate::abort::race_with_abort(async { (&mut *handle).await }, signal).await,
        None => Ok((&mut *handle).await),
    }
}

/// The text of a failed join: a panic keeps its payload (like
/// `tool_task_outcome` in the single-call path), other failures use the
/// `JoinError` display.
fn join_error_text(error: tokio::task::JoinError) -> String {
    if error.is_panic() {
        let payload = error.into_panic();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .map(str::to_owned)
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| String::from("unknown panic payload"));
        format!("panicked: {message}")
    } else {
        error.to_string()
    }
}

/// The per-call error text for a failed batch execution: an abort keeps the
/// TS abort message, everything else keeps the tool's own error (mirroring
/// `error_tool_result` in the single-call path).
fn batch_error_text(signal: &AbortSignal, error: &anyhow::Error) -> String {
    if signal.is_aborted() && is_abort_error(error) {
        "Tool execution aborted".to_string()
    } else {
        format!("{error:#}")
    }
}

pub(crate) enum Preparation {
    Prepared(PreparedToolCall),
    Immediate {
        result: AgentToolResult,
        is_error: bool,
    },
}

#[derive(Clone)]
pub(crate) struct PreparedToolCall {
    pub(crate) tool_call: ToolCall,
    pub(crate) tool: Arc<dyn AgentTool>,
    pub(crate) args: serde_json::Value,
}

/// Port of `shouldTerminateToolBatch`.
fn should_terminate_tool_batch(finalized_calls: &[FinalizedToolCallOutcome]) -> bool {
    !finalized_calls.is_empty()
        && finalized_calls
            .iter()
            .all(|finalized| finalized.result.terminate == Some(true))
}
