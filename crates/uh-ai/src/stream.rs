//! Public streaming facade.
//! Ported from `packages/ai/src/stream.ts`.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use crate::event_stream::AssistantMessageEventStream;
use crate::providers::simple_options::default_request_max_tokens;
use crate::registry::{ensure_builtins, get_api_provider};
use crate::types::{AssistantMessage, Context, Model, SimpleStreamOptions, StreamOptions};
use crate::utils_inner::ProviderError;

fn resolve_provider(api: &str) -> Result<Arc<dyn crate::registry::Provider>, ProviderError> {
    ensure_builtins();
    get_api_provider(api).ok_or_else(|| {
        ProviderError::Message(format!(
            "Unsupported API: {api} (only openai-completions is supported)"
        ))
    })
}

/// Resolve the provider for `model` and emit the two logs every entry point
/// writes per provider call (`stream` / `stream_simple`).
fn prepare(model: &Model, api: &str) -> Result<Arc<dyn crate::registry::Provider>, ProviderError> {
    let provider = resolve_provider(api)?;
    tracing::debug!(
        event = "provider_resolved",
        provider = %model.provider,
        model = %model.id,
        api = %api
    );
    // One `request_start` per provider call; the matching `request_end` is
    // emitted by the event stream when the terminal event lands.
    tracing::info!(
        event = "request_start",
        provider = %model.provider,
        model = %model.id,
        stream = true
    );
    Ok(provider)
}

// ---------------------------------------------------------------------------
// Combined-ceiling output clamp
// ---------------------------------------------------------------------------

/// Estimate a request's input tokens before it is sent, as the session
/// engine's compaction estimator does (`uh-core` cannot be a dependency
/// here, so the policy is restated): the last answered request's usage is
/// the provider's own count of everything up to its answer, so only the
/// messages after it are estimated. Chars/4 over the whole request stands
/// in without a usable anchor, and wins when it is larger.
fn estimated_input_tokens(context: &Context) -> u64 {
    let whole = whole_request_tokens(context);
    let messages = &context.messages;
    let Some(index) = messages
        .iter()
        .rposition(|message| usage_tokens(message).is_some())
    else {
        return whole;
    };
    // A compaction summary sits before the kept messages but is newer than
    // them: a kept answer's usage still counts the history it replaced.
    let anchor = message_timestamp(&messages[index]);
    if messages[..index]
        .iter()
        .any(|message| message_timestamp(message) > anchor)
    {
        return whole;
    }
    let trailing: u64 = messages[index + 1..]
        .iter()
        .map(message_chars)
        .fold(0u64, u64::saturating_add);
    let anchored = usage_tokens(&messages[index])
        .unwrap_or(0)
        .saturating_add(trailing.div_ceil(4));
    anchored.max(whole)
}

/// An answered request's context size by the provider's count; `None` for
/// failed or aborted turns and turns without usage.
fn usage_tokens(message: &crate::types::Message) -> Option<u64> {
    let crate::types::Message::Assistant(assistant) = message else {
        return None;
    };
    if matches!(
        assistant.stop_reason,
        crate::types::StopReason::Aborted | crate::types::StopReason::Error
    ) {
        return None;
    }
    let usage = &assistant.usage;
    let tokens = if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    };
    (tokens > 0).then_some(tokens)
}

