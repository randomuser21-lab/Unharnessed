//! API provider registry.
//!
//! Ported from `packages/ai/src/api-registry.ts`: providers register stream
//! functions per `api` identifier; `stream()`/`complete()` resolve the
//! provider for a model and forward.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use crate::event_stream::AssistantMessageEventStream;
use crate::types::{Context, Model, SimpleStreamOptions, StreamOptions};

/// A provider implementation for one API (the TS `ApiProvider`).
pub trait Provider: Send + Sync {
    /// The `api` identifier this provider serves, e.g. "openai-completions".
    fn api(&self) -> &str;

    fn stream(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&StreamOptions>,
    ) -> AssistantMessageEventStream;

    fn stream_simple(
        &self,
        model: &Model,
        context: &Context,
        options: Option<&SimpleStreamOptions>,
    ) -> AssistantMessageEventStream;
}

struct RegisteredProvider {
    provider: Arc<dyn Provider>,
    source_id: Option<String>,
}

fn registry() -> &'static RwLock<HashMap<String, RegisteredProvider>> {
    static REGISTRY: OnceLock<RwLock<HashMap<String, RegisteredProvider>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Register (or replace) the provider for `provider.api()`.
///
/// # Panics
///
/// Panics if the registry `RwLock` is poisoned (a thread panicked while
/// holding it).
pub fn register_api_provider(provider: Arc<dyn Provider>, source_id: Option<&str>) {
    let mut registry = registry().write().unwrap();
    registry.insert(
        provider.api().to_string(),
        RegisteredProvider {
            provider,
            source_id: source_id.map(std::string::ToString::to_string),
        },
    );
}

/// Look up the provider for an api identifier.
///
/// # Panics
///
/// Panics if the registry `RwLock` is poisoned (a thread panicked while
/// holding it).
#[must_use]
pub fn get_api_provider(api: &str) -> Option<Arc<dyn Provider>> {
    let resolved = registry()
        .read()
        .unwrap()
        .get(api)
        .map(|entry| entry.provider.clone());
    tracing::debug!(
        event = "provider_resolved",
        api,
        resolved = resolved.is_some()
    );
    resolved
}

/// Unregister providers installed with the given source id (extension teardown).
///
/// # Panics
///
/// Panics if the registry `RwLock` is poisoned (a thread panicked while
/// holding it).
pub fn unregister_api_providers(source_id: &str) {
    let mut registry = registry().write().unwrap();
    registry.retain(|_, entry| entry.source_id.as_deref() != Some(source_id));
}

/// Register the built-in providers (explicit Rust equivalent of the TS
/// side-effect import in `stream.ts` / `register-builtins.ts`).
///
/// Only OpenAI-compatible completions is built in. Any other `api` in the
/// model catalog resolves to no provider and surfaces a clear error through
/// [`crate::stream::stream`] rather than panicking.
///
/// # Panics
///
/// Panics if the registry `RwLock` is poisoned (a thread panicked while
/// holding it).
pub fn register_builtin_api_providers() {
    let mut registry = registry().write().unwrap();
    let builtins: Vec<Arc<dyn Provider>> = vec![Arc::new(
        crate::providers::openai_completions::OpenAICompletionsProvider,
    )];
    for provider in builtins {
        registry.insert(
            provider.api().to_string(),
            RegisteredProvider {
                provider,
                source_id: None,
            },
        );
    }
}

/// Ensure built-ins are present (idempotent; matches the TS import side effect).
pub fn ensure_builtins() {
    static ENSURED: OnceLock<()> = OnceLock::new();
    ENSURED.get_or_init(register_builtin_api_providers);
}
