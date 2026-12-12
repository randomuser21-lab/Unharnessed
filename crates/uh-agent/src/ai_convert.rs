//! Typed conversions between the loop's domain types and the shared
//! `uh_types::ai` wire types.
//!
//! The stream boundary used to bridge the two crates with
//! `serde_json::to_value` + `from_value` on **every** assistant message and
//! every delta, i.e. an allocation-heavy `serde_json::Value` tree per token.
//! These conversions are field-by-field: no intermediate `Value`, no
//! ambiguous wire shapes, and the fallible `expect` calls on provider data are
//! gone.
//!
//! Direction `uh_types::ai` -> `uh_agent` is expressed with `From` (the target
//! is local). The reverse direction cannot be a `From` impl because the
//! target `uh_types` type is foreign; `From<&Local> for Foreign` is allowed
//! because `&Local` is a fundamental local type, so the reverse conversions
//! take `&self` and clone the fields they need.
//!
//! Both sides carry `rest` catch-alls (a `#[serde(flatten)]` map) so a field
//! neither crate models — a provider's extra block or message key — survives
//! the crossing unchanged instead of being dropped at every conversion.

use serde_json::Value;
use uh_types::ai;
use uh_types::JsonMap;

use crate::stream::{AssistantMessageEvent, ToolDefinition};
use crate::types::{
    AssistantContent, AssistantMessage, AssistantMessageDiagnostic, ImageContent, Message, Model,
    StopReason, ThinkingContent, ThinkingLevel, ToolCall, ToolResultContent, ToolResultMessage,
    Usage, UsageCost, UserContent, UserMessage, UserPart,
};

/// The loop timestamps are `i64`; the wire type is `u64`. A value outside
/// `i64` is clamped instead of panicking on provider data (the old
/// `from_value` would have failed the whole conversion and the hot-path
/// `expect` would have panicked).
fn ts(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn back_ts(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn idx(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn number(value: f64) -> Value {
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// Agent-to-wire conversion failure: the wire `ToolCall.arguments` is a JSON
/// object (`JsonMap`), so a non-object agent-side value cannot cross without
/// erasing its shape. Surface it instead of silently substituting `{}`.
#[derive(Debug, Clone, PartialEq)]
pub enum ConversionError {
    /// Tool-call arguments were not a JSON object.
    NonObjectToolArguments {
        /// Name of the tool whose call carried the non-object arguments.
        tool_name: String,
        /// The offending arguments value, preserved for the error message.
        arguments: Value,
    },
}

impl std::fmt::Display for ConversionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonObjectToolArguments {
                tool_name,
                arguments,
            } => write!(
                f,
                "tool call arguments for tool \"{tool_name}\" must be a JSON object, received: {arguments}"
            ),
        }
    }
}

impl std::error::Error for ConversionError {}

// ---------------------------------------------------------------------------
// Usage / stop reasons / thinking levels
// ---------------------------------------------------------------------------

impl From<ai::UsageCost> for UsageCost {
    fn from(value: ai::UsageCost) -> Self {
        Self {
            input: value.input.as_f64(),
            output: value.output.as_f64(),
            cache_read: value.cache_read.as_f64(),
            cache_write: value.cache_write.as_f64(),
            total: value.total.as_f64(),
        }
    }
}

impl From<&UsageCost> for ai::UsageCost {
    fn from(value: &UsageCost) -> Self {
        Self {
            input: value.input.into(),
            output: value.output.into(),
            cache_read: value.cache_read.into(),
            cache_write: value.cache_write.into(),
            total: value.total.into(),
        }
    }
}

impl From<ai::ModelCost> for UsageCost {
    fn from(value: ai::ModelCost) -> Self {
        Self {
            input: value.input.as_f64(),
            output: value.output.as_f64(),
            cache_read: value.cache_read.as_f64(),
            cache_write: value.cache_write.as_f64(),
            total: 0.0,
        }
    }
}

impl From<&UsageCost> for ai::ModelCost {
    fn from(value: &UsageCost) -> Self {
        Self {
            input: value.input.into(),
            output: value.output.into(),
            cache_read: value.cache_read.into(),
            cache_write: value.cache_write.into(),
        }
    }
}

impl From<ai::Usage> for Usage {
    fn from(value: ai::Usage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            total_tokens: value.total_tokens,
            cost: value.cost.into(),
        }
    }
}

