//! `OpenAI` Completions streaming core.
//! Section of the port of `packages/ai/src/providers/openai-completions.ts`:
//! chunk-driven block state (`text/thinking/toolcalls/reasoning_details`), SSE
//! decoding, and the provider stream function.

use std::collections::HashMap;
use std::time::Duration;

use serde_json::{json, Map, Value};

use futures::FutureExt as _;

use crate::event_stream::{
    create_assistant_message_event_stream, linked_cancellation, AssistantMessageEventStream,
    AssistantMessageEventWriter,
};
use crate::providers::openai_completions::convert::{map_stop_reason, parse_chunk_usage};
use crate::providers::openai_completions::errors::openai_http_error;
use crate::providers::openai_completions::params::{build_headers, build_params};
use crate::providers::openai_completions::service_tier::apply_service_tier_pricing;
use crate::providers::openai_completions::{
    encode_reasoning_details, get_compat, resolve_cache_retention, OpenAICompletionsOptions,
    REASONING_FIELDS,
};
use crate::types::{
    done_reason, error_reason, AssistantContent, AssistantMessage, CacheRetention, Context, Model,
    StopReason, TextContent, ThinkingContent, ToolCall, Usage,
};
use crate::types::{AssistantMessageEvent, PartialAssistantMessage};
use crate::utils_inner::http::{send, HttpResponse, RequestOptions};
use crate::utils_inner::json_parse::{
    parse_json_with_repair, parse_streaming_json, repair_tool_call_arguments,
    StreamingJsonAccumulator, ToolArgsRepair,
};
use crate::utils_inner::sse::{ServerSentEvent, SseDecoder};
use crate::utils_inner::stream_failure::{
    record_stream_failure, truncate_raw_payload, ConnectionErrorKind, ProviderConnectionError,
    ProviderError,
};

/// Bounds on peer-controlled accumulation (R16). The byte budget is derived
/// from the clamped output budget in `run_stream` (see
/// [`received_byte_budget`]); these hard caps bound the block maps even for
/// a model advertising an effectively unbounded window.
const RECEIVED_BYTES_HARD_CAP: usize = 64 * 1024 * 1024;
const RECEIVED_BYTES_PER_TOKEN: usize = 64;
const RECEIVED_BYTES_MINIMUM: usize = 1024 * 1024;
const MAX_CONTENT_BLOCKS: usize = 1024;
const MAX_TOOL_CALL_BLOCKS: usize = 256;
const MAX_REASONING_DETAIL_ENTRIES: usize = 256;

/// Received-payload byte budget derived from the effective output-token
/// budget: the requested `max_tokens` (or the model's own maximum) clamped
/// to the context window when known. 64 bytes per token is generous for
/// text/tool-argument payloads plus JSON overhead, floored so a tiny
/// explicit budget cannot reject ordinary replies, and hard-capped so an
/// absurd advertised window cannot license unbounded memory.
fn received_byte_budget(model: &Model, max_tokens: Option<u64>) -> usize {
    let requested = max_tokens.unwrap_or(model.max_tokens);
    let effective = if model.context_window > 0 {
        if requested > 0 {
            requested.min(model.context_window)
        } else {
            model.context_window
        }
    } else {
        requested
    };
    let budget = effective
        .saturating_mul(RECEIVED_BYTES_PER_TOKEN as u64)
        .clamp(
            RECEIVED_BYTES_MINIMUM as u64,
            RECEIVED_BYTES_HARD_CAP as u64,
        );
    usize::try_from(budget).unwrap_or(RECEIVED_BYTES_HARD_CAP)
}

struct StreamingState {
    output: PartialAssistantMessage,
    text_block: Option<usize>,
    thinking_block: Option<usize>,
    tool_call_blocks_by_index: HashMap<u64, usize>,
    tool_call_blocks_by_id: HashMap<String, usize>,
    tool_call_partial_args: HashMap<usize, StreamingJsonAccumulator>,
    reasoning_details_by_index: Vec<(u64, Map<String, Value>)>,
    next_reasoning_details_index: u64,
    reasoning_details_block: Option<usize>,
    response_service_tier: Option<String>,
    /// A chunk carried a string `finish_reason` (the provider signalled
    /// completion; the mapped stop reason alone cannot show this because the
    /// initial output already defaults to `Stop`).
    observed_finish_reason: bool,
    accumulated_bytes: usize,
    received_byte_budget: usize,
    budget_exceeded: bool,
    tool_call_block_count: usize,
}

impl StreamingState {
    fn new(output: AssistantMessage) -> Self {
        Self {
            output: PartialAssistantMessage::new(output),
            text_block: None,
            thinking_block: None,
            tool_call_blocks_by_index: HashMap::new(),
            tool_call_blocks_by_id: HashMap::new(),
            tool_call_partial_args: HashMap::new(),
            reasoning_details_by_index: Vec::new(),
            next_reasoning_details_index: 0,
            reasoning_details_block: None,
            response_service_tier: None,
            observed_finish_reason: false,
            accumulated_bytes: 0,
            received_byte_budget: RECEIVED_BYTES_HARD_CAP,
            budget_exceeded: false,
            tool_call_block_count: 0,
        }
    }

    /// Account accumulated payload bytes against the budget. Returns
    /// `false` (and latches `budget_exceeded`) once the budget is passed,
    /// so the caller stops accumulating; `run_stream` then fails the stream.
    fn account_bytes(&mut self, bytes: usize) -> bool {
        self.accumulated_bytes = self.accumulated_bytes.saturating_add(bytes);
        if self.accumulated_bytes > self.received_byte_budget {
            self.budget_exceeded = true;
            return false;
        }
        true
    }

