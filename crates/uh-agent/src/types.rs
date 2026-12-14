//! Domain types for the agent loop, mirroring the TS reference
//! (`packages/agent/src/types.ts` and its AI message types).
//!
//! Serde field names use camelCase so serialized messages match the TS wire
//! format exactly (important for the proxy protocol and session JSONL parity).

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use uh_types::JsonMap;

use crate::abort::AbortSignal;
use crate::BoxFut;

/// Thinking/reasoning level for models that support it (see `types.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

/// TS `ServiceTier` (pi-ai): the requested provider service tier. The
/// wire names match the shared AI package's (serde lowercase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    Auto,
    Default,
    Flex,
    Scale,
    Priority,
}

/// How tool calls from one assistant message are executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolExecutionMode {
    /// Prepare, execute, and finalize each call before the next starts.
    Sequential,
    /// Preflight sequentially, execute allowed calls concurrently.
    #[default]
    Parallel,
}

/// Why an assistant response stopped, mirroring the TS `StopReason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    #[serde(rename = "stop")]
    Stop,
    #[serde(rename = "length")]
    Length,
    #[serde(rename = "toolUse")]
    ToolUse,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "aborted")]
    Aborted,
}

/// Text content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextContent {
    pub text: String,
    /// e.g. `OpenAI` responses message metadata (legacy id or `TextSignatureV1` JSON).
    #[serde(
        rename = "textSignature",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub text_signature: Option<String>,
    /// Catch-all for wire fields this type does not model, kept so a block
    /// survives a wire round-trip unchanged (TS spreads the raw block).
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Thinking/reasoning content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThinkingContent {
    pub thinking: String,
    #[serde(
        rename = "thinkingSignature",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_signature: Option<String>,
    /// True when safety filters redacted the thinking; the opaque payload lives
    /// in `thinking_signature` so it can be passed back to the API.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
    /// Catch-all for wire fields this type does not model.
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Base64-encoded image content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageContent {
    /// Base64 encoded image data.
    pub data: String,
    /// e.g. "image/jpeg", "image/png".
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    /// Catch-all for wire fields this type does not model.
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// A content block emitted by an assistant message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AssistantContent {
    Text(TextContent),
    Thinking(ThinkingContent),
    ToolCall(ToolCall),
}

/// A tool-call content block (TS `AgentToolCall`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Must be a JSON object; kept as `Value` like the TS `Record<string, any>`.
    pub arguments: serde_json::Value,
    /// Google-specific: opaque signature for reusing thought context.
    #[serde(
        rename = "thoughtSignature",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub thought_signature: Option<String>,
    /// Catch-all for wire fields this type does not model.
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Token and cost usage for one assistant message.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UsageCost {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(rename = "cacheRead", default)]
    pub cache_read: f64,
    #[serde(rename = "cacheWrite", default)]
    pub cache_write: f64,
    #[serde(default)]
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(rename = "cacheRead", default)]
    pub cache_read: u64,
    #[serde(rename = "cacheWrite", default)]
    pub cache_write: u64,
    #[serde(rename = "totalTokens", default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cost: UsageCost,
}

impl Usage {
    #[must_use]
    pub const fn zero() -> Self {
        Usage {
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 0,
            cost: UsageCost {
                input: 0.0,
                output: 0.0,
                cache_read: 0.0,
                cache_write: 0.0,
                total: 0.0,
            },
        }
    }
}

/// One entry in an assistant message's redacted diagnostics list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessageDiagnostic {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