impl From<&Usage> for ai::Usage {
    fn from(value: &Usage) -> Self {
        Self {
            input: value.input,
            output: value.output,
            cache_read: value.cache_read,
            cache_write: value.cache_write,
            total_tokens: value.total_tokens,
            cost: (&value.cost).into(),
        }
    }
}

impl From<ai::StopReason> for StopReason {
    fn from(value: ai::StopReason) -> Self {
        match value {
            ai::StopReason::Stop => Self::Stop,
            ai::StopReason::Length => Self::Length,
            ai::StopReason::ToolUse => Self::ToolUse,
            ai::StopReason::Error => Self::Error,
            ai::StopReason::Aborted => Self::Aborted,
            // Un-modeled provider reason (uh-types keeps it lenient so a
            // foreign session row never fails): the turn still ended, so map
            // to the neutral completed form rather than inventing a failure
            // - the raw string rides in the assistant row's
            // `stop_reason_raw` when the producer set it.
            ai::StopReason::Unknown => Self::Stop,
        }
    }
}

impl From<ai::DoneStopReason> for StopReason {
    fn from(value: ai::DoneStopReason) -> Self {
        match value {
            ai::DoneStopReason::Stop => Self::Stop,
            ai::DoneStopReason::Length => Self::Length,
            ai::DoneStopReason::ToolUse => Self::ToolUse,
        }
    }
}

impl From<ai::ErrorStopReason> for StopReason {
    fn from(value: ai::ErrorStopReason) -> Self {
        match value {
            ai::ErrorStopReason::Aborted => Self::Aborted,
            ai::ErrorStopReason::Error => Self::Error,
        }
    }
}

impl From<StopReason> for ai::StopReason {
    fn from(value: StopReason) -> Self {
        match value {
            StopReason::Stop => Self::Stop,
            StopReason::Length => Self::Length,
            StopReason::ToolUse => Self::ToolUse,
            StopReason::Error => Self::Error,
            StopReason::Aborted => Self::Aborted,
        }
    }
}

impl From<ai::ModelThinkingLevel> for ThinkingLevel {
    fn from(value: ai::ModelThinkingLevel) -> Self {
        match value {
            ai::ModelThinkingLevel::Off => Self::Off,
            ai::ModelThinkingLevel::Minimal => Self::Minimal,
            ai::ModelThinkingLevel::Low => Self::Low,
            ai::ModelThinkingLevel::Medium => Self::Medium,
            ai::ModelThinkingLevel::High => Self::High,
            ai::ModelThinkingLevel::Xhigh => Self::Xhigh,
            ai::ModelThinkingLevel::Max => Self::Max,
        }
    }
}

impl From<ThinkingLevel> for ai::ModelThinkingLevel {
    fn from(value: ThinkingLevel) -> Self {
        match value {
            ThinkingLevel::Off => Self::Off,
            ThinkingLevel::Minimal => Self::Minimal,
            ThinkingLevel::Low => Self::Low,
            ThinkingLevel::Medium => Self::Medium,
            ThinkingLevel::High => Self::High,
            ThinkingLevel::Xhigh => Self::Xhigh,
            ThinkingLevel::Max => Self::Max,
        }
    }
}

// ---------------------------------------------------------------------------
// Content blocks
// ---------------------------------------------------------------------------

impl From<ai::TextContent> for crate::types::TextContent {
    fn from(value: ai::TextContent) -> Self {
        Self {
            text: value.text,
            text_signature: value.text_signature,
            rest: value.rest,
        }
    }
}

impl From<&crate::types::TextContent> for ai::TextContent {
    fn from(value: &crate::types::TextContent) -> Self {
        Self {
            text: value.text.clone(),
            text_signature: value.text_signature.clone(),
            rest: value.rest.clone(),
        }
    }
}

impl From<ai::ThinkingContent> for ThinkingContent {
    fn from(value: ai::ThinkingContent) -> Self {
        Self {
            thinking: value.thinking,
            thinking_signature: value.thinking_signature,
            redacted: value.redacted,
            rest: value.rest,
        }
    }
}

impl From<&ThinkingContent> for ai::ThinkingContent {
    fn from(value: &ThinkingContent) -> Self {
        Self {
            thinking: value.thinking.clone(),
            thinking_signature: value.thinking_signature.clone(),
            redacted: value.redacted,
            rest: value.rest.clone(),
        }
    }
}

