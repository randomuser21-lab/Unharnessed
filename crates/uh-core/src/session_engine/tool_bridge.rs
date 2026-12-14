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

/// Cancels the tool's token if the surrounding future is dropped after the
/// loop signal aborted.
///
/// This replaces a detached relay task: the abort is relayed by polling the
/// signal alongside the tool future in the caller's own task (see
/// `execute`), so there is no spawned task whose panic could vanish. The
/// guard covers the one path polling cannot: if the caller drops this
/// future (e.g. an abort race in the loop), the tool future drops with it,
/// but clones of the token the tool handed to its own internal tasks must
/// still observe the abort.
struct AbortRelayGuard {
    abort: crate::tools::tool_definition::AbortSignal,
    signal: AbortSignal,
}

impl Drop for AbortRelayGuard {
    fn drop(&mut self) {
        if self.signal.is_aborted() {
            self.abort.cancel();
        }
    }
}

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

/// The capture file a tool result names in its details (`outputPath` and
/// spelling variants), when it names one.
fn capture_path_from_details(details: Option<&serde_json::Value>) -> Option<String> {
    let details = details?;
    [
        "outputPath",
        "fullOutputPath",
        "full_output_path",
        "output_path",
    ]
    .iter()
    .find_map(|key| {
        details
            .get(*key)
            .and_then(serde_json::Value::as_str)
            .filter(|path| !path.is_empty())
            .map(str::to_string)
    })
}

