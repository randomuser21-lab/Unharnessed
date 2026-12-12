//! Message normalization shared by providers.
//! Ported from `packages/ai/src/providers/transform-messages.ts`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde_json::Map;

use crate::types::{
    AssistantContent, AssistantMessage, Message, Model, ModelExt, StopReason, TextContent,
    ToolCall, ToolResultMessage, UserMessage, UserMessageContent, UserOrToolContent,
};

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";

fn replace_images_with_placeholder(
    content: &[UserOrToolContent],
    placeholder: &str,
) -> Vec<UserOrToolContent> {
    let mut result: Vec<UserOrToolContent> = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        if let UserOrToolContent::Image(_) = block {
            if !previous_was_placeholder {
                result.push(UserOrToolContent::Text(TextContent {
                    text: placeholder.to_string(),
                    text_signature: None,
                    rest: Map::default(),
                }));
            }
            previous_was_placeholder = true;
            continue;
        }
        previous_was_placeholder =
            matches!(block, UserOrToolContent::Text(text) if text.text == placeholder);
        result.push(block.clone());
    }
    result
}

/// One `Cow` per message: borrowed when the model accepts images, or when
/// the message has no image blocks to downgrade. Only a message whose blocks
/// were actually replaced becomes owned, so the common paths clone nothing.
fn downgrade_unsupported_images<'a>(
    messages: &'a [Message],
    model: &Model,
) -> Vec<Cow<'a, Message>> {
    if model.supports_image_input() {
        return messages.iter().map(Cow::Borrowed).collect();
    }

    messages
        .iter()
        .map(|msg| match msg {
            // Un-modeled row: no images to downgrade - pass it through.
            Message::Raw(_) => Cow::Borrowed(msg),
            Message::User(user) => {
                let UserMessageContent::Blocks(blocks) = &user.content else {
                    return Cow::Borrowed(msg);
                };
                // `replace_images_with_placeholder` on a block list without
                // images returns an identical copy, so skip building it.
                if !blocks
                    .iter()
                    .any(|block| matches!(block, UserOrToolContent::Image(_)))
                {
                    return Cow::Borrowed(msg);
                }
                let new_blocks =
                    replace_images_with_placeholder(blocks, NON_VISION_USER_IMAGE_PLACEHOLDER);
                if new_blocks == *blocks {
                    Cow::Borrowed(msg)
                } else {
                    Cow::Owned(Message::User(UserMessage {
                        content: UserMessageContent::Blocks(new_blocks),
                        ..user.clone()
                    }))
                }
            }
            Message::ToolResult(tool_result) => {
                if !tool_result
                    .content
                    .iter()
                    .any(|block| matches!(block, UserOrToolContent::Image(_)))
                {
                    return Cow::Borrowed(msg);
                }
                let new_content = replace_images_with_placeholder(
                    &tool_result.content,
                    NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                );
                if new_content == tool_result.content {
                    Cow::Borrowed(msg)
                } else {
                    Cow::Owned(Message::ToolResult(ToolResultMessage {
                        content: new_content,
                        ..tool_result.clone()
                    }))
                }
            }
            Message::Assistant(_) => Cow::Borrowed(msg),
        })
        .collect()
}

type Normalizer<'a> = dyn Fn(&str, &Model, &AssistantMessage) -> Option<String> + 'a;