    fn ensure_text_block(&mut self, writer: &AssistantMessageEventWriter) -> usize {
        if let Some(index) = self.text_block {
            return index;
        }
        if self.output.content.len() >= MAX_CONTENT_BLOCKS {
            self.budget_exceeded = true;
            return self.output.content.len().saturating_sub(1);
        }
        self.output
            .make_mut()
            .content
            .push(AssistantContent::Text(TextContent {
                text: String::new(),
                text_signature: None,
                rest: Map::default(),
            }));
        let index = self.output.content.len() - 1;
        self.text_block = Some(index);
        writer.push(AssistantMessageEvent::TextStart {
            content_index: index as u64,
            partial: self.output.clone(),
        });
        index
    }

    fn ensure_thinking_block(
        &mut self,
        thinking_signature: &str,
        writer: &AssistantMessageEventWriter,
    ) -> usize {
        if let Some(index) = self.thinking_block {
            return index;
        }
        if self.output.content.len() >= MAX_CONTENT_BLOCKS {
            self.budget_exceeded = true;
            return self.output.content.len().saturating_sub(1);
        }
        self.output
            .make_mut()
            .content
            .push(AssistantContent::Thinking(ThinkingContent {
                thinking: String::new(),
                thinking_signature: Some(thinking_signature.to_string()),
                redacted: None,
                rest: Map::default(),
            }));
        let index = self.output.content.len() - 1;
        self.thinking_block = Some(index);
        writer.push(AssistantMessageEvent::ThinkingStart {
            content_index: index as u64,
            partial: self.output.clone(),
        });
        index
    }

    fn ensure_tool_call_block(
        &mut self,
        stream_index: Option<u64>,
        id: Option<&str>,
        writer: &AssistantMessageEventWriter,
    ) -> usize {
        let mut block =
            stream_index.and_then(|index| self.tool_call_blocks_by_index.get(&index).copied());
        if block.is_none() {
            if let Some(id) = id {
                block = self.tool_call_blocks_by_id.get(id).copied();
            }
        }
        if let Some(index) = block {
            if let Some(stream_index) = stream_index {
                self.tool_call_blocks_by_index.insert(stream_index, index);
            }
            if let Some(id) = id {
                self.tool_call_blocks_by_id.insert(id.to_string(), index);
            }
            return index;
        }
        if self.tool_call_block_count >= MAX_TOOL_CALL_BLOCKS
            || self.output.content.len() >= MAX_CONTENT_BLOCKS
        {
            self.budget_exceeded = true;
            return self.output.content.len().saturating_sub(1);
        }
        self.tool_call_block_count += 1;
        self.output
            .make_mut()
            .content
            .push(AssistantContent::ToolCall(ToolCall {
                id: id.unwrap_or("").to_string(),
                name: String::new(),
                arguments: Map::default(),
                thought_signature: None,
                rest: Map::default(),
            }));
        let index = self.output.content.len() - 1;
        if let Some(stream_index) = stream_index {
            self.tool_call_blocks_by_index.insert(stream_index, index);
        }
        if let Some(id) = id {
            self.tool_call_blocks_by_id.insert(id.to_string(), index);
        }
        writer.push(AssistantMessageEvent::ToolcallStart {
            content_index: index as u64,
            partial: self.output.clone(),
        });
        index
    }
}

/// Finish all open blocks, emitting `*_end` events (port of `finishBlock`).
fn finish_blocks(state: &mut StreamingState, writer: &AssistantMessageEventWriter) {
    for index in 0..state.output.content.len() {
        match &state.output.content[index] {
            AssistantContent::Text(text) => writer.push(AssistantMessageEvent::TextEnd {
                content_index: index as u64,
                content: text.text.clone(),
                partial: state.output.clone(),
            }),
            AssistantContent::Thinking(thinking) => {
                writer.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index as u64,
                    content: thinking.thinking.clone(),
                    partial: state.output.clone(),
                });
            }
            AssistantContent::ToolCall(_) => {
                let partial_args = state.tool_call_partial_args.remove(&index);
                let arguments = partial_args.as_ref().map_or_else(
                    || json!({}),
                    |accumulator| parse_streaming_json(Some(accumulator.text())),
                );
                let arguments = arguments.as_object().cloned().unwrap_or_default();
                if let AssistantContent::ToolCall(tool_call) =
                    &mut state.output.make_mut().content[index]
                {
                    tool_call.arguments = arguments;
                }
                let tool_call = match &state.output.content[index] {
                    AssistantContent::ToolCall(tool_call) => tool_call.clone(),
                    _ => unreachable!("index points at a tool call"),
                };
                writer.push(AssistantMessageEvent::ToolcallEnd {
                    content_index: index as u64,
                    tool_call,
                    partial: state.output.clone(),
                });
            }
            // Un-modeled block: no modeled streaming events exist for it -
            // the block is already carried verbatim in the partial content,
            // nothing to finish.
            AssistantContent::Raw(_) => {}
        }
    }
}

