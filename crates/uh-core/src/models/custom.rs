//! models.json: custom providers/models, provider and per-model overrides.
//! Port of the config schema, `stripJsonComments`, `validateConfig`,
//! `parseModels`, `applyModelOverride`, and `mergeCompat`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use uh_types::ai::{Model, ModelCompat, ModelCost, ModelInput};
use uh_types::JsNumber;

/// Strip `//` line comments and trailing commas, leaving strings intact.
#[must_use]
pub fn strip_json_comments(input: &str) -> String {
    // Pass 1: remove // comments. Pass 2: remove trailing commas before } or ].
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    let bytes: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == '/' {
            while i < bytes.len() && bytes[i] != '\n' {
                i += 1;
            }
            continue;
        }
        out.push(c);
        i += 1;
    }
    // Trailing commas: `,(\s*[}\]])` outside strings.
    let mut cleaned = String::with_capacity(out.len());
    let mut in_string = false;
    let mut escaped = false;
    let chars: Vec<char> = cleaned_with_positions(&out);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            cleaned.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_string = true;
            cleaned.push(c);
            i += 1;
            continue;
        }
        if c == ',' {
            // Look ahead past whitespace: a closer means drop the comma.
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                i += 1;
                continue;
            }
        }
        cleaned.push(c);
        i += 1;
    }
    cleaned
}

fn cleaned_with_positions(s: &str) -> Vec<char> {
    s.chars().collect()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelCostConfig {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelDefinition {
    pub id: String,
    pub name: Option<String>,
    pub api: Option<String>,
    pub base_url: Option<String>,
    pub reasoning: Option<bool>,
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub input: Option<Vec<String>>,
    pub cost: Option<ModelCostConfig>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub headers: Option<BTreeMap<String, String>>,
    pub compat: Option<serde_json::Value>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelOverride {
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProviderConfig {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub compat: Option<serde_json::Value>,
    pub auth_header: Option<bool>,
    pub models: Option<Vec<ModelDefinition>>,
    pub model_overrides: Option<BTreeMap<String, ModelOverride>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    pub providers: BTreeMap<String, ProviderConfig>,
}

/// Header names whose values must never appear in `Debug` output: they
/// carry credentials by convention (mirrors the uh-ai `StreamOptions` rule).
fn is_sensitive_header_name(name: &str) -> bool {
    ["authorization", "x-api-key", "cookie", "proxy-authorization"]
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
}

fn redacted_headers(
    headers: Option<&BTreeMap<String, String>>,
) -> Option<BTreeMap<String, String>> {
    headers.map(|headers| {
        headers
            .iter()
            .map(|(name, value)| {
                let value = if is_sensitive_header_name(name) {
                    "[redacted]".to_string()
                } else {
                    value.clone()
                };
                (name.clone(), value)
            })
            .collect()
    })
}

fn redacted_model_overrides(
    overrides: Option<&BTreeMap<String, ModelOverride>>,
) -> Option<BTreeMap<String, Vec<String>>> {
    overrides.map(|overrides| {
        overrides
            .iter()
            .map(|(model_id, model_override)| {
                let names = model_override
                    .headers
                    .as_ref()
                    .map(|headers| headers.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                (model_id.clone(), names)
            })
            .collect()
    })
}

// Manual `Debug` impls: these config shapes carry `apiKey` and header
// values (often `Authorization`) from models.json; the derived impls
// would print them into logs and panics. Credential values are masked,
// header names and non-sensitive values stay visible.
impl std::fmt::Debug for ModelDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelDefinition")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("api", &self.api)
            .field("base_url", &self.base_url)
            .field("reasoning", &self.reasoning)
            .field("thinking_level_map", &self.thinking_level_map)
            .field("input", &self.input)
            .field("cost", &self.cost)
            .field("context_window", &self.context_window)
            .field("max_tokens", &self.max_tokens)
            .field("headers", &redacted_headers(self.headers.as_ref()))
            .field("compat", &self.compat)
            .finish()
    }
}

impl std::fmt::Debug for ModelOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelOverride")
            .field("headers", &redacted_headers(self.headers.as_ref()))
            .finish()
    }
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("api", &self.api)
            .field("headers", &redacted_headers(self.headers.as_ref()))
            .field("compat", &self.compat)
            .field("auth_header", &self.auth_header)
            .field("models", &self.models)
            .field("model_overrides", &redacted_model_overrides(self.model_overrides.as_ref()))
            .finish()
    }
}

