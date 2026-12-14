//! `OpenAI` Chat Completions streaming provider.
//!
//! Full port of `packages/ai/src/providers/openai-completions.ts`, split
//! across submodules: compat detection and options here, message/tool/usage
//! conversion in [`convert`], params and header assembly in [`params`], the
//! SDK-shaped user-facing error surface in [`errors`], and the chunk-driven
//! streaming core in [`stream`]. Compat detection
//! (provider/baseUrl heuristics plus explicit `model.compat`) and reasoning
//! effort mapping live here.

use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use crate::event_stream::{create_assistant_message_event_stream, AssistantMessageEventStream};
use crate::models::clamp_thinking_level;
use crate::providers::simple_options::build_base_options;
use crate::registry::Provider;
use crate::types::AssistantMessageEvent;
use crate::types::{
    AssistantContent, AssistantMessage, CacheRetention, Context, Model, ModelExt,
    ModelThinkingLevel, SimpleStreamOptions, StopReason, StreamOptions, Usage, UsageCost,
};

mod convert;
mod errors;
mod params;
mod service_tier;
mod stream;

pub(crate) use params::apply_bearer_authorization;
pub(crate) use stream::stream_openai_completions;

const API_OPENAI_COMPLETIONS: &str = "openai-completions";

const REASONING_DETAILS_SIGNATURE_TYPE: &str = "openai-completions.reasoning_details.v1";
pub(crate) const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

/// Provider-native options (`OpenAICompletionsOptions` in the TS reference).
#[derive(Clone, Default)]
pub(crate) struct OpenAICompletionsOptions {
    pub base: StreamOptions,
    pub reasoning_effort: Option<ModelThinkingLevel>,
    /// Explicit reasoning toggle. `None` preserves the provider/model default.
    pub reasoning_enabled: Option<bool>,
}

impl OpenAICompletionsOptions {
    pub(crate) fn from_base(base: StreamOptions) -> Self {
        Self {
            base,
            reasoning_effort: None,
            reasoning_enabled: None,
        }
    }
}

/// Fully resolved compat settings (`ResolvedOpenAICompletionsCompat`).
// A flat capability-flag contract mirroring the upstream compat table; reshaping is an API change.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedCompat {
    pub supports_store: bool,
    pub supports_developer_role: bool,
    pub supports_reasoning_effort: bool,
    pub supports_usage_in_streaming: bool,
    pub max_tokens_field: crate::types::MaxTokensField,
    pub requires_tool_result_name: bool,
    pub requires_assistant_after_tool_result: bool,
    pub requires_thinking_as_text: bool,
    pub requires_reasoning_content_on_assistant_messages: bool,
    pub thinking_format: crate::types::ThinkingFormat,
    pub supports_strict_mode: bool,
    pub send_session_affinity_headers: bool,
    pub supports_long_cache_retention: bool,
    pub zai_tool_stream: bool,
    pub vercel_gateway_routing: Option<uh_types::ai::VercelGatewayRouting>,
}

/// Lowercase host of a base URL, or empty when unparseable/hostless.
/// Detection must key on the parsed host, never a substring of the whole
/// URL: a path or userinfo containing `api.openai.com` / `deepseek.com`
/// must not misdetect the provider (and e.g. leak a prompt_cache_key).
#[must_use]
pub(crate) fn base_url_host(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
}

/// True when the base URL's host is `suffix` or a subdomain of it.
#[must_use]
pub(crate) fn base_url_host_suffix(base_url: &str, suffix: &str) -> bool {
    let host = base_url_host(base_url);
    host == suffix || host.ends_with(&format!(".{suffix}"))
}

