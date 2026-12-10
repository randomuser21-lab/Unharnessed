//! `OpenAI` Completions request params assembly.
//! Section of the port of `packages/ai/src/providers/openai-completions.ts`.

use std::collections::HashMap;

use reqwest::header::{HeaderName, HeaderValue};
use serde_json::{json, Map, Value};

use crate::models::supports_thinking;
use crate::providers::openai_completions::convert::{convert_messages, convert_tools};
use crate::providers::openai_completions::has_tool_history;
use crate::providers::openai_completions::{
    OpenAICompatCacheControl, OpenAICompletionsOptions, ResolvedCompat,
};
use crate::types::{CacheRetention, Context, Model, ModelExt, ModelThinkingLevel};
use crate::utils_inner::stream_failure::ProviderError;

// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
pub(crate) fn build_params(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
    compat: &ResolvedCompat,
    cache_retention: CacheRetention,
    cache_control: Option<&OpenAICompatCacheControl>,
) -> Value {
    let default_options = OpenAICompletionsOptions::default();
    let options = options.unwrap_or(&default_options);
    let messages = convert_messages(model, context, compat);
    let mut params = Map::new();
    params.insert("model".into(), json!(model.id));
    params.insert("messages".into(), json!(messages));
    params.insert("stream".into(), json!(true));

    let prompt_cache_key = if (model.base_url.contains("api.openai.com")
        && cache_retention != CacheRetention::None)
        || (cache_retention == CacheRetention::Long && compat.supports_long_cache_retention)
    {
        options.base.session_id.clone().map(Value::String)
    } else {
        None
    };
    if let Some(key) = prompt_cache_key {
        params.insert("prompt_cache_key".into(), key);
    }
    if cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        params.insert("prompt_cache_retention".into(), json!("24h"));
    }

    if compat.supports_usage_in_streaming {
        params.insert("stream_options".into(), json!({ "include_usage": true }));
    }

    if compat.supports_store {
        params.insert("store".into(), json!(false));
    }

    if let Some(max_tokens) = options.base.max_tokens {
        if compat.max_tokens_field == crate::types::MaxTokensField::MaxTokens {
            params.insert("max_tokens".into(), json!(max_tokens));
        } else {
            params.insert("max_completion_tokens".into(), json!(max_tokens));
        }
    }

    if let Some(temperature) = options.base.temperature {
        params.insert("temperature".into(), json!(temperature));
    }

    let mut tools: Option<Vec<Value>> = None;
    if let Some(context_tools) = &context.tools {
        if !context_tools.is_empty() {
            tools = Some(convert_tools(context_tools, compat));
            if compat.zai_tool_stream {
                params.insert("tool_stream".into(), json!(true));
            }
        }
    }
    if tools.is_none() && has_tool_history(&context.messages) {
        // Anthropic (via LiteLLM/proxy) requires the tools param when the
        // conversation has tool_calls/tool_results.
        tools = Some(Vec::new());
    }
    if let Some(tools) = &tools {
        params.insert("tools".into(), json!(tools));
    }

    if let Some(cache_control) = cache_control {
        apply_anthropic_cache_control(&mut params, cache_control);
    }

    if supports_thinking(model) {
        match compat.thinking_format {
            crate::types::ThinkingFormat::Zai | crate::types::ThinkingFormat::Qwen => {
                params.insert(
                    "enable_thinking".into(),
                    json!(options.reasoning_effort.is_some()),
                );
            }
            crate::types::ThinkingFormat::QwenChatTemplate => {
                params.insert(
                    "chat_template_kwargs".into(),
                    json!({
                        "enable_thinking": options.reasoning_effort.is_some(),
                        "preserve_thinking": true,
                    }),
                );
            }
            crate::types::ThinkingFormat::Deepseek => {
                params.insert(
                    "thinking".into(),
                    json!({
                        "type": if options.reasoning_effort.is_some() { "enabled" } else { "disabled" },
                    }),
                );
                if let Some(effort) = options.reasoning_effort {
                    let mapped = model
                        .thinking_level_map_value(effort)
                        .flatten()
                        .cloned()
                        .unwrap_or_else(|| effort.wire_name().to_string());
                    params.insert("reasoning_effort".into(), json!(mapped));
                }
            }
            crate::types::ThinkingFormat::Openrouter => {
                // OpenRouter distinguishes an omitted reasoning preference (use
                // the model default), an explicit toggle, and an explicit
                // effort selection.
                let declared_effort = options
                    .reasoning_effort
                    .filter(|_| compat.supports_reasoning_effort);
                if let Some(effort) = declared_effort {
                    let mapped = model
                        .thinking_level_map_value(effort)
                        .flatten()
                        .cloned()
                        .unwrap_or_else(|| effort.wire_name().to_string());
                    params.insert("reasoning".into(), json!({ "effort": mapped }));
                } else if options.reasoning_enabled == Some(true) {
                    params.insert("reasoning".into(), json!({ "enabled": true }));
                } else if options.reasoning_enabled == Some(false) {
                    let off = model
                        .thinking_level_map
                        .as_ref()
                        .and_then(|map| map.get(&ModelThinkingLevel::Off));
                    // TS `thinkingLevelMap?.off !== null`: only an explicit
                    // null suppresses the disable; a missing key or map still
                    // disables reasoning.
                    if !off.is_some_and(std::option::Option::is_none) {
                        if compat.supports_reasoning_effort {
                            let off_value = off
                                .and_then(|value| value.as_deref())
                                .unwrap_or("none")
                                .to_string();
                            params.insert("reasoning".into(), json!({ "effort": off_value }));
                        } else {
                            params.insert("reasoning".into(), json!({ "enabled": false }));
                        }
                    }
                }
            }
            crate::types::ThinkingFormat::Openai => {
                if let Some(effort) = options.reasoning_effort {
                    if compat.supports_reasoning_effort {
                        let mapped = model
                            .thinking_level_map_value(effort)
                            .flatten()
                            .cloned()
                            .unwrap_or_else(|| effort.wire_name().to_string());
                        params.insert("reasoning_effort".into(), json!(mapped));
                    }
                } else if options.reasoning_enabled == Some(false)
                    && compat.supports_reasoning_effort
                {
                    let off = model
                        .thinking_level_map
                        .as_ref()
                        .and_then(|map| map.get(&ModelThinkingLevel::Off));
                    // TS `thinkingLevelMap?.off !== null`: only an explicit
                    // null suppresses the disable; a missing key or map still
                    // sends the off value.
                    if !off.is_some_and(std::option::Option::is_none) {
                        let off_value = off
                            .and_then(|value| value.as_deref())
                            .unwrap_or("none")
                            .to_string();
                        params.insert("reasoning_effort".into(), json!(off_value));
                    }
                }
            }
        }
    }

    // OpenAI accepts a top-level service_tier. Prime Inference tolerates but
    // ignores the field (probed 2026-09-01), so it is not forwarded; other
    // OpenAI-compatible gateways may reject unknown fields (TS #2144).
    if let Some(service_tier) = options.base.service_tier {
        if model.provider == "openai" {
            params.insert(
                "service_tier".into(),
                serde_json::to_value(service_tier).unwrap_or(Value::Null),
            );
        }
    }

    if model.base_url.contains("ai-gateway.vercel.sh") {
        if let Some(crate::types::CompatKind::OpenAiCompletions(compat)) = model.compat_kind() {
            if let Some(routing) = &compat.as_ref().vercel_gateway_routing {
                let mut gateway_options = Map::new();
                if let Some(only) = &routing.only {
                    gateway_options.insert("only".into(), json!(only));
                }
                if let Some(order) = &routing.order {
                    gateway_options.insert("order".into(), json!(order));
                }
                if !gateway_options.is_empty() {
                    params.insert(
                        "providerOptions".into(),
                        json!({ "gateway": Value::Object(gateway_options) }),
                    );
                }
            }
        }
    }

    Value::Object(params)
}

