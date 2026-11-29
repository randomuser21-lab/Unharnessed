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
}

impl ToolDefinitionBridge {
    #[must_use]
    pub fn new(definition: ToolDefinition) -> Self {
        Self {
            definition,
            log: None,
            session_id: String::new(),
        }
    }

    /// Attach the session's tool-usage log so every execution is recorded.
    #[must_use]
    pub fn with_log(
        definition: ToolDefinition,
        log: Arc<super::tool_usage_log::ToolUsageLog>,
        session_id: String,
    ) -> Self {
        Self {
            definition,
            log: Some(log),
            session_id,
        }
    }
}

fn convert_content(result: ToolExecutionResult) -> Vec<ToolResultContent> {
    convert_content_blocks(result.content)
}

fn convert_content_blocks(
    blocks: Vec<crate::tools::tool_definition::ToolContentBlock>,
) -> Vec<ToolResultContent> {
    blocks
        .into_iter()
        .map(|block| match block {
            crate::tools::tool_definition::ToolContentBlock::Text { text } => {
                ToolResultContent::text(text)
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
    for line in text.split_inclusive('\n') {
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
        let definition = self.definition.clone();
        let tool_name = definition.name.clone();
        let log = self.log.clone();
        let session_id = self.session_id.clone();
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
            let f = definition.execute.clone();
            let logged_params = params.clone();
            let started = Instant::now();
            let executed: anyhow::Result<ToolExecutionResult> =
                f(&tool_call_id, params, Some(abort), tool_on_update).await;
            let duration_ms = started.elapsed().as_millis() as u64;
            match executed {
                Ok(result) => {
                    if let Some(log) = &log {
                        let excerpt = result
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                crate::tools::tool_definition::ToolContentBlock::Text { text } => {
                                    Some(text.clone())
                                }
                                crate::tools::tool_definition::ToolContentBlock::Image {
                                    ..
                                } => None,
                            })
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
                        log.record(super::tool_usage_log::ToolUsageLog::entry(
                            &tool_name,
                            &session_id,
                            &tool_call_id,
                            &logged_params,
                            duration_ms,
                            !result.is_error,
                            error_message.as_deref(),
                            &excerpt,
                        ));
                    }
                    let details = result.details.clone().unwrap_or(serde_json::Value::Null);
                    let is_error = result.is_error;
                    Ok(AgentToolResult {
                        content: convert_content(result),
                        details,
                        terminate: None,
                        is_error,
                    })
                }
                Err(error) => {
                    if let Some(log) = &log {
                        let message = format!("{error:#}");
                        log.record(super::tool_usage_log::ToolUsageLog::entry(
                            &tool_name,
                            &session_id,
                            &tool_call_id,
                            &logged_params,
                            duration_ms,
                            false,
                            Some(&message),
                            "",
                        ));
                    }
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
        let definition = self.definition.clone();
        let log = self.log.clone();
        let session_id = self.session_id.clone();
        Box::pin(async move {
            let started = Instant::now();
            let codes = calls
                .iter()
                .map(|(_, params)| code_from_params(params))
                .collect::<Vec<_>>();
            let params = serde_json::json!({ "code": codes });
            let abort = crate::tools::tool_definition::AbortSignal::new();
            let settled = crate::tools::tool_definition::AbortSignal::new();
            let _settled_guard = settled.clone().drop_guard();
            let relay_abort = abort.clone();
            tokio::spawn(async move {
                tokio::select! {
                    () = signal.aborted() => relay_abort.cancel(),
                    () = settled.cancelled() => {}
                }
            });
            let f = definition.execute.clone();
            let executed = f("batch", params, Some(abort), None).await;
            let duration_ms = started.elapsed().as_millis() as u64;
            let combined = match executed {
                Ok(combined) => combined,
                Err(error) => {
                    // A merged batch still stands for every call in it: log
                    // each one as failed with its own id/params, just like the
                    // single-call error path, before returning the error.
                    if let Some(log) = &log {
                        let message = format!("{error:#}");
                        for (id, params) in calls {
                            log.record(super::tool_usage_log::ToolUsageLog::entry(
                                &definition.name,
                                &session_id,
                                &id,
                                &params,
                                duration_ms,
                                false,
                                Some(&message),
                                "",
                            ));
                        }
                    }
                    return Err(error);
                }
            };
            let text = combined
                .content
                .iter()
                .filter_map(|block| match block {
                    crate::tools::tool_definition::ToolContentBlock::Text { text } => {
                        Some(text.clone())
                    }
                    crate::tools::tool_definition::ToolContentBlock::Image { .. } => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let blocks = split_result_blocks(&text);
            let mut out = Vec::with_capacity(calls.len());
            for (index, (id, params)) in calls.into_iter().enumerate() {
                let body = blocks
                    .iter()
                    .find(|(number, _)| *number == index + 1)
                    .map_or_else(
                        || "parallel cell produced no output".to_string(),
                        |(_, body)| body.clone(),
                    );
                let is_error = body.contains("status=error") || combined.is_error;
                if let Some(log) = &log {
                    let error =
                        is_error.then(|| body.lines().next().unwrap_or("tool error").to_string());
                    log.record(super::tool_usage_log::ToolUsageLog::entry(
                        &definition.name,
                        &session_id,
                        &id,
                        &params,
                        duration_ms,
                        !is_error,
                        error.as_deref(),
                        &body,
                    ));
                }
                out.push((
                    id,
                    AgentToolResult {
                        content: vec![ToolResultContent::text(body)],
                        details: combined.details.clone().unwrap_or(serde_json::Value::Null),
                        terminate: None,
                        is_error,
                    },
                ));
            }
            Ok(out)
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