/// Handle one parsed SSE chunk. Returns the chunk value for testability.
// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
fn handle_chunk(
    chunk: &Value,
    model: &Model,
    state: &mut StreamingState,
    writer: &AssistantMessageEventWriter,
) {
    if !chunk.is_object() || state.budget_exceeded {
        return;
    }
    if let Some(id) = chunk.get("id").and_then(|value| value.as_str()) {
        if state.output.response_id.is_none() {
            state.output.make_mut().response_id = Some(id.to_string());
        }
    }
    if let Some(service_tier) = chunk.get("service_tier").and_then(|value| value.as_str()) {
        state.response_service_tier = Some(service_tier.to_string());
    }
    if let Some(chunk_model) = chunk.get("model").and_then(|value| value.as_str()) {
        if !chunk_model.is_empty()
            && chunk_model != model.id
            && state.output.response_model.is_none()
        {
            state.output.make_mut().response_model = Some(chunk_model.to_string());
        }
    }
    if let Some(parsed_usage) = chunk
        .get("usage")
        .and_then(|usage| parse_chunk_usage(usage, model))
    {
        state.output.make_mut().usage = parsed_usage;
    }

    let Some(choice) = chunk
        .get("choices")
        .and_then(|choices| choices.as_array())
        .and_then(|choices| choices.first())
    else {
        return;
    };

    // Fallback: some providers (e.g., Moonshot) return usage in choice.usage.
    if !chunk.get("usage").is_some_and(serde_json::Value::is_object) {
        if let Some(parsed_usage) = choice
            .get("usage")
            .and_then(|usage| parse_chunk_usage(usage, model))
        {
            state.output.make_mut().usage = parsed_usage;
        }
    }

    if let Some(finish_reason) = choice.get("finish_reason").and_then(|value| value.as_str()) {
        state.observed_finish_reason = true;
        let (stop_reason, error_message) = map_stop_reason(finish_reason);
        state.output.make_mut().stop_reason = stop_reason;
        if error_message.is_some() {
            state.output.make_mut().error_message = error_message;
        }
    }

    let Some(delta) = choice.get("delta").and_then(|value| value.as_object()) else {
        return;
    };

    // Text content.
    if let Some(content) = delta.get("content").and_then(|value| value.as_str()) {
        if !content.is_empty() {
            if !state.account_bytes(content.len()) {
                return;
            }
            let index = state.ensure_text_block(writer);
            if state.budget_exceeded {
                return;
            }
            if let Some(AssistantContent::Text(text)) =
                state.output.make_mut().content.get_mut(index)
            {
                text.text.push_str(content);
            }
            writer.push(AssistantMessageEvent::TextDelta {
                content_index: index as u64,
                delta: content.to_string(),
                partial: state.output.clone(),
            });
        }
    }

    // Some endpoints return reasoning in reasoning_content (llama.cpp),
    // or reasoning (other openai compatible endpoints). Use the first
    // non-empty reasoning field to avoid duplication.
    let mut found_reasoning_field: Option<(&str, &str)> = None;
    for field in REASONING_FIELDS {
        if let Some(value) = delta.get(field).and_then(|value| value.as_str()) {
            if !value.is_empty() {
                found_reasoning_field = Some((field, value));
                break;
            }
        }
    }
    if let Some((field, reasoning_delta)) = found_reasoning_field {
        if !state.account_bytes(reasoning_delta.len()) {
            return;
        }
        let index = state.ensure_thinking_block(field, writer);
        if state.budget_exceeded {
            return;
        }
        if let Some(AssistantContent::Thinking(thinking)) =
            state.output.make_mut().content.get_mut(index)
        {
            thinking.thinking.push_str(reasoning_delta);
        }
        writer.push(AssistantMessageEvent::ThinkingDelta {
            content_index: index as u64,
            delta: reasoning_delta.to_string(),
            partial: state.output.clone(),
        });
    }

    // Tool calls.
    if let Some(tool_calls) = delta.get("tool_calls").and_then(|value| value.as_array()) {
        for tool_call in tool_calls {
            let stream_index = tool_call.get("index").and_then(serde_json::Value::as_u64);
            let id = tool_call.get("id").and_then(|value| value.as_str());
            let index = state.ensure_tool_call_block(stream_index, id, writer);
            if state.budget_exceeded {
                return;
            }
            if let Some(AssistantContent::ToolCall(block)) =
                state.output.make_mut().content.get_mut(index)
            {
                if block.id.is_empty() {
                    if let Some(id) = id {
                        block.id = id.to_string();
                        state.tool_call_blocks_by_id.insert(id.to_string(), index);
                    }
                }
                if block.name.is_empty() {
                    if let Some(name) = tool_call
                        .get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(|value| value.as_str())
                    {
                        block.name = name.to_string();
                    }
                }
            }
            let mut delta_text = String::new();
            if let Some(arguments) = tool_call
                .get("function")
                .and_then(|function| function.get("arguments"))
                .and_then(|value| value.as_str())
            {
                if !state.account_bytes(arguments.len()) {
                    return;
                }
                delta_text = arguments.to_string();
                let parsed = state
                    .tool_call_partial_args
                    .entry(index)
                    .or_default()
                    .append(arguments);
                if let Some(parsed) = parsed {
                    if let Some(AssistantContent::ToolCall(block)) =
                        state.output.make_mut().content.get_mut(index)
                    {
                        block.arguments = parsed.as_object().cloned().unwrap_or_default();
                    }
                }
            }
            writer.push(AssistantMessageEvent::ToolcallDelta {
                content_index: index as u64,
                delta: delta_text,
                partial: state.output.clone(),
            });
        }
    }

    // Structured reasoning details (e.g., encrypted reasoning + tool binding).
    if let Some(reasoning_details) = delta
        .get("reasoning_details")
        .and_then(|value| value.as_array())
    {
        for detail in reasoning_details {
            let Some(detail_object) = detail.as_object() else {
                continue;
            };
            if !state.account_bytes(detail.to_string().len()) {
                return;
            }
            let explicit_index = detail.get("index").and_then(serde_json::Value::as_u64);
            let index = explicit_index.unwrap_or(state.next_reasoning_details_index);
            state.next_reasoning_details_index = state
                .next_reasoning_details_index
                .max(index.saturating_add(1));
            if let Some((_, merged)) = state
                .reasoning_details_by_index
                .iter_mut()
                .find(|(existing, _)| *existing == index)
            {
                for (key, value) in detail_object {
                    if let (
                        Some(Value::String(previous)),
                        Value::String(fragment),
                        "text" | "summary",
                    ) = (merged.get_mut(key), value, key.as_str())
                    {
                        previous.push_str(fragment);
                    } else {
                        merged.insert(key.clone(), value.clone());
                    }
                }
            } else {
                if state.reasoning_details_by_index.len() >= MAX_REASONING_DETAIL_ENTRIES {
                    state.budget_exceeded = true;
                    return;
                }
                state
                    .reasoning_details_by_index
                    .push((index, detail_object.clone()));
            }

            if detail.get("type").and_then(|value| value.as_str()) == Some("reasoning.encrypted") {
                if let (Some(id), Some(data)) = (
                    detail.get("id").and_then(|value| value.as_str()),
                    detail.get("data").filter(|value| !value.is_null()),
                ) {
                    let _ = data;
                    for block in &mut state.output.make_mut().content {
                        if let AssistantContent::ToolCall(tool_call) = block {
                            if tool_call.id == id {
                                tool_call.thought_signature = Some(detail.to_string());
                            }
                        }
                    }
                }
            }
        }
        // The signature is encoded once at stream end (and on the error path)
        // by `encode_reasoning_details_signature`, not per delta (TS PR #2783).
        if !state.reasoning_details_by_index.is_empty() && state.reasoning_details_block.is_none() {
            if state.output.content.len() >= MAX_CONTENT_BLOCKS {
                state.budget_exceeded = true;
                return;
            }
            state
                .output
                .make_mut()
                .content
                .push(AssistantContent::Thinking(ThinkingContent {
                    thinking: String::new(),
                    thinking_signature: None,
                    redacted: Some(true),
                    rest: Map::default(),
                }));
            let index = state.output.content.len() - 1;
            state.reasoning_details_block = Some(index);
            writer.push(AssistantMessageEvent::ThinkingStart {
                content_index: index as u64,
                partial: state.output.clone(),
            });
        }
    }
}

