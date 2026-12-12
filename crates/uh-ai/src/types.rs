//! AI surface types for providers.
//!
//! The wire/domain types (messages, content blocks, usage, stream events,
//! models) live in [`uh_types::ai`] and are re-exported here for provider
//! code. This module adds the provider-internal option structs
//! ([`StreamOptions`], [`SimpleStreamOptions`]) and hooks that never cross
//! the wire, plus small extension helpers over the shared types.

use tokio_util::sync::CancellationToken;

pub use uh_types::JsNumber;

pub use uh_types::ai::{
    AssistantContentBlock as AssistantContent, AssistantMessage, AssistantMessageDiagnostic,
    AssistantMessageEvent, CacheRetention, CompatKind, Context, DiagnosticCode,
    DiagnosticErrorInfo, DoneStopReason, ErrorStopReason, ImageContent, MaxTokensField, Message,
    Model, ModelCompat, ModelCost, ModelInput, ModelThinkingLevel, OpenAiCompletionsCompat,
    PartialAssistantMessage, Provider, ProviderResponse, ServiceTier, StopReason, TextContent,
    ThinkingContent, ThinkingFormat, ThinkingLevelMap, Tool, ToolCall, ToolResultMessage,
    Transport, Usage, UsageCost, UserContent as UserMessageContent,
    UserContentBlock as UserOrToolContent, UserMessage,
};

// ---------------------------------------------------------------------------
// User/tool-result block payload view
// ---------------------------------------------------------------------------

/// Provider payload view of one user/tool-result content block.
///
/// Most provider conversions map a block to either a text part or an image
/// part. Un-modeled blocks ([`UserOrToolContent::Raw`]: a missing `type` tag,
/// as persisted by earlier daemon builds, or an unknown kind from a newer
/// build) never reach the prompt as structured parts - a bare text block maps
/// to [`UserBlockPayload::Text`], a bare image block to
/// [`UserBlockPayload::Image`], and anything else to [`UserBlockPayload::Opaque`]
/// (its JSON, as text) so no content is silently dropped from a request.
#[derive(Debug, Clone, PartialEq)]
pub enum UserBlockPayload<'a> {
    Text(&'a str),
    Image { data: &'a str, mime_type: &'a str },
    Opaque(String),
}

/// Classify a user/tool-result block for provider payload conversion.
#[must_use]
pub fn user_block_payload(block: &UserOrToolContent) -> UserBlockPayload<'_> {
    if let Some(text) = block.text() {
        return UserBlockPayload::Text(text);
    }
    if let Some((data, mime_type)) = block.image() {
        return UserBlockPayload::Image { data, mime_type };
    }
    // Un-modeled without recognized text/image fields: pass the block JSON
    // through as text so a resumed conversation never silently loses content.
    let json = match serde_json::to_value(block) {
        Ok(value) => value.to_string(),
        Err(error) => format!("{{\"serialize_error\": {error:?}}}"),
    };
    UserBlockPayload::Opaque(json)
}

// ---------------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------------

/// Hook invoked with the outbound provider payload before sending. Return None
/// to keep the payload unchanged.
pub type OnPayloadHook =
    std::sync::Arc<dyn Fn(serde_json::Value, &Model) -> Option<serde_json::Value> + Send + Sync>;

/// Hook invoked after the HTTP response is received and before the body is read.
pub type OnResponseHook = std::sync::Arc<dyn Fn(ProviderResponse, &Model) + Send + Sync>;

/// Options shared by all providers (`StreamOptions` in the TS reference).
#[derive(Clone, Default)]
pub struct StreamOptions {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub signal: Option<CancellationToken>,
    pub api_key: Option<String>,
    pub transport: Option<Transport>,
    pub service_tier: Option<ServiceTier>,
    pub cache_retention: Option<CacheRetention>,
    pub session_id: Option<String>,
    pub on_payload: Option<OnPayloadHook>,
    pub on_response: Option<OnResponseHook>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    pub timeout_ms: Option<u64>,
    pub metadata: Option<std::collections::HashMap<String, serde_json::Value>>,
}

/// Header names whose values must never appear in `Debug` output (logs,
/// panic messages): they carry credentials by convention.
fn is_sensitive_header_name(name: &str) -> bool {
    [
        "authorization",
        "x-api-key",
        "cookie",
        "proxy-authorization",
    ]
    .iter()
    .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}

/// Whether a metadata key looks like it carries a credential (an api key or
/// an adjacent secret), so its value is redacted from `Debug` output. Keys
/// are compared lower-cased with `-`/`_` removed, so `api_key`, `Api-Key`,
/// and `apikey` all match.
fn is_api_key_like_metadata_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    normalized.contains("apikey")
        || normalized.contains("authorization")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("token")
        || normalized.contains("cookie")
}

impl std::fmt::Debug for StreamOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `api_key` is already masked below; headers and metadata can carry
        // the same credentials, so redact their sensitive entries too while
        // keeping the (non-secret) names and other values visible.
        let headers = self.headers.as_ref().map(|headers| {
            headers
                .iter()
                .map(|(name, value)| {
                    let value = if is_sensitive_header_name(name) {
                        "<redacted>".to_string()
                    } else {
                        value.clone()
                    };
                    (name.clone(), value)
                })
                .collect::<std::collections::HashMap<_, _>>()
        });
        let metadata = self.metadata.as_ref().map(|metadata| {
            metadata
                .iter()
                .map(|(key, value)| {
                    let value = if is_api_key_like_metadata_key(key) {
                        serde_json::Value::String("<redacted>".to_string())
                    } else {
                        value.clone()
                    };
                    (key.clone(), value)
                })
                .collect::<std::collections::HashMap<_, _>>()
        });
        f.debug_struct("StreamOptions")
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("signal", &self.signal.is_some())
            .field("api_key", &self.api_key.as_ref().map(|_| "<set>"))
            .field("transport", &self.transport)
            .field("service_tier", &self.service_tier)
            .field("cache_retention", &self.cache_retention)
            .field("session_id", &self.session_id)
            .field("on_payload", &self.on_payload.is_some())
            .field("on_response", &self.on_response.is_some())
            .field("headers", &headers)
            .field("timeout_ms", &self.timeout_ms)
            .field("metadata", &metadata)
            .finish()
    }
}