impl std::fmt::Debug for ModelsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelsConfig")
            .field("providers", &self.providers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Result of loading models.json.
#[derive(Debug, Default)]
pub struct CustomModelsResult {
    pub models: Vec<Model>,
    pub error: Option<String>,
}

/// Parse the models.json document (comment/trailing-comma tolerant).
///
/// # Errors
///
/// Returns a human-readable error string when the document is not valid
/// JSON after comment and trailing-comma stripping.
pub fn parse_models_config(content: &str) -> Result<ModelsConfig, String> {
    let stripped = strip_json_comments(content);
    serde_json::from_str(&stripped).map_err(|error| format!("Invalid models.json: {error}"))
}

/// Port of `validateConfig`: semantic checks beyond the schema.
///
/// # Errors
///
/// Returns a human-readable error string when a custom provider lacks the
/// required base URL, API key, or API kind, or defines a model with a
/// missing id or a zero `contextWindow`/`maxTokens`.
pub fn validate_config(config: &ModelsConfig) -> Result<(), String> {
    for (provider_name, provider_config) in &config.providers {
        let models = provider_config.models.as_deref().unwrap_or_default();
        let has_model_overrides = provider_config
            .model_overrides
            .as_ref()
            .is_some_and(|overrides| !overrides.is_empty());
        if models.is_empty() {
            if provider_config.base_url.is_none()
                && provider_config.headers.is_none()
                && provider_config.compat.is_none()
                && !has_model_overrides
            {
                return Err(format!(
                    "Provider {provider_name}: must specify \"baseUrl\", \"headers\", \"compat\", \"modelOverrides\", or \"models\"."
                ));
            }
        } else {
            if provider_config.base_url.is_none() {
                return Err(format!(
                    "Provider {provider_name}: \"baseUrl\" is required when defining custom models."
                ));
            }
            if provider_config.api_key.is_none() {
                return Err(format!(
                    "Provider {provider_name}: \"apiKey\" is required when defining custom models."
                ));
            }
        }
        for model in models {
            let has_model_api = model.api.is_some();
            if provider_config.api.is_none() && !has_model_api {
                return Err(format!(
                    "Provider {provider_name}, model {}: no \"api\" specified. Set at provider or model level.",
                    model.id
                ));
            }
            if model.id.is_empty() {
                return Err(format!("Provider {provider_name}: model missing \"id\""));
            }
            if let Some(window) = model.context_window {
                if window == 0 {
                    return Err(format!(
                        "Provider {provider_name}, model {}: invalid contextWindow",
                        model.id
                    ));
                }
            }
            if let Some(max_tokens) = model.max_tokens {
                if max_tokens == 0 {
                    return Err(format!(
                        "Provider {provider_name}, model {}: invalid maxTokens",
                        model.id
                    ));
                }
            }
        }
    }
    Ok(())
}

fn cost_from_config(config: &ModelCostConfig) -> ModelCost {
    ModelCost {
        input: JsNumber::from(config.input.unwrap_or(0.0)),
        output: JsNumber::from(config.output.unwrap_or(0.0)),
        cache_read: JsNumber::from(config.cache_read.unwrap_or(0.0)),
        cache_write: JsNumber::from(config.cache_write.unwrap_or(0.0)),
    }
}

fn model_inputs(values: Option<&Vec<String>>) -> Vec<ModelInput> {
    values.map_or_else(
        || vec![ModelInput::Text],
        |items| {
            items
                .iter()
                .map(|item| match item.as_str() {
                    "image" => ModelInput::Image,
                    _ => ModelInput::Text,
                })
                .collect()
        },
    )
}

fn compat_from_value(value: Option<&serde_json::Value>) -> Option<ModelCompat> {
    let value = value?;
    serde_json::from_value(value.clone()).ok()
}

/// Compat merge: override fields win; nested routing objects merge.
#[must_use]
pub fn merge_compat(base: Option<&ModelCompat>, over: Option<ModelCompat>) -> Option<ModelCompat> {
    let over = over?;
    let mut merged = base.map(|compat| compat.raw.clone()).unwrap_or_default();
    for (key, value) in over.raw {
        // Routing sub-objects merge instead of replacing.
        if key == "vercelGatewayRouting" {
            if let (Some(existing), Some(incoming)) = (
                merged.get(&key).and_then(|v| v.as_object()).cloned(),
                value.as_object(),
            ) {
                let mut combined = existing;
                for (sub_key, sub_value) in incoming {
                    combined.insert(sub_key.clone(), sub_value.clone());
                }
                merged.insert(key.clone(), serde_json::Value::Object(combined));
                continue;
            }
        }
        merged.insert(key.clone(), value.clone());
    }
    Some(ModelCompat { raw: merged })
}

/// Parse models.json into custom models.
pub fn load_custom_models(content: &str) -> CustomModelsResult {
    let config = match parse_models_config(content) {
        Ok(config) => config,
        Err(error) => {
            return CustomModelsResult {
                error: Some(error),
                ..Default::default()
            }
        }
    };
    load_custom_models_from_config(&config)
}

/// Build custom models from an already-parsed [`ModelsConfig`].
/// Splitting the parse from the build lets a caller that also needs the
/// raw config (provider request auth, per-model headers) parse
/// models.json once instead of twice.
pub fn load_custom_models_from_config(config: &ModelsConfig) -> CustomModelsResult {
    if let Err(error) = validate_config(config) {
        return CustomModelsResult {
            error: Some(error),
            ..Default::default()
        };
    }

    let mut result = CustomModelsResult::default();
    for (provider_name, provider_config) in &config.providers {
        // Custom models.
        let model_defs = provider_config.models.as_deref().unwrap_or_default();
        if model_defs.is_empty() {
            continue;
        }
        for model_def in model_defs {
            let api = model_def.api.clone().or_else(|| provider_config.api.clone());
            let Some(api) = api else { continue };
            let base_url = model_def
                .base_url
                .clone()
                .or_else(|| provider_config.base_url.clone());
            let Some(base_url) = base_url else { continue };
            let compat = merge_compat(None, compat_from_value(provider_config.compat.as_ref()));
            result.models.push(Model {
                id: model_def.id.clone(),
                name: model_def
                    .name
                    .clone()
                    .unwrap_or_else(|| model_def.id.clone()),
                api,
                provider: provider_name.clone(),
                base_url,
                reasoning: model_def.reasoning.unwrap_or(false),
                // TS `thinkingLevelMap: modelDef.thinkingLevelMap`: the
                // definition's map is the model's, parsed from the same
                // wire names the override merge uses.
                thinking_level_map: model_def.thinking_level_map.as_ref().and_then(|map| {
                    serde_json::from_value::<uh_types::ai::ThinkingLevelMap>(
                        serde_json::to_value(map).ok()?,
                    )
                    .ok()
                }),
                input: model_inputs(model_def.input.as_ref()),
                cost: model_def.cost.as_ref().map_or_else(
                    || cost_from_config(&ModelCostConfig::default()),
                    cost_from_config,
                ),
                context_window: model_def.context_window.unwrap_or(128_000),
                max_tokens: model_def.max_tokens.unwrap_or(16_384),
                featured: None,
                headers: None,
                compat,
            });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_comments_and_trailing_commas() {
        let input = r#"{
            // a comment
            "providers": {
                "ollama": { "baseUrl": "http://localhost", "apiKey": "x", }, // trailing
            },
        }"#;
        let stripped = strip_json_comments(input);
        let parsed: serde_json::Value = serde_json::from_str(&stripped).unwrap();
        assert!(parsed["providers"]["ollama"]["baseUrl"].is_string());
    }

    #[test]
    fn validates_custom_provider_requirements() {
        let config = parse_models_config(
            r#"{ "providers": { "custom": { "baseUrl": "http://x", "models": [ { "id": "m" } ] } } }"#,
        )
        .unwrap();
        // A provider defining custom models without apiKey fails.
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("apiKey"));
    }

    #[test]
    fn parses_custom_models_with_defaults() {
        let result = load_custom_models(
            r#"{ "providers": { "ollama": {
                "baseUrl": "http://localhost:11434",
                "apiKey": "none",
                "api": "openai-completions",
                "models": [ { "id": "llama3", "name": "Llama 3" } ]
            } } }"#,
        );
        assert!(result.error.is_none());
        assert_eq!(result.models.len(), 1);
        assert_eq!(result.models[0].id, "llama3");
        assert_eq!(result.models[0].base_url, "http://localhost:11434");
        assert_eq!(result.models[0].context_window, 128_000);
    }

    /// TS `thinkingLevelMap: modelDef.thinkingLevelMap`: a model
    /// definition's map is the model's, so a locally-defined route that
    /// declares addressable thinking levels keeps them (the definition's
    /// levels drive `/effort` through the shared thinking helpers).
    #[test]
    fn parses_a_custom_model_definition_thinking_level_map() {
        let result = load_custom_models(
            r#"{ "providers": { "battery": {
                "baseUrl": "http://127.0.0.1:9",
                "apiKey": "sk-local",
                "api": "openai-completions",
                "models": [ {
                    "id": "chat-plus",
                    "reasoning": false,
                    "thinkingLevelMap": { "off": null, "xhigh": "xhigh" }
                } ]
            } } }"#,
        );
        assert!(result.error.is_none());
        let map = result.models[0]
            .thinking_level_map
            .as_ref()
            .expect("the definition's thinkingLevelMap is the model's");
        assert_eq!(map.get(&uh_types::ai::ModelThinkingLevel::Off), Some(&None));
        assert_eq!(
            map.get(&uh_types::ai::ModelThinkingLevel::Xhigh),
            Some(&Some("xhigh".to_string()))
        );
    }
}
