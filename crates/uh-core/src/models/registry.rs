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
    [
        "authorization",
        "x-api-key",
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

    #[must_use]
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
    #[must_use]
    pub fn get_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Built-in + custom models (auth not filtered).
    #[must_use]
    pub fn get_all(&self) -> &[Model] {
        &self.models
    }

    /// Models whose provider has configured auth (TS `getAvailable`). The
    /// per-model auth probe is answered once per provider (the port of TS
    /// #2479's `getAvailable` memo): the catalog walks hundreds of models
    /// over a few dozen providers and each probe rebuilds the provider's
    /// auth-source candidates, while a same-registry probe is stable by
    /// construction (`&self`, no mutation between models).
    #[must_use]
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

    /// Models `rlm.find_models` may search: the auth-configured ones.
    /// (Credentials no longer become stale or expire in a store: a
    /// rejected key is handled by the provider failover chain only.)
    #[must_use]
    pub fn get_rlm_searchable_models(&self) -> Vec<&Model> {
        self.get_available()
    }

    /// Configured means `models.toml` carries request auth for the
    /// provider (a literal `api_key`, `headers`, or `auth_header`).
    /// There is no credential store to consult anymore.
    #[must_use]
    pub fn has_configured_auth(&self, model: &Model) -> bool {
        self.has_configured_provider_request_auth(&model.provider)
    }

    fn has_configured_provider_request_auth(&self, provider: &str) -> bool {
        let Some(config) = self.provider_request_configs.get(provider) else {
            return false;
        };
        if config.headers.is_some() || config.auth_header.is_some() {
            return true;
        }
        // The configured key is a literal: non-empty means configured.
        config
            .api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    }

    pub fn refresh(&mut self) {
        self.provider_request_configs.clear();
        self.model_request_headers.clear();
        self.load_error = None;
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
        self.augment_removed();
    }

    /// Append the removed catalog this process installed (`removed::install`).
    ///
    /// A `models.toml` provider of the same name and model wins: the file is
    /// the user's own configuration and stays the last word on it. The
    /// catalog itself is never fetched here — the snapshot is a memory read,
    /// so no registry build (and no session) waits on the network.
    fn augment_removed(&mut self) {
        let Some(snapshot) = crate::removed::snapshot() else {
            return;
        };
        for model in &snapshot.models {
            let configured = self
                .models
                .iter()
                .any(|known| known.provider == model.provider && known.id == model.id);
            if !configured {
                self.models.push(model.clone());
            }
        }
        self.provider_request_configs
            .entry(crate::removed::PROVIDER.to_string())
            .or_insert_with(|| ProviderRequestConfig {
                api_key: Some(snapshot.api_key.clone()),
                headers: Some(snapshot.request_headers()),
                auth_header: None,
            });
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
            Ok(config) => load_custom_models_from_config(config),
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
        // The `models.toml` literal is the only key source: no store,
        // no environment, no command resolution.
        let provider_config = self.provider_request_configs.get(&model.provider).cloned();
        let api_key = provider_config
            .as_ref()
            .and_then(|config| config.api_key.clone())
            .filter(|key| !key.trim().is_empty());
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
