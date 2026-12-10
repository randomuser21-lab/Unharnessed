//! Tool-call batch execution (TS `executeToolCalls`): sequential and parallel
//! dispatch, per-tool preparation outcomes, batch termination, and tool-result
//! message emission. Section of the port of
//! `packages/agent/src/agent-loop.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::abort::AbortSignal;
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
        Task(tokio::task::JoinHandle<anyhow::Result<FinalizedToolCallOutcome>>),
        // Boxed: the finalized outcome holds the tool call's ordered
        // argument map (insertion-ordered for wire parity), which dwarfs
        // the join handle and would trip `large_enum_variant`.
        Outcome(Box<FinalizedToolCallOutcome>),
        /// One coalesced batch returning finalized outcomes with their source
        /// indexes (several tool calls share one physical execution).
        Batch(tokio::task::JoinHandle<anyhow::Result<Vec<(usize, FinalizedToolCallOutcome)>>>),
    }

    // Prepare-time validation: parallel dispatch maps batch results back by
    // tool call id (coalescing builds an id-keyed map), so a duplicate id
    // would silently collapse entries. Reject before any start event.
    let mut seen_ids: HashSet<&str> = HashSet::with_capacity(tool_calls.len());
    for tool_call in tool_calls {
        if !seen_ids.insert(tool_call.id.as_str()) {
            return Err(anyhow::anyhow!("duplicate tool call id {}", tool_call.id));
        }
    }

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
            let prepared_map = group
                .iter()
                .map(|(index, prepared)| {
                    (prepared.tool_call.id.clone(), (*index, prepared.clone()))
                })
                .collect::<HashMap<_, _>>();
            let semaphore = Arc::clone(&semaphore);
            let expected = calls.len();
            let handle = tokio::spawn(async move {
                let no_updates: AgentToolUpdateCallback = Arc::new(|_| {});
                let results = {
                    let _permit = semaphore.acquire().await?;
                    tool.execute_batch(calls, signal, no_updates).await?
                };
                // Finalize-time coverage: the batch must return exactly one
                // result per call, with no id repeated (a repeated id would
                // mask a missing one).
                anyhow::ensure!(
                    results.len() == expected,
                    "batch returned {} results for {expected} calls",
                    results.len()
                );
                let mut finalizeds = Vec::new();
                let mut seen_ids: HashSet<String> = HashSet::with_capacity(results.len());
                for (id, result) in results {
                    anyhow::ensure!(
                        seen_ids.insert(id.clone()),
                        "duplicate batch result for call {id}"
                    );
                    let (index, prepared) = prepared_map
                        .get(&id)
                        .ok_or_else(|| anyhow::anyhow!("batch result for unknown call {id}"))?;
                    let finalized =
                        finalize_executed_tool_call(prepared, outcome_from_result(result));
                    emit_tool_execution_end(&finalized, &sink).await?;
                    finalizeds.push((*index, finalized));
                }
                Ok(finalizeds)
            });
            entries[group[0].0] = Some(TaskOrOutcome::Batch(handle));
            cursor = end;
            continue;
        }

        let (index, prepared) = pending[cursor].clone();
        let sink = Arc::clone(emit);
        let signal = signal.cloned().unwrap_or_default();
        let semaphore = Arc::clone(&semaphore);
        let handle = tokio::spawn(async move {
            let executed = {
                let _permit = semaphore.acquire().await?;
                execute_prepared_tool_call(&prepared, Some(&signal), &sink).await
            };
            let finalized = finalize_executed_tool_call(&prepared, executed);
            emit_tool_execution_end(&finalized, &sink).await?;
            Ok(finalized)
        });
        entries[index] = Some(TaskOrOutcome::Task(handle));
        cursor += 1;
    }

    // Promise.all semantics: await every entry; results stay in source order.
    // Drain every handle before propagating any error: an early return here
    // used to drop the remaining entries, detaching their tasks so their
    // results were lost mid-flight. Record the first error, keep collecting
    // into source-indexed slots, and only then propagate.
    let mut by_index: Vec<Option<FinalizedToolCallOutcome>> =
        (0..tool_calls.len()).map(|_| None).collect();
    let mut first_error: Option<anyhow::Error> = None;
    for (index, entry) in entries.into_iter().enumerate() {
        match entry {
            None => {}
            Some(TaskOrOutcome::Outcome(finalized)) => {
                by_index[index] = Some(*finalized);
            }
            Some(TaskOrOutcome::Task(handle)) => match handle.await {
                Ok(Ok(finalized)) => by_index[index] = Some(finalized),
                Ok(Err(error)) => record_first_error(&mut first_error, error),
                Err(error) => record_first_error(
                    &mut first_error,
                    anyhow::anyhow!("Parallel tool execution task failed: {error}"),
                ),
            },
            Some(TaskOrOutcome::Batch(handle)) => match handle.await {
                Ok(Ok(batch)) => {
                    for (batch_index, finalized) in batch {
                        if batch_index >= by_index.len() {
                            record_first_error(
                                &mut first_error,
                                anyhow::anyhow!("batch result index {batch_index} out of range"),
                            );
                        } else if by_index[batch_index].is_some() {
                            record_first_error(
                                &mut first_error,
                                anyhow::anyhow!("duplicate batch outcome for index {batch_index}"),
                            );
                        } else {
                            by_index[batch_index] = Some(finalized);
                        }
                    }
                }
                Ok(Err(error)) => record_first_error(&mut first_error, error),
                Err(error) => record_first_error(
                    &mut first_error,
                    anyhow::anyhow!("Parallel tool batch failed: {error}"),
                ),
            },
        }
    }
    if let Some(error) = first_error {
        return Err(error);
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

/// Keep the first parallel-collection error; later ones are drained and
/// dropped so every spawned task is awaited before any error propagates.
fn record_first_error(slot: &mut Option<anyhow::Error>, error: anyhow::Error) {
    if slot.is_none() {
        *slot = Some(error);
    }
}

/// Port of `shouldTerminateToolBatch`.
fn should_terminate_tool_batch(finalized_calls: &[FinalizedToolCallOutcome]) -> bool {
    !finalized_calls.is_empty()
        && finalized_calls
            .iter()
            .all(|finalized| finalized.result.terminate == Some(true))
}