/// Port of the TS `encodeReasoningDetailsSignature`: encode the merged
/// reasoning-details signature once at stream end and on the error path,
/// instead of on every `reasoning_details` delta.
fn encode_reasoning_details_signature(state: &mut StreamingState) {
    let Some(block_index) = state.reasoning_details_block else {
        return;
    };
    state
        .reasoning_details_by_index
        .sort_by_key(|(index, _)| *index);
    let details: Vec<Value> = std::mem::take(&mut state.reasoning_details_by_index)
        .into_iter()
        .map(|(_, detail)| Value::Object(detail))
        .collect();
    if let Some(AssistantContent::Thinking(thinking)) =
        state.output.make_mut().content.get_mut(block_index)
    {
        thinking.thinking_signature = Some(encode_reasoning_details(&details));
    }
}

/// Port of the TS catch settle: finalize tool-call blocks whose parsed
/// preview may lag the accumulated text under the growth throttle.
///
/// The final parse is a bounded local repair ([`repair_tool_call_arguments`]):
/// it runs the repair pass at most once and is explicit about an unrecoverable
/// payload. A malformed tool call that cannot be recovered is logged once here
/// (never silent) while the block settles with empty arguments, exactly as the
/// streaming preview would have shown.
fn settle_partial_tool_calls(state: &mut StreamingState) {
    for (index, accumulator) in &mut state.tool_call_partial_args {
        let Some(AssistantContent::ToolCall(block)) =
            state.output.make_mut().content.get_mut(*index)
        else {
            continue;
        };
        match repair_tool_call_arguments(accumulator.text()) {
            ToolArgsRepair::Ok(value) => {
                block.arguments = value.as_object().cloned().unwrap_or_default();
            }
            ToolArgsRepair::Failed { error } => {
                block.arguments = Map::new();
                tracing::warn!(
                    event = "tool_call_arguments_unrecoverable",
                    tool = %block.name,
                    error = %error,
                    "tool-call arguments could not be parsed after one repair attempt"
                );
            }
        }
    }
}

/// TS-catch settle shared by every stream-error exit: encode the
/// reasoning-details signature, settle the partial tool calls, and copy the
/// accumulator into `output` so the error event carries the partial message.
fn settle_state_on_error(state: &mut StreamingState, output: &mut AssistantMessage) {
    encode_reasoning_details_signature(state);
    settle_partial_tool_calls(state);
    *output = state.output.clone().into();
}

fn error_to_message(error: &ProviderError) -> String {
    match error {
        ProviderError::StreamFailure(failure) => failure.message.clone(),
        other => other.to_string(),
    }
}

/// Port of `streamOpenAICompletions`.
pub(crate) fn stream_openai_completions(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
) -> AssistantMessageEventStream {
    let options = options.cloned();
    let model = model.clone();
    let context = context.clone();
    let (writer, reader) = create_assistant_message_event_stream();
    // Cancellation follows the consumer: dropping the returned stream (or
    // cancelling the caller's signal) cancels this linked token, which
    // the request races -- the detached producer must not run to
    // completion for a reader that has gone away.
    let cancel = linked_cancellation(
        Some(writer.cancellation_token()),
        options.as_ref().and_then(|options| options.base.signal.clone()),
    );

    tokio::spawn(async move {
        let mut output = AssistantMessage {
            content: Vec::new(),
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: crate::utils_inner::diagnostics::now_ms(),
            rest: Map::default(),
        };

        // A panic anywhere in the producer (a hook, a hostile index, ...)
        // must still terminate the stream: without catch_unwind the task
        // dies before `writer.end`, and the reader pends forever.
        let result = std::panic::AssertUnwindSafe(run_stream(
            &model,
            &context,
            options.as_ref(),
            &mut output,
            &writer,
            &cancel,
        ))
        .catch_unwind()
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => {
                output.stop_reason = StopReason::Error;
                output.error_message =
                    Some("Provider stream panicked and was terminated".to_string());
                let message = output.clone();
                writer.push(AssistantMessageEvent::Error {
                    reason: error_reason(StopReason::Error),
                    error: message.clone(),
                });
                writer.end(Some(message));
                cancel.cancel();
                return;
            }
        };
        match result {
            Ok(()) => {
                if let Some(reason) = done_reason(output.stop_reason) {
                    writer.push(AssistantMessageEvent::Done {
                        reason,
                        message: output,
                    });
                    writer.end(None);
                } else {
                    // `run_stream` already rejects error/aborted stop
                    // reasons, but one reaching here must still
                    // terminate through the error event, never panic.
                    writer.push(AssistantMessageEvent::Error {
                        reason: error_reason(output.stop_reason),
                        error: output.clone(),
                    });
                    writer.end(Some(output));
                }
            }
            Err(error) => {
                output.stop_reason = if error == ProviderError::Aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                output.error_message = Some(error_to_message(&error));
                record_stream_failure(
                    (&model.provider, &model.id, &model.api),
                    &mut output,
                    &error,
                );
                writer.push(AssistantMessageEvent::Error {
                    reason: error_reason(output.stop_reason),
                    error: output.clone(),
                });
                writer.end(Some(output));
            }
        }
        // Release the linked-cancellation forwarders now that the
        // producer is finished, whichever token fired (or neither).
        cancel.cancel();
    });

    reader
}

