//! `ModelRegistry`: holds the user custom (models.toml) entries; resolves
//! request auth per provider/model. Port of model-registry.ts.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use uh_types::ai::Model;

use crate::auth::manager::AuthStorage;

use super::custom::{load_custom_models_from_config, CustomModelsResult};

/// Request-auth bits a provider can configure in models.toml.
#[derive(Clone, Default)]
pub struct ProviderRequestConfig {
    pub api_key: Option<String>,
    /// Ordered (`BTreeMap`): these headers merge into request-header maps
    /// that providers iterate deterministically.
    pub headers: Option<BTreeMap<String, String>>,
    pub auth_header: Option<bool>,
}

/// The result of `getApiKeyAndHeaders`.
#[derive(Clone, Default, PartialEq)]
pub struct ResolvedRequestAuth {
    pub ok: bool,
    pub api_key: Option<String>,
    /// Ordered (`BTreeMap`): providers iterate this map when composing
    /// request headers, and unordered iteration would order them randomly.
    pub headers: Option<BTreeMap<String, String>>,
    pub error: Option<String>,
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

// Manual `Debug` impls: the derived impls would print resolved API keys
// and credential-bearing header values into logs and panics.
impl std::fmt::Debug for ProviderRequestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRequestConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("headers", &redacted_headers(self.headers.as_ref()))
            .field("auth_header", &self.auth_header)
            .finish()
    }
}

impl std::fmt::Debug for ResolvedRequestAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedRequestAuth")
            .field("ok", &self.ok)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("headers", &redacted_headers(self.headers.as_ref()))
            .field("error", &self.error)
            .finish()
    }
}

/// Composed model catalog with auth-aware availability.
pub struct ModelRegistry {
    pub auth: AuthStorage,
    models_toml_path: Option<PathBuf>,
    models: Vec<Model>,
    load_error: Option<String>,
    provider_request_configs: HashMap<String, ProviderRequestConfig>,
    model_request_headers: HashMap<String, BTreeMap<String, String>>,
}

impl ModelRegistry {
    pub fn create(auth: AuthStorage, models_toml_path: impl Into<PathBuf>) -> Self {
        Self::new(auth, Some(models_toml_path.into()))
    }

    pub fn in_memory(auth: AuthStorage) -> Self {
        Self::new(auth, None)
    }

    fn new(auth: AuthStorage, models_toml_path: Option<PathBuf>) -> Self {
        let mut registry = Self {
            auth,
            models_toml_path,
            models: Vec::new(),
            load_error: None,
            provider_request_configs: HashMap::new(),
            model_request_headers: HashMap::new(),
        };
        registry.load_models();
        registry
    }

    /// Error from loading models.toml, if any.
    pub fn get_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Built-in + custom models (auth not filtered).
    pub fn get_all(&self) -> &[Model] {
        &self.models
    }

    /// Models whose provider has configured auth (TS `getAvailable`). The
    /// per-model auth probe is answered once per provider (the port of TS
    /// #2479's `getAvailable` memo): the catalog walks hundreds of models
    /// over a few dozen providers and each probe rebuilds the provider's
    /// auth-source candidates, while a same-registry probe is stable by
    /// construction (`&self`, no mutation between models).
    pub fn get_available(&self) -> Vec<&Model> {
        let mut auth_by_provider: HashMap<&str, bool> = HashMap::new();
        self.models
            .iter()
            .filter(|model| {
                *auth_by_provider
                    .entry(model.provider.as_str())
                    .or_insert_with(|| self.has_configured_auth(model))
            })
            .collect()
    }

    /// Models `rlm.find_models` may search: auth-configured, and not on a
    /// stale or expired provider credential. The per-model status probe
    /// is answered once per provider (the port of TS #2479's
    /// `_authenticatedRlmModels` memo — same stability argument as
    /// [`Self::get_available`]).
    pub fn get_rlm_searchable_models(&self) -> Vec<&Model> {
        let mut status_by_provider: HashMap<&str, bool> = HashMap::new();
        self.get_available()
            .into_iter()
            .filter(|model| {
                *status_by_provider
                    .entry(model.provider.as_str())
                    .or_insert_with(|| {
                        let status = self.auth.get_auth_status(&model.provider);
                        status.source != Some(crate::auth::types::AuthSource::Stale)
                            && status.label.as_deref() != Some("expired")
                    })
            })
            .collect()
    }

    pub fn has_configured_auth(&self, model: &Model) -> bool {
        self.auth.has_auth(&model.provider)
            || self.has_configured_provider_request_auth(&model.provider)
    }

    fn has_configured_provider_request_auth(&self, provider: &str) -> bool {
        let Some(config) = self.provider_request_configs.get(provider) else {
            return false;
        };
        if config.headers.is_some() || config.auth_header.is_some() {
            return true;
        }
        config.api_key.as_deref().is_some_and(|key| {
            crate::auth::resolve_config_value::resolve_config_value(key).is_some()
        })
    }

    pub fn refresh(&mut self) {
        self.provider_request_configs.clear();
        self.model_request_headers.clear();
        self.load_error = None;
        self.auth.reload();
        self.load_models();
    }

    fn load_models(&mut self) {
        let path = self.models_toml_path.clone();
        let result = match &path {
            Some(path) => self.load_custom_models_file(path),
            None => CustomModelsResult::default(),
        };
        if let Some(error) = &result.error {
            self.load_error = Some(error.clone());
        }
        self.models = result.models;
    }