impl From<ai::ImageContent> for ImageContent {
    fn from(value: ai::ImageContent) -> Self {
        Self {
            data: value.data,
            mime_type: value.mime_type,
            rest: value.rest,
        }
    }
}

impl From<&ImageContent> for ai::ImageContent {
    fn from(value: &ImageContent) -> Self {
        Self {
            data: value.data.clone(),
            mime_type: value.mime_type.clone(),
            rest: value.rest.clone(),
        }
    }
}

impl From<ai::ToolCall> for ToolCall {
    fn from(value: ai::ToolCall) -> Self {
        Self {
            id: value.id,
            name: value.name,
            arguments: Value::Object(value.arguments),
            thought_signature: value.thought_signature,
            rest: value.rest,
        }
    }
}

impl TryFrom<&ToolCall> for ai::ToolCall {
    type Error = ConversionError;

    fn try_from(value: &ToolCall) -> Result<Self, Self::Error> {
        let Value::Object(map) = &value.arguments else {
            return Err(ConversionError::NonObjectToolArguments {
                tool_name: value.name.clone(),
                arguments: value.arguments.clone(),
            });
        };
        Ok(Self {
            id: value.id.clone(),
            name: value.name.clone(),
            arguments: map.clone(),
            thought_signature: value.thought_signature.clone(),
            rest: value.rest.clone(),
        })
    }
}

impl From<ai::AssistantContentBlock> for AssistantContent {
    fn from(value: ai::AssistantContentBlock) -> Self {
        match value {
            ai::AssistantContentBlock::Text(text) => Self::Text(text.into()),
            ai::AssistantContentBlock::Thinking(thinking) => Self::Thinking(thinking.into()),
            ai::AssistantContentBlock::ToolCall(call) => Self::ToolCall(call.into()),
            // Un-modeled block (uh-types keeps it lenient so a foreign
            // session row never fails): the runtime surface only models
            // text/thinking/tool-call, so degrade to a text block carrying
            // the block's verbatim JSON - lossy in shape, lossless in
            // payload; the original block survives in the session store
            // (uh-types is the storage surface, this the runtime surface).
            ai::AssistantContentBlock::Raw(value) => Self::Text(crate::types::TextContent {
                text: value.to_string(),
                text_signature: None,
                rest: JsonMap::new(),
            }),
        }
    }
}

impl TryFrom<&AssistantContent> for ai::AssistantContentBlock {
    type Error = ConversionError;

    fn try_from(value: &AssistantContent) -> Result<Self, Self::Error> {
        Ok(match value {
            AssistantContent::Text(text) => Self::Text(text.into()),
            AssistantContent::Thinking(thinking) => Self::Thinking(thinking.into()),
            AssistantContent::ToolCall(call) => Self::ToolCall(ai::ToolCall::try_from(call)?),
        })
    }
}