fn message_timestamp(message: &crate::types::Message) -> u64 {
    match message {
        crate::types::Message::User(user) => user.timestamp,
        crate::types::Message::Assistant(assistant) => assistant.timestamp,
        crate::types::Message::ToolResult(result) => result.timestamp,
        // Un-modeled row: no modeled timestamp - 0 keeps the estimator's
        // contract (the raw row's own field survives in the session store).
        crate::types::Message::Raw(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// Serialized-JSON char memo (S3)
// ---------------------------------------------------------------------------
//
// Tool schemas (and tool-call arguments / opaque blocks) do not change
// during a turn, but the estimator used to re-serialize them on every
// request. The cache is keyed by a structural hash of the JSON, so a repeat
// request pays only a hash walk. `chars().count()` is kept exactly — it is
// the TS `String.length` parity the clamp depends on.
// A hash collision on a key yields a wrong estimate here: unlike the text
// memo, the JSON memo keeps no content check (the clamp needs a stable
// estimate, not an exact one).

const JSON_CHAR_CACHE_LIMIT: usize = 4096;

#[derive(Clone, Copy)]
struct JsonCharMemo {
    chars: u64,
    serializations: u64,
}

fn json_chars_cache() -> &'static Mutex<HashMap<u64, JsonCharMemo>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<u64, JsonCharMemo>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn memo_serializations(key: u64) -> u64 {
    json_chars_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.get(&key).map(|memo| memo.serializations))
        .unwrap_or(0)
}

fn hash_number(number: &serde_json::Number, hasher: &mut DefaultHasher) {
    if let Some(value) = number.as_i64() {
        (0u8, value).hash(hasher);
    } else if let Some(value) = number.as_u64() {
        (1u8, value).hash(hasher);
    } else {
        (2u8, number.as_f64().unwrap_or(0.0).to_bits()).hash(hasher);
    }
}

fn hash_json(value: &serde_json::Value, hasher: &mut DefaultHasher) {
    match value {
        serde_json::Value::Null => 0u8.hash(hasher),
        serde_json::Value::Bool(value) => (1u8, value).hash(hasher),
        serde_json::Value::Number(value) => {
            2u8.hash(hasher);
            hash_number(value, hasher);
        }
        serde_json::Value::String(value) => (3u8, value).hash(hasher),
        serde_json::Value::Array(values) => {
            (4u8, values.len()).hash(hasher);
            for value in values {
                hash_json(value, hasher);
            }
        }
        serde_json::Value::Object(values) => {
            (5u8, values.len()).hash(hasher);
            for (key, value) in values {
                key.hash(hasher);
                hash_json(value, hasher);
            }
        }
    }
}

fn value_key(value: &serde_json::Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    10u8.hash(&mut hasher);
    hash_json(value, &mut hasher);
    hasher.finish()
}

fn arguments_key(arguments: &serde_json::Map<String, serde_json::Value>) -> u64 {
    let mut hasher = DefaultHasher::new();
    12u8.hash(&mut hasher);
    arguments.len().hash(&mut hasher);
    for (key, value) in arguments {
        key.hash(&mut hasher);
        hash_json(value, &mut hasher);
    }
    hasher.finish()
}

fn tool_key(tool: &crate::types::Tool) -> u64 {
    let mut hasher = DefaultHasher::new();
    11u8.hash(&mut hasher);
    tool.name.hash(&mut hasher);
    tool.description.hash(&mut hasher);
    hash_json(&tool.parameters, &mut hasher);
    hasher.finish()
}

fn json_chars(
    value: &impl serde::Serialize,
    key: u64,
    cache: &Mutex<HashMap<u64, JsonCharMemo>>,
) -> u64 {
    if let Some(chars) = cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(&key).map(|memo| memo.chars))
    {
        return chars;
    }
    let chars = serde_json::to_string(value).map_or(0, |json| json.chars().count() as u64);
    if let Ok(mut cache) = cache.lock() {
        if cache.len() >= JSON_CHAR_CACHE_LIMIT {
            // `HashMap::keys()` has no order: the evicted entry is an
            // arbitrary one, not the oldest.
            if let Some(victim) = cache.keys().next().copied() {
                cache.remove(&victim);
            }
        }
        let memo = cache.entry(key).or_insert(JsonCharMemo {
            chars,
            serializations: 0,
        });
        memo.chars = chars;
        memo.serializations += 1;
    }
    chars
}

// ---------------------------------------------------------------------------
// Message-text char memo (R8)
// ---------------------------------------------------------------------------
//
// Prompt text is re-counted on every request of a turn. Key by a structural
// hash and compare the stored content on a hit: a mutated string (or a hash
// collision) recomputes instead of returning a stale size. The entry count is
// capped like the JSON memo's.

const TEXT_CHAR_CACHE_LIMIT: usize = 4096;

/// Byte bounds for the text memo: entries retain the full prompt text for
/// the process life, so cap both a single retained text and the total
/// retained bytes. Oversized texts are still counted (never cached);
/// eviction is arbitrary-entry, like the entry-count cap.
const TEXT_CACHE_MAX_ENTRY_BYTES: usize = 64 * 1024;
const TEXT_CACHE_MAX_TOTAL_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
struct TextCharMemo {
    text: Box<str>,
    chars: u64,
    serializations: u64,
}