/// Transformed content for an assistant message, or `None` when every block
/// already matches what it should be sent as. The owned vector is built
/// lazily (only once a block actually changes, materializing the unchanged
/// prefix before it), so an unchanged assistant message can stay borrowed by
/// the caller. `tool_call_id_map` is updated exactly as the previous eager
/// transform did: once per renamed tool call, in block order.
fn transformed_assistant_content(
    assistant: &AssistantMessage,
    model: &Model,
    normalize_tool_call_id: &Normalizer<'_>,
    tool_call_id_map: &mut HashMap<String, String>,
) -> Option<Vec<AssistantContent>> {
    fn materialize(
        owned: &mut Option<Vec<AssistantContent>>,
        content: &[AssistantContent],
        upto: usize,
    ) {
        if owned.is_none() {
            *owned = Some(content[..upto].to_vec());
        }
    }

    let is_same_model = assistant.provider == model.provider
        && assistant.api == model.api
        && assistant.model == model.id;
    let mut owned: Option<Vec<AssistantContent>> = None;

    for (index, block) in assistant.content.iter().enumerate() {
        match block {
            AssistantContent::Thinking(thinking) => {
                let redacted = thinking.redacted.unwrap_or(false);
                if redacted {
                    if is_same_model {
                        if let Some(out) = &mut owned {
                            out.push(block.clone());
                        }
                    } else {
                        materialize(&mut owned, &assistant.content, index);
                    }
                    continue;
                }
                if is_same_model && thinking.thinking_signature.is_some() {
                    if let Some(out) = &mut owned {
                        out.push(block.clone());
                    }
                    continue;
                }
                if thinking.thinking.trim().is_empty() {
                    materialize(&mut owned, &assistant.content, index);
                    continue;
                }
                if is_same_model {
                    if let Some(out) = &mut owned {
                        out.push(block.clone());
                    }
                    continue;
                }
                materialize(&mut owned, &assistant.content, index);
                if let Some(out) = &mut owned {
                    out.push(AssistantContent::Text(TextContent {
                        text: thinking.thinking.clone(),
                        text_signature: None,
                        rest: Map::default(),
                    }));
                }
            }
            AssistantContent::Text(_) => {
                if let Some(out) = &mut owned {
                    out.push(block.clone());
                }
            }
            // Un-modeled block: preserved verbatim, same as modeled
            // non-thinking blocks - this pass only rewrites thinking
            // redactions and tool-call IDs.
            AssistantContent::Raw(_) => {
                if let Some(out) = &mut owned {
                    out.push(block.clone());
                }
            }
            AssistantContent::ToolCall(tool_call) => {
                let mut changed_id: Option<String> = None;
                let mut changed = false;
                if !is_same_model {
                    if tool_call.thought_signature.is_some() {
                        changed = true;
                    }
                    if let Some(normalized) =
                        normalize_tool_call_id(&tool_call.id, model, assistant)
                    {
                        if normalized != tool_call.id {
                            changed = true;
                            changed_id = Some(normalized);
                        }
                    }
                }
                if !changed {
                    if let Some(out) = &mut owned {
                        out.push(block.clone());
                    }
                    continue;
                }
                if let Some(normalized) = &changed_id {
                    tool_call_id_map.insert(tool_call.id.clone(), normalized.clone());
                }
                materialize(&mut owned, &assistant.content, index);
                let mut normalized: ToolCall = tool_call.clone();
                if !is_same_model && tool_call.thought_signature.is_some() {
                    normalized.thought_signature = None;
                }
                if let Some(normalized_id) = changed_id {
                    normalized.id = normalized_id;
                }
                if let Some(out) = &mut owned {
                    out.push(AssistantContent::ToolCall(normalized));
                }
            }
        }
    }

    owned
}

