//! models.toml: custom providers/models, provider and per-model overrides.
//! Port of the config schema, `validateConfig`, `parseModels`,
//! `applyModelOverride`, and `mergeCompat`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use uh_types::ai::{Model, ModelCompat, ModelCost, ModelInput};
use uh_types::JsNumber;

// The `alias`es are the product's original camelCase spellings (the TS
// `models.json` shape, and what a hand-written or migrated file carries).
// Without them such a file parses to an empty provider list and the only
// symptom is `"base_url" is required`, i.e. "No models available" - the
// whole config silently ignored. The `snake_case` spelling stays canonical
// (it is what [`crate::models::local`] writes back).

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct ModelCostConfig {
    pub input: Option<f64>,
    pub output: Option<f64>,
    #[serde(alias = "cacheRead")]
    pub cache_read: Option<f64>,
    #[serde(alias = "cacheWrite")]
    pub cache_write: Option<f64>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct ModelDefinition {
    pub id: String,
    pub name: Option<String>,
    pub api: Option<String>,
    #[serde(alias = "baseUrl")]
    pub base_url: Option<String>,
    pub reasoning: Option<bool>,
    #[serde(alias = "thinkingLevelMap")]
    pub thinking_level_map: Option<BTreeMap<String, Option<String>>>,
    pub input: Option<Vec<String>>,
    pub cost: Option<ModelCostConfig>,
    #[serde(alias = "contextWindow")]
    pub context_window: Option<u64>,
    #[serde(alias = "maxTokens")]
    pub max_tokens: Option<u64>,
    pub headers: Option<BTreeMap<String, String>>,
    pub compat: Option<serde_json::Value>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct ModelOverride {
    pub headers: Option<BTreeMap<String, String>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct ProviderConfig {
    pub name: Option<String>,
    #[serde(alias = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(alias = "apiKey")]
    pub api_key: Option<String>,
    pub api: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub compat: Option<serde_json::Value>,
    #[serde(alias = "authHeader")]
    pub auth_header: Option<bool>,
    pub models: Option<Vec<ModelDefinition>>,
    #[serde(alias = "modelOverrides")]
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
    [
        "authorization",
        "api-key",
        "x-api-key",
        "x-goog-api-key",
        "x-auth-token",
        "x-amz-security-token",
        "cookie",
        "proxy-authorization",
    ]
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
                    .map_or_default(|headers| headers.keys().cloned().collect::<Vec<_>>());
                (model_id.clone(), names)
            })
            .collect()
    })
}

// Manual `Debug` impls: these config shapes carry `apiKey` and header
// values (often `Authorization`) from models.toml; the derived impls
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
            .field(
                "model_overrides",
                &redacted_model_overrides(self.model_overrides.as_ref()),
            )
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

/// Result of loading models.toml.
#[derive(Debug, Default)]
pub struct CustomModelsResult {
    pub models: Vec<Model>,
    pub error: Option<String>,
}

/// Parse the models.toml document.
///
/// # Errors
///
/// Returns a human-readable error string when the document is not valid
/// TOML or does not match the [`ModelsConfig`] schema.
pub fn parse_models_config(content: &str) -> Result<ModelsConfig, String> {
    toml::from_str(content).map_err(|error| {
        // `Display` embeds the offending source line. For an unquoted
        // `api_key = sk-...` that line IS the credential, and this message goes
        // to stderr (and to a log) on `model list`. Report the message and the
        // line number, never the text.
        let line = error.span().map(|span| {
            let end = span.start.min(content.len());
            content[..end].bytes().filter(|byte| *byte == b'\n').count() + 1
        });
        match line {
            Some(line) => format!("Invalid models.toml: {} (line {line})", error.message()),
            None => format!("Invalid models.toml: {}", error.message()),
        }
    })
}

/// The effective `models.toml` path for a caller-supplied models path.
///
/// Callers outside the models subsystem were migrated to pass
/// `models.toml` directly; a legacy `models.json` path still resolves to
/// its `.toml` sibling so those callers keep working until they are
/// migrated, and a present `models.json` file is ignored with a
/// one-time warning (there is no automatic migration: rename the file
/// and convert its contents by hand).
#[must_use]
pub fn resolve_models_toml_path(path: &std::path::Path) -> std::path::PathBuf {
    if path.extension().is_some_and(|ext| ext == "toml") {
        return path.to_path_buf();
    }
    let toml_path = path.with_extension("toml");
    if path.exists() {
        static WARNED: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
        > = std::sync::OnceLock::new();
        let warned = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        let first = warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(path.to_path_buf());
        if first {
            tracing::warn!(
                event = "models_json_ignored",
                path = %path.display(),
                replacement = %toml_path.display(),
                "models.json is ignored; providers now live in models.toml (no automatic migration)"
            );
        }
    }
    toml_path
}