/// Per-chunk idle bound for the streaming body when the caller did not set
/// `timeout_ms`: the `OpenAI` SDK family's default request timeout (10
/// minutes). It bounds a stall between chunks, not the whole generation --
/// a stream that keeps producing chunks is unaffected however long it runs,
/// while a body that goes silent (dead peer, wedged gateway) fails instead
/// of parking the turn forever.
const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 600_000;

/// The idle budget for one body read: the caller's `timeout_ms` when set,
/// otherwise the documented default above.
fn stream_idle_timeout(timeout_ms: Option<u64>) -> Duration {
    Duration::from_millis(timeout_ms.unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS))
}

/// The retryable connection-timeout failure an expired idle budget produces
/// (it surfaces as the SDK family's "Request timed out." text).
fn stream_idle_timeout_error(idle: Duration) -> ProviderError {
    ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::Timeout,
        cause: format!(
            "stream body idle exceeded the {}ms timeout",
            idle.as_millis()
        ),
    })
}

/// Read the next streaming chunk, failing with a connection timeout if the
/// body produces nothing within `idle`.
async fn next_text_within_idle(
    response: &mut HttpResponse,
    idle: Duration,
) -> Result<Option<String>, ProviderError> {
    match tokio::time::timeout(idle, response.next_text()).await {
        Ok(result) => result,
        Err(_) => Err(stream_idle_timeout_error(idle)),
    }
}

// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
async fn run_stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
    output: &mut AssistantMessage,
    writer: &AssistantMessageEventWriter,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), ProviderError> {
    let base_options = options.map_or_default(|options| options.base.clone());
    // No direct env fallback here either (see stream_simple above).
    let api_key = base_options
        .api_key
        .clone()
        .filter(|key| !key.is_empty())
        .unwrap_or_default();
    let compat = get_compat(model);
    let cache_retention = resolve_cache_retention(base_options.cache_retention);
    let cache_session_id = if cache_retention == CacheRetention::None {
        None
    } else {
        base_options.session_id.clone()
    };

    let mut params = build_params(model, context, options, &compat, cache_retention);
    if let Some(on_payload) = &base_options.on_payload {
        if let Some(next) = on_payload(params.clone(), model) {
            params = next;
        }
    }

    let url = format!("{}/chat/completions", model.base_url.trim_end_matches('/'));
    let headers = build_headers(
        model,
        &api_key,
        base_options.headers.as_ref(),
        cache_session_id.as_deref(),
        &compat,
    )?;

    let idle_timeout = stream_idle_timeout(base_options.timeout_ms);
    let mut response: HttpResponse = send(RequestOptions {
        method: reqwest::Method::POST,
        url,
        headers,
        body: Some(params.to_string()),
        // The linked token (caller signal OR reader dropped): the send and
        // every body read race it through HttpResponse.
        signal: Some(cancel.clone()),
        timeout_ms: base_options.timeout_ms,
    })
    .await?;

    if let Some(on_response) = &base_options.on_response {
        on_response(
            crate::types::ProviderResponse {
                status: response.status,
                // Collected into the ordered map: the hook payload can
                // serialize, and the HTTP header arrival order is not a
                // stable serialization order.
                headers: response.headers.clone().into_iter().collect(),
            },
            model,
        );
    }

    // The TS provider goes through the `openai` SDK, which throws on every
    // non-OK status (2xx only) and whose `APIError` message the provider
    // surfaces verbatim as the assistant message's error message.
    if !(200..300).contains(&response.status) {
        const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
        // A retryable class is the only retry signal this layer sees; the
        // ladder itself is host-owned. The body is never logged.
        if response.status == 429 || response.status >= 500 {
            tracing::warn!(
                event = "request_retry",
                provider = %model.provider,
                model = %model.id,
                attempt = 1,
                status = response.status,
                reason = "retryable_status",
            );
        }
        // Cap the error-body read: a misbehaving endpoint must not be able
        // to stream an unbounded body into memory before we surface the
        // status. Bound the read by the same idle budget: on expiry the
        // connection timeout surfaces instead of the HTTP error below.
        // Aborts propagate; other read failures keep whatever was collected
        // and are logged (the body itself is never logged).
        let mut body = String::new();
        let mut truncated = false;
        let read = tokio::time::timeout(idle_timeout, async {
            loop {
                match response.next_text().await {
                    Ok(Some(chunk)) => {
                        if body.len() + chunk.len() <= MAX_ERROR_BODY_BYTES {
                            body.push_str(&chunk);
                        } else {
                            let mut end = MAX_ERROR_BODY_BYTES - body.len();
                            while end > 0 && !chunk.is_char_boundary(end) {
                                end -= 1;
                            }
                            body.push_str(&chunk[..end]);
                            truncated = true;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(ProviderError::Aborted) => return Err(ProviderError::Aborted),
                    Err(error) => {
                        tracing::warn!(
                            event = "http_error_body_read_failed",
                            provider = %model.provider,
                            model = %model.id,
                            status = response.status,
                            error = %error,
                        );
                        break;
                    }
                }
            }
            Ok::<(), ProviderError>(())
        })
        .await;
        match read {
            Err(_) => return Err(stream_idle_timeout_error(idle_timeout)),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(())) => {}
        }
        if truncated {
            body.push_str("\u{2026}[truncated]");
        }
        return Err(openai_http_error(
            response.status,
            &body,
            response.headers.clone(),
        ));
    }

    writer.push(AssistantMessageEvent::Start {
        partial: PartialAssistantMessage::new(output.clone()),
    });

    let mut state = StreamingState::new(output.clone());
    state.received_byte_budget = received_byte_budget(model, base_options.max_tokens);
    let mut decoder = SseDecoder::new();
    let mut saw_done = false;
    let mut sse_parse_failures: u64 = 0;
    loop {
        let chunk = match next_text_within_idle(&mut response, idle_timeout).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                // TS catch: encode the reasoning-details signature, then
                // settle the partial tool calls before the error event
                // carries the message (TS PR #2783). An idle-timeout expiry
                // reaches this same path as a retryable connection timeout.
                settle_state_on_error(&mut state, output);
                return Err(error);
            }
        };
        let events = decoder.push_text(&chunk);
        for event in &events {
            if let Err(error) = apply_sse_event(
                event,
                model,
                &mut state,
                writer,
                &mut saw_done,
                &mut sse_parse_failures,
            ) {
                settle_state_on_error(&mut state, output);
                return Err(error);
            }
        }
    }
    for event in decoder.finish() {
        if let Err(error) = apply_sse_event(
            &event,
            model,
            &mut state,
            writer,
            &mut saw_done,
            &mut sse_parse_failures,
        ) {
            settle_state_on_error(&mut state, output);
            return Err(error);
        }
    }
    // A stream is trustworthy only when the provider signalled completion: a
    // `finish_reason` on some chunk or the `[DONE]` sentinel. Either signal
    // alone satisfies endpoints that omit the other (the compat path);
    // ending with neither means the connection was truncated or the body was
    // not SSE at all (e.g. an HTML error page served with 200), and dropped
    // malformed payloads mean chunks were lost along the way. Both must fail
    // the stream instead of becoming `Done(Stop)`; no known endpoint
    // legitimately closes with neither signal, so there is no blanket
    // exemption beyond the either-signal rule above. An abort wins over this
    // verdict, matching the transport-error path.
    if sse_parse_failures > 0 || (!state.observed_finish_reason && !saw_done) {
        if cancel.is_cancelled() {
            settle_state_on_error(&mut state, output);
            return Err(ProviderError::Aborted);
        }
        tracing::warn!(
            event = "openai_sse_stream_rejected_at_eof",
            provider = %model.provider,
            model = %model.id,
            parse_failures = sse_parse_failures,
            observed_finish_reason = state.observed_finish_reason,
            saw_done,
            "openai-completions stream ended without a trustworthy terminal signal; failing instead of Done"
        );
        settle_state_on_error(&mut state, output);
        return Err(ProviderError::Message(if sse_parse_failures > 0 {
            format!(
                "Malformed provider stream: {sse_parse_failures} malformed SSE payload(s) dropped"
            )
        } else {
            "Malformed provider stream: ended without finish_reason or [DONE]".to_string()
        }));
    }
    // The multiplier table is OpenAI's own; gateways price tiers per endpoint.
    if model.provider == "openai" {
        apply_service_tier_pricing(
            &mut state.output.make_mut().usage,
            state.response_service_tier.as_deref(),
            &model.id,
        );
    }

    encode_reasoning_details_signature(&mut state);
    finish_blocks(&mut state, writer);
    *output = state.output.into();

    if cancel.is_cancelled() {
        return Err(ProviderError::Aborted);
    }
    if output.stop_reason == StopReason::Aborted {
        return Err(ProviderError::Aborted);
    }
    if output.stop_reason == StopReason::Error {
        return Err(ProviderError::Message(
            output
                .error_message
                .clone()
                .unwrap_or_else(|| "Provider returned an error stop reason".to_string()),
        ));
    }

    Ok(())
}

/// Parse the JSON payload of an SSE event; `None` for `[DONE]` and comments.
#[cfg(test)]
#[path = "stream_bench.rs"]
mod stream_bench;

/// Strictly classified payload of one SSE event.
///
/// Payloads are complete JSON documents by SSE construction, so there is no
/// partial-JSON salvage (and no silent `{}`) here: a payload that does not
/// parse strictly (after the one bounded `repair_json` pass) is
/// [`SsePayload::Malformed`], a truthy top-level `error` is
/// [`SsePayload::ProviderError`], and only `[DONE]`, blank keep-alives, and
/// JSON-object chunks pass through otherwise.
enum SsePayload {
    /// The `[DONE]` sentinel was observed.
    Done,
    /// Blank `data:` payload (keep-alive): nothing to parse, not a failure.
    Empty,
    /// A parsed JSON-object chunk, ready for `handle_chunk`.
    Chunk(Value),
    /// Unparseable or non-object payload; the caller logs and counts it.
    Malformed(String),
    /// Provider-sent error (error-shaped chunk or named `error` event);
    /// the caller surfaces it as a stream error immediately.
    ProviderError(String),
}