/// Core port of `transformMessages`: tool-call ID normalization plus
/// synthetic tool results for unanswered calls, dropping errored assistant
/// turns. Messages needing no change are returned borrowed from `messages`;
/// only changed messages (and the synthetic tool results) are owned, so the
/// caller can consume the history without deep-cloning it on every request.
// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
pub fn transform_messages_with_normalizer<'a>(
    messages: &'a [Message],
    model: &Model,
    normalize_tool_call_id: &Normalizer<'_>,
) -> Vec<Cow<'a, Message>> {
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();
    let image_aware = downgrade_unsupported_images(messages, model);

    // Normalize into borrowed/owned messages: unchanged messages are not
    // cloned here, and the ID map is fully built before the filtering pass
    // below, preserving the original two-phase semantics exactly. Only a
    // message that actually changes (renamed tool call/result, rewritten or
    // dropped thinking block, downgraded images above) becomes owned.
    let mut transformed: Vec<Cow<'a, Message>> = Vec::with_capacity(image_aware.len());
    for msg in image_aware {
        transformed.push(match msg {
            Cow::Borrowed(msg) => match msg {
                Message::User(_) => Cow::Borrowed(msg),
                // Un-modeled row: nothing to normalize - pass it through.
                Message::Raw(_) => Cow::Borrowed(msg),
                Message::ToolResult(tool_result) => {
                    if let Some(normalized) = tool_call_id_map.get(&tool_result.tool_call_id) {
                        if normalized == &tool_result.tool_call_id {
                            Cow::Borrowed(msg)
                        } else {
                            Cow::Owned(Message::ToolResult(ToolResultMessage {
                                tool_call_id: normalized.clone(),
                                ..tool_result.clone()
                            }))
                        }
                    } else {
                        Cow::Borrowed(msg)
                    }
                }
                Message::Assistant(assistant) => {
                    match transformed_assistant_content(
                        assistant,
                        model,
                        normalize_tool_call_id,
                        &mut tool_call_id_map,
                    ) {
                        None => Cow::Borrowed(msg),
                        Some(content) => {
                            Cow::Owned(Message::Assistant(crate::types::AssistantMessage {
                                content,
                                ..assistant.clone()
                            }))
                        }
                    }
                }
            },
            Cow::Owned(message) => match message {
                Message::User(user) => Cow::Owned(Message::User(user)),
                // Un-modeled row: already owned - keep it as-is.
                Message::Raw(message) => Cow::Owned(Message::Raw(message)),
                Message::ToolResult(tool_result) => {
                    if let Some(normalized) = tool_call_id_map.get(&tool_result.tool_call_id) {
                        if normalized == &tool_result.tool_call_id {
                            Cow::Owned(Message::ToolResult(tool_result))
                        } else {
                            Cow::Owned(Message::ToolResult(ToolResultMessage {
                                tool_call_id: normalized.clone(),
                                ..tool_result
                            }))
                        }
                    } else {
                        Cow::Owned(Message::ToolResult(tool_result))
                    }
                }
                Message::Assistant(assistant) => {
                    match transformed_assistant_content(
                        &assistant,
                        model,
                        normalize_tool_call_id,
                        &mut tool_call_id_map,
                    ) {
                        None => Cow::Owned(Message::Assistant(assistant)),
                        Some(content) => {
                            Cow::Owned(Message::Assistant(crate::types::AssistantMessage {
                                content,
                                ..assistant
                            }))
                        }
                    }
                }
            },
        });
    }

    // This preserves thinking signatures and satisfies API requirements.
    let mut result: Vec<Cow<'a, Message>> = Vec::new();
    let mut pending_tool_calls: Vec<ToolCall> = Vec::new();
    let mut existing_tool_result_ids: HashSet<String> = HashSet::new();
    // Epoch millis fit u64 for ~584 million years; the u128 duration's millis are the timestamp's convention.
    #[allow(clippy::cast_possible_truncation)]
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);

    let insert_synthetic_tool_results =
        |result: &mut Vec<Cow<'a, Message>>,
         pending: &mut Vec<ToolCall>,
         existing: &mut HashSet<String>| {
            for tool_call in pending.drain(..) {
                if !existing.contains(&tool_call.id) {
                    result.push(Cow::Owned(Message::ToolResult(ToolResultMessage {
                        tool_call_id: tool_call.id,
                        tool_name: tool_call.name,
                        content: vec![UserOrToolContent::Text(TextContent {
                            text: "No result provided".to_string(),
                            text_signature: None,
                            rest: Map::default(),
                        })],
                        details: None,
                        is_error: true,
                        timestamp: now,
                        rest: Map::default(),
                    })));
                }
            }
            existing.clear();
        };

    for msg in transformed {
        match &*msg {
            Message::Assistant(assistant) => {
                insert_synthetic_tool_results(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );

                // Skip errored/aborted assistant messages entirely.
                // These are incomplete turns that shouldn't be replayed.
                if matches!(
                    assistant.stop_reason,
                    StopReason::Error | StopReason::Aborted
                ) {
                    continue;
                }

                let tool_calls: Vec<ToolCall> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(tool_call) => Some(tool_call.clone()),
                        _ => None,
                    })
                    .collect();
                if !tool_calls.is_empty() {
                    pending_tool_calls = tool_calls;
                    existing_tool_result_ids.clear();
                }
            }
            Message::ToolResult(tool_result) => {
                if !pending_tool_calls
                    .iter()
                    .any(|tool_call| tool_call.id == tool_result.tool_call_id)
                {
                    continue;
                }
                existing_tool_result_ids.insert(tool_result.tool_call_id.clone());
            }
            Message::User(_) => {
                insert_synthetic_tool_results(
                    &mut result,
                    &mut pending_tool_calls,
                    &mut existing_tool_result_ids,
                );
            }
            // Un-modeled row: no tool-call bookkeeping applies - the row is
            // pushed as-is below.
            Message::Raw(_) => {}
        }
        result.push(msg);
    }

    insert_synthetic_tool_results(
        &mut result,
        &mut pending_tool_calls,
        &mut existing_tool_result_ids,
    );

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Usage;

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            content: UserMessageContent::Text(text.to_string()),
            timestamp: 0,
            rest: Map::default(),
        })
    }

    fn assistant_with_tool_call(id: &str) -> Message {
        Message::Assistant(crate::types::AssistantMessage {
            content: vec![AssistantContent::ToolCall(ToolCall {
                id: id.to_string(),
                name: "echo".to_string(),
                arguments: Map::default(),
                thought_signature: None,
                rest: Map::default(),
            })],
            api: "openai-completions".into(),
            provider: "test".into(),
            model: "m".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: Map::default(),
        })
    }

    fn test_model() -> Model {
        Model {
            id: "m".into(),
            name: "m".into(),
            api: "openai-completions".into(),
            provider: "test".into(),
            base_url: "http://localhost".into(),
            reasoning: false,
            thinking_level_map: None,
            input: vec![crate::types::ModelInput::Text],
            cost: crate::types::zero_model_cost(),
            context_window: 128_000,
            max_tokens: 8192,
            featured: None,
            headers: None,
            compat: None,
        }
    }

    #[test]
    fn inserts_synthetic_tool_results_for_unanswered_calls() {
        let messages = vec![
            user("hi"),
            assistant_with_tool_call("call-1"),
            user("again"),
        ];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), &|_, _, _| None);
        // tool call assistant, synthetic result, then the user message
        assert_eq!(transformed.len(), 4);
        assert!(matches!(&*transformed[0], crate::types::Message::User(_)));
        match &*transformed[2] {
            Message::ToolResult(result) => {
                assert_eq!(result.tool_call_id, "call-1");
                assert!(result.is_error);
                assert!(matches!(&result.content[0],
                    UserOrToolContent::Text(text) if text.text == "No result provided"));
            }
            other => panic!("expected synthetic tool result, got {other:?}"),
        }
    }

    #[test]
    fn drops_errored_assistant_turns() {
        let Message::Assistant(mut assistant) = assistant_with_tool_call("call-1") else {
            unreachable!()
        };
        assistant.stop_reason = StopReason::Error;
        let messages = vec![user("hi"), Message::Assistant(assistant)];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), &|_, _, _| None);
        assert_eq!(transformed.len(), 1);
    }

    #[test]
    fn keeps_matched_tool_results_and_drops_orphans() {
        let messages = vec![
            assistant_with_tool_call("call-1"),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "call-1".into(),
                tool_name: "echo".into(),
                content: vec![],
                details: None,
                is_error: false,
                timestamp: 1,
                rest: Map::default(),
            }),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "orphan".into(),
                tool_name: "echo".into(),
                content: vec![],
                details: None,
                is_error: false,
                timestamp: 2,
                rest: Map::default(),
            }),
        ];
        let transformed =
            transform_messages_with_normalizer(&messages, &test_model(), &|_, _, _| None);
        assert_eq!(transformed.len(), 2);
    }
}