fn convert_content_blocks(
    blocks: Vec<crate::tools::tool_definition::ToolContentBlock>,
    tool_name: &str,
    details: Option<&serde_json::Value>,
) -> Vec<ToolResultContent> {
    // Only `ipython` output is truncated at the bridge: a huge cell result
    // must not flood the model context. Every other tool owns its own
    // truncation/capture (a `details` capture path included); truncating
    // them here with no capture path permanently dropped their middle
    // before persistence. When the tool names a real capture path, the
    // truncation note points at it instead of dropping the middle.
    // Images pass through untouched.
    let capture_path = capture_path_from_details(details);
    let capture = capture_path.as_deref().map(std::path::Path::new);
    blocks
        .into_iter()
        .map(|block| match block {
            crate::tools::tool_definition::ToolContentBlock::Text { text } => {
                if tool_name == "ipython" {
                    let total = text.len() as u64;
                    ToolResultContent::text(
                        crate::session_engine::ipython_jobs::truncate_tool_output(
                            &text, capture, total,
                        ),
                    )
                } else {
                    ToolResultContent::text(text)
                }
            }
            crate::tools::tool_definition::ToolContentBlock::Image { data, mime_type } => {
                ToolResultContent::Image(uh_agent::types::ImageContent {
                    data,
                    mime_type,
                    rest: uh_types::JsonMap::new(),
                })
            }
        })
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
            // No detached relay task (its dropped `JoinHandle` hid panics
            // and left the task unawaited): the loop signal is polled
            // alongside the tool future below in this task, cancelling
            // `abort` when it fires. This guard only covers the drop path
            // (see `AbortRelayGuard`).
            let _abort_guard = AbortRelayGuard {
                abort: abort.clone(),
                signal: signal.clone(),
            };
            // Streamed tool updates become `tool_execution_update` events:
            // the same in-flight previews TS forwards to attached clients
            // (streaming cell/bash output, and the kernel-boot stage notes
            // the interactive loader mirrors). The loop's callback owns the
            // accepting/abort gating.
            let update_tool_name = tool_name.clone();
            let tool_on_update: Option<crate::tools::tool_definition::OnUpdate> =
                Some(Arc::new(move |update| {
                    let update_details = update.details.clone();
                    on_update(AgentToolResult {
                        content: convert_content_blocks(
                            update.content,
                            &update_tool_name,
                            update_details.as_ref(),
                        ),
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
            let executed: anyhow::Result<ToolExecutionResult> = {
                let mut execute_fut =
                    execute_fn(&tool_call_id, params, Some(abort.clone()), tool_on_update);
                // Relay in-task: on abort, cancel the tool token but keep
                // polling the tool future to completion instead of dropping
                // it, so the tool unwinds via its token as it did when a
                // spawned relay cancelled it. `biased` checks the signal
                // first on every poll, so when the signal and the tool are
                // ready at once the token is cancelled before the result is
                // taken — never left uncancelled. `signal.aborted()` is
                // cancel-safe (it re-checks the watch value on each call),
                // and `relay_pending` disables the branch after it fires
                // so an already-aborted signal cannot spin the loop.
                let mut relay_pending = true;
                loop {
                    tokio::select! {
                        biased;
                        () = signal.aborted(), if relay_pending => {
                            abort.cancel();
                            relay_pending = false;
                        }
                        result = &mut execute_fut => break result,
                    }
                }
            };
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
                                excerpt
                                    .lines()
                                    .find(|line| line.contains("status=error"))
                                    .map(str::to_string)
                                    .or_else(|| {
                                        result
                                            .details
                                            .as_ref()
                                            .and_then(|details| details.get("status"))
                                            .and_then(serde_json::Value::as_str)
                                            .map(|status| format!("status={status}"))
                                    })
                                    .unwrap_or_else(|| "tool error".to_string())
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
                        content: convert_content_blocks(
                            result.content,
                            &tool_name,
                            result.details.as_ref(),
                        ),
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

    // No batch override: `supports_batch` stays at the trait default
    // (`false`) and the dead merged-batch module was removed. Calls of one
    // tool from a message each run as their own request; concurrency for
    // `ipython` is explicit via `background` + the `bg` manager, or
    // `await asyncio.gather(...)` inside one cell.
    fn execution_mode(&self) -> Option<LoopToolExecutionMode> {
        // The uh-core contract has no parallel variant; sequential tools
        // carry the only override.
        (self.definition.execution_mode == Some(ExecutionMode::Sequential))
            .then_some(LoopToolExecutionMode::Sequential)
    }
}

/// A loop-visible ACP tool (`compress` / `acp_status`) backed by an
/// [`AcpRuntime`](super::compact_session::acp::AcpRuntime). The model-facing
/// contract (name, description, schema) comes from the uh-core
/// [`ToolDefinition`](crate::tools::tool_definition::ToolDefinition); the
/// executor dispatches on the tool name to the runtime's `acp_compress` /
/// `acp_status`.
pub struct AcpToolDefinitionBridge {
    definition: ToolDefinition,
    runtime: Arc<super::compact_session::acp::AcpRuntime>,
}

impl AcpToolDefinitionBridge {
    #[must_use]
    pub fn new(
        definition: ToolDefinition,
        runtime: Arc<super::compact_session::acp::AcpRuntime>,
    ) -> Self {
        Self {
            definition,
            runtime,
        }
    }
}

impl AgentTool for AcpToolDefinitionBridge {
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

    fn execute(
        self: Arc<Self>,
        tool_call_id: String,
        params: serde_json::Value,
        _signal: AbortSignal,
        _on_update: AgentToolUpdateCallback,
    ) -> uh_agent::BoxFut<'static, anyhow::Result<AgentToolResult>> {
        let runtime = Arc::clone(&self.runtime);
        let name = self.definition.name.clone();
        Box::pin(async move {
            let text = match name.as_str() {
                "compress" => {
                    let content = params
                        .get("content")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    // The exchange's own tool call id is the block's `runId`:
                    // V0 journals one block per call, so the call IS the run
                    // (and the id ties the block to the receipt a reader sees).
                    super::compact_session::acp::acp_compress(&runtime, &tool_call_id, content)
                        .await?
                }
                "acp_status" => {
                    let session = runtime.session.lock().await;
                    super::compact_session::acp::acp_status(&runtime, &session)
                }
                "search_context" => {
                    let query = params
                        .get("query")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let limit = params
                        .get("limit")
                        .and_then(serde_json::Value::as_u64)
                        .map(|value| value as usize);
                    let session = runtime.session.lock().await;
                    super::compact_session::acp::acp_search(&session, query, limit)
                }
                "decompress" => {
                    // Two selectors, both optional in the schema: a call may
                    // carry either or both, and the executor names the
                    // missing one when neither is there.
                    let block_ids = string_list(&params, "blockIds");
                    let refs = string_list(&params, "refs");
                    let to_file = params.get("toFile").and_then(serde_json::Value::as_str);
                    super::compact_session::acp::acp_decompress(
                        &runtime, &block_ids, &refs, to_file,
                    )
                    .await?
                }
                other => anyhow::bail!("unknown acp tool {other}"),
            };
            Ok(AgentToolResult {
                content: vec![ToolResultContent::text(text)],
                details: serde_json::Value::Null,
                terminate: None,
                is_error: false,
            })
        })
    }
}

/// The trimmed non-empty strings of an optional JSON string array argument.
fn string_list(params: &serde_json::Value, key: &str) -> Vec<String> {
    let Some(values) = params.get(key).and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    values
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect()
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
