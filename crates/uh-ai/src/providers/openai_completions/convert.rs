//! `OpenAI` Completions conversion: reasoning-details signatures, messages, and tools.
//! Section of the port of `packages/ai/src/providers/openai-completions.ts`.

use serde_json::{json, Map, Value};

use crate::models::calculate_cost;
use crate::providers::openai_completions::{decode_reasoning_details, ResolvedCompat};
use crate::providers::transform_messages::transform_messages_with_normalizer;
use crate::types::{
    AssistantContent, Context, MessageExt, Model, ModelInput, StopReason, TextContent,
    ThinkingContent, Tool, ToolCall, Usage, UsageCost, UserMessageContent, UserOrToolContent,
};

/// Convert a conversation into Chat Completions `messages` params.
/// Port of `convertMessages` including tool-result bridging and image replay.
// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
pub(crate) fn convert_messages(
    model: &Model,
    context: &Context,
    compat: &ResolvedCompat,
) -> Vec<Value> {
    use crate::types::Message;
    let mut params: Vec<Value> = Vec::new();

    let transformed =
        transform_messages_with_normalizer(&context.messages, model, &|id, model, _| {
            Some(normalize_tool_call_id(id, model))
        });

    if let Some(system_prompt) = &context.system_prompt {
        let use_developer_role = model.reasoning && compat.supports_developer_role;
        let role = if use_developer_role {
            "developer"
        } else {
            "system"
        };
        params.push(json!({
            "role": role,
            "content": String::from(system_prompt),
        }));
    }

    let mut last_role: Option<&'static str> = None;
    let mut index = 0usize;
    while index < transformed.len() {
        let msg: &Message = &transformed[index];
        // Some providers don't allow user messages directly after tool results.
        if compat.requires_assistant_after_tool_result
            && last_role == Some("toolResult")
            && matches!(msg, Message::User(_))
        {
            params.push(json!({
                "role": "assistant",
                "content": "I have processed the tool results.",
            }));
        }

        match msg {
            // Un-modeled row: the OpenAI wire has no shape for it - drop it
            // from the request (it survives in the session store) rather
            // than sending an API-invalid role.
            Message::Raw(_) => {}
            Message::User(user) => match &user.content {
                UserMessageContent::Text(text) => params.push(json!({
                    "role": "user",
                    "content": String::from(text),
                })),
                UserMessageContent::Blocks(blocks) => {
                    let content_blocks: Vec<Value> = blocks
                        .iter()
                        .map(|item| match crate::types::user_block_payload(item) {
                            crate::types::UserBlockPayload::Text(text) => json!({
                                "type": "text",
                                "text": String::from(text),
                            }),
                            crate::types::UserBlockPayload::Image { data, mime_type } => json!({
                                "type": "image_url",
                                "image_url": { "url": format!("data:{mime_type};base64,{data}") },
                            }),
                            crate::types::UserBlockPayload::Opaque(json) => json!({
                                "type": "text",
                                "text": String::from(&json),
                            }),
                        })
                        .collect();
                    if content_blocks.is_empty() {
                        index += 1;
                        continue;
                    }
                    params.push(json!({
                        "role": "user",
                        "content": content_blocks,
                    }));
                }
            },
            Message::Assistant(assistant) => {
                let mut assistant_msg = Map::new();
                assistant_msg.insert("role".into(), json!("assistant"));
                // Some providers don't accept null content; use empty string instead.
                assistant_msg.insert(
                    "content".into(),
                    if compat.requires_assistant_after_tool_result {
                        json!("")
                    } else {
                        Value::Null
                    },
                );

                let text_blocks: Vec<&TextContent> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Text(text) if !text.text.trim().is_empty() => Some(text),
                        _ => None,
                    })
                    .collect();
                let assistant_text = text_blocks
                    .iter()
                    .map(|block| String::from(&block.text))
                    .collect::<String>();

                let replay_reasoning_details: Vec<Value> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Thinking(thinking) => {
                            decode_reasoning_details(thinking.thinking_signature.as_deref())
                        }
                        _ => None,
                    })
                    .flatten()
                    .collect();
                if !replay_reasoning_details.is_empty() {
                    assistant_msg
                        .insert("reasoning_details".into(), json!(replay_reasoning_details));
                }

                let non_empty_thinking_blocks: Vec<&ThinkingContent> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::Thinking(thinking)
                            if decode_reasoning_details(thinking.thinking_signature.as_deref())
                                .is_none()
                                && !thinking.thinking.trim().is_empty() =>
                        {
                            Some(thinking)
                        }
                        _ => None,
                    })
                    .collect();

                if !non_empty_thinking_blocks.is_empty() {
                    if compat.requires_thinking_as_text {
                        let thinking_text = non_empty_thinking_blocks
                            .iter()
                            .map(|block| String::from(&block.thinking))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        assistant_msg.insert(
                            "content".into(),
                            json!([{
                                "type": "text",
                                "text": thinking_text,
                            }]),
                        );
                        for block in &text_blocks {
                            assistant_msg["content"]
                                .as_array_mut()
                                .expect("content is an array")
                                .push(json!({
                                    "type": "text",
                                    "text": String::from(&block.text),
                                }));
                        }
                    } else {
                        // Always send assistant text as a plain string.
                        if !assistant_text.is_empty() {
                            assistant_msg.insert("content".into(), json!(assistant_text));
                        }

                        let reasoning_text = non_empty_thinking_blocks
                            .iter()
                            .map(|block| String::from(&block.thinking))
                            .collect::<Vec<_>>()
                            .join("\n");
                        let reasoning_field =
                            if compat.requires_reasoning_content_on_assistant_messages {
                                Some("reasoning_content")
                            } else {
                                non_empty_thinking_blocks[0].thinking_signature.as_deref()
                            };
                        match reasoning_field {
                            Some(field) => {
                                assistant_msg.insert(field.to_string(), json!(reasoning_text));
                            }
                            None => {
                                assistant_msg.insert(
                                    "content".into(),
                                    if assistant_text.is_empty() {
                                        json!(reasoning_text)
                                    } else {
                                        json!(format!("{reasoning_text}\n\n{assistant_text}"))
                                    },
                                );
                            }
                        }
                    }
                } else if !assistant_text.is_empty() {
                    assistant_msg.insert("content".into(), json!(assistant_text));
                }

                let tool_calls: Vec<&ToolCall> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(tool_call) => Some(tool_call),
                        _ => None,
                    })
                    .collect();
                if !tool_calls.is_empty() {
                    assistant_msg.insert(
                        "tool_calls".into(),
                        json!(tool_calls
                            .iter()
                            .map(|tool_call| json!({
                                "id": tool_call.id,
                                "type": "function",
                                "function": {
                                    "name": tool_call.name,
                                    "arguments": serde_json::Value::Object(tool_call.arguments.clone()).to_string(),
                                },
                            }))
                            .collect::<Vec<_>>()),
                    );
                    let reasoning_details: Vec<Value> = tool_calls
                        .iter()
                        .filter_map(|tool_call| {
                            tool_call
                                .thought_signature
                                .as_ref()
                                .and_then(|signature| serde_json::from_str(signature).ok())
                        })
                        .collect();
                    if !reasoning_details.is_empty() && replay_reasoning_details.is_empty() {
                        assistant_msg.insert("reasoning_details".into(), json!(reasoning_details));
                    }
                }
                if compat.requires_reasoning_content_on_assistant_messages
                    && model.reasoning
                    && !assistant_msg.contains_key("reasoning_content")
                {
                    assistant_msg.insert("reasoning_content".into(), json!(""));
                }
                if !replay_reasoning_details.is_empty()
                    && assistant_msg.get("content") == Some(&Value::Null)
                    && !assistant_msg.contains_key("tool_calls")
                {
                    assistant_msg.insert("content".into(), json!(""));
                }
                // Skip assistant messages that have no content and no tool calls.
                let content_value = assistant_msg.get("content");
                let has_content = match content_value {
                    Some(Value::Null) | None => false,
                    Some(Value::String(text)) => !text.is_empty(),
                    Some(Value::Array(array)) => !array.is_empty(),
                    Some(_) => true,
                };
                if !has_content
                    && !assistant_msg.contains_key("tool_calls")
                    && replay_reasoning_details.is_empty()
                {
                    index += 1;
                    continue;
                }
                params.push(Value::Object(assistant_msg));
            }
            Message::ToolResult(_) => {
                let mut image_blocks: Vec<Value> = Vec::new();
                let mut j = index;
                while j < transformed.len() {
                    let Message::ToolResult(tool_msg) = &*transformed[j] else {
                        break;
                    };

                    let text_result = tool_msg
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            UserOrToolContent::Text(text) => Some(text.text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_images = tool_msg
                        .content
                        .iter()
                        .any(|block| matches!(block, UserOrToolContent::Image(_)));

                    let has_text = !text_result.is_empty();
                    let mut tool_result_msg = Map::new();
                    tool_result_msg.insert("role".into(), json!("tool"));
                    tool_result_msg.insert(
                        "content".into(),
                        json!(String::from(if has_text {
                            text_result.as_str()
                        } else if has_images {
                            "(see attached image)"
                        } else {
                            ""
                        })),
                    );
                    tool_result_msg.insert("tool_call_id".into(), json!(tool_msg.tool_call_id));
                    if compat.requires_tool_result_name && !tool_msg.tool_name.is_empty() {
                        tool_result_msg.insert("name".into(), json!(tool_msg.tool_name));
                    }
                    params.push(Value::Object(tool_result_msg));

                    if has_images
                        && model
                            .input
                            .iter()
                            .any(|mode| matches!(mode, ModelInput::Image))
                    {
                        for block in &tool_msg.content {
                            if let UserOrToolContent::Image(image) = block {
                                image_blocks.push(json!({
                                    "type": "image_url",
                                    "image_url": { "url": format!("data:{};base64,{}", image.mime_type, image.data) },
                                }));
                            }
                        }
                    }
                    j += 1;
                }

                index = j;
                if image_blocks.is_empty() {
                    last_role = Some("toolResult");
                } else {
                    if compat.requires_assistant_after_tool_result {
                        params.push(json!({
                            "role": "assistant",
                            "content": "I have processed the tool results.",
                        }));
                    }
                    let mut content_items = vec![json!({
                        "type": "text",
                        "text": "Attached image(s) from tool result:",
                    })];
                    content_items.extend(image_blocks);
                    params.push(json!({
                        "role": "user",
                        "content": content_items,
                    }));
                    last_role = Some("user");
                }
                continue;
            }
        }

        last_role = Some(msg.role());
        index += 1;
    }

    params
}