fn text_chars_cache() -> &'static Mutex<HashMap<u64, TextCharMemo>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<u64, TextCharMemo>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn text_key(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    13u8.hash(&mut hasher);
    text.hash(&mut hasher);
    hasher.finish()
}

fn text_chars(text: &str) -> u64 {
    text_chars_in(text, text_chars_cache())
}

fn text_chars_in(text: &str, cache: &Mutex<HashMap<u64, TextCharMemo>>) -> u64 {
    let key = text_key(text);
    if let Some(chars) = cache.lock().ok().and_then(|cache| {
        cache
            .get(&key)
            .filter(|memo| &*memo.text == text)
            .map(|memo| memo.chars)
    }) {
        return chars;
    }
    let chars = text.chars().count() as u64;
    if text.len() > TEXT_CACHE_MAX_ENTRY_BYTES {
        return chars;
    }
    if let Ok(mut cache) = cache.lock() {
        let serializations = cache
            .remove(&key)
            .map_or(1, |memo| memo.serializations.saturating_add(1));
        let mut retained: usize = cache.values().map(|memo| memo.text.len()).sum();
        while !cache.is_empty()
            && (cache.len() >= TEXT_CHAR_CACHE_LIMIT
                || retained.saturating_add(text.len()) > TEXT_CACHE_MAX_TOTAL_BYTES)
        {
            if let Some(victim) = cache.keys().next().copied() {
                if let Some(old) = cache.remove(&victim) {
                    retained = retained.saturating_sub(old.text.len());
                }
            } else {
                break;
            }
        }
        cache.insert(
            key,
            TextCharMemo {
                text: text.into(),
                chars,
                serializations,
            },
        );
    }
    chars
}

/// Chars/4 over the text the provider will serialize, images at 1,200
/// tokens each.
fn whole_request_tokens(context: &Context) -> u64 {
    const TOOL_ENVELOPE_CHARS: u64 = 48;
    let mut chars = context.system_prompt.as_deref().map_or(0, text_chars);
    // Tool definitions serialize into every request (the provider sends
    // each schema on every call), so they claim input room like the
    // tool-call arguments below. Providers wrap each schema in their own
    // envelope on the wire (OpenAI-completions:
    // `{"type":"function","function":...}` plus flags like `strict`), so
    // every tool also counts the widest envelope's chars.
    let cache = json_chars_cache();
    for tool in context.tools.iter().flatten() {
        chars = chars.saturating_add(TOOL_ENVELOPE_CHARS + json_chars(tool, tool_key(tool), cache));
    }
    for message in &context.messages {
        chars = chars.saturating_add(message_chars(message));
    }
    chars.div_ceil(4)
}

fn message_chars(message: &crate::types::Message) -> u64 {
    match message {
        // Un-modeled row: its verbatim JSON counts toward the context
        // estimate like any other payload.
        crate::types::Message::Raw(value) => text_chars(&value.to_string()),
        crate::types::Message::User(user) => match &user.content {
            crate::types::UserMessageContent::Text(text) => text_chars(text),
            crate::types::UserMessageContent::Blocks(blocks) => user_content_block_chars(blocks),
        },
        crate::types::Message::Assistant(assistant) => assistant
            .content
            .iter()
            .map(|block| match block {
                crate::types::AssistantContent::Text(text) => text_chars(&text.text),
                crate::types::AssistantContent::Thinking(thinking) => {
                    text_chars(&thinking.thinking)
                }
                // Un-modeled block: its verbatim JSON counts toward the
                // context estimate like any other payload.
                crate::types::AssistantContent::Raw(value) => text_chars(&value.to_string()),
                crate::types::AssistantContent::ToolCall(call) => {
                    text_chars(&call.name).saturating_add(json_chars(
                            &call.arguments,
                            arguments_key(&call.arguments),
                            json_chars_cache(),
                        ))
                }
            })
            .fold(0u64, u64::saturating_add),
        crate::types::Message::ToolResult(result) => user_content_block_chars(&result.content),
    }
}

