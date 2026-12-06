//! Faux content-block constructors, the model/option/step types, and the
//! small constants shared by the provider modules.

use std::sync::Arc;

use serde_json::Map;

use crate::types::{
    AssistantContent, AssistantMessage, Context, Model, ModelCost, ModelInput, StopReason,
    StreamOptions, TextContent, ThinkingContent, ToolCall, Usage,
};
use crate::utils_inner::diagnostics::now_ms;

use super::content::random_id;

pub(super) const DEFAULT_API: &str = "faux";
pub(super) const DEFAULT_PROVIDER: &str = "faux";
pub(super) const DEFAULT_MODEL_ID: &str = "faux-1";
pub(super) const DEFAULT_MODEL_NAME: &str = "Faux Model";
pub(super) const DEFAULT_BASE_URL: &str = "http://localhost:0";
pub(super) const DEFAULT_MIN_TOKEN_SIZE: usize = 3;
pub(super) const DEFAULT_MAX_TOKEN_SIZE: usize = 5;

/// Model definition accepted by `register_faux_provider`.
#[derive(Debug, Clone, Default)]
pub struct FauxModelDefinition {
    pub id: String,
    pub name: Option<String>,
    pub reasoning: Option<bool>,
    pub input: Option<Vec<ModelInput>>,
    pub cost: Option<ModelCost>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
}

/// Options for a scripted faux assistant message.
#[derive(Debug, Clone, Default)]
pub struct FauxAssistantMessageOptions {
    pub stop_reason: Option<StopReason>,
    pub error_message: Option<String>,
    pub response_id: Option<String>,
    pub timestamp: Option<u64>,
}

#[must_use]
pub fn faux_text(text: &str) -> AssistantContent {
    AssistantContent::Text(TextContent {
        text: text.to_string(),
        text_signature: None,
        rest: Map::default(),
    })
}

#[must_use]
pub fn faux_thinking(thinking: &str) -> AssistantContent {
    AssistantContent::Thinking(ThinkingContent {
        thinking: thinking.to_string(),
        thinking_signature: None,
        redacted: None,
        rest: Map::default(),
    })
}

pub fn faux_tool_call(
    name: &str,
    arguments: &serde_json::Value,
    id: Option<&str>,
) -> AssistantContent {
    AssistantContent::ToolCall(ToolCall {
        id: id.map_or_else(|| random_id("tool"), std::string::ToString::to_string),
        name: name.to_string(),
        arguments: arguments.as_object().cloned().unwrap_or_default(),
        thought_signature: None,
        rest: Map::default(),
    })
}

/// Build a faux assistant message from plain text (mirrors the TS
/// `fauxAssistantMessage` string overload).
#[must_use]
pub fn faux_assistant_text_message(
    text: &str,
    options: FauxAssistantMessageOptions,
) -> AssistantMessage {
    faux_assistant_message(vec![faux_text(text)], options)
}

/// Build a faux assistant message (helper mirroring `fauxAssistantMessage`).
pub fn faux_assistant_message(
    content: Vec<AssistantContent>,
    options: FauxAssistantMessageOptions,
) -> AssistantMessage {
    AssistantMessage {
        content,
        api: DEFAULT_API.to_string(),
        provider: DEFAULT_PROVIDER.to_string(),
        model: DEFAULT_MODEL_ID.to_string(),
        response_model: None,
        response_id: options.response_id,
        diagnostics: Some(Vec::new()),
        usage: Usage::default(),
        stop_reason: options.stop_reason.unwrap_or(StopReason::Stop),
        stop_reason_raw: None,
        error_message: options.error_message,
        timestamp: options.timestamp.unwrap_or_else(now_ms),
        rest: Map::default(),
    }
}

/// Response step: a fixed message or a factory computing one per call.
pub type FauxResponseFactory = Arc<
    dyn Fn(&Context, Option<&StreamOptions>, u64, &Model) -> Result<AssistantMessage, String>
        + Send
        + Sync,
>;

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // the TS shape is a tagged union of the same payloads
pub enum FauxResponseStep {
    Message(AssistantMessage),
    /// A message whose stream starts after `delay_ms` (harness pacing: the
    /// delay holds the request in flight so verification harnesses can
    /// capture mid-turn states). Verification harness only.
    Delayed {
        message: AssistantMessage,
        delay_ms: u64,
    },
    Factory(FauxResponseFactory),
}

/// Options accepted by `register_faux_provider`.
#[derive(Default)]
pub struct RegisterFauxProviderOptions {
    pub api: Option<String>,
    pub provider: Option<String>,
    pub models: Option<Vec<FauxModelDefinition>>,
    pub tokens_per_second: Option<f64>,
    pub token_size_min: Option<usize>,
    pub token_size_max: Option<usize>,
}