/// Normalize a tool call ID for providers that reject long/pipe-separated IDs.
pub(crate) fn normalize_tool_call_id(id: &str, model: &Model) -> String {
    if id.contains('|') {
        let call_id = id.split('|').next().unwrap_or("");
        call_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(40)
            .collect()
    } else if model.provider == "openai" {
        id.chars().take(40).collect()
    } else {
        id.to_string()
    }
}

pub(crate) fn convert_tools(tools: &[Tool], compat: &ResolvedCompat) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let mut function = Map::new();
            function.insert("name".into(), json!(tool.name));
            function.insert("description".into(), json!(tool.description));
            function.insert("parameters".into(), tool.parameters.clone());
            // Only include strict if provider supports it. Some reject unknown fields.
            if compat.supports_strict_mode {
                function.insert("strict".into(), json!(false));
            }
            json!({
                "type": "function",
                "function": Value::Object(function),
            })
        })
        .collect()
}

/// Checked `u64` conversion for one peer-controlled usage field.
///
/// Integral floats (e.g. `42.0` from providers that serialize counts as
/// JSON floats) are accepted; anything else present is warned about and
/// treated as zero rather than silently becoming zero.
fn usage_field_u64(value: &Value, field: &str) -> u64 {
    if let Some(value) = value.as_u64() {
        return value;
    }
    if let Some(value) = value.as_f64() {
        if value == 0.0 {
            return 0;
        }
        // Checked conversion: formatting an integral float with `.0`
        // precision and parsing rejects values outside the `u64` range
        // instead of saturating/truncating through a cast.
        if value > 0.0 && value.fract() == 0.0 && value.is_finite() {
            if let Ok(parsed) = format!("{value:.0}").parse::<u64>() {
                return parsed;
            }
        }
    }
    tracing::warn!(field = %field, "ignoring unparseable usage field");
    0
}