/// The keys of `raw` that the modeled block does not read: they become the
/// block's `rest` catch-all, so a bare block converted through its payload
/// keeps the fields this crate does not model.
fn raw_rest(raw: &Value, known: &[&str]) -> JsonMap {
    let Some(map) = raw.as_object() else {
        return JsonMap::new();
    };
    map.iter()
        .filter(|(key, _)| !known.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Map one wire block to its agent-side part. Modeled blocks convert
/// directly; a `Raw` block is first read through the wire type's
/// `text()`/`image()` helpers (bare `{"text": ...}` / `{"data": ...}`
/// blocks written without a `type` tag still carry their payload), and any
/// other shape is preserved verbatim as [`UserPart::Raw`] instead of being
/// silently dropped.
fn user_block(value: ai::UserContentBlock) -> UserPart {
    match value {
        ai::UserContentBlock::Text(text) => UserPart::Text(text.into()),
        ai::UserContentBlock::Image(image) => UserPart::Image(image.into()),
        ai::UserContentBlock::Raw(raw) => {
            let block = ai::UserContentBlock::Raw(raw.clone());
            if let Some(text) = block.text() {
                let text_signature = raw
                    .get("textSignature")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                UserPart::Text(crate::types::TextContent {
                    text: text.to_owned(),
                    text_signature,
                    rest: raw_rest(&raw, &["type", "text", "textSignature"]),
                })
            } else if let Some((data, mime_type)) = block.image() {
                UserPart::Image(ImageContent {
                    data: data.to_owned(),
                    mime_type: mime_type.to_owned(),
                    rest: raw_rest(&raw, &["type", "data", "mimeType"]),
                })
            } else {
                UserPart::Raw(raw)
            }
        }
    }
}

impl From<ai::UserContent> for UserContent {
    fn from(value: ai::UserContent) -> Self {
        match value {
            ai::UserContent::Text(text) => Self::Text(text),
            ai::UserContent::Blocks(blocks) => {
                Self::Parts(blocks.into_iter().map(user_block).collect())
            }
        }
    }
}

impl From<&UserContent> for ai::UserContent {
    fn from(value: &UserContent) -> Self {
        match value {
            UserContent::Text(text) => Self::Text(text.clone()),
            UserContent::Parts(parts) => Self::Blocks(
                parts
                    .iter()
                    .map(|part| match part {
                        UserPart::Text(text) => ai::UserContentBlock::Text(text.into()),
                        UserPart::Image(image) => ai::UserContentBlock::Image(image.into()),
                        UserPart::Raw(raw) => ai::UserContentBlock::Raw(raw.clone()),
                    })
                    .collect(),
            ),
        }
    }
}

impl From<ai::UserMessage> for UserMessage {
    fn from(value: ai::UserMessage) -> Self {
        Self {
            content: value.content.into(),
            timestamp: ts(value.timestamp),
            rest: value.rest,
        }
    }
}

impl From<&UserMessage> for ai::UserMessage {
    fn from(value: &UserMessage) -> Self {
        Self {
            content: (&value.content).into(),
            timestamp: back_ts(value.timestamp),
            rest: value.rest.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Diagnostics (rare; manual field mapping keeps even this path Value-free)
// ---------------------------------------------------------------------------

fn diagnostic_error_to_value(error: &ai::DiagnosticErrorInfo) -> Value {
    let mut map = error.rest.clone();
    if let Some(name) = &error.name {
        map.insert("name".into(), Value::String(name.clone()));
    }
    map.insert("message".into(), Value::String(error.message.clone()));
    if let Some(stack) = &error.stack {
        map.insert("stack".into(), Value::String(stack.clone()));
    }
    if let Some(code) = &error.code {
        map.insert(
            "code".into(),
            match code {
                ai::DiagnosticCode::Str(text) => Value::String(text.clone()),
                ai::DiagnosticCode::Num(value) => number(value.as_f64()),
            },
        );
    }
    Value::Object(map)
}

fn diagnostic_error_from_value(value: &Value) -> Option<ai::DiagnosticErrorInfo> {
    // The wire's diagnostic error is a typed object, while the loop's own
    // helper (`assistant_message_diagnostic`) writes the formatted error as a
    // plain string. Read the string (and any other scalar) through `message`
    // instead of dropping the only text the diagnostic carries.
    let Value::Object(map) = value else {
        return match value {
            Value::Null => None,
            Value::String(text) => Some(ai::DiagnosticErrorInfo {
                name: None,
                message: text.clone(),
                stack: None,
                code: None,
                rest: JsonMap::new(),
            }),
            other => Some(ai::DiagnosticErrorInfo {
                name: None,
                message: other.to_string(),
                stack: None,
                code: None,
                rest: JsonMap::new(),
            }),
        };
    };
    let message = map.get("message")?.as_str()?.to_owned();
    let name = map.get("name").and_then(Value::as_str).map(str::to_owned);
    let stack = map.get("stack").and_then(Value::as_str).map(str::to_owned);
    let code = match map.get("code") {
        Some(Value::String(text)) => Some(ai::DiagnosticCode::Str(text.clone())),
        Some(value) => value
            .as_f64()
            .map(|value| ai::DiagnosticCode::Num(value.into())),
        None => None,
    };
    let mut rest = map.clone();
    for key in ["name", "message", "stack", "code"] {
        rest.remove(key);
    }
    Some(ai::DiagnosticErrorInfo {
        name,
        message,
        stack,
        code,
        rest,
    })
}

impl From<ai::AssistantMessageDiagnostic> for AssistantMessageDiagnostic {
    fn from(value: ai::AssistantMessageDiagnostic) -> Self {
        Self {
            kind: value.type_,
            timestamp: ts(value.timestamp),
            error: value.error.as_ref().map(diagnostic_error_to_value),
            details: value.details.map(Value::Object),
        }
    }
}

impl From<&AssistantMessageDiagnostic> for ai::AssistantMessageDiagnostic {
    fn from(value: &AssistantMessageDiagnostic) -> Self {
        Self {
            type_: value.kind.clone(),
            timestamp: back_ts(value.timestamp),
            error: value.error.as_ref().and_then(diagnostic_error_from_value),
            details: match &value.details {
                Some(Value::Object(map)) => Some(map.clone()),
                _ => None,
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

impl From<ai::AssistantMessage> for AssistantMessage {
    fn from(value: ai::AssistantMessage) -> Self {
        Self {
            content: value.content.into_iter().map(Into::into).collect(),
            api: value.api,
            provider: value.provider,
            model: value.model,
            response_model: value.response_model,
            response_id: value.response_id,
            diagnostics: value
                .diagnostics
                .map(|items| items.into_iter().map(Into::into).collect()),
            usage: value.usage.into(),
            stop_reason: value.stop_reason.into(),
            stop_reason_raw: value.stop_reason_raw,
            error_message: value.error_message,
            timestamp: ts(value.timestamp),
            rest: value.rest,
        }
    }
}

impl TryFrom<&AssistantMessage> for ai::AssistantMessage {
    type Error = ConversionError;

    fn try_from(value: &AssistantMessage) -> Result<Self, Self::Error> {
        Ok(Self {
            content: value
                .content
                .iter()
                .map(ai::AssistantContentBlock::try_from)
                .collect::<Result<Vec<_>, _>>()?,
            api: value.api.clone(),
            provider: value.provider.clone(),
            model: value.model.clone(),
            response_model: value.response_model.clone(),
            response_id: value.response_id.clone(),
            diagnostics: value
                .diagnostics
                .as_ref()
                .map(|items| items.iter().map(Into::into).collect::<Vec<_>>()),
            usage: (&value.usage).into(),
            stop_reason: value.stop_reason.into(),
            stop_reason_raw: value.stop_reason_raw.clone(),
            error_message: value.error_message.clone(),
            timestamp: back_ts(value.timestamp),
            rest: value.rest.clone(),
        })
    }
}

impl From<ai::ToolResultMessage> for ToolResultMessage {
    fn from(value: ai::ToolResultMessage) -> Self {
        Self {
            tool_call_id: value.tool_call_id,
            tool_name: value.tool_name,
            content: value
                .content
                .into_iter()
                .map(|block| match user_block(block) {
                    UserPart::Text(text) => ToolResultContent::Text(text),
                    UserPart::Image(image) => ToolResultContent::Image(image),
                    UserPart::Raw(raw) => ToolResultContent::Raw(raw),
                })
                .collect(),
            details: value.details,
            is_error: value.is_error,
            timestamp: ts(value.timestamp),
            rest: value.rest,
        }
    }
}

impl From<&ToolResultMessage> for ai::ToolResultMessage {
    fn from(value: &ToolResultMessage) -> Self {
        Self {
            tool_call_id: value.tool_call_id.clone(),
            tool_name: value.tool_name.clone(),
            content: value
                .content
                .iter()
                .map(|content| match content {
                    ToolResultContent::Text(text) => ai::UserContentBlock::Text(text.into()),
                    ToolResultContent::Image(image) => ai::UserContentBlock::Image(image.into()),
                    ToolResultContent::Raw(raw) => ai::UserContentBlock::Raw(raw.clone()),
                })
                .collect(),
            details: value.details.clone(),
            is_error: value.is_error,
            timestamp: back_ts(value.timestamp),
            rest: value.rest.clone(),
        }
    }
}

impl From<ai::Message> for Message {
    fn from(value: ai::Message) -> Self {
        match value {
            ai::Message::User(user) => Self::User(user.into()),
            ai::Message::Assistant(assistant) => Self::Assistant(assistant.into()),
            ai::Message::ToolResult(result) => Self::ToolResult(result.into()),
            // Un-modeled role row (uh-types keeps it lenient so a foreign
            // session file never fails): the runtime Message surface only
            // models user/assistant/tool-result, so carry the row verbatim
            // as user text - visible in the transcript, payload lossless;
            // the original row survives in the session store.
            ai::Message::Raw(value) => Self::User(crate::types::UserMessage {
                content: crate::types::UserContent::Text(value.to_string()),
                timestamp: value
                    .get("timestamp")
                    .and_then(serde_json::Value::as_i64)
                    .unwrap_or(0),
                rest: JsonMap::new(),
            }),
        }
    }
}

impl TryFrom<&Message> for ai::Message {
    type Error = ConversionError;

    fn try_from(value: &Message) -> Result<Self, Self::Error> {
        Ok(match value {
            Message::User(user) => Self::User(user.into()),
            Message::Assistant(assistant) => {
                Self::Assistant(ai::AssistantMessage::try_from(assistant)?)
            }
            Message::ToolResult(result) => Self::ToolResult(result.into()),
        })
    }
}

// ---------------------------------------------------------------------------
// Models, tools, and stream events
// ---------------------------------------------------------------------------

impl From<ai::Model> for Model {
    fn from(value: ai::Model) -> Self {
        Self {
            id: value.id,
            name: value.name,
            api: value.api,
            provider: value.provider,
            base_url: value.base_url,
            reasoning: value.reasoning,
            cost: value.cost.into(),
            context_window: value.context_window,
            max_tokens: value.max_tokens,
        }
    }
}

/// Build the wire model from the agent-side descriptor, supplying every
/// field the agent `Model` does not carry explicitly.
///
/// The agent `Model` is a minimal loop descriptor: it has no
/// `thinking_level_map`, `input`, `featured`, `headers`, or `compat`. The
/// former blanket `From<&Model> for ai::Model` silently zeroed those fields
/// (`None`/empty), so a model converted that way reached providers with its
/// thinking-level map, input modalities, featured flag, headers, and compat
/// overrides stripped. Callers that need a wire model must now pass those
/// fields explicitly, so `None`/empty here is a deliberate choice made at
/// the call site rather than a silent default.
#[must_use]
pub fn wire_model_from_agent_model(
    value: &Model,
    thinking_level_map: Option<ai::ThinkingLevelMap>,
    input: Vec<ai::ModelInput>,
    featured: Option<bool>,
    headers: Option<std::collections::BTreeMap<String, String>>,
    compat: Option<ai::ModelCompat>,
) -> ai::Model {
    ai::Model {
        id: value.id.clone(),
        name: value.name.clone(),
        api: value.api.clone(),
        provider: value.provider.clone(),
        base_url: value.base_url.clone(),
        reasoning: value.reasoning,
        thinking_level_map,
        input,
        cost: (&value.cost).into(),
        context_window: value.context_window,
        max_tokens: value.max_tokens,
        featured,
        headers,
        compat,
    }
}

impl From<ai::Tool> for ToolDefinition {
    fn from(value: ai::Tool) -> Self {
        Self {
            name: value.name,
            description: value.description,
            parameters: value.parameters,
        }
    }
}

impl From<&ToolDefinition> for ai::Tool {
    fn from(value: &ToolDefinition) -> Self {
        Self {
            name: value.name.clone(),
            description: value.description.clone(),
            parameters: value.parameters.clone(),
        }
    }
}

/// Convert an owned wire stream event into the loop's event shape without any
/// intermediate `serde_json::Value`. This is the per-token hot path: every
/// field — including the whole accumulating partial message and each delta —
/// is moved out of `event`, so no copy of the partial is made here.
#[must_use]
pub fn stream_event_from_ai(event: ai::AssistantMessageEvent) -> Option<AssistantMessageEvent> {
    use crate::stream::AssistantMessageEvent as Out;
    use ai::AssistantMessageEvent as In;
    Some(match event {
        In::Start { partial } => Out::Start {
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::TextStart {
            content_index,
            partial,
        } => Out::TextStart {
            content_index: idx(content_index),
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::TextDelta {
            content_index,
            delta,
            partial,
        } => Out::TextDelta {
            content_index: idx(content_index),
            delta,
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::TextEnd {
            content_index,
            content,
            partial,
        } => Out::TextEnd {
            content_index: idx(content_index),
            content,
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::ThinkingStart {
            content_index,
            partial,
        } => Out::ThinkingStart {
            content_index: idx(content_index),
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::ThinkingDelta {
            content_index,
            delta,
            partial,
        } => Out::ThinkingDelta {
            content_index: idx(content_index),
            delta,
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::ThinkingEnd {
            content_index,
            partial,
            ..
        } => Out::ThinkingEnd {
            content_index: idx(content_index),
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::ToolcallStart {
            content_index,
            partial,
        } => Out::ToolCallStart {
            content_index: idx(content_index),
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::ToolcallDelta {
            content_index,
            delta,
            partial,
        } => Out::ToolCallDelta {
            content_index: idx(content_index),
            delta,
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::ToolcallEnd {
            content_index,
            tool_call,
            partial,
        } => Out::ToolCallEnd {
            content_index: idx(content_index),
            tool_call: tool_call.into(),
            partial: AssistantMessage::from(ai::AssistantMessage::from(partial)),
        },
        In::Done { reason, message } => Out::Done {
            reason: reason.into(),
            message: AssistantMessage::from(message),
        },
        In::Error { reason, error } => Out::Error {
            reason: reason.into(),
            error: AssistantMessage::from(error),
        },
    })
}

/// Borrowed adapter for callers that only hold a wire event by reference
/// (wire-shape tests and host-side inspection). The production stream pump
/// uses [`stream_event_from_ai`] with the event it already owns, so this copy
/// is never on the per-token path.
#[must_use]
pub fn stream_event_from_ai_ref(
    event: &ai::AssistantMessageEvent,
) -> Option<AssistantMessageEvent> {
    stream_event_from_ai(event.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::assistant_message_diagnostic;

    /// The wire catch-alls carry the fields neither crate models (a
    /// provider's extra block or message key). They must cross in both
    /// directions: the conversions used to rebuild every block and message
    /// with an empty `rest`, so reading a message off the wire and handing it
    /// back dropped those keys.
    #[test]
    fn wire_catch_all_fields_survive_both_directions() {
        let wire: ai::AssistantMessage = serde_json::from_value(serde_json::json!({
            "content": [{
                "type": "text",
                "text": "hi",
                "cacheControl": { "ttl": 60 }
            }],
            "api": "openai-completions",
            "provider": "test",
            "model": "m",
            "usage": {
                "input": 0,
                "output": 0,
                "cacheRead": 0,
                "cacheWrite": 0,
                "totalTokens": 0,
                "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
            },
            "stopReason": "stop",
            "timestamp": 0,
            "providerExtra": { "region": "eu" }
        }))
        .expect("wire message");

        let agent = AssistantMessage::from(wire);
        assert_eq!(
            agent.rest.get("providerExtra"),
            Some(&serde_json::json!({ "region": "eu" }))
        );
        let AssistantContent::Text(text) = &agent.content[0] else {
            panic!("a text block");
        };
        assert_eq!(
            text.rest.get("cacheControl"),
            Some(&serde_json::json!({ "ttl": 60 }))
        );

        let back = ai::AssistantMessage::try_from(&agent).expect("wire conversion");
        assert_eq!(
            back.rest.get("providerExtra"),
            Some(&serde_json::json!({ "region": "eu" }))
        );
        let ai::AssistantContentBlock::Text(text) = &back.content[0] else {
            panic!("a text block");
        };
        assert_eq!(
            text.rest.get("cacheControl"),
            Some(&serde_json::json!({ "ttl": 60 }))
        );
    }

    /// A bare text block (no `type` tag) read through its payload keeps the
    /// keys the modeled block does not read instead of dropping them.
    #[test]
    fn a_bare_text_block_keeps_its_unmodeled_keys() {
        let wire = ai::UserContent::Blocks(vec![ai::UserContentBlock::Raw(serde_json::json!({
            "text": "hi",
            "fromCache": true
        }))]);
        let UserContent::Parts(parts) = UserContent::from(wire) else {
            panic!("parts");
        };
        let UserPart::Text(text) = &parts[0] else {
            panic!("a text part");
        };
        assert_eq!(text.rest.get("fromCache"), Some(&serde_json::json!(true)));
    }

    /// The loop's own diagnostic helper (`assistant_message_diagnostic`)
    /// stores the formatted error as a plain JSON string, while the wire
    /// diagnostic error is a typed object. The text must cross as that
    /// object's `message` instead of being dropped by the conversion.
    #[test]
    fn a_string_diagnostic_error_reaches_the_wire() {
        let error = anyhow::anyhow!("provider exploded");
        let diagnostic = assistant_message_diagnostic("provider_stream_failure", &error, None);
        let wire = ai::AssistantMessageDiagnostic::from(&diagnostic);
        assert_eq!(
            wire.error.as_ref().map(|error| error.message.as_str()),
            Some("provider exploded")
        );
    }
}