fn apply_anthropic_cache_control(
    params: &mut Map<String, Value>,
    cache_control: &OpenAICompatCacheControl,
) {
    // Last tool.
    if let Some(tools) = params
        .get_mut("tools")
        .and_then(|value| value.as_array_mut())
    {
        if let Some(last_tool) = tools.last_mut() {
            last_tool
                .as_object_mut()
                .expect("tools entries are objects")
                .insert("cache_control".into(), cache_control.to_json());
        }
    }
    let Some(messages) = params
        .get_mut("messages")
        .and_then(|value| value.as_array_mut())
    else {
        return;
    };
    // System prompt.
    for message in messages.iter_mut() {
        let role = message.get("role").and_then(|value| value.as_str());
        if role == Some("system") || role == Some("developer") {
            add_cache_control_to_message(message, cache_control);
            break;
        }
    }
    // Last conversation message (user/assistant/tool), from the end.
    for message in messages.iter_mut().rev() {
        let role = message
            .get("role")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if (role == "user" || role == "assistant" || role == "tool")
            && add_cache_control_to_message(message, cache_control)
        {
            break;
        }
    }
}

fn add_cache_control_to_message(
    message: &mut Value,
    cache_control: &OpenAICompatCacheControl,
) -> bool {
    let cache_json = cache_control.to_json();
    match message.get_mut("content") {
        Some(Value::String(content)) => {
            if content.is_empty() {
                return false;
            }
            let text = content.clone();
            message
                .as_object_mut()
                .expect("messages are objects")
                .insert(
                    "content".into(),
                    json!([{
                        "type": "text",
                        "text": text,
                        "cache_control": cache_json,
                    }]),
                );
            true
        }
        Some(Value::Array(content)) => {
            for part in content.iter_mut().rev() {
                if part.get("type").and_then(|value| value.as_str()) == Some("text") {
                    part.as_object_mut()
                        .expect("text parts are objects")
                        .insert("cache_control".into(), cache_json);
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// Validate one header name/value pair and push it, replacing any earlier
/// header with the same name (case-insensitive).
///
/// # Errors
///
/// Returns a config error when the name or value is not a valid HTTP header
/// name/value, instead of letting the HTTP layer discover it at send time.
/// The value itself is never echoed in the error (it may be a credential).
fn push_header(
    headers: &mut Vec<(String, String)>,
    name: String,
    value: String,
) -> Result<(), ProviderError> {
    HeaderName::try_from(name.as_str()).map_err(|_| {
        ProviderError::Message(format!("Invalid header name: {name}"))
    })?;
    HeaderValue::try_from(value.as_str()).map_err(|_| {
        ProviderError::Message(format!("Invalid value for header: {name}"))
    })?;
    headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
    headers.push((name, value));
    Ok(())
}

/// Assemble request headers, validating every name/value and deduplicating
/// by case-insensitive name (later sources win, as before).
///
/// # Errors
///
/// Returns the same `No API key for provider: ...` message as the
/// simple-stream entry point when `api_key` is empty, and a config error
/// when any header name/value (including the generated `Authorization`
/// value) is invalid.
pub(crate) fn build_headers(
    model: &Model,
    api_key: &str,
    options_headers: Option<&HashMap<String, String>>,
    cache_session_id: Option<&str>,
    compat: &ResolvedCompat,
) -> Result<Vec<(String, String)>, ProviderError> {
    if api_key.is_empty() {
        return Err(ProviderError::Message(format!(
            "No API key for provider: {}",
            model.provider
        )));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in model.headers.iter().flatten() {
        push_header(&mut headers, name.clone(), value.clone())?;
    }

    if let Some(session_id) = cache_session_id {
        if compat.send_session_affinity_headers {
            push_header(&mut headers, "session_id".into(), session_id.to_string())?;
            push_header(
                &mut headers,
                "x-client-request-id".into(),
                session_id.to_string(),
            )?;
            push_header(
                &mut headers,
                "x-session-affinity".into(),
                session_id.to_string(),
            )?;
        }
    }

    if let Some(options_headers) = options_headers {
        for (name, value) in options_headers {
            push_header(&mut headers, name.clone(), value.clone())?;
        }
    }

    // The generated Bearer credential is authoritative: drop any configured
    // Authorization duplicate (case-insensitive) so exactly one is sent.
    headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case("authorization"));
    let authorization = format!("Bearer {api_key}");
    HeaderValue::try_from(authorization.as_str()).map_err(|_| {
        ProviderError::Message("Invalid Authorization header value".to_string())
    })?;
    headers.insert(0, ("Authorization".into(), authorization));
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::clamp_thinking_level;
    use crate::types::{Message, StreamOptions, UserMessage, UserMessageContent};

    /// A models.json-shaped model: the built-in catalog is gone, so the
    /// request-shaping tests build their fixture the way a custom entry does.
    fn test_model(provider: &str, id: &str) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "api": "openai-completions",
            "provider": provider,
            "baseUrl": "https://example.com",
            "reasoning": false,
            "input": ["text"],
            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
            "contextWindow": 128_000,
            "maxTokens": 4_096,
        }))
        .expect("test model parses")
    }

    /// Port of the TS #2497 pin: the provider layer owns no team
    /// lookup — a request with a team id set and no caller header
    /// carries no team header (the auth storage is the single owner of
    /// the team header).
    #[test]
    fn prime_inference_adds_no_team_header_the_caller_did_not_pass() {
        std::env::set_var("PRIME_TEAM_ID", "cli-profile-team");
        let model = test_model("openai", "gpt-4");
        let compat = crate::providers::openai_completions::get_compat(&model);
        let headers =
            build_headers(&model, "k", None, None, &compat).expect("valid test headers");
        std::env::remove_var("PRIME_TEAM_ID");
        assert!(
            headers
                .iter()
                .all(|(name, _)| !name.eq_ignore_ascii_case("X-Prime-Team-ID")),
            "the provider must not inject a team header: {headers:?}"
        );

        // A caller header (the auth owner's merged headers) still ships.
        let caller = std::collections::HashMap::from([(
            "X-Prime-Team-ID".to_string(),
            "auth-owner-team".to_string(),
        )]);
        let headers = build_headers(&model, "k", Some(&caller), None, &compat)
            .expect("valid test headers");
        assert!(
            headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("X-Prime-Team-ID") && value == "auth-owner-team"
            }),
            "the auth owner's header must ship: {headers:?}"
        );
    }

    /// Assemble params for a model with a reasoning level requested.
    /// Mirrors `streamSimpleOpenAICompletions`: the requested level clamps
    /// through the model's thinking-level map, the effort rides along as
    /// `reasoning_effort` unless clamped to off, and the explicit on/off
    /// toggle rides along as `reasoning_enabled`.
    fn reasoning_params_for(model: &Model, level: ModelThinkingLevel) -> Map<String, Value> {
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text("Hi".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        let clamped = clamp_thinking_level(model, level);
        let mut options = OpenAICompletionsOptions::from_base(StreamOptions {
            api_key: Some("test".into()),
            ..Default::default()
        });
        options.reasoning_effort = (clamped != ModelThinkingLevel::Off).then_some(clamped);
        options.reasoning_enabled = Some(clamped != ModelThinkingLevel::Off);
        let params = build_params(
            model,
            &context,
            Some(&options),
            &crate::providers::openai_completions::get_compat(model),
            CacheRetention::None,
            None,
        );
        match params {
            Value::Object(map) => map,
            _ => panic!("build_params returns a JSON object"),
        }
    }

    /// Assemble params with a service tier requested over the base
    /// stream options (the shape the daemon's provider adapter and
    /// `stream_simple` both hand the completions path).
    fn tiered_params(
        provider: &str,
        model_id: &str,
        tier: Option<crate::types::ServiceTier>,
    ) -> Map<String, Value> {
        let model = test_model(provider, model_id);
        let context = Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                content: UserMessageContent::Text("Hi".into()),
                timestamp: 1,
                rest: Map::default(),
            })],
            tools: None,
        };
        let options = OpenAICompletionsOptions::from_base(StreamOptions {
            api_key: Some("test".into()),
            service_tier: tier,
            ..Default::default()
        });
        let params = build_params(
            &model,
            &context,
            Some(&options),
            &crate::providers::openai_completions::get_compat(&model),
            CacheRetention::None,
            None,
        );
        match params {
            Value::Object(map) => map,
            _ => panic!("build_params returns a JSON object"),
        }
    }

    /// TS #2144: the completions path forwards `service_tier` for `OpenAI`
    /// only — other OpenAI-compatible gateways may reject unknown fields.
    #[test]
    fn forwards_service_tier_for_openai() {
        use crate::types::ServiceTier;
        let params = tiered_params("openai", "gpt-4", Some(ServiceTier::Priority));
        assert_eq!(
            params.get("service_tier"),
            Some(&json!("priority")),
            "the requested tier must reach the request"
        );
        let unset = tiered_params("openai", "gpt-4", None);
        assert!(
            !unset.contains_key("service_tier"),
            "no tier requested means no field"
        );
    }

    /// Port of the TS regression (#2519, gateway-verified 2026-09-21):
    /// a route sends only the reasoning parameters its compat selects —
    /// an effort-declared route sends `reasoning_effort` values, a
    /// toggle-declared route the `reasoning` object — and
    /// `enable_thinking` never reaches an effort-declared route. These
    /// fixtures hold the two rebuilt shapes so the request shaping keeps
    /// its #2519 coverage independent of any catalog.
    #[test]
    fn sends_only_the_declared_reasoning_parameters_for_live_rebuilt_routes() {
        // Effort-declared route: reasoning_effort with the declared
        // levels, no reasoning object, no enable_thinking.
        let mut effort_model = test_model("openai", "gpt-4");
        effort_model.thinking_level_map = Some(
            [(
                crate::types::ModelThinkingLevel::High,
                Some("high".to_string()),
            )]
            .into_iter()
            .collect(),
        );
        effort_model.compat = Some(crate::types::ModelCompat::from_kind(
            crate::types::CompatKind::OpenAiCompletions(Box::new(
                crate::types::OpenAiCompletionsCompat {
                    supports_reasoning_effort: Some(true),
                    ..Default::default()
                },
            )),
        ));
        for level in [ModelThinkingLevel::High] {
            let params = reasoning_params_for(&effort_model, level);
            for key in ["enable_thinking", "chat_template_kwargs", "reasoning"] {
                assert!(
                    !params.contains_key(key),
                    "effort route: request must not carry {key}"
                );
            }
            // medium is not declared by the route; the clamp sends the nearest level
            assert_eq!(params.get("reasoning_effort"), Some(&json!("high")));
        }

        // Toggle-declared route: the reasoning object only, with the
        // declared on and off arms.
        let mut toggle_model = effort_model;
        toggle_model.compat = Some(crate::types::ModelCompat::from_kind(
            crate::types::CompatKind::OpenAiCompletions(Box::new(
                crate::types::OpenAiCompletionsCompat {
                    supports_reasoning_effort: Some(false),
                    thinking_format: Some(crate::types::ThinkingFormat::Openrouter),
                    ..Default::default()
                },
            )),
        ));
        let mut declared_map = crate::types::ThinkingLevelMap::new();
        declared_map.insert(ModelThinkingLevel::Minimal, None);
        declared_map.insert(ModelThinkingLevel::Low, None);
        declared_map.insert(ModelThinkingLevel::Medium, None);
        declared_map.insert(ModelThinkingLevel::High, Some("high".to_string()));
        declared_map.insert(ModelThinkingLevel::Xhigh, None);
        declared_map.insert(ModelThinkingLevel::Max, None);
        toggle_model.thinking_level_map = Some(declared_map);

        let params = reasoning_params_for(&toggle_model, ModelThinkingLevel::High);
        assert_eq!(params.get("reasoning"), Some(&json!({ "enabled": true })));
        assert!(!params.contains_key("reasoning_effort"));
        for key in ["enable_thinking", "chat_template_kwargs"] {
            assert!(
                !params.contains_key(key),
                "toggle route: request must not carry {key}"
            );
        }
        let params = reasoning_params_for(&toggle_model, ModelThinkingLevel::Off);
        assert_eq!(params.get("reasoning"), Some(&json!({ "enabled": false })));
    }
}