/// Text chars plus 4,800 per image (1,200 tokens) — the session engine's
/// per-image estimate; raw blocks count their serialized JSON (`user_block_payload`
/// passes un-modeled blocks through as text, so their bytes reach the prompt).
fn user_content_block_chars(blocks: &[crate::types::UserOrToolContent]) -> u64 {
    blocks
        .iter()
        .map(|block| match block {
            crate::types::UserOrToolContent::Text(text) => text_chars(&text.text),
            crate::types::UserOrToolContent::Image(_) => 4_800,
            crate::types::UserOrToolContent::Raw(value) => {
                json_chars(value, value_key(value), json_chars_cache())
            }
        })
        .fold(0u64, u64::saturating_add)
}

/// Clamp the requested output budget against the model's combined
/// input+output ceiling: a provider that enforces `input + max_tokens <=
/// contextWindow` rejects an unsatisfiable request outright (the live
/// 400: 1,017,457 input + 32,000 requested output on a 1,048,576 window),
/// so the facade shrinks the output budget to whatever room the estimated
/// input leaves ([`output_room`]).
///
/// The TS facade never clamps; this is a deliberate Rust-side guard, and the
/// one that bounds a request: the default budget is the model's whole max
/// output. Budget-folding thinking providers (Anthropic, Bedrock) add their
/// thinking budget after this clamp, capped at the same room.
fn clamp_output_budget(model: &Model, context: &Context, options: Option<&mut StreamOptions>) {
    let Some(options) = options else {
        return;
    };
    let requested = options
        .max_tokens
        .or_else(|| default_request_max_tokens(model));
    let Some(requested) = requested else {
        return; // no default budget to clamp
    };
    if let Some(available) = output_room(model, context).filter(|room| requested > *room) {
        options.max_tokens = Some(available);
    }
}

/// The output room a request leaves under the model's combined input+output
/// ceiling: the window minus the estimated input ([`estimated_input_tokens`]).
/// `None` when the window is unknown, or when the input alone fills it: no
/// budget can save that request, so it stays as sent for the overflow
/// recovery arm.
pub(crate) fn output_room(model: &Model, context: &Context) -> Option<u64> {
    if model.context_window == 0 {
        return None;
    }
    let available = model
        .context_window
        .saturating_sub(estimated_input_tokens(context));
    (available > 0).then_some(available)
}

/// Start streaming a completion for `model` using provider-native options.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    let provider = prepare(model, &model.api)?;
    let mut options = options;
    clamp_output_budget(model, context, options.as_mut());
    Ok(provider.stream(model, context, options.as_ref()))
}

/// Await the final assistant message of a provider-native stream.
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub async fn complete(
    model: &Model,
    context: &Context,
    options: Option<StreamOptions>,
) -> Result<AssistantMessage, ProviderError> {
    let stream = stream(model, context, options)?;
    Ok(stream.result().await)
}

/// Start a streaming completion with unified reasoning options (`streamSimple`).
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessageEventStream, ProviderError> {
    let provider = prepare(model, &model.api)?;
    let mut options = options;
    // A `None` caller still gets the default output budget downstream
    // (`build_base_options` fills the model's max output), so
    // materialize the options to clamp that default too. The materialized
    // default builds the same request otherwise.
    let simple = options.get_or_insert_with(SimpleStreamOptions::default);
    clamp_output_budget(model, context, Some(&mut simple.base));
    Ok(provider.stream_simple(model, context, options.as_ref()))
}