/// Detect compatibility settings from provider and baseUrl for known providers.
/// Provider takes precedence over URL-based detection since it's explicitly configured.
fn detect_compat(model: &Model) -> ResolvedCompat {
    let provider = model.provider.as_str();
    let base_url = model.base_url.as_str();

    let host = base_url_host(base_url);
    let has_suffix = |suffix: &str| host == suffix || host.ends_with(&format!(".{suffix}"));
    let is_zai = provider == "zai" || has_suffix("api.z.ai");
    let is_moonshot = provider == "moonshotai"
        || provider == "moonshotai-cn"
        || host.starts_with("api.moonshot.");
    let is_cloudflare_workers_ai =
        provider == "cloudflare-workers-ai" || has_suffix("api.cloudflare.com");
    let is_cloudflare_ai_gateway =
        provider == "cloudflare-ai-gateway" || has_suffix("gateway.ai.cloudflare.com");

    let is_non_standard = provider == "cerebras"
        || has_suffix("cerebras.ai")
        || provider == "xai"
        || has_suffix("api.x.ai")
        || has_suffix("chutes.ai")
        || has_suffix("deepseek.com")
        || is_zai
        || is_moonshot
        || provider == "opencode"
        || has_suffix("opencode.ai")
        || is_cloudflare_workers_ai
        || is_cloudflare_ai_gateway;

    let use_max_tokens = has_suffix("chutes.ai") || is_moonshot || is_cloudflare_ai_gateway;

    let is_grok = provider == "xai" || has_suffix("api.x.ai");
    let is_deep_seek = provider == "deepseek" || has_suffix("deepseek.com");

    ResolvedCompat {
        supports_store: !is_non_standard,
        supports_developer_role: !is_non_standard,
        supports_reasoning_effort: !is_grok && !is_zai && !is_moonshot && !is_cloudflare_ai_gateway,
        supports_usage_in_streaming: true,
        max_tokens_field: if use_max_tokens {
            crate::types::MaxTokensField::MaxTokens
        } else {
            crate::types::MaxTokensField::MaxCompletionTokens
        },
        requires_tool_result_name: false,
        requires_assistant_after_tool_result: false,
        requires_thinking_as_text: false,
        requires_reasoning_content_on_assistant_messages: is_deep_seek,
        thinking_format: if is_deep_seek {
            crate::types::ThinkingFormat::Deepseek
        } else if is_zai {
            crate::types::ThinkingFormat::Zai
        } else {
            crate::types::ThinkingFormat::Openai
        },
        vercel_gateway_routing: None,
        zai_tool_stream: false,
        supports_strict_mode: !is_moonshot && !is_cloudflare_ai_gateway,
        send_session_affinity_headers: false,
        supports_long_cache_retention: !(is_cloudflare_workers_ai || is_cloudflare_ai_gateway),
    }
}

/// Resolve compat for a model: explicit `model.compat` fields override the
/// detected defaults.
pub(crate) fn get_compat(model: &Model) -> ResolvedCompat {
    let detected = detect_compat(model);
    let Some(compat) = model.compat_kind() else {
        return detected;
    };
    let crate::types::CompatKind::OpenAiCompletions(compat) = compat else {
        return detected;
    };
    let compat = compat.as_ref();
    ResolvedCompat {
        supports_store: compat.supports_store.unwrap_or(detected.supports_store),
        supports_developer_role: compat
            .supports_developer_role
            .unwrap_or(detected.supports_developer_role),
        supports_reasoning_effort: compat
            .supports_reasoning_effort
            .unwrap_or(detected.supports_reasoning_effort),
        supports_usage_in_streaming: compat
            .supports_usage_in_streaming
            .unwrap_or(detected.supports_usage_in_streaming),
        max_tokens_field: compat.max_tokens_field.unwrap_or(detected.max_tokens_field),
        requires_tool_result_name: compat
            .requires_tool_result_name
            .unwrap_or(detected.requires_tool_result_name),
        requires_assistant_after_tool_result: compat
            .requires_assistant_after_tool_result
            .unwrap_or(detected.requires_assistant_after_tool_result),
        requires_thinking_as_text: compat
            .requires_thinking_as_text
            .unwrap_or(detected.requires_thinking_as_text),
        requires_reasoning_content_on_assistant_messages: compat
            .requires_reasoning_content_on_assistant_messages
            .unwrap_or(detected.requires_reasoning_content_on_assistant_messages),
        thinking_format: compat.thinking_format.unwrap_or(detected.thinking_format),
        vercel_gateway_routing: compat
            .vercel_gateway_routing
            .clone()
            .or(detected.vercel_gateway_routing),
        zai_tool_stream: compat.zai_tool_stream.unwrap_or(detected.zai_tool_stream),
        supports_strict_mode: compat
            .supports_strict_mode
            .unwrap_or(detected.supports_strict_mode),
        send_session_affinity_headers: compat
            .send_session_affinity_headers
            .unwrap_or(detected.send_session_affinity_headers),
        supports_long_cache_retention: compat
            .supports_long_cache_retention
            .unwrap_or(detected.supports_long_cache_retention),
    }
}

/// The process-wide `UNHARNESSED_CACHE_RETENTION` override, read once: the
/// variable is set before the process starts and the resolver runs on every
/// request.
static CACHE_RETENTION_OVERRIDE: LazyLock<Option<CacheRetention>> = LazyLock::new(|| {
    (std::env::var("UNHARNESSED_CACHE_RETENTION").as_deref() == Ok("long"))
        .then_some(CacheRetention::Long)
});

