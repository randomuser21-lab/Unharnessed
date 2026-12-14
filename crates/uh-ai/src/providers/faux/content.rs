//! Faux text/usage helpers: deterministic token estimation, context
//! serialization, prompt-cache simulation, and message (re)construction.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rand::Rng;
use serde_json::Map;

use crate::types::{
    AssistantContent, AssistantMessage, Context, Message, MessageExt, Model, StopReason,
    StreamOptions, ToolResultMessage, Usage, UsageCost, UserMessageContent,
};
use crate::utils_inner::diagnostics::now_ms;

pub(super) fn estimate_tokens_from_chars(chars: usize) -> u64 {
    // The faux token estimate is f64 math by design (chars/4, rounded up); ceil() makes it integral and non-negative.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let tokens = (chars as f64 / 4.0).ceil() as u64;
    tokens
}

pub(super) fn estimate_tokens(text: &str) -> u64 {
    estimate_tokens_from_chars(text.chars().count())
}

/// A random id for a scripted resource.
///
/// Not deterministic: the module's scripted *content* is, the ids (provider
/// api, source id, tool-call ids) are not.
#[must_use]
pub(super) fn random_id(prefix: &str) -> String {
    let mut rng = rand::thread_rng();
    let random: u32 = rng.gen();
    format!("{prefix}:{}:{random:x}", now_ms())
}
fn content_to_text(content: &UserMessageContent) -> String {
    match content {
        UserMessageContent::Text(text) => text.clone(),
        UserMessageContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match crate::types::user_block_payload(block) {
                crate::types::UserBlockPayload::Text(text) => text.to_string(),
                crate::types::UserBlockPayload::Image { data, mime_type } => {
                    format!("[image:{}:{}]", mime_type, data.len())
                }
                crate::types::UserBlockPayload::Opaque(json) => json,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(super) fn assistant_content_to_text(content: &[AssistantContent]) -> String {
    content
        .iter()
        .map(|block| match block {
            AssistantContent::Text(text) => text.text.clone(),
            AssistantContent::Thinking(thinking) => thinking.thinking.clone(),
            AssistantContent::ToolCall(tool_call) => {
                format!(
                    "{}:{}",
                    tool_call.name,
                    serde_json::Value::Object(tool_call.arguments.clone())
                )
            }
            // Un-modeled block: its verbatim JSON is the text the faux
            // provider can see.
            AssistantContent::Raw(value) => value.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_result_to_text(message: &ToolResultMessage) -> String {
    let mut parts = vec![message.tool_name.clone()];
    parts.extend(message.content.iter().map(|block| {
        match crate::types::user_block_payload(block) {
            crate::types::UserBlockPayload::Text(text) => text.to_string(),
            crate::types::UserBlockPayload::Image { data, mime_type } => {
                format!("[image:{}:{}]", mime_type, data.len())
            }
            crate::types::UserBlockPayload::Opaque(json) => json,
        }
    }));
    parts.join("\n")
}

fn message_to_text(message: &Message) -> String {
    match message {
        Message::User(user) => content_to_text(&user.content),
        Message::Assistant(assistant) => assistant_content_to_text(&assistant.content),
        Message::ToolResult(tool_result) => tool_result_to_text(tool_result),
        // Un-modeled row: its verbatim JSON is the text the faux provider
        // can see.
        Message::Raw(value) => value.to_string(),
    }
}

fn serialize_context(context: &Context) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(system_prompt) = &context.system_prompt {
        parts.push(format!("system:{system_prompt}"));
    }
    for message in &context.messages {
        parts.push(format!("{}:{}", message.role(), message_to_text(message)));
    }
    if let Some(tools) = &context.tools {
        if !tools.is_empty() {
            parts.push(format!(
                "tools:{}",
                serde_json::to_string(&tools).unwrap_or_default()
            ));
        }
    }
    parts.join("\n\n")
}

fn common_prefix_length(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(left, right)| left == right)
        .count()
}

/// Upper bound on faux prompt-cache sessions: a long-lived registration
/// must not retain every session's serialized prompt forever.
const MAX_PROMPT_CACHE_SESSIONS: usize = 128;

pub(super) fn with_usage_estimate(
    mut message: AssistantMessage,
    model: &Model,
    context: &Context,
    options: Option<&StreamOptions>,
    prompt_cache: &Mutex<HashMap<String, Arc<String>>>,
) -> AssistantMessage {
    let prompt_text = serialize_context(context);
    let prompt_chars = prompt_text.chars().count();
    let prompt_tokens = estimate_tokens_from_chars(prompt_chars);
    let output_tokens = estimate_tokens(&assistant_content_to_text(&message.content));
    let mut input = prompt_tokens;
    let mut cache_read = 0u64;
    let mut cache_write = 0u64;
    let session_id = options.and_then(|options| options.session_id.clone());
    let cache_retention_none = options.map(|options| {
        matches!(
            options.cache_retention,
            Some(crate::types::CacheRetention::None)
        )
    });

    if let Some(session_id) = session_id {
        if !cache_retention_none.unwrap_or(false) {
            // Snapshot the previous prompt under the lock and compute the
            // common prefix outside it: the scan is O(prompt) and must not
            // block other sessions' cache lookups.
            let previous = {
                let cache = prompt_cache.lock().unwrap();
                cache.get(&session_id).cloned()
            };
            let cached = previous.as_deref().map(|previous_prompt| {
                let cached_chars = common_prefix_length(previous_prompt, &prompt_text);
                (
                    estimate_tokens_from_chars(cached_chars),
                    estimate_tokens_from_chars(prompt_chars - cached_chars),
                )
            });
            match cached {
                Some((read, write)) => {
                    cache_read = read;
                    cache_write = write;
                    input = prompt_tokens.saturating_sub(cache_read);
                }
                None => cache_write = prompt_tokens,
            }
            let mut cache = prompt_cache.lock().unwrap();
            if !cache.contains_key(&session_id) {
                while cache.len() >= MAX_PROMPT_CACHE_SESSIONS {
                    let Some(evict) = cache.keys().next().cloned() else {
                        break;
                    };
                    cache.remove(&evict);
                }
            }
            cache.insert(session_id, Arc::new(prompt_text));
        }
    }

    message.usage = Usage {
        input,
        output: output_tokens,
        cache_read,
        cache_write,
        // `cache_write` is the uncached tail, already counted in `input`:
        // the total is the context size the compaction threshold reads.
        total_tokens: input
            .saturating_add(output_tokens)
            .saturating_add(cache_read),
        cost: UsageCost::default(),
    };
    // Priced at the model's rates like a real provider's usage (a free
    // model, the default, costs nothing).
    crate::models::calculate_cost(model, &mut message.usage);
    message
}

pub(super) fn split_string_by_token_size(
    text: &str,
    min_token_size: usize,
    max_token_size: usize,
) -> Vec<String> {
    let mut rng = rand::thread_rng();
    let mut chunks: Vec<String> = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, _)) = chars.peek() {
        let token_size = rng.gen_range(min_token_size..=max_token_size);
        let char_size = (token_size * 4).max(1);
        for _ in 0..char_size {
            if chars.next().is_none() {
                break;
            }
        }
        let end = chars.peek().map_or(text.len(), |&(index, _)| index);
        chunks.push(text[start..end].to_string());
    }
    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

pub(super) fn clone_message(
    message: &AssistantMessage,
    api: &str,
    provider: &str,
    model_id: &str,
) -> AssistantMessage {
    let mut cloned = message.clone();
    cloned.api = api.to_string();
    cloned.provider = provider.to_string();
    cloned.model = model_id.to_string();
    // The served message is produced at serve time — a real provider stamps
    // its assistant messages when the stream starts, while a scripted
    // template carries its parse-time stamp. Harness pacing (`delayMs`)
    // resolves before this, so a delayed response lands with its post-delay
    // timestamp.
    cloned.timestamp = now_ms();
    cloned
}

pub(super) fn create_error_message(
    message: &str,
    api: &str,
    provider: &str,
    model_id: &str,
) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: api.to_string(),
        provider: provider.to_string(),
        model: model_id.to_string(),
        response_model: None,
        response_id: None,
        diagnostics: Some(Vec::new()),
        usage: Usage::default(),
        stop_reason: StopReason::Error,
        stop_reason_raw: None,
        error_message: Some(message.to_string()),
        timestamp: now_ms(),
        rest: Map::default(),
    }
}