    fn load_custom_models_file(&mut self, path: &Path) -> CustomModelsResult {
        // A legacy `models.json` path resolves to its `models.toml`
        // sibling (warned once in `resolve_models_toml_path`); the file
        // actually read is always the TOML one.
        let path_buf = super::custom::resolve_models_toml_path(path);
        let path = path_buf.as_path();
        if !path.exists() {
            return CustomModelsResult::default();
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            return CustomModelsResult {
                error: Some(format!(
                    "Failed to load models.toml\n\nFile: {}",
                    path.display()
                )),
                ..Default::default()
            };
        };
        // Parse models.toml once: the same parsed document feeds both the
        // custom-model build and the provider/model request config below
        // (it used to be parsed twice per load).
        let config = super::custom::parse_models_config(&content);
        let mut result = match &config {
            Ok(config) => {
                load_custom_models_from_config(config)
            }
            Err(error) => CustomModelsResult {
                error: Some(error.clone()),
                ..Default::default()
            },
        };
        // Provider/model request config from the same parsed document.
        if result.error.is_none() {
            if let Ok(config) = &config {
                for (provider, provider_config) in &config.providers {
                    if provider_config.api_key.is_some()
                        || provider_config.headers.is_some()
                        || provider_config.auth_header.is_some()
                    {
                        self.provider_request_configs.insert(
                            provider.clone(),
                            ProviderRequestConfig {
                                api_key: provider_config.api_key.clone(),
                                headers: provider_config.headers.clone(),
                                auth_header: provider_config.auth_header,
                            },
                        );
                    }
                    if let Some(model_overrides) = &provider_config.model_overrides {
                        for (model_id, model_override) in model_overrides {
                            self.store_model_headers(
                                provider,
                                model_id,
                                model_override.headers.clone(),
                            );
                        }
                    }
                    if let Some(model_defs) = &provider_config.models {
                        for model_def in model_defs {
                            self.store_model_headers(
                                provider,
                                &model_def.id,
                                model_def.headers.clone(),
                            );
                        }
                    }
                }
            }
        }
        if let Some(error) = &result.error {
            // Keep built-ins only; message mirrors the TS load failure format.
            if !error.contains("models.toml") {
                result.error = Some(format!("{error}\n\nFile: {}", path.display()));
            }
        }
        result
    }

    fn store_model_headers(
        &mut self,
        provider: &str,
        model_id: &str,
        headers: Option<BTreeMap<String, String>>,
    ) {
        let key = format!("{provider}:{model_id}");
        match headers {
            Some(headers) if !headers.is_empty() => {
                self.model_request_headers.insert(key, headers);
            }
            _ => {
                self.model_request_headers.remove(&key);
            }
        }
    }

    /// Reload local state and re-resolve the available models.
    #[allow(clippy::unused_async, clippy::unused_async_trait_impl)]
    pub async fn refresh_available_models(&mut self) -> Vec<Model> {
        self.refresh();
        self.load_models();
        self.get_available().into_iter().cloned().collect()
    }

    /// Resolve request auth: API key + merged headers for a model.
    pub fn get_api_key_and_headers(
        &mut self,
        model: &Model,
        request_headers: Option<&BTreeMap<String, String>>,
    ) -> ResolvedRequestAuth {
        let stored = self
            .auth
            .get_api_key_with_source_token(&model.provider, false);
        let mut api_key = stored.api_key;
        let provider_config = self.provider_request_configs.get(&model.provider).cloned();
        if api_key.is_none() {
            if let Some(config) = &provider_config {
                if let Some(configured) = &config.api_key {
                    if let Some(resolved) =
                        crate::auth::resolve_config_value::resolve_config_value(configured)
                    {
                        api_key = Some(resolved);
                    }
                }
            }
        }
        let provider_headers = provider_config
            .as_ref()
            .and_then(|config| config.headers.clone());
        let model_request_key = format!("{}:{}", model.provider, model.id);
        let model_request_headers = self.model_request_headers.get(&model_request_key).cloned();

        let mut headers: BTreeMap<String, String> = BTreeMap::new();
        if let Some(model_headers) = &model.headers {
            headers.extend(model_headers.clone());
        }
        if let Some(provider_headers) = provider_headers {
            headers.extend(provider_headers);
        }
        if let Some(model_request_headers) = model_request_headers {
            headers.extend(model_request_headers);
        }
        if provider_config
            .as_ref()
            .and_then(|config| config.auth_header)
            .unwrap_or(false)
        {
            let Some(api_key) = &api_key else {
                return ResolvedRequestAuth {
                    ok: false,
                    error: Some(format!("No API key found for \"{}\"", model.provider)),
                    ..Default::default()
                };
            };
            headers.insert("Authorization".to_string(), format!("Bearer {api_key}"));
        }
        if let Some(request_headers) = request_headers {
            headers.extend(request_headers.clone());
        }
        ResolvedRequestAuth {
            ok: true,
            api_key,
            headers: (!headers.is_empty()).then_some(headers),
            error: None,
        }
    }
}

// The unit battery lives in the child module (registry::tests); its
// use-super glob resolves through this facade's bindings and re-exports.
#[cfg(test)]
mod tests;
