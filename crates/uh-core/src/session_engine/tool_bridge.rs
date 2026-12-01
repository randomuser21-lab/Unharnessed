//! Bridge uh-core tool definitions into the uh-agent loop's `AgentTool`.
//! Port role: TS createAgentSession assembles tools from the built-in set;
//! this adapter is the Rust equivalent of passing `ToolDefinition`s to the
//! loop unchanged.

use std::sync::Arc;
use std::time::Instant;

use uh_agent::abort::AbortSignal;
use uh_agent::types::{
    AgentTool, AgentToolResult, AgentToolUpdateCallback,
    ToolExecutionMode as LoopToolExecutionMode, ToolResultContent,
};

use crate::tools::tool_definition::{ExecutionMode, ToolDefinition, ToolExecutionResult};

/// A loop-visible tool backed by a uh-core definition.
pub struct ToolDefinitionBridge {
    definition: ToolDefinition,
    log: Option<Arc<super::tool_usage_log::ToolUsageLog>>,
    session_id: String,
    /// The request the tool call belongs to (the request-timing sequence
    /// number), so `tool_start`/`tool_end` correlate with the
    /// `request_start`/`request_end` pair of the same turn. `0` when the
    /// session wires no request timing (the correlation the `turn_start`
    /// row already uses for a turn boundary).
    request_seq: Arc<super::request_timing::RequestSeqCounter>,
    /// The session model (`provider/id`), the same selector the turn rows
    /// carry.
    model: String,
}

impl ToolDefinitionBridge {
    #[must_use]
    pub fn new(definition: ToolDefinition) -> Self {
        Self {
            definition,
            log: None,
            session_id: String::new(),
            request_seq: Arc::new(super::request_timing::RequestSeqCounter::inert()),
            model: String::new(),
        }
    }

    /// Attach the session's tool-usage log so every execution is recorded.
    #[must_use]
    pub fn with_log(
        definition: ToolDefinition,
        log: Arc<super::tool_usage_log::ToolUsageLog>,
        session_id: String,
        request_seq: Arc<super::request_timing::RequestSeqCounter>,
        model: String,
    ) -> Self {
        Self {
            definition,
            log: Some(log),
            session_id,
            request_seq,
            model,
        }
    }
}

fn convert_content_blocks(
    blocks: Vec<crate::tools::tool_definition::ToolContentBlock>,
) -> Vec<ToolResultContent> {
    // Truncate long text output at the source so a huge cell result cannot
    // flood the model context; images pass through untouched.
    blocks
        .into_iter()
        .map(|block| match block {
            crate::tools::tool_definition::ToolContentBlock::Text { text } => {
                let total = text.len() as u64;
                ToolResultContent::text(crate::session_engine::ipython_jobs::truncate_tool_output(
                    &text,
                    None,
                    total,
                ))
            }
            crate::tools::tool_definition::ToolContentBlock::Image { data, mime_type } => {
                ToolResultContent::Image(uh_agent::types::ImageContent { data, mime_type })
            }
        })
        .collect()
}

