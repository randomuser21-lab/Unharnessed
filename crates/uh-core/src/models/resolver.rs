//! Model resolution, scoping, and CLI selection. Port of model-resolver.ts.

mod cli;
mod failover;
mod scope;

pub use cli::{resolve_cli_model, ResolveCliModelResult};
pub use failover::{failover_candidates, find_initial_model, InitialModelOptions};
pub use scope::{
    build_fallback_model, find_exact_model_reference_match, find_preferred_default_model,
    resolve_model_scope_from_models, ScopedModel,
};

#[cfg(test)]
mod tests {
    use super::scope::{fuzzy_exact, fuzzy_match_model};
    use super::*;
    use uh_agent::types::ThinkingLevel;
    use uh_types::ai::Model;

    fn model(provider: &str, id: &str, name: &str) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": name, "api": "openai-completions", "provider": provider,
            "baseUrl": "", "reasoning": false, "input": [], "cost": {
                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0
            },
            "contextWindow": 100_000, "maxTokens": 8192
        }))
        .unwrap()
    }

    fn catalog() -> Vec<Model> {
        vec![
            model("anthropic", "claude-sonnet-4-5", "Sonnet"),
            model("anthropic", "claude-sonnet-4-5-20250929", "Sonnet dated"),
            model("zai", "glm-5.3", "GLM"),
            model("openrouter", "openai/gpt-4o", "GPT-4o"),
        ]
    }

    #[test]
    fn failover_candidates_order_by_catalog_after_current() {
        let mut catalog = catalog();
        catalog.push(model("deepseek", "glm-5.3", "GLM via deepseek"));
        catalog.push(model("openrouter", "glm-5.3", "GLM via openrouter"));
        // The zai entry (provider at catalog position 2) fails over to the
        // providers after it in catalog order (openrouter's provider first
        // appears at position 3, deepseek at 4).
        let current = model("zai", "glm-5.3", "GLM");
        let candidates = failover_candidates(&current, &catalog);
        assert_eq!(
            candidates
                .iter()
                .map(|model| model.provider.as_str())
                .collect::<Vec<_>>(),
            vec!["openrouter", "deepseek"]
        );
        // A later provider wraps to the front of the catalog.
        let current = model("openrouter", "glm-5.3", "GLM");
        let candidates = failover_candidates(&current, &catalog);
        assert_eq!(
            candidates
                .iter()
                .map(|model| model.provider.as_str())
                .collect::<Vec<_>>(),
            vec!["deepseek", "zai"]
        );
        // No other provider serves the model: no candidates, no failover.
        let current = model("anthropic", "claude-sonnet-4-5", "Sonnet");
        assert_eq!(failover_candidates(&current, &catalog).len(), 0);
        // The current provider itself is never a candidate, even when the
        // catalog carries a second entry for it.
        let current = model("deepseek", "glm-5.3", "GLM");
        let candidates = failover_candidates(&current, &catalog);
        assert!(candidates.iter().all(|model| model.provider != "deepseek"));
    }

    #[test]
    fn exact_and_fuzzy_matching() {
        let catalog = catalog();
        let exact = find_exact_model_reference_match("anthropic/claude-sonnet-4-5", &catalog);
        assert_eq!(exact.map(|m| m.id.as_str()), Some("claude-sonnet-4-5"));
        // Bare id matches uniquely.
        assert_eq!(
            fuzzy_exact("claude-sonnet", &catalog).map(|m| m.id.as_str()),
            Some("claude-sonnet-4-5")
        );
        // Aliases beat dated versions in fuzzy matching.
        let fuzzy = fuzzy_match_model("claude-sonnet", &catalog);
        assert_eq!(fuzzy.map(|m| m.id.as_str()), Some("claude-sonnet-4-5"));
    }

    #[test]
    fn scoped_patterns_and_thinking_levels() {
        let catalog = catalog();
        let patterns = vec!["claude-sonnet".to_string(), "glm-5.3:high".to_string()];
        let scoped = resolve_model_scope_from_models(&patterns, &catalog);
        assert_eq!(scoped.len(), 2);
        assert_eq!(scoped[0].model.id, "claude-sonnet-4-5");
        assert!(scoped[0].thinking_level.is_none());
        assert_eq!(scoped[1].thinking_level, Some(ThinkingLevel::High));
    }

    #[test]
    fn cli_provider_model_resolution() {
        let catalog = catalog();
        let resolved = resolve_cli_model(Some("anthropic"), "claude-sonnet-4-5", &catalog);
        assert!(resolved.error.is_none());
        assert_eq!(
            resolved.model.as_ref().map(|m| m.id.as_str()),
            Some("claude-sonnet-4-5")
        );

        let inferred = resolve_cli_model(None, "anthropic/claude-sonnet-4-5", &catalog);
        assert!(inferred.error.is_none());
        assert_eq!(
            inferred.model.as_ref().map(|m| m.provider.as_str()),
            Some("anthropic")
        );

        let unknown = resolve_cli_model(Some("nope"), "x", &catalog);
        assert!(unknown.error.unwrap().contains("Unknown provider"));

        let missing = resolve_cli_model(Some("anthropic"), "missing-model", &catalog);
        // Falls back to the provider template with a warning.
        assert_eq!(
            missing.model.as_ref().map(|m| m.id.as_str()),
            Some("missing-model")
        );
        assert!(missing.warning.unwrap().contains("Using custom model id"));
    }

    #[test]
    fn openrouter_slash_ids_resolve_without_provider_inference() {
        let catalog = catalog();
        let resolved = resolve_cli_model(None, "openai/gpt-4o", &catalog);
        assert!(resolved.error.is_none());
        assert_eq!(
            resolved.model.as_ref().map(|m| m.provider.as_str()),
            Some("openrouter")
        );
    }

    /// The compiled per-provider id is only a hint: a default must come
    /// from the resolved catalog so a renamed/dropped catalog entry never
    /// sends resolution to a model the catalog does not carry.
    #[test]
    fn provider_defaults_are_derived_from_the_resolved_catalog() {
        let mut catalog = vec![
            model("anthropic", "claude-sonnet-4-5", "Sonnet"),
            model("anthropic", "claude-future", "Future"),
        ];
        catalog[1].featured = Some(true);
        catalog[1].cost.input = uh_types::JsNumber::from(7.0);

        // The compiled id is absent: the featured catalog entry is the
        // provider default instead.
        let preferred = find_preferred_default_model(&catalog).expect("preferred default");
        assert_eq!(preferred.id, "claude-future");

        // An unknown id inherits that catalog-carried template, not
        // catalog[0]'s, and not a table-only id.
        let fallback = build_fallback_model("anthropic", "custom-id", &catalog).expect("fallback");
        assert_eq!(fallback.id, "custom-id");
        assert_eq!(fallback.cost.input.0, 7.0);

        // A provider absent from the compiled table still resolves a
        // fallback from its own catalog entry.
        let unlisted = vec![model("new-provider", "base-model", "Base")];
        let fallback = build_fallback_model("new-provider", "custom-id", &unlisted)
            .expect("unlisted provider fallback");
        assert_eq!(fallback.id, "custom-id");
    }

    #[test]
    fn initial_model_prefers_cli_flags() {
        let catalog = catalog();
        let options = InitialModelOptions {
            cli_provider: Some("anthropic"),
            cli_model: Some("claude-sonnet-4-5"),
            scoped_models: &[],
            is_continuing: false,
            default_provider: Some("openrouter"),
            default_model_id: Some("openai/gpt-4o"),
            all_models: &catalog,
            available_models: &catalog,
        };
        let model = find_initial_model(&options).expect("flagged model resolves");
        assert_eq!(model.provider, "anthropic");
        assert_eq!(model.id, "claude-sonnet-4-5");
    }

    #[test]
    fn initial_model_saved_default_wins_over_featured_default() {
        let catalog = catalog();
        let options = InitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: false,
            default_provider: Some("anthropic"),
            default_model_id: Some("claude-sonnet-4-5"),
            all_models: &catalog,
            available_models: &catalog,
        };
        let model = find_initial_model(&options).expect("saved default resolves");
        assert_eq!(model.provider, "anthropic");
        assert_eq!(model.id, "claude-sonnet-4-5");
    }

    #[test]
    fn initial_model_rebuilds_missing_saved_id_on_template() {
        let catalog = catalog();
        let options = InitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: false,
            default_provider: Some("anthropic"),
            default_model_id: Some("claude-future-model"),
            all_models: &catalog,
            available_models: &catalog,
        };
        let model = find_initial_model(&options).expect("template rebuild resolves");
        assert_eq!(model.provider, "anthropic");
        assert_eq!(model.id, "claude-future-model");
    }

    #[test]
    fn initial_model_falls_back_to_the_first_provider_default() {
        let catalog = catalog();
        let options = InitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &[],
            is_continuing: false,
            default_provider: None,
            default_model_id: None,
            all_models: &catalog,
            available_models: &catalog,
        };
        // The first provider's catalog-derived default wins.
        let model = find_initial_model(&options).expect("provider default resolves");
        assert_eq!(model.provider, "anthropic");
        assert_eq!(model.id, "claude-sonnet-4-5");
        // An empty available catalog resolves to nothing.
        let empty = InitialModelOptions {
            available_models: &[],
            ..options
        };
        assert_eq!(find_initial_model(&empty), None);
    }

    #[test]
    fn initial_model_scope_prefers_saved_default_in_scope() {
        let catalog = catalog();
        let scoped = resolve_model_scope_from_models(
            &["claude-sonnet".to_string(), "glm".to_string()],
            &catalog,
        );
        let options = InitialModelOptions {
            cli_provider: None,
            cli_model: None,
            scoped_models: &scoped,
            is_continuing: false,
            default_provider: Some("zai"),
            default_model_id: Some("glm-5.3"),
            all_models: &catalog,
            available_models: &catalog,
        };
        let model = find_initial_model(&options).expect("scoped model resolves");
        assert_eq!(model.provider, "zai");
        // The saved default is in scope and wins over scoped order.
        assert_eq!(model.id, "glm-5.3");
        // A continued session skips the scope entirely.
        let continued = InitialModelOptions {
            is_continuing: true,
            ..options
        };
        let model = find_initial_model(&continued).expect("saved default resolves");
        assert_eq!(model.provider, "zai");
        assert_eq!(model.id, "glm-5.3");
    }
}