pub(crate) fn resolve_cache_retention(cache_retention: Option<CacheRetention>) -> CacheRetention {
    cache_retention
        .or(*CACHE_RETENTION_OVERRIDE)
        .unwrap_or(CacheRetention::Short)
}

pub(crate) fn has_tool_history(messages: &[crate::types::Message]) -> bool {
    use crate::types::Message;
    for msg in messages {
        if let Message::ToolResult(_) = msg {
            return true;
        }
        if let Message::Assistant(assistant) = msg {
            if assistant
                .content
                .iter()
                .any(|block| matches!(block, AssistantContent::ToolCall(_)))
            {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Reasoning details signatures
// ---------------------------------------------------------------------------

pub(crate) fn encode_reasoning_details(details: &[Value]) -> String {
    json!({
        "type": REASONING_DETAILS_SIGNATURE_TYPE,
        "details": details,
    })
    .to_string()
}

pub(crate) fn decode_reasoning_details(signature: Option<&str>) -> Option<Vec<Value>> {
    let signature = signature?;
    if !signature.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(signature).ok()?;
    if parsed.get("type")?.as_str()? != REASONING_DETAILS_SIGNATURE_TYPE {
        return None;
    }
    let details = parsed.get("details")?.as_array()?;
    for detail in details {
        if !detail.is_object() {
            return None;
        }
    }
    Some(details.clone())
}

/// Port of `streamSimpleOpenAICompletions`.
pub(crate) fn stream_simple_openai_completions(
    model: &Model,
    context: &Context,
    options: Option<&SimpleStreamOptions>,
) -> AssistantMessageEventStream {
    // No direct env fallback here: credential resolution (env, stale and
    // runtime sources included) is the caller's AuthStorage job.
    let api_key = options
        .and_then(|options| options.base.api_key.clone())
        .filter(|key| !key.is_empty());
    let Some(api_key) = api_key else {
        let (writer, reader) = create_assistant_message_event_stream();
        let mut message = AssistantMessage {
            content: Vec::new(),
            api: model.api.clone(),
            provider: model.provider.clone(),
            model: model.id.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::default(),
            stop_reason: StopReason::Error,
            stop_reason_raw: None,
            error_message: Some(format!("No API key for provider: {}", model.provider)),
            timestamp: crate::utils_inner::diagnostics::now_ms(),
            rest: Map::default(),
        };
        message.usage.cost = UsageCost::default();
        writer.push(AssistantMessageEvent::Error {
            reason: crate::types::ErrorStopReason::Error,
            error: message.clone(),
        });
        writer.end(Some(message));
        return reader;
    };

    let base = build_base_options(model, options, Some(&api_key));
    let requested_reasoning = options.and_then(|options| options.reasoning);
    let reasoning_specified = requested_reasoning.is_some();
    let clamped_reasoning =
        requested_reasoning.map(|reasoning| clamp_thinking_level(model, reasoning));
    let reasoning_effort = clamped_reasoning.filter(|level| *level != ModelThinkingLevel::Off);

    let stream_options = OpenAICompletionsOptions {
        base,
        reasoning_effort,
        reasoning_enabled: if reasoning_specified {
            Some(clamped_reasoning != Some(ModelThinkingLevel::Off))
        } else {
            None
        },
    };
    stream_openai_completions(model, context, Some(&stream_options))
}

/// Registry provider for the `openai-completions` API.
pub struct OpenAICompletionsProvider;

impl Provider for OpenAICompletionsProvider {
    fn api(&self) -> &str {
        API_OPENAI_COMPLETIONS
    }

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream {
        let options = options.map(|base| OpenAICompletionsOptions::from_base(base.clone()));
        stream_openai_completions(model, context, options.as_ref())
    }

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream {
        stream_simple_openai_completions(model, context, options)
    }
}


#[cfg(test)]
mod host_tests {
    use super::*;

    #[test]
    fn host_suffix_ignores_path_and_userinfo() {
        assert!(base_url_host_suffix("https://api.openai.com/v1", "api.openai.com"));
        assert!(base_url_host_suffix("https://user:deepseek.com@api.openai.com/v1?x=1", "api.openai.com"));
        assert!(!base_url_host_suffix("https://api.openai.com.evil.test/v1", "api.openai.com"));
        assert!(!base_url_host_suffix("https://example.test/api.openai.com/v1", "api.openai.com"));
        assert!(!base_url_host_suffix("https://example.test/v1?next=deepseek.com", "deepseek.com"));
        assert!(base_url_host_suffix("https://api.deepseek.com/v1", "deepseek.com"));
        assert!(!base_url_host_suffix("not a url", "deepseek.com"));
    }
}
