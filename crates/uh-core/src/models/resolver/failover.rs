//! Failover candidates and the initial-model selection.

use uh_types::ai::Model;

use super::cli::resolve_cli_model;
use super::scope::{build_fallback_model, find_preferred_default_model, ScopedModel};

#[must_use]
pub fn failover_candidates(current: &Model, available: &[Model]) -> Vec<Model> {
    // Same model id, other providers: first catalog entry wins per provider.
    let mut candidates: Vec<&Model> = Vec::new();
    for model in available
        .iter()
        .filter(|model| model.id == current.id && model.provider != current.provider)
    {
        if !candidates
            .iter()
            .any(|candidate| candidate.provider == model.provider)
        {
            candidates.push(model);
        }
    }
    // Rotate so the provider after `current` (by catalog position) leads:
    // with catalog order A, B, C the candidates for B are C then A.
    let current_position = available
        .iter()
        .position(|model| model.provider == current.provider);
    if let Some(position) = current_position {
        candidates.sort_by_key(|candidate| {
            let candidate_position = available
                .iter()
                .position(|model| model.provider == candidate.provider)
                .unwrap_or(usize::MAX);
            if candidate_position > position {
                candidate_position
            } else {
                candidate_position + available.len()
            }
        });
    }
    candidates.into_iter().cloned().collect()
}

/// Inputs to the startup-model lookup (TS `findInitialModel`, composed with
/// the `--models`-scope handling from `prepareSessionOptions`).
#[derive(Clone, Copy)]
pub struct InitialModelOptions<'a> {
    /// Explicit `--provider` flag.
    pub cli_provider: Option<&'a str>,
    /// Explicit `--model` flag (a `provider/model` reference is inferred).
    pub cli_model: Option<&'a str>,
    /// Models resolved from `--models` patterns (against the available
    /// catalog, TS `resolveModelScope`).
    pub scoped_models: &'a [ScopedModel],
    /// A continued/resumed session skips the scoped-model step (TS
    /// `isContinuing`).
    pub is_continuing: bool,
    /// Saved default provider (settings `defaultProvider`).
    pub default_provider: Option<&'a str>,
    /// Saved default model id (settings `defaultModel`).
    pub default_model_id: Option<&'a str>,
    /// The full catalog (custom + built-in, auth not filtered).
    pub all_models: &'a [Model],
    /// The auth-configured catalog (TS `refreshAvailableModels`).
    pub available_models: &'a [Model],
}

/// The startup model, in the TS priority order:
/// 1. CLI flags (`--provider` + `--model`, resolved against the full catalog;
///    an unresolved flagged model resolves to `None`, the caller's error)
/// 2. The `--models` scope: the saved default when it is in scope, else the
///    first scoped model (skipped for a continued session)
/// 3. The saved settings default, rebuilt from the provider template when the
///    saved id is missing from the catalog
/// 4. The featured default (the first provider's catalog-derived default)
/// 5. The first available model.
#[must_use]
pub fn find_initial_model(options: &InitialModelOptions<'_>) -> Option<Model> {
    let resolved = find_initial_model_inner(options);
    if let Some(model) = &resolved {
        tracing::debug!(
            event = "model_resolved",
            provider = %model.provider,
            model = %model.id,
            source = "initial"
        );
    }
    resolved
}

fn find_initial_model_inner(options: &InitialModelOptions<'_>) -> Option<Model> {
    if let (Some(provider), Some(pattern)) = (options.cli_provider, options.cli_model) {
        let resolved = resolve_cli_model(Some(provider), pattern, options.all_models);
        // A flagged model that cannot resolve fails the whole lookup; the
        // caller surfaces the error (TS exits the process at this point).
        return resolved.model;
    }
    if !options.scoped_models.is_empty() && !options.is_continuing {
        let saved_in_scope = options
            .default_provider
            .zip(options.default_model_id)
            .and_then(|(provider, id)| {
                options
                    .scoped_models
                    .iter()
                    .find(|scoped| scoped.model.provider == provider && scoped.model.id == id)
            });
        return saved_in_scope
            .or_else(|| options.scoped_models.first())
            .map(|scoped| scoped.model.clone());
    }
    if let (Some(provider), Some(id)) = (options.default_provider, options.default_model_id) {
        if let Some(found) = options
            .available_models
            .iter()
            .find(|model| model.provider == provider && model.id == id)
        {
            return Some(found.clone());
        }
        // A saved id missing from this build's snapshot survives on the
        // provider template.
        if let Some(rebuilt) = build_fallback_model(provider, id, options.available_models) {
            return Some(rebuilt);
        }
    }
    find_preferred_default_model(options.available_models)
        .cloned()
        .or_else(|| options.available_models.first().cloned())
}