/// Mirrors the TS `createAssistantMessageDiagnostic`.
pub fn assistant_message_diagnostic(
    kind: impl Into<String>,
    error: &anyhow::Error,
    details: Option<serde_json::Value>,
) -> AssistantMessageDiagnostic {
    AssistantMessageDiagnostic {
        kind: kind.into(),
        timestamp: crate::now_ms(),
        error: Some(serde_json::Value::String(format!("{error:#}"))),
        details,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserMessage {
    #[serde(default)]
    pub content: UserContent,
    #[serde(default)]
    pub timestamp: i64,
    /// Catch-all for wire fields this message does not model.
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Parts(Vec<UserPart>),
}

impl Default for UserContent {
    fn default() -> Self {
        UserContent::Text(String::new())
    }
}

/// One block of a multi-part user message.
///
/// Blocks that are not a well-formed `text`/`image` block are preserved
/// verbatim as [`UserPart::Raw`] (mirroring the wire-side
/// `uh_types::ai::UserContentBlock::Raw` catch-all) instead of failing the
/// whole message decode or being dropped at the wire boundary. Serialized
/// verbatim for `Raw`; the modeled variants use the derived tagged form.
#[derive(Debug, Clone, PartialEq)]
pub enum UserPart {
    Text(TextContent),
    Image(ImageContent),
    /// Un-modeled block, preserved verbatim.
    Raw(serde_json::Value),
}

/// Serialize a modeled block as its flat wire object: the `type` tag first,
/// then the content fields (the order the derived tagged form produces).
fn serialize_tagged_block<T: Serialize, S: serde::Serializer>(
    tag: &str,
    content: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = serde_json::to_value(content)
        .map_err(|e| <S::Error as serde::ser::Error>::custom(e.to_string()))?;
    let serde_json::Value::Object(entries) = value else {
        return Err(<S::Error as serde::ser::Error>::custom(
            "content block must serialize to an object",
        ));
    };
    let mut map = serde_json::Map::with_capacity(entries.len() + 1);
    map.insert(
        "type".to_string(),
        serde_json::Value::String(tag.to_string()),
    );
    // Entries move in after the tag, but an entry carrying the tag key
    // itself (a `rest` field named "type") must not overwrite it.
    for (key, value) in entries {
        if key != "type" {
            map.insert(key, value);
        }
    }
    serde_json::Value::Object(map).serialize(serializer)
}

/// Decode a modeled block's content from its raw object without its `type`
/// tag (filtered out, as the derived tagged form consumed it).
fn decode_block_content<T: serde::de::DeserializeOwned>(
    raw: &serde_json::Map<String, serde_json::Value>,
) -> Result<T, serde_json::Error> {
    T::deserialize(serde::de::value::MapDeserializer::new(
        raw.iter()
            .filter(|(key, _)| key.as_str() != "type")
            .map(|(key, value)| (key.as_str(), value)),
    ))
}

impl Serialize for UserPart {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serialize_tagged_block("text", text, serializer),
            Self::Image(image) => serialize_tagged_block("image", image, serializer),
            Self::Raw(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for UserPart {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let tag = value.get("type").and_then(serde_json::Value::as_str);
        let decoded = match tag {
            Some("text") => value
                .as_object()
                .and_then(|raw| decode_block_content::<TextContent>(raw).ok())
                .map(Self::Text),
            Some("image") => value
                .as_object()
                .and_then(|raw| decode_block_content::<ImageContent>(raw).ok())
                .map(Self::Image),
            _ => None,
        };
        Ok(decoded.unwrap_or(Self::Raw(value)))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    pub content: Vec<AssistantContent>,
    #[serde(default)]
    pub api: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    /// Concrete `chunk.model` when different from the requested model.
    #[serde(
        rename = "responseModel",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub response_model: Option<String>,
    /// Provider-specific response/message identifier when exposed.
    #[serde(
        rename = "responseId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<AssistantMessageDiagnostic>>,
    pub usage: Usage,
    #[serde(rename = "stopReason")]
    pub stop_reason: StopReason,
    /// Provider's raw stop/finish reason when it mapped to "error".
    #[serde(
        rename = "stopReasonRaw",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub stop_reason_raw: Option<String>,
    #[serde(
        rename = "errorMessage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub error_message: Option<String>,
    #[serde(default)]
    pub timestamp: i64,
    /// Catch-all for wire fields this message does not model, kept so a
    /// message survives a wire round-trip unchanged (TS spreads the raw
    /// message into its own shape).
    #[serde(flatten)]
    pub rest: JsonMap,
}

impl AssistantMessage {
    #[must_use]
    pub fn tool_calls(&self) -> Vec<&ToolCall> {
        self.content
            .iter()
            .filter_map(|c| match c {
                AssistantContent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResultMessage {
    #[serde(rename = "toolCallId")]
    pub tool_call_id: String,
    #[serde(rename = "toolName")]
    pub tool_name: String,
    pub content: Vec<ToolResultContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
    #[serde(rename = "isError")]
    pub is_error: bool,
    #[serde(default)]
    pub timestamp: i64,
    /// Catch-all for wire fields this message does not model.
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Content blocks allowed in a tool result (text or image), plus preserved
/// un-modeled blocks. See [`UserPart`] for the verbatim `Raw` contract.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolResultContent {
    Text(TextContent),
    Image(ImageContent),
    /// Un-modeled block, preserved verbatim.
    Raw(serde_json::Value),
}

impl Serialize for ToolResultContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serialize_tagged_block("text", text, serializer),
            Self::Image(image) => serialize_tagged_block("image", image, serializer),
            Self::Raw(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ToolResultContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let tag = value.get("type").and_then(serde_json::Value::as_str);
        let decoded = match tag {
            Some("text") => value
                .as_object()
                .and_then(|raw| decode_block_content::<TextContent>(raw).ok())
                .map(Self::Text),
            Some("image") => value
                .as_object()
                .and_then(|raw| decode_block_content::<ImageContent>(raw).ok())
                .map(Self::Image),
            _ => None,
        };
        Ok(decoded.unwrap_or(Self::Raw(value)))
    }
}

impl ToolResultContent {
    pub fn text(s: impl Into<String>) -> Self {
        ToolResultContent::Text(TextContent {
            text: s.into(),
            text_signature: None,
            rest: uh_types::JsonMap::new(),
        })
    }
}

/// A standard LLM-bound message (user / assistant / toolResult).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
}

/// An app-specific custom agent message (TS `CustomAgentMessages` declaration
/// merging). Hosts use arbitrary roles here and filter/convert them in
/// `convert_to_llm`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomAgentMessage {
    pub role: String,
    #[serde(flatten)]
    pub payload: serde_json::Value,
}

/// Agent-level message: standard messages plus custom app messages.
///
/// Mirrors TS `AgentMessage = Message | CustomAgentMessages[keyof ...]`.
// `Standard` mirrors the TS union member shape; boxing it would ripple
// through every consumer of the wire type for no practical benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum AgentMessage {
    Standard(Message),
    Custom(CustomAgentMessage),
}

impl Serialize for AgentMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            AgentMessage::Standard(message) => message.serialize(serializer),
            AgentMessage::Custom(custom) => custom.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AgentMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Dispatch on the `role` tag instead of an untagged fallback: a
        // malformed *standard* message (known role, bad fields) must surface
        // its decode error rather than degrade into `Custom`, where the
        // default LLM conversion would silently drop it. Only genuinely
        // unknown roles become `Custom`.
        let value = serde_json::Value::deserialize(deserializer)?;
        match value.get("role").and_then(serde_json::Value::as_str) {
            Some("user" | "assistant" | "toolResult") => serde_json::from_value::<Message>(value)
                .map(Self::Standard)
                .map_err(serde::de::Error::custom),
            _ => serde_json::from_value::<CustomAgentMessage>(value)
                .map(Self::Custom)
                .map_err(serde::de::Error::custom),
        }
    }
}

impl AgentMessage {
    #[must_use]
    pub fn role(&self) -> &str {
        match self {
            AgentMessage::Standard(Message::User(_)) => "user",
            AgentMessage::Standard(Message::Assistant(_)) => "assistant",
            AgentMessage::Standard(Message::ToolResult(_)) => "toolResult",
            AgentMessage::Custom(custom) => custom.role.as_str(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        AgentMessage::Standard(Message::User(UserMessage {
            content: UserContent::Text(content.into()),
            timestamp: crate::now_ms(),
            rest: uh_types::JsonMap::new(),
        }))
    }

    pub fn timestamp(&self) -> i64 {
        match self {
            AgentMessage::Standard(Message::User(m)) => m.timestamp,
            AgentMessage::Standard(Message::Assistant(m)) => m.timestamp,
            AgentMessage::Standard(Message::ToolResult(m)) => m.timestamp,
            // Custom messages carry arbitrary payloads; a missing/absent
            // timestamp property reads as 0.
            AgentMessage::Custom(m) => m
                .payload
                .get("timestamp")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0),
        }
    }
}

impl From<Message> for AgentMessage {
    fn from(m: Message) -> Self {
        AgentMessage::Standard(m)
    }
}

impl From<AssistantMessage> for AgentMessage {
    fn from(m: AssistantMessage) -> Self {
        AgentMessage::Standard(Message::Assistant(m))
    }
}

impl From<ToolResultMessage> for AgentMessage {
    fn from(m: ToolResultMessage) -> Self {
        AgentMessage::Standard(Message::ToolResult(m))
    }
}

impl From<UserMessage> for AgentMessage {
    fn from(m: UserMessage) -> Self {
        AgentMessage::Standard(Message::User(m))
    }
}

/// Minimal model descriptor the loop needs (TS `Model<any>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub api: String,
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub reasoning: bool,
    /// Cost multipliers, mirroring `Model.cost`.
    #[serde(default)]
    pub cost: UsageCost,
    #[serde(rename = "contextWindow", default)]
    pub context_window: u64,
    #[serde(rename = "maxTokens", default)]
    pub max_tokens: u64,
}

impl Model {
    /// Placeholder for a state that has no model yet. `api`/`provider` are
    /// `"unknown"`, which no provider accepts: a run that reaches the model
    /// call with this value fails with `Unsupported API: unknown`. Hosts must
    /// set a real model before the first turn.
    #[must_use]
    pub fn unknown() -> Self {
        Model {
            id: "unknown".into(),
            name: "unknown".into(),
            api: "unknown".into(),
            provider: "unknown".into(),
            base_url: String::new(),
            reasoning: false,
            cost: UsageCost::default(),
            context_window: 0,
            max_tokens: 0,
        }
    }
}

/// Final or partial result produced by a tool.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AgentToolResult {
    pub content: Vec<ToolResultContent>,
    #[serde(default)]
    pub details: serde_json::Value,
    /// Hint that the agent should stop after the current tool batch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminate: Option<bool>,
    /// The tool returned normally but reports a failure (a cell that
    /// raised): the result message carries `isError` like a thrown error.
    #[serde(skip)]
    pub is_error: bool,
}

impl AgentToolResult {
    pub fn text(s: impl Into<String>) -> Self {
        AgentToolResult {
            content: vec![ToolResultContent::text(s)],
            details: serde_json::Value::Null,
            terminate: None,
            is_error: false,
        }
    }

    /// Error tool result shape used throughout the TS loop.
    pub fn error(s: impl Into<String>) -> Self {
        AgentToolResult {
            content: vec![ToolResultContent::text(s)],
            details: serde_json::Value::Object(serde_json::Map::new()),
            terminate: None,
            is_error: true,
        }
    }
}

/// Callback used by tools to publish partial execution updates.
pub type AgentToolUpdateCallback = Arc<dyn Fn(AgentToolResult) + Send + Sync>;

/// Tool definition used by the agent runtime.
///
/// The TS reference validates arguments against a `TypeBox` schema. Here the
/// schema is a plain JSON Schema `Value` and validation runs through
/// [`crate::validation`], which implements the subset of JSON Schema the
/// product's tool schemas use (type checks, required properties, nested
/// objects/arrays, enums, and primitive coercion).
pub trait AgentTool: Send + Sync + 'static {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema describing the tool parameters.
    fn parameters(&self) -> &serde_json::Value;
    /// Human-readable label for UI display.
    fn label(&self) -> &str {
        self.name()
    }
    /// Optional compatibility shim for raw tool-call arguments before schema
    /// validation. Return `None` to keep the arguments unchanged.
    fn prepare_arguments(&self, _args: &serde_json::Value) -> Option<serde_json::Value> {
        None
    }
    /// Execute the tool call. Return `Err` on failure instead of encoding
    /// errors in `content`, exactly like a `throw` in the TS reference.
    fn execute(
        self: Arc<Self>,
        tool_call_id: String,
        params: serde_json::Value,
        signal: AbortSignal,
        on_update: AgentToolUpdateCallback,
    ) -> BoxFut<'static, anyhow::Result<AgentToolResult>>;
    /// Per-tool execution mode override.
    fn execution_mode(&self) -> Option<ToolExecutionMode> {
        None
    }

    /// Whether calls of this tool from one assistant message can be
    /// coalesced into one concurrent execution by the parallel dispatcher.
    fn supports_batch(&self) -> bool {
        false
    }

    /// Execute several calls of the same tool as one batch. The default keeps
    /// the old sequential behavior for tools that do not override it.
    fn execute_batch(
        self: Arc<Self>,
        calls: Vec<(String, serde_json::Value)>,
        signal: AbortSignal,
        on_update: AgentToolUpdateCallback,
    ) -> BoxFut<'static, anyhow::Result<Vec<(String, AgentToolResult)>>> {
        Box::pin(async move {
            // Per-call errors, like the single-call path: one failing call
            // must not abort the remaining calls in the batch (the old `?`
            // dropped every later result). An aborted signal short-circuits
            // the rest without executing them.
            let mut results = Vec::with_capacity(calls.len());
            for (id, params) in calls {
                if signal.is_aborted() {
                    results.push((id, AgentToolResult::error("Tool execution aborted")));
                    continue;
                }
                let result = match self
                    .clone()
                    .execute(id.clone(), params, signal.clone(), on_update.clone())
                    .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        let text = if signal.is_aborted()
                            && crate::abort::is_abort_error(&error)
                        {
                            "Tool execution aborted".to_string()
                        } else {
                            format!("{error:#}")
                        };
                        AgentToolResult::error(text)
                    }
                };
                results.push((id, result));
            }
            Ok(results)
        })
    }
}