fn parse_sse_event_data(event: &ServerSentEvent) -> SsePayload {
    let data = event.data.trim();
    if data == "[DONE]" {
        return SsePayload::Done;
    }
    if data.is_empty() {
        return SsePayload::Empty;
    }
    if event.event.as_deref() == Some("error") {
        // A named error event is terminal whatever the payload shape: take
        // the provider message out of an error object when there is one,
        // otherwise surface the bounded raw text.
        return SsePayload::ProviderError(match parse_json_with_repair(data) {
            Ok(value) => chunk_error_message(&value).unwrap_or_else(|| truncate_raw_payload(data)),
            Err(_) => truncate_raw_payload(data),
        });
    }
    match parse_json_with_repair(data) {
        Ok(value) => {
            if let Some(message) = chunk_error_message(&value) {
                SsePayload::ProviderError(message)
            } else if value.is_object() {
                SsePayload::Chunk(value)
            } else {
                SsePayload::Malformed(format!("expected a JSON object payload, got {value}"))
            }
        }
        Err(error) => SsePayload::Malformed(error.to_string()),
    }
}

/// The provider error message of an error-shaped chunk, if the chunk carries
/// a truthy top-level `error`.
///
/// Mirrors the HTTP error surface in `errors`: a non-empty string `error` is
/// the message, an object `error` contributes its non-empty `message`, and
/// anything else truthy stringifies. Falsy values (`null`, `false`, `0`,
/// `""`) are not errors — several endpoints stamp `"error": null` on every
/// healthy chunk.
fn chunk_error_message(chunk: &Value) -> Option<String> {
    let error = chunk.get("error")?;
    match error {
        Value::Null | Value::Bool(false) => None,
        Value::String(message) if message.is_empty() => None,
        Value::String(message) => Some(message.clone()),
        Value::Number(number) if number.as_f64() == Some(0.0) => None,
        Value::Object(_) => Some(
            error
                .get("message")
                .and_then(Value::as_str)
                .filter(|message| !message.is_empty())
                .map_or_else(|| error.to_string(), str::to_string),
        ),
        other => Some(other.to_string()),
    }
}