/// Await the final assistant message of a simple stream (`completeSimple`).
///
/// # Errors
///
/// Returns `Err` when no API provider is registered for `model.api`.
pub async fn complete_simple(
    model: &Model,
    context: &Context,
    options: Option<SimpleStreamOptions>,
) -> Result<AssistantMessage, ProviderError> {
    let stream = stream_simple(model, context, options)?;
    Ok(stream.result().await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        AssistantContent, AssistantMessage, ImageContent, TextContent, ThinkingContent, ToolCall,
        ToolResultMessage, Usage, UserMessage, UserMessageContent, UserOrToolContent,
    };
    use serde_json::json;
    use serde_json::Map;

    fn test_model(context_window: u64, max_tokens: u64) -> Model {
        serde_json::from_value(json!({
            "id": "m", "name": "m", "api": "openai-completions", "provider": "p",
            "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": context_window, "maxTokens": max_tokens,
        }))
        .expect("test model")
    }

    fn text_context(chars: usize) -> Context {
        Context {
            system_prompt: None,
            messages: vec![crate::types::Message::User(UserMessage {
                content: UserMessageContent::Text("x".repeat(chars)),
                timestamp: 0,
                rest: Map::default(),
            })],
            tools: None,
        }
    }

    /// R8 failure modes: repeated text is counted once; a mutated string (or
    /// a colliding key holding different content) recomputes; growth is
    /// capped. Each test uses its own cache so the global one is untouched.
        #[test]
    fn text_cache_bounds_retained_bytes() {
        let cache = Mutex::new(HashMap::new());
        let large = "a".repeat(TEXT_CACHE_MAX_ENTRY_BYTES + 1);
        assert_eq!(text_chars_in(&large, &cache), (TEXT_CACHE_MAX_ENTRY_BYTES + 1) as u64);
        assert!(cache.lock().unwrap().is_empty(), "oversized texts must not be retained");
        for i in 0..40u32 {
            let text = format!("{i:04}{}", "x".repeat(32 * 1024));
            assert_eq!(text_chars_in(&text, &cache), text.chars().count() as u64);
        }
        let retained: usize = cache.lock().unwrap().values().map(|m| m.text.len()).sum();
        assert!(retained <= TEXT_CACHE_MAX_TOTAL_BYTES, "retained {retained}");
    }

#[test]
    fn text_chars_memoizes_and_recomputes_on_mutation() {
        let cache = Mutex::new(HashMap::new());
        let text = "r8-mémo".repeat(20);
        let expected = text.chars().count() as u64;
        assert_eq!(text_chars_in(&text, &cache), expected);
        assert_eq!(text_chars_in(&text, &cache), expected);
        assert_eq!(
            cache.lock().unwrap()[&text_key(&text)].serializations,
            1,
            "an unchanged text must be counted once"
        );
        let changed = format!("{text}!");
        assert_eq!(
            text_chars_in(&changed, &cache),
            changed.chars().count() as u64
        );
        assert_eq!(
            cache.lock().unwrap()[&text_key(&text)].serializations,
            1,
            "a different text must not overwrite the old memo"
        );
    }

    #[test]
    fn a_text_cache_collision_recomputes_from_content() {
        let cache = Mutex::new(HashMap::new());
        let key = text_key("collision-a");
        cache.lock().unwrap().insert(
            key,
            TextCharMemo {
                text: "collision-b".into(),
                chars: 999,
                serializations: 0,
            },
        );
        assert_eq!(
            text_chars_in("collision-a", &cache),
            "collision-a".chars().count() as u64
        );
        assert_eq!(cache.lock().unwrap()[&key].serializations, 1);
    }

    #[test]
    fn the_text_cache_stays_bounded() {
        let cache = Mutex::new(HashMap::new());
        for n in 0..TEXT_CHAR_CACHE_LIMIT + 50 {
            let text = format!("growth-{n}");
            assert_eq!(text_chars_in(&text, &cache), text.chars().count() as u64);
        }
        assert!(cache.lock().unwrap().len() <= TEXT_CHAR_CACHE_LIMIT);
    }

    #[test]
    fn the_estimate_counts_the_serialized_tool_schemas() {
        let tool: crate::types::Tool = serde_json::from_value(json!({
            "name": "lookup",
            "description": "x".repeat(1_600),
            "parameters": {"type": "object"}
        }))
        .expect("tool parses");
        let serialized = serde_json::to_string(&tool).expect("tool serializes");
        let mut context = text_context(3_000);
        context.tools = Some(vec![tool]);
        // The tool schema's serialized bytes plus its wire envelope join
        // the text under chars/4.
        assert_eq!(
            estimated_input_tokens(&context),
            (3_000 + 48 + serialized.chars().count() as u64).div_ceil(4)
        );
    }

    /// S3 failure modes: (1) every request re-serializes an unchanged
    /// schema; (2) a changed schema reuses the old size; (3) a cache key
    /// collision mixes two different schemas. The cache counts the actual
    /// serializations per schema key.
    #[test]
    fn an_unchanged_tool_schema_is_serialized_once_across_requests() {
        let tool: crate::types::Tool = serde_json::from_value(json!({
            "name": "memo-probe",
            "description": "d".repeat(800),
            "parameters": {"type": "object"}
        }))
        .expect("tool parses");
        let key = tool_key(&tool);
        let mut first_context = text_context(100);
        first_context.tools = Some(vec![tool.clone()]);
        let first = estimated_input_tokens(&first_context);
        assert_eq!(memo_serializations(key), 1);
        // A new request in the same turn builds a fresh Context with the
        // same immutable tools.
        let mut second_context = text_context(100);
        second_context.tools = Some(vec![tool.clone()]);
        assert_eq!(estimated_input_tokens(&second_context), first);
        assert_eq!(memo_serializations(key), 1);
        // A changed schema is a different key: its size is recomputed and
        // the clamp estimate changes with it.
        let mut changed = tool;
        changed.description = "d".repeat(1_600);
        let changed_key = tool_key(&changed);
        let mut third_context = text_context(100);
        third_context.tools = Some(vec![changed]);
        assert!(estimated_input_tokens(&third_context) > first);
        assert_eq!(memo_serializations(changed_key), 1);
        assert_eq!(memo_serializations(key), 1);
    }

    #[test]
    fn the_estimate_counts_raw_blocks_as_their_serialized_json() {
        // Raw blocks reach the prompt as text (`user_block_payload`'s
        // opaque arm), so their serialized bytes claim input room.
        let value = json!({"unmodeled": "y".repeat(4_000)});
        let serialized = serde_json::to_string(&value).expect("value serializes");
        let mut context = text_context(3_000);
        context
            .messages
            .push(crate::types::Message::User(UserMessage {
                content: UserMessageContent::Blocks(vec![UserOrToolContent::Raw(value)]),
                timestamp: 0,
                rest: Map::default(),
            }));
        assert_eq!(
            estimated_input_tokens(&context),
            (3_000 + serialized.chars().count() as u64).div_ceil(4)
        );
    }

    #[test]
    fn tool_schemas_shrink_the_room_the_clamp_leaves() {
        // A tool-carrying request the text-only estimate called
        // satisfiable now clamps: the schemas eat the output room. The
        // input must still fit the window — zero room leaves the budget
        // for the overflow recovery arm instead.
        let model = test_model(1_000, 40_000);
        let mut context = text_context(3_000); // 750 text tokens
        let tool: crate::types::Tool = serde_json::from_value(json!({
            "name": "lookup",
            "description": "x".repeat(400),
            "parameters": {"type": "object"}
        }))
        .expect("tool parses");
        let serialized = serde_json::to_string(&tool).expect("tool serializes");
        context.tools = Some(vec![tool]);
        let mut options = StreamOptions {
            max_tokens: Some(250),
            ..Default::default()
        };
        clamp_output_budget(&model, &context, Some(&mut options));
        // 250 exactly fit the 750-token text input; the schema's
        // serialized tokens leave less room than the budget requests,
        // so the budget clamps to exactly what is left.
        let room =
            1_000u64.saturating_sub((3_000 + 48 + serialized.chars().count() as u64).div_ceil(4));
        assert_eq!(options.max_tokens, Some(room));
        assert!(room > 0 && room < 250);
    }

    #[test]
    fn clamp_shrinks_an_unsatisfiable_output_budget() {
        // The live failure shape: an input estimate leaving less room than
        // the requested output budget.
        let model = test_model(1_000, 40_000);
        let context = text_context(3_000); // 750 estimated input tokens
        let mut options = StreamOptions {
            max_tokens: Some(400),
            ..Default::default()
        };
        clamp_output_budget(&model, &context, Some(&mut options));
        assert_eq!(options.max_tokens, Some(250));
    }

    #[test]
    fn clamp_resolves_the_default_budget_when_none_set() {
        // The main-loop shape: no explicit max_tokens, so the effective
        // request budget is the model's max output.
        let model = test_model(1_000, 40_000);
        let context = text_context(3_600); // 900 estimated input tokens
        let mut options = StreamOptions::default();
        clamp_output_budget(&model, &context, Some(&mut options));
        assert_eq!(options.max_tokens, Some(100));
    }

    #[test]
    fn satisfiable_requests_pass_through_unchanged() {
        let model = test_model(1_000, 40_000);
        let context = text_context(3_000); // 750 estimated input tokens
        let mut options = StreamOptions {
            max_tokens: Some(200),
            ..Default::default()
        };
        clamp_output_budget(&model, &context, Some(&mut options));
        assert_eq!(options.max_tokens, Some(200));
        // No explicit budget and the default fits: nothing materializes.
        let model = test_model(100_000, 4_096); // default request budget 4_096
        let mut options = StreamOptions::default();
        clamp_output_budget(&model, &context, Some(&mut options));
        assert_eq!(options.max_tokens, None);
    }

    #[test]
    fn clamp_takes_whatever_room_exists() {
        // A sub-floor budget still fits: the clamp honors exactly the room
        // the estimate leaves (250 room -> 250 requested output).
        let model = test_model(1_000, 40_000);
        let context = text_context(3_000); // 750 estimated input tokens
        let mut options = StreamOptions {
            max_tokens: Some(400),
            ..Default::default()
        };
        clamp_output_budget(&model, &context, Some(&mut options));
        assert_eq!(options.max_tokens, Some(250));
        // The input estimate fills the window: no budget can save the
        // request, so it stays as sent for the overflow recovery arm.
        let context = text_context(4_400); // 1,100 estimated input tokens
        let mut options = StreamOptions {
            max_tokens: Some(400),
            ..Default::default()
        };
        clamp_output_budget(&model, &context, Some(&mut options));
        assert_eq!(options.max_tokens, Some(400));
    }

    #[test]
    fn unknown_window_and_missing_options_leave_the_request_alone() {
        let model = test_model(0, 40_000);
        let mut options = StreamOptions {
            max_tokens: Some(400),
            ..Default::default()
        };
        clamp_output_budget(&model, &text_context(9_000), Some(&mut options));
        assert_eq!(options.max_tokens, Some(400));
        // A model declaring no max output sends no budget to clamp.
        let model = test_model(1_000, 0);
        let mut options = StreamOptions::default();
        clamp_output_budget(&model, &text_context(4_200), Some(&mut options));
        assert_eq!(options.max_tokens, None);
    }

    #[test]
    fn estimator_counts_text_thinking_tool_calls_and_images() {
        let context = Context {
            system_prompt: Some("1234".to_string()), // 1 token
            messages: vec![
                crate::types::Message::User(UserMessage {
                    content: UserMessageContent::Blocks(vec![
                        UserOrToolContent::Text(TextContent {
                            text: "12345678".to_string(), // 2 tokens
                            text_signature: None,
                            rest: Map::default(),
                        }),
                        UserOrToolContent::Image(ImageContent {
                            data: "QQ==".to_string(),
                            mime_type: "image/png".to_string(),
                            rest: Map::default(),
                        }), // 1,200 tokens
                    ]),
                    timestamp: 0,
                    rest: Map::default(),
                }),
                crate::types::Message::Assistant(AssistantMessage {
                    content: vec![
                        AssistantContent::Thinking(ThinkingContent {
                            thinking: "12345678".to_string(), // 2 tokens
                            thinking_signature: None,
                            redacted: None,
                            rest: Map::default(),
                        }),
                        AssistantContent::ToolCall(ToolCall {
                            id: "c".to_string(),
                            name: "bash".to_string(), // 5 chars
                            arguments: json!({"code": "ls"}).as_object().cloned().unwrap(),
                            // 12 chars
                            thought_signature: None,
                            rest: Map::default(),
                        }),
                    ],
                    api: "openai-completions".into(),
                    provider: "p".into(),
                    model: "m".into(),
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::default(),
                    stop_reason: crate::types::StopReason::Stop,
                    stop_reason_raw: None,
                    error_message: None,
                    timestamp: 0,
                    rest: Map::default(),
                }),
                crate::types::Message::ToolResult(ToolResultMessage {
                    tool_call_id: "c".to_string(),
                    tool_name: "bash".to_string(),
                    content: vec![UserOrToolContent::Text(TextContent {
                        text: "12345678".to_string(), // 2 tokens
                        text_signature: None,
                        rest: Map::default(),
                    })],
                    details: None,
                    is_error: false,
                    timestamp: 0,
                    rest: Map::default(),
                }),
            ],
            tools: None,
        };
        // 1 (system) + 2 + 1_200 + 2 + ceil((5 + 12) / 4) = 5 + 1_200 + 2
        assert_eq!(estimated_input_tokens(&context), 1 + 2 + 1_200 + 2 + 5 + 2);
    }
}
