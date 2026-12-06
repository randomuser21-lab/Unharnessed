//! Model-facing AI message surface, ported from `packages/ai/src/types.ts`.
//!
//! Field names and JSON shapes match the TypeScript wire format exactly
//! (camelCase keys, `type`-tagged content blocks, `role`-tagged messages).
//!
//! The surface is split into cohesive submodules (content blocks, usage and
//! stop reasons, messages, request context, stream events, models); every
//! member is re-exported here, so external `ai::` paths are unchanged.

mod content;
mod context;
mod events;
mod messages;
mod models;
mod usage;

pub mod thinking_levels;

pub use content::{
    AssistantContentBlock, ImageContent, TextContent, TextSignaturePhase, TextSignatureV1,
    ThinkingContent, ToolCall, UserContent, UserContentBlock,
};
pub use context::{Context, Tool, SESSION_TAIL_PREFIX};
pub use events::{AssistantMessageEvent, PartialAssistantMessage};
pub use messages::{
    AssistantMessage, AssistantMessageDiagnostic, DiagnosticCode, DiagnosticErrorInfo, Message,
    ToolResultMessage, UserMessage,
};
pub use models::{clamp_service_tier, supports_fast_mode, Model, ModelCost, ModelInput};
pub use thinking_levels::{
    clamp_thinking_level, get_supported_thinking_levels, models_are_equal, supports_thinking,
    thinking_level_from_str, thinking_level_map, EXTENDED_THINKING_LEVELS,
    SUPPORTED_THINKING_LEVELS,
};
pub use usage::{DoneStopReason, ErrorStopReason, StopReason, Usage, UsageCost};

// The compatibility settings family (the OpenAI-completions compat block,
// the three format enums, the OpenAI-responses and Anthropic compat
// blocks, and ModelCompat/CompatKind) lives in the child module; every
// member keeps its pub level and the pub use re-exports keep every
// external ai:: path stable. ZERO bumps.
mod compat;
pub use compat::{
    AnthropicMessagesCompat, CacheControlFormat, CompatKind, MaxTokensField, ModelCompat,
    OpenAiCompletionsCompat, OpenAiResponsesCompat, ThinkingFormat,
};

// The routing family (the Vercel gateway routing) lives in the child
// module; every member keeps its pub level and the pub use re-exports keep
// every external ai:: path stable. ZERO bumps.
mod routing;
pub use routing::VercelGatewayRouting;

use serde::{Deserialize, Serialize};

// The unit battery globs `super::*`, so the crate-root names it uses stay in
// scope on this facade (test builds only).
#[cfg(test)]
use crate::JsNumber;
#[cfg(test)]
use models::supports_service_tier;
#[cfg(test)]
use serde_json::Value;

// ---------------------------------------------------------------------------
// APIs and providers
// ---------------------------------------------------------------------------

/// TS `Api = KnownApi | (string & {})`. The wire value is an arbitrary string.
pub type Api = String;

/// TS `Provider = KnownProvider | string`.
pub type Provider = String;

// ---------------------------------------------------------------------------
// Thinking levels
// ---------------------------------------------------------------------------

/// Reasoning effort levels accepted by the model-facing surface.
///
/// Alias of [`ModelThinkingLevel`]: the model-facing surface accepts the
/// same ladder (`minimal` ... `max`), so one type single-sources the wire
/// vocabulary instead of a near-copy that silently drifts from it.
pub type ThinkingLevel = ModelThinkingLevel;

/// `ThinkingLevel` plus the explicit `off` value used by agent state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl ModelThinkingLevel {
    /// The wire name shared by the `thinkingLevelMap` keys, the CLI
    /// `--thinking` values, and the daemon `create` config (`"off"`,
    /// `"minimal"`, ...).
    #[must_use]
    pub fn wire_name(self) -> &'static str {
        match self {
            ModelThinkingLevel::Off => "off",
            ModelThinkingLevel::Minimal => "minimal",
            ModelThinkingLevel::Low => "low",
            ModelThinkingLevel::Medium => "medium",
            ModelThinkingLevel::High => "high",
            ModelThinkingLevel::Xhigh => "xhigh",
            ModelThinkingLevel::Max => "max",
        }
    }
}

/// Maps Unharnessed thinking levels to provider/model-specific values.
/// `None` values mark a level as unsupported.
///
/// Ordered (`BTreeMap`): the map serializes into wire JSON (the model
/// catalog) and unordered iteration would leak random key order into the
/// bytes.
pub type ThinkingLevelMap = std::collections::BTreeMap<ModelThinkingLevel, Option<String>>;

// ---------------------------------------------------------------------------
// Provider options
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheRetention {
    None,
    Short,
    Long,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Transport {
    Sse,
    Websocket,
    WebsocketCached,
    Auto,
}

/// TS `ServiceTier = "auto" | "default" | "flex" | "scale" | "priority" | null`.
/// The wire value can be absent or an explicit null, both mapping to `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    Auto,
    Default,
    Flex,
    Scale,
    Priority,
}

/// HTTP response metadata handed to the `onResponse` hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderResponse {
    pub status: u16,
    /// Ordered (`BTreeMap`): response metadata can serialize into failure
    /// diagnostics on the wire; unordered iteration would leak random key
    /// order into the bytes.
    pub headers: std::collections::BTreeMap<String, String>,
}

// The unit battery lives in the child module (ai::tests); its use-super
// glob resolves through this facade's bindings and re-exports.
#[cfg(test)]
mod tests;