/// Apply one SSE event to the stream state.
///
/// Returns `Err` only for a provider-sent error or a derived byte/block
/// budget breach in `handle_chunk`, which the caller settles and returns
/// immediately. Malformed payloads are logged (bounded: error text
/// and length, never the payload) and counted in `parse_failures` so the
/// stream fails at end of input instead of silently losing the chunk; the
/// count is also what the end-of-stream verdict reports.
fn apply_sse_event(
    event: &ServerSentEvent,
    model: &Model,
    state: &mut StreamingState,
    writer: &AssistantMessageEventWriter,
    saw_done: &mut bool,
    parse_failures: &mut u64,
) -> Result<(), ProviderError> {
    match parse_sse_event_data(event) {
        SsePayload::Done => {
            *saw_done = true;
            Ok(())
        }
        SsePayload::Empty => Ok(()),
        SsePayload::Chunk(chunk) => {
            handle_chunk(&chunk, model, state, writer);
            if state.budget_exceeded {
                return Err(ProviderError::Message(
                    "Provider stream exceeded its response budget (derived byte/block cap)"
                        .to_string(),
                ));
            }
            Ok(())
        }
        SsePayload::Malformed(error) => {
            *parse_failures = parse_failures.saturating_add(1);
            tracing::warn!(
                event = "openai_sse_payload_parse_failed",
                provider = %model.provider,
                model = %model.id,
                parse_failures = *parse_failures,
                data_len = event.data.len(),
                error = %error,
                "malformed SSE payload dropped; stream will fail at end of input"
            );
            Ok(())
        }
        SsePayload::ProviderError(message) => Err(ProviderError::Message(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // The thinking-channel pins (the two provider envelopes) live in
    // their own child module with this file's test harness.
    #[path = "stream_pins.rs"]
    mod stream_pins;

    /// Serve one SSE response body for the provider's POST and return the
    /// bound address.
    async fn serve_sse(body: String) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 8192];
            let _ = socket.read(&mut request).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        addr
    }

    /// Run the provider stream against the SSE body and return the final
    /// assistant message.
    async fn stream_final_message(mut model: Value, body: String) -> AssistantMessage {
        let addr = serve_sse(body).await;
        model["baseUrl"] = json!(format!("http://{addr}"));
        let model: Model = serde_json::from_value(model).unwrap();
        let options = OpenAICompletionsOptions::from_base(crate::types::StreamOptions {
            api_key: Some("test".into()),
            ..Default::default()
        });
        let mut reader = stream_openai_completions(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![],
                tools: None,
            },
            Some(&options),
        );
        loop {
            let event = reader.next_event().await.unwrap();
            if let AssistantMessageEvent::Done { message, .. } = event {
                return message;
            }
            if let AssistantMessageEvent::Error { error, .. } = event {
                panic!("stream failed: {:?}", error.error_message);
            }
        }
    }

    fn completions_model(id: &str, provider: &str, input: f64, output: f64) -> Value {
        json!({
            "id": id,
            "name": id,
            "api": "openai-completions",
            "provider": provider,
            "reasoning": false,
            "input": ["text"],
            "cost": { "input": input, "output": output, "cacheRead": 0.0, "cacheWrite": 0.0 },
            "contextWindow": 128_000,
            "maxTokens": 8192,
        })
    }

    // Captured chat-completions chunk shapes: OpenAI echoes `service_tier` on
    // the chunks that served the request; the final usage-only chunk carries
    // the token accounting.
    const TIERED_CONTENT_CHUNK: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"service_tier\":\"priority\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":null}]}\n\n";
    const USAGE_CHUNK: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-5.5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1000000,\"completion_tokens\":1000000,\"total_tokens\":2000000,\"prompt_tokens_details\":{\"cached_tokens\":0}}}\n\n";
    const DONE: &str = "data: [DONE]\n\n";

    fn tier_on_usage_sse(tier: &str) -> String {
        let content = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n\n";
        let usage = format!("data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"service_tier\":\"{tier}\",\"choices\":[],\"usage\":{{\"prompt_tokens\":1000000,\"completion_tokens\":1000000,\"total_tokens\":2000000,\"prompt_tokens_details\":{{\"cached_tokens\":0}}}}}}\n\n");
        format!("{content}{usage}{DONE}")
    }

    #[tokio::test]
    async fn openai_priority_tier_captured_from_earlier_chunk() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message =
            stream_final_message(model, format!("{TIERED_CONTENT_CHUNK}{USAGE_CHUNK}{DONE}")).await;
        assert_eq!(message.usage.input, 1_000_000);
        assert_eq!(message.usage.output, 1_000_000);
        assert!((message.usage.cost.input.as_f64() - 3.125).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 25.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 28.125).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openai_priority_tier_doubles_other_models() {
        let model = completions_model("gpt-5.6", "openai", 1.25, 10.0);
        let message = stream_final_message(model, tier_on_usage_sse("priority")).await;
        assert!((message.usage.cost.input.as_f64() - 2.5).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 20.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 22.5).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openai_flex_tier_halves_cost() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message = stream_final_message(model, tier_on_usage_sse("flex")).await;
        assert!((message.usage.cost.input.as_f64() - 0.625).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 5.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 5.625).abs() < 1e-9);
    }

    #[tokio::test]
    async fn openai_default_tier_keeps_catalog_cost() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message = stream_final_message(model, tier_on_usage_sse("default")).await;
        assert!((message.usage.cost.input.as_f64() - 1.25).abs() < 1e-9);
        assert!((message.usage.cost.output.as_f64() - 10.0).abs() < 1e-9);
        assert!((message.usage.cost.total.as_f64() - 11.25).abs() < 1e-9);
    }

    /// Run the provider stream and return the terminal message, whether the
    /// stream ended with `Done` or with `Error`.
    async fn stream_terminal_message(mut model: Value, body: String) -> AssistantMessage {
        let addr = serve_sse(body).await;
        model["baseUrl"] = json!(format!("http://{addr}"));
        let model: Model = serde_json::from_value(model).unwrap();
        let options = OpenAICompletionsOptions::from_base(crate::types::StreamOptions {
            api_key: Some("test".into()),
            ..Default::default()
        });
        let mut reader = stream_openai_completions(
            &model,
            &Context {
                system_prompt: None,
                messages: vec![],
                tools: None,
            },
            Some(&options),
        );
        loop {
            match reader.next_event().await.unwrap() {
                AssistantMessageEvent::Done { message, .. } => return message,
                AssistantMessageEvent::Error { error, .. } => return error,
                _ => {}
            }
        }
    }

    fn only_text(message: &AssistantMessage) -> String {
        match &message.content[..] {
            [AssistantContent::Text(text)] => text.text.clone(),
            other => panic!("expected one text block: {other:?}"),
        }
    }

    const CONTENT_CHUNK: &str = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";

    // R10 terminal-signal rule: EOF after content with neither a
    // `finish_reason` nor `[DONE]` is a truncated stream, not `Done(Stop)`;
    // the partial content rides the error message.
    #[tokio::test]
    async fn eof_without_finish_or_done_is_error_not_done_stop() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let message = stream_terminal_message(model, CONTENT_CHUNK.to_string()).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        let error_message = message.error_message.as_deref().unwrap_or_default();
        assert!(
            error_message.contains("ended without finish_reason or [DONE]"),
            "{error_message}"
        );
        assert_eq!(only_text(&message), "partial");
    }

    // A non-SSE body (an HTML error page served with 200) yields no chunks at
    // all; it must fail the same way instead of becoming an empty success.
    #[tokio::test]
    async fn html_body_without_sse_events_is_error_not_done_stop() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let body = "<html><head><title>Bad Gateway</title></head><body>oops</body></html>\n\n";
        let message = stream_terminal_message(model, body.to_string()).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        let error_message = message.error_message.as_deref().unwrap_or_default();
        assert!(
            error_message.contains("ended without finish_reason or [DONE]"),
            "{error_message}"
        );
        assert!(message.content.is_empty(), "{:?}", message.content);
    }

    // An error-shaped chunk mid-stream surfaces the provider's message as a
    // stream error right away, preserving the content streamed before it.
    #[tokio::test]
    async fn error_shaped_chunk_surfaces_provider_message() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let body = format!(
            "{CONTENT_CHUNK}data: {{\"error\":{{\"message\":\"upstream exploded\",\"type\":\"server_error\"}}}}\n\n"
        );
        let message = stream_terminal_message(model, body).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(message.error_message.as_deref(), Some("upstream exploded"));
        assert_eq!(only_text(&message), "partial");
    }

    // A malformed payload must not be silently dropped as `{}`: even when a
    // valid `[DONE]` follows, the lost chunk fails the stream (the parse
    // failure is logged and counted on the way).
    #[tokio::test]
    async fn malformed_payload_fails_stream_even_when_done_follows() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let body = format!("{CONTENT_CHUNK}data: <not-json>\n\n{DONE}");
        let message = stream_terminal_message(model, body).await;
        assert_eq!(message.stop_reason, StopReason::Error);
        let error_message = message.error_message.as_deref().unwrap_or_default();
        assert!(
            error_message.contains("1 malformed SSE payload"),
            "{error_message}"
        );
        assert_eq!(only_text(&message), "partial");
    }

    // Compat path: a `finish_reason` alone (no `[DONE]`) succeeds, and a
    // healthy chunk stamping `"error": null` is not an error.
    #[tokio::test]
    async fn finish_reason_without_done_and_error_null_chunk_still_succeeds() {
        let model = completions_model("gpt-5.5", "openai", 1.25, 10.0);
        let body = "data: {\"error\":null,\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"}}]}\n\ndata: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        let message = stream_terminal_message(model, body.to_string()).await;
        assert_eq!(message.stop_reason, StopReason::Stop);
        assert_eq!(message.error_message, None);
        assert_eq!(only_text(&message), "Hi");
    }
}