fn code_from_params(params: &serde_json::Value) -> String {
    match params.get("code") {
        Some(serde_json::Value::String(code)) => code.clone(),
        Some(serde_json::Value::Array(codes)) => codes
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn split_result_blocks(text: &str) -> Vec<(usize, String)> {
    let mut positions = Vec::new();
    let mut offset = 0usize;
    let mut fence: Option<String> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(marker) = &fence {
            // Cell bodies are fenced with a run longer than any backtick run
            // they contain, so only the exact marker closes the block.
            if trimmed == marker {
                fence = None;
            }
            offset += line.len();
            continue;
        }
        if trimmed.len() >= 2 && trimmed.bytes().all(|byte| byte == b'`') {
            fence = Some(trimmed.to_string());
            offset += line.len();
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(stripped) = trimmed.strip_prefix('[') {
            if let Some(end) = stripped.find("] status=") {
                let number = &stripped[..end];
                if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
                    if let Ok(number) = number.parse::<usize>() {
                        positions.push((number, offset, offset + line.len()));
                    }
                }
            }
        }
        offset += line.len();
    }
    let ends = positions
        .iter()
        .skip(1)
        .map(|(_, start, _)| *start)
        .chain(std::iter::once(text.len()))
        .collect::<Vec<_>>();
    positions
        .into_iter()
        .zip(ends)
        .map(|((number, start, _), end)| (number, text[start..end].trim_end().to_string()))
        .collect()
}

/// Calls sharing one merged engine request: `(background, wait_for)` plus the
/// original position, id and parameters of each call.
type BatchGroup = ((bool, Vec<String>), Vec<(usize, String, serde_json::Value)>);

/// Per-call execution options for the merged ipython request.
fn batch_mode(params: &serde_json::Value) -> (bool, Vec<String>) {
    let background = params
        .get("background")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let wait_for = params
        .get("wait_for")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    (background, wait_for)
}

fn cell_status(details: Option<&serde_json::Value>, source_index: usize) -> Option<String> {
    let cells = details?.get("cells")?.as_array()?;
    cells
        .iter()
        .find(|cell| {
            cell.get("sourceIndex").and_then(serde_json::Value::as_u64) == Some(source_index as u64)
        })?
        .get("status")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn cell_duration_ms(details: Option<&serde_json::Value>, source_index: usize) -> Option<u64> {
    let cells = details?.get("cells")?.as_array()?;
    cells
        .iter()
        .find(|cell| {
            cell.get("sourceIndex").and_then(serde_json::Value::as_u64) == Some(source_index as u64)
        })?
        .get("durationMs")
        .and_then(serde_json::Value::as_u64)
}

/// Detached-cell acknowledgements emitted by the background branch.
fn background_ack_lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("[bg:") && (line.contains("] started") || line.contains("] queued"))
        })
        .map(str::to_string)
        .collect()
}