pub(crate) fn parse_chunk_usage(raw_usage: &Value, model: &Model) -> Option<Usage> {
    // An empty (or non-object) usage object carries no counts; ignore it
    // rather than zeroing usage already reported by an earlier chunk.
    if raw_usage.as_object().is_none_or(Map::is_empty) {
        return None;
    }
    let get_field = |parent: &Value, field: &str| -> Option<u64> {
        parent.get(field).map(|value| usage_field_u64(value, field))
    };
    let prompt_tokens = get_field(raw_usage, "prompt_tokens").unwrap_or(0);
    let reported_cached_tokens = raw_usage
        .get("prompt_tokens_details")
        .and_then(|details| get_field(details, "cached_tokens"))
        .or_else(|| get_field(raw_usage, "prompt_cache_hit_tokens"))
        .unwrap_or(0);
    let cache_write_tokens = raw_usage
        .get("prompt_tokens_details")
        .and_then(|details| get_field(details, "cache_write_tokens"))
        .unwrap_or(0);

    // Normalize to the provider-layer usage accounting semantics:
    // - cacheRead: hits from cache created by previous requests only
    // - cacheWrite: tokens written to cache in this request
    // Some OpenAI-compatible providers report cached_tokens as (previous
    // hits + current writes). Remove cacheWrite from cacheRead in that case.
    let cache_read_tokens = if cache_write_tokens > 0 {
        reported_cached_tokens.saturating_sub(cache_write_tokens)
    } else {
        reported_cached_tokens
    };

    let input = prompt_tokens
        .saturating_sub(cache_read_tokens)
        .saturating_sub(cache_write_tokens);
    // OpenAI completion_tokens already includes reasoning_tokens.
    let output_tokens = get_field(raw_usage, "completion_tokens").unwrap_or(0);
    let mut usage = Usage {
        input,
        output: output_tokens,
        cache_read: cache_read_tokens,
        cache_write: cache_write_tokens,
        total_tokens: input
            .saturating_add(output_tokens)
            .saturating_add(cache_read_tokens)
            .saturating_add(cache_write_tokens),
        cost: UsageCost::default(),
    };
    calculate_cost(model, &mut usage);
    Some(usage)
}

pub(crate) fn map_stop_reason(reason: &str) -> (StopReason, Option<String>) {
    match reason {
        "stop" | "end" => (StopReason::Stop, None),
        "length" => (StopReason::Length, None),
        "function_call" | "tool_calls" => (StopReason::ToolUse, None),
        "content_filter" => (
            StopReason::Error,
            Some("Provider finish_reason: content_filter".to_string()),
        ),
        "network_error" => (
            StopReason::Error,
            Some("Provider finish_reason: network_error".to_string()),
        ),
        other => (
            StopReason::Error,
            Some(format!("Provider finish_reason: {other}")),
        ),
    }
}
