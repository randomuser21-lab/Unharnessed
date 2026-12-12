//! Faux token-paced streaming: chunk scheduling, delta emission, and the
//! abort paths shared by every served response.

use serde_json::Map;

use crate::event_stream::AssistantMessageEventWriter;
use crate::types::{
    done_reason, error_reason, AssistantContent, AssistantMessage, AssistantMessageEvent,
    ErrorStopReason, PartialAssistantMessage, StopReason, TextContent, ThinkingContent, ToolCall,
};
use crate::utils_inner::diagnostics::now_ms;

use super::content::{estimate_tokens, split_string_by_token_size};

pub(super) async fn schedule_chunk(
    chunk: &str,
    tokens_per_second: Option<f64>,
    signal: Option<&tokio_util::sync::CancellationToken>,
) {
    if let Some(rate) = tokens_per_second {
        if rate > 0.0 {
            // The streaming rate delay is f64 math (tokens / rate -> ms); Duration's unit is u64 ms.
            #[allow(clippy::cast_precision_loss)]
            let delay_ms = (estimate_tokens(chunk) as f64 / rate) * 1000.0;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let sleep = tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64));
            // Race the pacing hold against cancellation so an abort lands
            // promptly instead of after the full chunk delay; the caller's
            // is_cancelled check turns the wake into the abort event.
            if let Some(signal) = signal {
                tokio::select! {
                    () = sleep => {},
                    () = signal.cancelled() => {},
                }
            } else {
                sleep.await;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
pub(super) async fn stream_with_deltas(
    writer: &AssistantMessageEventWriter,
    message: &AssistantMessage,
    min_token_size: usize,
    max_token_size: usize,
    tokens_per_second: Option<f64>,
    signal: Option<&tokio_util::sync::CancellationToken>,
) {
    let mut partial = message.clone();
    partial.content = Vec::new();
    if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
        abort_or(writer, &partial);
        return;
    }

    writer.push(AssistantMessageEvent::Start {
        partial: PartialAssistantMessage::new(partial.clone()),
    });

    for index in 0..message.content.len() {
        if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            abort_or(writer, &partial);
            return;
        }

        let block = message.content[index].clone();

        match block {
            // Un-modeled block: kept verbatim in the streamed message (no
            // modeled streaming event exists for it), so foreign block shapes
            // still round-trip through the faux provider.
            AssistantContent::Raw(value) => {
                partial.content.push(AssistantContent::Raw(value.clone()));
            }
            AssistantContent::Thinking(thinking_block) => {
                partial
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                        rest: Map::default(),
                    }));
                writer.push(AssistantMessageEvent::ThinkingStart {
                    content_index: index as u64,
                    partial: PartialAssistantMessage::new(partial.clone()),
                });
                for chunk in split_string_by_token_size(
                    &thinking_block.thinking,
                    min_token_size,
                    max_token_size,
                ) {
                    schedule_chunk(&chunk, tokens_per_second, signal).await;
                    if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                        abort_or(writer, &partial);
                        return;
                    }
                    if let Some(AssistantContent::Thinking(content)) =
                        partial.content.get_mut(index)
                    {
                        content.thinking += &chunk;
                    }
                    writer.push(AssistantMessageEvent::ThinkingDelta {
                        content_index: index as u64,
                        delta: chunk,
                        partial: PartialAssistantMessage::new(partial.clone()),
                    });
                }
                writer.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: index as u64,
                    content: thinking_block.thinking,
                    partial: PartialAssistantMessage::new(partial.clone()),
                });
            }
            AssistantContent::Text(text_block) => {
                partial.content.push(AssistantContent::Text(TextContent {
                    text: String::new(),
                    text_signature: None,
                    rest: Map::default(),
                }));
                writer.push(AssistantMessageEvent::TextStart {
                    content_index: index as u64,
                    partial: PartialAssistantMessage::new(partial.clone()),
                });
                for chunk in
                    split_string_by_token_size(&text_block.text, min_token_size, max_token_size)
                {
                    schedule_chunk(&chunk, tokens_per_second, signal).await;
                    if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                        abort_or(writer, &partial);
                        return;
                    }
                    if let Some(AssistantContent::Text(content)) = partial.content.get_mut(index) {
                        content.text += &chunk;
                    }
                    writer.push(AssistantMessageEvent::TextDelta {
                        content_index: index as u64,
                        delta: chunk,
                        partial: PartialAssistantMessage::new(partial.clone()),
                    });
                }
                writer.push(AssistantMessageEvent::TextEnd {
                    content_index: index as u64,
                    content: text_block.text,
                    partial: PartialAssistantMessage::new(partial.clone()),
                });
            }
            AssistantContent::ToolCall(tool_call_block) => {
                partial.content.push(AssistantContent::ToolCall(ToolCall {
                    id: tool_call_block.id.clone(),
                    name: tool_call_block.name.clone(),
                    arguments: Map::default(),
                    thought_signature: None,
                    rest: Map::default(),
                }));
                writer.push(AssistantMessageEvent::ToolcallStart {
                    content_index: index as u64,
                    partial: PartialAssistantMessage::new(partial.clone()),
                });
                let arguments_text =
                    serde_json::Value::Object(tool_call_block.arguments.clone()).to_string();
                for chunk in
                    split_string_by_token_size(&arguments_text, min_token_size, max_token_size)
                {
                    schedule_chunk(&chunk, tokens_per_second, signal).await;
                    if signal.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                        abort_or(writer, &partial);
                        return;
                    }
                    writer.push(AssistantMessageEvent::ToolcallDelta {
                        content_index: index as u64,
                        delta: chunk,
                        partial: PartialAssistantMessage::new(partial.clone()),
                    });
                }
                if let Some(AssistantContent::ToolCall(content)) = partial.content.get_mut(index) {
                    content.arguments.clone_from(&tool_call_block.arguments);
                }
                writer.push(AssistantMessageEvent::ToolcallEnd {
                    content_index: index as u64,
                    tool_call: tool_call_block.clone(),
                    partial: PartialAssistantMessage::new(partial.clone()),
                });
            }
        }
    }

    match done_reason(message.stop_reason) {
        Some(reason) => writer.push(AssistantMessageEvent::Done {
            reason,
            message: message.clone(),
        }),
        None => writer.push(AssistantMessageEvent::Error {
            reason: error_reason(message.stop_reason),
            error: message.clone(),
        }),
    }
    writer.end(Some(message.clone()));
}

/// Push the aborted terminal event for `partial` and end the stream.
pub(super) fn abort_or(writer: &AssistantMessageEventWriter, partial: &AssistantMessage) {
    let aborted = create_aborted_message(partial);
    writer.push(AssistantMessageEvent::Error {
        reason: ErrorStopReason::Aborted,
        error: aborted.clone(),
    });
    writer.end(Some(aborted));
}

pub(super) fn create_aborted_message(partial: &AssistantMessage) -> AssistantMessage {
    let mut aborted = partial.clone();
    aborted.stop_reason = StopReason::Aborted;
    aborted.error_message = Some("Request was aborted".to_string());
    aborted.timestamp = now_ms();
    aborted
}
