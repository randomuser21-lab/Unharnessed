//! `compat` validation for catalog entries (`isModelCompat` in the TS).
//!
//! Ported from `packages/ai/src/model-compat-schema.ts`: the top-level keys
//! of a `compat` object must match the schema the model's `api` selects
//! (unknown keys reject the entry), and every value must match its declared
//! type. Nested objects (Vercel gateway routing) keep the TS default of
//! allowing additional properties, so the check here is structural, per the
//! `TypeBox` validators — deliberately independent of the permissive
//! `uh_types` wire structs.

use serde_json::Value;

const OPENAI_COMPLETIONS_KEYS: &[&str] = &[
    "zaiToolStream",
    "sendSessionAffinityHeaders",
    "supportsStore",
    "supportsDeveloperRole",
    "supportsReasoningEffort",
    "supportsUsageInStreaming",
    "maxTokensField",
    "requiresToolResultName",
    "requiresAssistantAfterToolResult",
    "requiresThinkingAsText",
    "requiresReasoningContentOnAssistantMessages",
    "thinkingFormat",
    "cacheControlFormat",
    "vercelGatewayRouting",
    "supportsStrictMode",
    "supportsLongCacheRetention",
];

const THINKING_FORMATS: &[&str] = &[
    "openai",
    "openrouter",
    "deepseek",
    "zai",
    "qwen",
    "qwen-chat-template",
];

/// Whether a catalog entry's `compat` object is valid for its `api`.
///
/// `None` (no compat) is always valid. APIs without a declared compat shape
/// reject every compat object: catalog data can only select among transports
/// the client knows, and unknown compat surfaces are exactly that.
///
#[must_use]
pub fn is_model_compat(api: &str, compat: Option<&serde_json::Map<String, Value>>) -> bool {
    let Some(compat) = compat else {
        return true;
    };
    if api != "openai-completions" {
        return false;
    }
    let keys = OPENAI_COMPLETIONS_KEYS;
    compat
        .iter()
        .all(|(key, value)| keys.contains(&key.as_str()) && field_valid(key, value))
}

fn field_valid(key: &str, value: &Value) -> bool {
    match key {
        "maxTokensField" => matches!(value.as_str(), Some("max_completion_tokens" | "max_tokens")),
        "thinkingFormat" => THINKING_FORMATS.contains(&value.as_str().unwrap_or_default()),
        "cacheControlFormat" => value.as_str() == Some("anthropic"),
        "vercelGatewayRouting" => vercel_gateway_routing_valid(value),
        _ => value.is_boolean(),
    }
}

fn string_list_valid(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn vercel_gateway_routing_valid(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.iter().all(|(key, value)| match key.as_str() {
        "only" | "order" => string_list_valid(value),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn compat(value: Value) -> serde_json::Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => unreachable!(),
        }
    }

    #[test]
    fn absent_compat_is_always_valid() {
        assert!(is_model_compat("gemini", None));
        assert!(is_model_compat("openai-completions", None));
    }

    #[test]
    fn completions_compat_accepts_declared_keys_only() {
        assert!(is_model_compat(
            "openai-completions",
            Some(&compat(
                json!({"supportsStore": true, "thinkingFormat": "zai"})
            ))
        ));
        assert!(!is_model_compat(
            "openai-completions",
            Some(&compat(json!({"supportsStore": true, "nope": 1})))
        ));
        assert!(!is_model_compat(
            "openai-completions",
            Some(&compat(json!({"supportsStore": "yes"})))
        ));
        assert!(!is_model_compat(
            "openai-completions",
            Some(&compat(json!({"thinkingFormat": "ultra"})))
        ));
        assert!(!is_model_compat(
            "openai-completions",
            Some(&compat(json!({"cacheControlFormat": "openai"})))
        ));
        assert!(!is_model_compat(
            "openai-completions",
            Some(&compat(json!({"maxTokensField": "maxOutputTokens"})))
        ));
        assert!(is_model_compat(
            "openai-completions",
            Some(&compat(json!({"maxTokensField": "max_completion_tokens"})))
        ));
    }

    #[test]
    fn unknown_api_rejects_compat_objects() {
        assert!(!is_model_compat(
            "gemini",
            Some(&compat(json!({"supportsLongCacheRetention": true})))
        ));
    }

    #[test]
    fn nested_routing_types_are_checked() {
        assert!(is_model_compat(
            "openai-completions",
            Some(&compat(
                json!({"vercelGatewayRouting": {"only": ["prov-a"], "order": []}})
            ))
        ));
        assert!(!is_model_compat(
            "openai-completions",
            Some(&compat(json!({"vercelGatewayRouting": {"only": "prov-a"}})))
        ));
    }
}