/// Build one call's `details` from the merged batch payload.
///
/// The merged payload (and its `cells` array) is shared by every call in the
/// group, so cloning it whole once per call is wasteful. This rebuilds the
/// object in its original key order, cloning only the cells that belong to
/// `local` — byte-for-byte what an in-place `status`/`cells` edit of a full
/// clone produced.
fn per_call_details(
    combined: Option<&serde_json::Value>,
    status: Option<&str>,
    local: usize,
) -> serde_json::Value {
    let Some(base) = combined else {
        return serde_json::Value::Null;
    };
    // Without a per-cell status the payload passes through unchanged.
    let (Some(status), serde_json::Value::Object(map)) = (status, base) else {
        return base.clone();
    };
    let mut rebuilt = serde_json::Map::new();
    for (key, value) in map {
        if key.as_str() == "cells" {
            let mine: Vec<serde_json::Value> = value
                .as_array()
                .map(|cells| {
                    cells
                        .iter()
                        .filter(|cell| {
                            cell.get("sourceIndex").and_then(serde_json::Value::as_u64)
                                == Some(local as u64)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            // No matching cell: keep the full array, as the in-place edit did.
            let cells = if mine.is_empty() {
                value.clone()
            } else {
                serde_json::Value::Array(mine)
            };
            rebuilt.insert(key.clone(), cells);
        } else {
            rebuilt.insert(key.clone(), value.clone());
        }
    }
    let mut details = serde_json::Value::Object(rebuilt);
    details["status"] = serde_json::json!(status);
    details
}

impl AgentTool for ToolDefinitionBridge {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn description(&self) -> &str {
        &self.definition.description
    }

    fn parameters(&self) -> &serde_json::Value {
        &self.definition.parameters
    }

    fn label(&self) -> &str {
        &self.definition.label
    }

    fn prepare_arguments(&self, args: &serde_json::Value) -> Option<serde_json::Value> {
        self.definition
            .prepare_arguments
            .as_ref()
            .map(|prepare| prepare(args.clone()))
    }

    fn execute(
        self: Arc<Self>,
        tool_call_id: String,
        params: serde_json::Value,
        signal: AbortSignal,
        on_update: AgentToolUpdateCallback,
    ) -> uh_agent::BoxFut<'static, anyhow::Result<AgentToolResult>> {
        // Clone only what this call uses: the executor is a shared `Arc` and
        // the name is the single field the usage log needs. The rest of the
        // `ToolDefinition` (schema, prompt snippet, ...) stays on `self`.
        let execute_fn = self.definition.execute.clone();
        let tool_name = self.definition.name.clone();
        let log = self.log.clone();
        let session_id = self.session_id.clone();
        // The call's request correlation, read once: the counter is shared
        // with the request-timing wiring, so a later request bumping it can
        // never renumber a call still in flight.
        let request_seq = self.request_seq.current();
        let model = self.model.clone();
        Box::pin(async move {
            let abort = crate::tools::tool_definition::AbortSignal::new();
            // Ends the relay below when the call settles or is dropped: a
            // completed call must leave no task parked on the run's signal.
            let settled = tokio_util::sync::CancellationToken::new();
            let _settled_guard = settled.clone().drop_guard();
            {
                // Wire the loop's signal into the tool's cancellation token.
                let abort = abort.clone();
                let signal = signal.clone();
                tokio::spawn(async move {
                    // Park on the signal's watch channel: an abort fires the
                    // cancellation token immediately. When the call is dropped
                    // by an abort, `settled` and `signal.aborted()` can both be
                    // ready at once — check the abort first and re-check it in
                    // the settled arm so the token is never left uncancelled.
                    tokio::select! {
                        biased;
                        () = signal.aborted() => abort.cancel(),
                        () = settled.cancelled() => {
                            if signal.is_aborted() {
                                abort.cancel();
                            }
                        }
                    }
                });
            }
            // Streamed tool updates become `tool_execution_update` events:
            // the same in-flight previews TS forwards to attached clients
            // (streaming cell/bash output, and the kernel-boot stage notes
            // the interactive loader mirrors). The loop's callback owns the
            // accepting/abort gating.
            let tool_on_update: Option<crate::tools::tool_definition::OnUpdate> =
                Some(Arc::new(move |update| {
                    on_update(AgentToolResult {
                        content: convert_content_blocks(update.content),
                        details: update.details.unwrap_or(serde_json::Value::Null),
                        terminate: None,
                        is_error: false,
                    });
                }));
            // Only pay for the log's parameter copy when a log is attached.
            let logged_params = log.as_ref().map(|_| params.clone());
            let started = Instant::now();
            // The tool call in the shared log: start and end bracket the
            // execution, the usage log below keeps the full record.
            tracing::info!(
                event = "tool_start",
                tool = %tool_name,
                session_id = %session_id,
                request_seq,
                model = %model,
            );
            let executed: anyhow::Result<ToolExecutionResult> =
                execute_fn(&tool_call_id, params, Some(abort), tool_on_update).await;
            let duration_ms = started.elapsed().as_millis() as u64;
            match executed {
                Ok(result) => {
                    if let (Some(log), Some(logged_params)) = (&log, logged_params.as_ref()) {
                        // Borrow the text blocks for the excerpt instead of
                        // cloning each one: `as_text` yields `&str` and the
                        // `join` copies once into the final `String`.
                        let excerpt = result
                            .content
                            .iter()
                            .filter_map(crate::tools::tool_definition::ToolContentBlock::as_text)
                            .collect::<Vec<_>>()
                            .join("\n");
                        let error_message = if result.is_error {
                            let from_details = result
                                .details
                                .as_ref()
                                .and_then(|details| details.get("errorEname"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string);
                            Some(from_details.unwrap_or_else(|| {
                                excerpt.lines().next().unwrap_or("tool error").to_string()
                            }))
                        } else {
                            None
                        };
                        log.record(&super::tool_usage_log::ToolUsageLog::entry(
                            super::tool_usage_log::Entry {
                                tool: &tool_name,
                                session_id: &session_id,
                                tool_call_id: &tool_call_id,
                                params: logged_params,
                                duration_ms,
                                ok: !result.is_error,
                                error: error_message.as_deref(),
                                output_excerpt: &excerpt,
                            },
                        ));
                    }
                    let details = result.details.clone().unwrap_or(serde_json::Value::Null);
                    let is_error = result.is_error;
                    tracing::info!(
                        event = "tool_end",
                        tool = %tool_name,
                        session_id = %session_id,
                        request_seq,
                        model = %model,
                        duration_ms,
                        ok = !is_error,
                    );
                    Ok(AgentToolResult {
                        content: convert_content_blocks(result.content),
                        details,
                        terminate: None,
                        is_error,
                    })
                }
                Err(error) => {
                    if let (Some(log), Some(logged_params)) = (&log, logged_params.as_ref()) {
                        let message = format!("{error:#}");
                        log.record(&super::tool_usage_log::ToolUsageLog::entry(
                            super::tool_usage_log::Entry {
                                tool: &tool_name,
                                session_id: &session_id,
                                tool_call_id: &tool_call_id,
                                params: logged_params,
                                duration_ms,
                                ok: false,
                                error: Some(&message),
                                output_excerpt: "",
                            },
                        ));
                    }
                    tracing::info!(
                        event = "tool_end",
                        tool = %tool_name,
                        session_id = %session_id,
                        request_seq,
                        model = %model,
                        duration_ms,
                        ok = false,
                    );
                    Err(error)
                }
            }
        })
    }

    /// Several `ipython` calls from one assistant message share one REPL
    /// request and run concurrently inside it.
    fn supports_batch(&self) -> bool {
        self.definition.name == "ipython"
    }

    fn execute_batch(
        self: Arc<Self>,
        calls: Vec<(String, serde_json::Value)>,
        signal: uh_agent::abort::AbortSignal,
        _on_update: uh_agent::types::AgentToolUpdateCallback,
    ) -> uh_agent::BoxFut<'static, anyhow::Result<Vec<(String, AgentToolResult)>>> {
        // Clone only what the batch uses: the shared executor `Arc` and the
        // name the usage log records. The full `ToolDefinition` stays put.
        let execute_fn = self.definition.execute.clone();
        let tool_name = self.definition.name.clone();
        let log = self.log.clone();
        let session_id = self.session_id.clone();
        // One merged request is one tool call from the loop's side: the whole
        // batch shares the request correlation.
        let request_seq = self.request_seq.current();
        let model = self.model.clone();
        Box::pin(async move {
            let total = calls.len();
            // Calls with different execution modes cannot share one request:
            // `background`/`wait_for` used to be dropped by the merge, so a
            // detached call silently ran in the foreground. Group by mode and
            // pass each group's own options to the engine.
            let mut groups: Vec<BatchGroup> = Vec::new();
            for (index, (id, params)) in calls.into_iter().enumerate() {
                let mode = batch_mode(&params);
                if let Some(group) = groups.iter_mut().find(|(candidate, _)| *candidate == mode) {
                    group.1.push((index, id, params));
                } else {
                    groups.push((mode, vec![(index, id, params)]));
                }
            }
            let mut results: Vec<Option<(String, AgentToolResult)>> =
                (0..total).map(|_| None).collect();
            for ((background, wait_for), group) in groups {
                let codes = group
                    .iter()
                    .map(|(_, _, params)| code_from_params(params))
                    .collect::<Vec<_>>();
                let params = serde_json::json!({
                    "code": codes,
                    "background": background,
                    "wait_for": wait_for,
                });
                tracing::info!(
                    event = "tool_start",
                    tool = %tool_name,
                    session_id = %session_id,
                    request_seq,
                    model = %model,
                );
                let batch_started = Instant::now();
                let abort = crate::tools::tool_definition::AbortSignal::new();
                let settled = crate::tools::tool_definition::AbortSignal::new();
                let _settled_guard = settled.clone().drop_guard();
                let relay_abort = abort.clone();
                let signal = signal.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = signal.aborted() => relay_abort.cancel(),
                        () = settled.cancelled() => {}
                    }
                });
                let combined = match execute_fn("batch", params, Some(abort), None).await {
                    Ok(combined) => combined,
                    Err(error) => {
                        tracing::info!(
                            event = "tool_end",
                            tool = %tool_name,
                            session_id = %session_id,
                            request_seq,
                            model = %model,
                            duration_ms = batch_started.elapsed().as_millis() as u64,
                            ok = false,
                        );
                        // A merged request still stands for every call in it:
                        // log each one as failed with its own id/params.
                        if let Some(log) = &log {
                            let message = format!("{error:#}");
                            for (_, id, params) in group {
                                // No per-cell timing survives a failed merged
                                // request; never present the batch wall time
                                // as if it belonged to each call.
                                log.record(&super::tool_usage_log::ToolUsageLog::entry(
                                    super::tool_usage_log::Entry {
                                        tool: &tool_name,
                                        session_id: &session_id,
                                        tool_call_id: &id,
                                        params: &params,
                                        duration_ms: 0,
                                        ok: false,
                                        error: Some(&message),
                                        output_excerpt: "",
                                    },
                                ));
                            }
                        }
                        return Err(error);
                    }
                };
                tracing::info!(
                    event = "tool_end",
                    tool = %tool_name,
                    session_id = %session_id,
                    request_seq,
                    model = %model,
                    duration_ms = batch_started.elapsed().as_millis() as u64,
                    ok = !combined.is_error,
                );
                let text = combined
                    .content
                    .iter()
                    .filter_map(crate::tools::tool_definition::ToolContentBlock::as_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                let blocks = split_result_blocks(&text);
                let skipped = blocks
                    .iter()
                    .filter(|(_, body)| body.contains("status=skipped"))
                    .map(|(number, _)| *number)
                    .collect::<Vec<_>>();
                let mut acks = background_ack_lines(&text).into_iter();
                let group_len = group.len();
                for (local_index, (global_index, id, params)) in group.into_iter().enumerate() {
                    let local = local_index + 1;
                    let body = blocks
                        .iter()
                        .find(|(number, _)| *number == local)
                        .map(|(_, body)| body.clone())
                        .or_else(|| {
                            if background && !skipped.contains(&local) {
                                acks.next()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| {
                            // A single foreground cell is executed directly by
                            // the engine and emits no `[n] status=` block: its
                            // whole output belongs to that one call.
                            if group_len == 1 && blocks.is_empty() {
                                text.trim().to_string()
                            } else {
                                "parallel cell produced no output".to_string()
                            }
                        });
                    // A failed cell must not mark every other call in the
                    // batch as failed: consult this call's own cell status.
                    let status = cell_status(combined.details.as_ref(), local);
                    let is_error = match status.as_deref() {
                        Some("error" | "aborted" | "lost") => true,
                        Some(_) => false,
                        None => combined.is_error || body.contains("status=error"),
                    };
                    let details =
                        per_call_details(combined.details.as_ref(), status.as_deref(), local);
                    if let Some(log) = &log {
                        let error = is_error
                            .then(|| body.lines().next().unwrap_or("tool error").to_string());
                        // The merged request's wall time is not each cell's
                        // duration: use the engine's per-cell timing when it
                        // provides one, and leave it unset otherwise.
                        let duration_ms =
                            cell_duration_ms(combined.details.as_ref(), local).unwrap_or(0);
                        log.record(&super::tool_usage_log::ToolUsageLog::entry(
                            super::tool_usage_log::Entry {
                                tool: &tool_name,
                                session_id: &session_id,
                                tool_call_id: &id,
                                params: &params,
                                duration_ms,
                                ok: !is_error,
                                error: error.as_deref(),
                                output_excerpt: &body,
                            },
                        ));
                    }
                    let total = body.len() as u64;
                    let body = crate::session_engine::ipython_jobs::truncate_tool_output(
                        &body,
                        None,
                        total,
                    );
                    results[global_index] = Some((
                        id,
                        AgentToolResult {
                            content: vec![ToolResultContent::text(body)],
                            details,
                            terminate: None,
                            is_error,
                        },
                    ));
                }
            }
            Ok(results
                .into_iter()
                .flatten()
                .collect::<Vec<(String, AgentToolResult)>>())
        })
    }

    fn execution_mode(&self) -> Option<LoopToolExecutionMode> {
        // The uh-core contract has no parallel variant; sequential tools
        // carry the only override.
        (self.definition.execution_mode == Some(ExecutionMode::Sequential))
            .then_some(LoopToolExecutionMode::Sequential)
    }
}

/// Wrap a definition in the loop's tool trait.
#[must_use]
pub fn bridge_tool(definition: ToolDefinition) -> Arc<dyn AgentTool> {
    Arc::new(ToolDefinitionBridge::new(definition))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shout_args(mut args: serde_json::Value) -> serde_json::Value {
        if let Some(text) = args.get("text").and_then(|t| t.as_str()) {
            args["text"] = serde_json::json!(text.to_uppercase());
        }
        args
    }

    fn echo_definition(is_error: bool) -> ToolDefinition {
        let is_error = std::sync::Arc::new(is_error);
        ToolDefinition {
            name: "echo".to_string(),
            label: "Echo".to_string(),
            description: "Echoes its input".to_string(),
            prompt_snippet: String::new(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
            execution_mode: Some(ExecutionMode::Sequential),
            prepare_arguments: Some(shout_args),
            execute: Arc::new(move |_id, params, _signal, _on_update| {
                let text = params
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string();
                let is_error = *is_error;
                Box::pin(async move {
                    if is_error {
                        anyhow::bail!("echo failed");
                    }
                    Ok(ToolExecutionResult::text(format!("echo: {text}")))
                })
            }),
        }
    }

    #[test]
    fn split_result_blocks_ignores_status_lines_inside_cell_bodies() {
        // A cell printing `[2] status=` used to split its own block early and
        // lose the rest of its output (reviewer's `spoofed` case).
        let text = "[1] status=ok\n```\n[2] status=spoofed\n```\n\n\
                    [2] status=error\n```\nboom\n```";
        let blocks = split_result_blocks(text);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].0, 1);
        assert!(blocks[0].1.contains("[2] status=spoofed"));
        assert_eq!(blocks[1].0, 2);
        assert!(blocks[1].1.starts_with("[2] status=error"));
    }

    #[tokio::test]
    async fn bridges_definition_into_the_loop_contract() {
        let tool = bridge_tool(echo_definition(false));
        assert_eq!(tool.name(), "echo");
        assert_eq!(tool.description(), "Echoes its input");
        assert_eq!(tool.label(), "Echo");
        assert!(tool.parameters().get("properties").is_some());
        assert_eq!(
            tool.execution_mode(),
            Some(LoopToolExecutionMode::Sequential)
        );
        // prepare_arguments flows through.
        let prepared = tool.prepare_arguments(&serde_json::json!({ "text": "hi" }));
        assert_eq!(prepared.unwrap()["text"], "HI");
        // Execution returns the loop's result shape.
        let result = tool
            .clone()
            .execute(
                "call-1".to_string(),
                serde_json::json!({ "text": "hello" }),
                AbortSignal::default(),
                Arc::new(|_result| {}),
            )
            .await
            .unwrap();
        assert_eq!(result.content.len(), 1);
    }

    /// Streamed tool updates reach the loop's update callback (TS `onUpdate`
    /// -> `tool_execution_update`): the interactive loader's kernel-boot
    /// note and live cell output ride this channel.
    #[tokio::test]
    async fn streamed_updates_reach_the_loop_callback() {
        use std::sync::Mutex;
        let definition = ToolDefinition {
            name: "progress".to_string(),
            label: "Progress".to_string(),
            description: "Reports progress".to_string(),
            prompt_snippet: String::new(),
            parameters: serde_json::json!({ "type": "object" }),
            execution_mode: None,
            prepare_arguments: None,
            execute: Arc::new(|_id, _params, _signal, on_update| {
                Box::pin(async move {
                    if let Some(on_update) = on_update {
                        on_update(crate::tools::tool_definition::ToolUpdate {
                            content: vec![crate::tools::tool_definition::ToolContentBlock::text(
                                "starting",
                            )],
                            details: Some(serde_json::json!({ "status": "starting" })),
                        });
                    }
                    Ok(ToolExecutionResult::text("done"))
                })
            }),
        };
        let tool = bridge_tool(definition);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        tool.execute(
            "call-3".to_string(),
            serde_json::json!({}),
            AbortSignal::default(),
            Arc::new(move |result| sink.lock().unwrap().push(result)),
        )
        .await
        .unwrap();
        let updates = seen.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            updates[0].details,
            serde_json::json!({ "status": "starting" })
        );
        assert_eq!(
            updates[0].content,
            vec![ToolResultContent::text("starting")]
        );
    }

    #[tokio::test]
    async fn errors_surface_as_err_like_a_throw() {
        let tool = bridge_tool(echo_definition(true));
        let error = tool
            .clone()
            .execute(
                "call-2".to_string(),
                serde_json::json!({ "text": "x" }),
                AbortSignal::default(),
                Arc::new(|_result| {}),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("echo failed"));
    }
}
