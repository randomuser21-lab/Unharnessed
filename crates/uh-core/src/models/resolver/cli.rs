//! CLI model selection: `--model` parsing and the initial-model choice.

use uh_agent::types::ThinkingLevel;
use uh_types::ai::Model;

use super::scope::{build_fallback_model, parse_model_pattern};

/// Result of CLI model resolution.
#[derive(Debug, Default)]
pub struct ResolveCliModelResult {
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

/// Resolve one model from `--provider`/`--model` flags against the full
/// catalog (not just auth-configured models).
#[must_use]
pub fn resolve_cli_model(
    cli_provider: Option<&str>,
    cli_model: &str,
    all_models: &[Model],
) -> ResolveCliModelResult {
    let result = resolve_cli_model_inner(cli_provider, cli_model, all_models);
    match (&result.model, &result.error) {
        (Some(model), _) => tracing::debug!(
            event = "model_resolved",
            provider = %model.provider,
            model = %model.id,
            source = "cli"
        ),
        (None, Some(error)) => {
            tracing::warn!(event = "model_error", source = "cli", error = %error);
        }
        (None, None) => {}
    }
    result
}

fn resolve_cli_model_inner(
    cli_provider: Option<&str>,
    cli_model: &str,
    all_models: &[Model],
) -> ResolveCliModelResult {
    let mut result = ResolveCliModelResult::default();
    if all_models.is_empty() {
        result.error = Some(
            "No models available. Check your installation or add models to models.json."
                .to_string(),
        );
        return result;
    }
    let mut provider = None;
    if let Some(cli_provider) = cli_provider {
        let canonical = all_models
            .iter()
            .find(|model| model.provider.to_lowercase() == cli_provider.to_lowercase())
            .map(|model| model.provider.clone());
        if let Some(p) = canonical {
            provider = Some(p);
        } else {
            result.error = Some(format!(
                "Unknown provider \"{cli_provider}\". Use \"unharnessed model list\" to see available providers/models."
            ));
            return result;
        }
    }

    let mut pattern = cli_model.to_string();
    let mut inferred_provider = false;
    if provider.is_none() {
        if let Some(slash) = cli_model.find('/') {
            let maybe_provider = &cli_model[..slash];
            let canonical = all_models
                .iter()
                .find(|model| model.provider.to_lowercase() == maybe_provider.to_lowercase())
                .map(|model| model.provider.clone());
            if let Some(p) = canonical {
                provider = Some(p);
                pattern = cli_model[slash + 1..].to_string();
                inferred_provider = true;
            }
        }
    }

    // Exact matches without provider inference (ids that contain slashes).
    if provider.is_none() {
        let lower = cli_model.to_lowercase();
        let exact = all_models
            .iter()
            .find(|model| {
                model.id.to_lowercase() == lower
                    || format!("{}/{}", model.provider, model.id).to_lowercase() == lower
            })
            .cloned();
        if let Some(model) = exact {
            result.model = Some(model);
            return result;
        }
    }

    if let Some(provider) = &provider {
        if cli_provider.is_some() {
            let prefix = format!("{provider}/");
            if pattern.to_lowercase().starts_with(&prefix.to_lowercase()) {
                pattern = pattern[prefix.len()..].to_string();
            }
        }
    }

    let candidates: Vec<&Model> = match &provider {
        Some(provider) => all_models
            .iter()
            .filter(|model| model.provider == *provider)
            .collect(),
        None => all_models.iter().collect(),
    };
    // Scope to the candidate slice for pattern parsing.
    let candidate_refs: Vec<Model> = candidates.into_iter().cloned().collect();
    let parsed = parse_model_pattern(&pattern, &candidate_refs, true);
    if let Some(model) = parsed.model {
        return ResolveCliModelResult {
            model: Some(model.clone()),
            thinking_level: parsed.thinking_level,
            warning: parsed.warning,
            error: None,
        };
    }

    if inferred_provider {
        let lower = cli_model.to_lowercase();
        let exact = all_models
            .iter()
            .find(|model| {
                model.id.to_lowercase() == lower
                    || format!("{}/{}", model.provider, model.id).to_lowercase() == lower
            })
            .cloned();
        if let Some(model) = exact {
            result.model = Some(model);
            return result;
        }
        let fallback = parse_model_pattern(cli_model, all_models, true);
        if fallback.model.is_some() {
            return ResolveCliModelResult {
                model: fallback.model.cloned(),
                thinking_level: fallback.thinking_level,
                warning: fallback.warning,
                error: None,
            };
        }
    }

    if let Some(provider) = &provider {
        if let Some(fallback_model) = build_fallback_model(provider, &pattern, all_models) {
            let fallback_warning = match parsed.warning {
                Some(warning) => format!(
                    "{warning} Model \"{pattern}\" not found for provider \"{provider}\". Using custom model id."
                ),
                None => format!(
                    "Model \"{pattern}\" not found for provider \"{provider}\". Using custom model id."
                ),
            };
            return ResolveCliModelResult {
                model: Some(fallback_model),
                thinking_level: None,
                warning: Some(fallback_warning),
                error: None,
            };
        }
    }

    let display = match &provider {
        Some(provider) => format!("{provider}/{pattern}"),
        None => cli_model.to_string(),
    };
    result.error = Some(format!(
        "Model \"{display}\" not found. Use \"unharnessed model list\" to see available models."
    ));
    result
}