/// Context snapshot passed to the low-level agent loop and tool hooks.
#[derive(Clone, Default)]
pub struct AgentContext {
    pub system_prompt: String,
    pub messages: Arc<Vec<AgentMessage>>,
    pub tools: Vec<Arc<dyn AgentTool>>,
}

/// Events emitted by the agent loop (TS `AgentEvent`).
#[derive(Debug, Clone)]
pub enum AgentEvent {
    AgentStart,
    /// Last event of a run; carries all messages produced by the run.
    /// The list is shared: each listener clone bumps one reference instead of
    /// deep-copying every message the run produced.
    AgentEnd {
        messages: Arc<Vec<AgentMessage>>,
    },
    TurnStart,
    TurnEnd {
        message: AgentMessage,
        tool_results: Vec<ToolResultMessage>,
    },
    MessageStart {
        message: AgentMessage,
    },
    /// Only emitted for assistant messages during streaming. The message
    /// and the delta event are shared snapshots: a listener clone bumps two
    /// references instead of deep-copying the partial.
    MessageUpdate {
        message: Arc<AgentMessage>,
        assistant_message_event: Arc<crate::stream::AssistantMessageEvent>,
    },
    MessageEnd {
        message: AgentMessage,
    },
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
    },
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        args: serde_json::Value,
        partial_result: AgentToolResult,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        result: AgentToolResult,
        is_error: bool,
    },
}

/// Result returned from `beforeToolCall`: `block: true` prevents execution and
/// the loop emits an error tool result with `reason` instead.
#[derive(Debug, Clone, Default)]
pub struct BeforeToolCallResult {
    pub block: bool,
    pub reason: Option<String>,
}

/// Context passed to `beforeToolCall` after arguments are validated.
#[derive(Clone)]
pub struct BeforeToolCallContext {
    pub assistant_message: AssistantMessage,
    pub tool_call: ToolCall,
    pub args: serde_json::Value,
    pub context: Arc<AgentContext>,
}

/// Context passed to `should_stop_after_turn` and `get_continuation_messages`.
#[derive(Clone)]
pub struct ShouldStopAfterTurnContext {
    pub message: AssistantMessage,
    pub tool_results: Vec<ToolResultMessage>,
    pub context: Arc<AgentContext>,
}

pub type GetContinuationMessagesContext = ShouldStopAfterTurnContext;