/// Port of `validateConfig`: semantic checks beyond the schema.
///
/// # Errors
///
/// Returns a human-readable error string when a custom provider lacks the
/// required base URL, API key, or API kind, or defines a model with a
/// missing id or a zero `context_window`/`max_tokens`.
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
                    "Provider {provider_name}: \"base_url\" is required when defining custom models."
                ));
            }
            // Request auth is `api_key`, `headers`, or `auth_header` — the
            // same rule `has_configured_provider_request_auth` applies at
            // discovery time, so a provider that discovery admits is never
            // rejected here (wave 4 reconciled the two: an `auth_header`-only
            // provider defines models and refuses at switch time with
            // "No API key found" instead of failing the whole discovery).
            if provider_config.api_key.is_none()
                && provider_config.headers.is_none()
                && provider_config.auth_header.is_none()
            {
                return Err(format!(
                    "Provider {provider_name}: \"api_key\", \"headers\", or \"auth_header\" is required when defining custom models."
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
                        "Provider {provider_name}, model {}: invalid context_window",
                        model.id
                    ));
                }
            }
            if let Some(max_tokens) = model.max_tokens {
                if max_tokens == 0 {
                    return Err(format!(
                        "Provider {provider_name}, model {}: invalid max_tokens",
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

/// Compat merge: override fields win; nested routing objects merge. Without
/// an override the base is carried over unchanged, so a caller can merge a
/// provider compat with an optional per-model one in a single call.
#[must_use]
pub fn merge_compat(base: Option<&ModelCompat>, over: Option<ModelCompat>) -> Option<ModelCompat> {
    let Some(over) = over else {
        return base.cloned();
    };
    let mut merged = base.map_or_default(|compat| compat.raw.clone());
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
        merged.insert(key, value);
    }
    Some(ModelCompat { raw: merged })
}

/// Parse models.toml into custom models.
#[must_use]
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
/// models.toml once instead of twice.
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
            let api = model_def
                .api
                .clone()
                .or_else(|| provider_config.api.clone());
            let Some(api) = api else { continue };
            let base_url = model_def
                .base_url
                .clone()
                .or_else(|| provider_config.base_url.clone());
            let Some(base_url) = base_url else { continue };
            // TS `parseModels`: the model's compat overrides the provider's
            // field by field. Reading only the provider's table silently
            // dropped every per-model `[providers.<p>.models.compat]` entry.
            let provider_compat = compat_from_value(provider_config.compat.as_ref());
            let compat = merge_compat(
                provider_compat.as_ref(),
                compat_from_value(model_def.compat.as_ref()),
            );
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
                // TS `thinkingLevelMap: modelDef.thinking_level_map`: the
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
    fn parses_toml_comments() {
        // TOML comments are native (# to end of line); a models.toml with
        // comments parses unchanged.
        let config = parse_models_config(
            r#"
            # a comment
            [providers.ollama]
            base_url = "http://localhost"
            api_key = "x" # trailing
            "#,
        )
        .unwrap();
        assert_eq!(
            config.providers["ollama"].base_url.as_deref(),
            Some("http://localhost")
        );
    }

    #[test]
    fn parses_a_toml_compat_table_into_the_opaque_json_map() {
        // `compat` stays an opaque map read by camelCase keys downstream:
        // a TOML table under it must land in the JSON value unchanged.
        let config = parse_models_config(
            r#"
            [providers.custom]
            base_url = "http://x"
            api_key = "k"
            [providers.custom.compat]
            supportsDeveloperRole = false
            maxTokensField = "max_tokens"
            "#,
        )
        .unwrap();
        let compat = config.providers["custom"]
            .compat
            .as_ref()
            .expect("compat table parsed");
        assert_eq!(compat["supportsDeveloperRole"], serde_json::json!(false));
        assert_eq!(compat["maxTokensField"], serde_json::json!("max_tokens"));
    }

    /// TS `parseModels`: a model definition's compat overrides its
    /// provider's table field by field. Reading only the provider's entry
    /// left a `[providers.<p>.models.compat]` table parsed but applied
    /// nowhere, so a per-model quirk never reached the request.
    #[test]
    fn merges_a_model_definitions_compat_over_the_providers() {
        let result = load_custom_models(
            r#"
            [providers.custom]
            base_url = "http://x"
            api_key = "k"
            api = "openai-completions"
            [providers.custom.compat]
            supportsDeveloperRole = false
            maxTokensField = "max_completion_tokens"
            [[providers.custom.models]]
            id = "m"
            [providers.custom.models.compat]
            supportsDeveloperRole = true
            "#,
        );
        assert!(result.error.is_none());
        let compat = result.models[0]
            .compat
            .as_ref()
            .expect("a model definition's compat reaches the model")
            .raw
            .clone();
        assert_eq!(compat["supportsDeveloperRole"], serde_json::json!(true));
        // The provider's other keys survive the merge.
        assert_eq!(
            compat["maxTokensField"],
            serde_json::json!("max_completion_tokens")
        );
    }

    /// A model without its own compat table keeps the provider's entire
    /// entry (the merge must not read an absent override as "no compat").
    #[test]
    fn keeps_the_providers_compat_for_a_model_without_its_own() {
        let result = load_custom_models(
            r#"
            [providers.custom]
            base_url = "http://x"
            api_key = "k"
            api = "openai-completions"
            [providers.custom.compat]
            supportsStore = false
            [[providers.custom.models]]
            id = "m"
            "#,
        );
        assert!(result.error.is_none());
        let compat = result.models[0]
            .compat
            .as_ref()
            .expect("the provider compat reaches the model")
            .raw
            .clone();
        assert_eq!(compat["supportsStore"], serde_json::json!(false));
    }

    #[test]
    fn validates_custom_provider_requirements() {
        let config = parse_models_config(
            r#"
            [providers.custom]
            base_url = "http://x"
            [[providers.custom.models]]
            id = "m"
            "#,
        )
        .unwrap();
        // A provider defining custom models without api_key fails.
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("api_key"));
    }

    #[test]
    fn parses_custom_models_with_defaults() {
        let result = load_custom_models(
            r#"
            [providers.ollama]
            base_url = "http://localhost:11434"
            api_key = "none"
            api = "openai-completions"
            [[providers.ollama.models]]
            id = "llama3"
            name = "Llama 3"
            "#,
        );
        assert!(result.error.is_none());
        assert_eq!(result.models.len(), 1);
        assert_eq!(result.models[0].id, "llama3");
        assert_eq!(result.models[0].base_url, "http://localhost:11434");
        assert_eq!(result.models[0].context_window, 128_000);
    }

    /// The product's original `models.json` spellings, which a hand-written or
    /// migrated file carries: the `camelCase` keys must load like their
    /// `snake_case` twins. They used to be dropped silently, so a fully valid
    /// config parsed to an empty provider list and the only symptom was
    /// "No models available".
    #[test]
    fn parses_the_camel_case_spellings_of_a_custom_config() {
        let result = load_custom_models(
            r#"
            [providers.local]
            name = "Local endpoint"
            baseUrl = "http://localhost:8080/v1"
            apiKey = "sk-local"
            api = "openai-completions"
            authHeader = false

            [[providers.local.models]]
            id = "m"
            name = "M"
            reasoning = true
            contextWindow = 200000
            maxTokens = 32000

            [providers.local.models.thinkingLevelMap]
            low = "low"

            [providers.local.models.cost]
            input = 1.5
            cacheRead = 0.25
            "#,
        );
        assert!(result.error.is_none(), "error: {:?}", result.error);
        assert_eq!(result.models.len(), 1);
        let model = &result.models[0];
        assert_eq!(model.base_url, "http://localhost:8080/v1");
        assert_eq!(model.context_window, 200_000);
        assert_eq!(model.max_tokens, 32_000);
        assert!(model.reasoning);
        assert_eq!(
            model
                .thinking_level_map
                .as_ref()
                .and_then(|map| map.get(&uh_types::ai::ModelThinkingLevel::Low)),
            Some(&Some("low".to_string()))
        );
        assert_eq!(model.cost.input, JsNumber::from(1.5));
        assert_eq!(model.cost.cache_read, JsNumber::from(0.25));
    }

    /// TS `thinkingLevelMap: modelDef.thinkingLevelMap`: a model
    /// definition's map is the model's, so a locally-defined route that
    /// declares addressable thinking levels keeps them (the definition's
    /// levels drive `/effort` through the shared thinking helpers).
    #[test]
    fn parses_a_custom_model_definition_thinking_level_map() {
        let result = load_custom_models(
            r#"
            [providers.battery]
            base_url = "http://127.0.0.1:9"
            api_key = "sk-local"
            api = "openai-completions"
            [[providers.battery.models]]
            id = "chat-plus"
            reasoning = false
            [providers.battery.models.thinking_level_map]
            xhigh = "xhigh"
            "#,
        );
        // TOML has no null: a level mapped to None in JSON is simply
        // absent here, which the thinking helpers treat identically.
        assert!(result.error.is_none(), "error: {:?}", result.error);
        let map = result.models[0]
            .thinking_level_map
            .as_ref()
            .expect("the definition's thinking_level_map is the model's");
        assert_eq!(
            map.get(&uh_types::ai::ModelThinkingLevel::Xhigh),
            Some(&Some("xhigh".to_string()))
        );
    }

    #[test]
    fn a_broken_document_does_not_echo_the_line_it_broke_on() {
        // A hand-written models.toml with an unquoted key is the common typo,
        // and the parser's own Display prints the offending line. Sent to
        // stderr by `model list`, that line is the credential.
        let content = "[providers.local]\nbase_url = \"http://x/v1\"\napi_key = sk-LIVE-SECRET\n";
        let error = super::parse_models_config(content).expect_err("invalid TOML");
        assert!(
            !error.contains("sk-LIVE-SECRET"),
            "the message must not carry the source line: {error}"
        );
        assert!(
            error.contains("line 3"),
            "the message must locate the problem: {error}"
        );
    }
}