/// Unified options with reasoning passed to `stream_simple()`/`complete_simple()`.
#[derive(Clone, Default, Debug)]
pub struct SimpleStreamOptions {
    pub base: StreamOptions,
    /// Explicit model reasoning selection. Omit to preserve the provider default.
    pub reasoning: Option<ModelThinkingLevel>,
}

impl SimpleStreamOptions {
    #[must_use]
    pub fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            reasoning: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Extension helpers over the shared wire types
// ---------------------------------------------------------------------------

/// Provider-side helpers over [`Model`] (the TS `Model` methods live with the
/// type definition; here they are an extension trait because `Model` itself
/// is owned by `uh-types`).
pub trait ModelExt {
    /// Parsed compat overrides for this model, when present and parseable.
    /// A present-but-unparseable compat logs once (see
    /// `warn_compat_parse_failed_once`) and yields `None`, so callers fall
    /// back to detected defaults without conflating invalid config with
    /// absent compat in the logs.
    fn compat_kind(&self) -> Option<CompatKind>;
    /// Value mapped for a thinking level (provider-specific string); the outer
    /// Option is None when the map is absent, the inner when the level is
    /// unsupported/absent.
    fn thinking_level_map_value(&self, level: ModelThinkingLevel) -> Option<Option<&String>>;
    /// Whether the model accepts image input blocks.
    fn supports_image_input(&self) -> bool;
}

/// Log a compat parse failure once per (provider, model, api, error): the
/// failure is a persistent config problem, so repeating it on every request
/// (and every `compat_kind` call within one) would only spam the log. The
/// raw compat is never logged - only the model's identity and the decode
/// error. The dedup set is keyed by model identity, so it stays catalog-sized.
fn warn_compat_parse_failed_once(model: &Model, error: &serde_json::Error) {
    static LOGGED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let logged = LOGGED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let key = format!(
        "{}\u{0}{}\u{0}{}\u{0}{error}",
        model.provider, model.id, model.api
    );
    let Ok(mut seen) = logged.lock() else {
        return;
    };
    if !seen.insert(key) {
        return;
    }
    drop(seen);
    tracing::warn!(
        event = "model_compat_parse_failed",
        provider = %model.provider,
        model = %model.id,
        api = %model.api,
        error = %error,
        "model compat failed to parse; ignoring compat overrides"
    );
}

impl ModelExt for Model {
    fn compat_kind(&self) -> Option<CompatKind> {
        let compat = self.compat.as_ref()?;
        match compat.kind() {
            Ok(kind) => Some(kind),
            Err(error) => {
                warn_compat_parse_failed_once(self, &error);
                None
            }
        }
    }

    fn thinking_level_map_value(&self, level: ModelThinkingLevel) -> Option<Option<&String>> {
        self.thinking_level_map
            .as_ref()
            .map(|map| map.get(&level).and_then(|value| value.as_ref()))
    }

    fn supports_image_input(&self) -> bool {
        self.input
            .iter()
            .any(|mode| matches!(mode, ModelInput::Image))
    }
}

// ---------------------------------------------------------------------------
// Stop-reason mapping helpers
// ---------------------------------------------------------------------------

/// Map a [`StopReason`] to the terminal reason of a `done` event.
///
/// Returns `None` for `error`/`aborted`, which only terminate streams
/// through `error` events; callers route `None` to the error-event arm
/// (see [`error_reason`]) instead of panicking on a reachable value.
#[must_use]
pub fn done_reason(reason: StopReason) -> Option<DoneStopReason> {
    match reason {
        StopReason::Stop => Some(DoneStopReason::Stop),
        StopReason::Length => Some(DoneStopReason::Length),
        StopReason::ToolUse => Some(DoneStopReason::ToolUse),
        // Un-modeled reason: not a modeled done form - route to the
        // error-event arm like error/aborted so the unexpected value
        // surfaces instead of masquerading as a clean stop.
        StopReason::Error | StopReason::Aborted | StopReason::Unknown => None,
    }
}

/// Map a [`StopReason`] to the terminal reason of an `error` event.
#[must_use]
pub fn error_reason(reason: StopReason) -> ErrorStopReason {
    match reason {
        StopReason::Aborted => ErrorStopReason::Aborted,
        _ => ErrorStopReason::Error,
    }
}

/// Role tag of a message on the wire (`user`, `assistant`, `toolResult`).
pub trait MessageExt {
    fn role(&self) -> &'static str;
}

impl MessageExt for Message {
    fn role(&self) -> &'static str {
        match self {
            Message::User(_) => "user",
            Message::Assistant(_) => "assistant",
            Message::ToolResult(_) => "toolResult",
            // Un-modeled row: the original role string lives in the raw
            // value; the static tag keeps the trait's wire vocabulary.
            Message::Raw(_) => "unknown",
        }
    }
}

/// All-zero model cost ($0 per million tokens).
#[must_use]
pub fn zero_model_cost() -> ModelCost {
    ModelCost {
        input: 0.0.into(),
        output: 0.0.into(),
        cache_read: 0.0.into(),
        cache_write: 0.0.into(),
    }
}
