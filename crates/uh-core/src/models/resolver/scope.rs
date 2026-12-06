//! Model scoping: exact/fuzzy reference matching, fallback construction,
//! and scope resolution.

use uh_agent::types::ThinkingLevel;
use uh_types::ai::Model;

/// (custom) model list, so no default names a model the user cannot select.
fn catalog_default_model<'a>(provider: &str, available_models: &'a [Model]) -> Option<&'a Model> {
    let mut first = None;
    for model in available_models
        .iter()
        .filter(|model| model.provider == provider)
    {
        if first.is_none() {
            first = Some(model);
        }
        if model.featured == Some(true) {
            return Some(model);
        }
    }
    first
}

/// A resolved model plus an explicit thinking level from the pattern.
#[derive(Debug, Clone)]
pub struct ScopedModel {
    pub model: Model,
    pub thinking_level: Option<ThinkingLevel>,
}

/// True when a model id looks like an alias (no date suffix).
pub(super) fn is_alias(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    id.len() < 9
        || !id[id.len() - 9..].starts_with('-')
        || id[id.len() - 8..].parse::<u32>().is_err()
}

/// Exact reference match: canonical provider/id, provider/id split, or an
/// unambiguous bare id.
#[must_use]
pub fn find_exact_model_reference_match<'a>(
    model_reference: &str,
    available_models: &'a [Model],
) -> Option<&'a Model> {
    let trimmed = model_reference.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.to_lowercase();
    let canonical: Vec<&Model> = available_models
        .iter()
        .filter(|model| format!("{}/{}", model.provider, model.id).to_lowercase() == normalized)
        .collect();
    if canonical.len() == 1 {
        return Some(canonical[0]);
    }
    if canonical.len() > 1 {
        return None;
    }
    if let Some(slash) = trimmed.find('/') {
        let provider = trimmed[..slash].trim();
        let model_id = trimmed[slash + 1..].trim();
        if !provider.is_empty() && !model_id.is_empty() {
            let provider_matches: Vec<&Model> = available_models
                .iter()
                .filter(|model| {
                    model.provider.to_lowercase() == provider.to_lowercase()
                        && model.id.to_lowercase() == model_id.to_lowercase()
                })
                .collect();
            if provider_matches.len() == 1 {
                return Some(provider_matches[0]);
            }
            if provider_matches.len() > 1 {
                return None;
            }
        }
    }
    let id_matches: Vec<&Model> = available_models
        .iter()
        .filter(|model| model.id.to_lowercase() == normalized)
        .collect();
    if id_matches.len() == 1 {
        Some(id_matches[0])
    } else {
        None
    }
}

pub(super) fn fuzzy_match_model<'a>(
    pattern: &str,
    available_models: &'a [Model],
) -> Option<&'a Model> {
    let normalized = pattern.to_lowercase();
    let matches: Vec<&Model> = available_models
        .iter()
        .filter(|model| {
            model.id.to_lowercase().contains(&normalized)
                || model.name.to_lowercase().contains(&normalized)
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    let (aliases, dated): (Vec<&Model>, Vec<&Model>) =
        matches.into_iter().partition(|model| is_alias(&model.id));
    let pool = if aliases.is_empty() { dated } else { aliases };
    pool.into_iter().max_by(|a, b| a.id.cmp(&b.id))
}

/// Rebuild an unknown id on a provider template (custom/unlisted models).
#[must_use]
pub fn build_fallback_model(
    provider: &str,
    model_id: &str,
    available_models: &[Model],
) -> Option<Model> {
    let provider_models: Vec<&Model> = available_models
        .iter()
        .filter(|model| model.provider == provider)
        .collect();
    if provider_models.is_empty() {
        return None;
    }
    // Derive the template from the resolved catalog, not from the
    // compiled id alone: a provider missing from the table (or whose
    // compiled id was renamed upstream) still has catalog carriers.
    let template = catalog_default_model(provider, available_models)?;
    let mut model = template.clone();
    model.id = model_id.to_string();
    model.name = model_id.to_string();
    Some(model)
}

/// Preferred default: the catalog-derived default of the first provider in
/// catalog order.
#[must_use]
pub fn find_preferred_default_model(available_models: &[Model]) -> Option<&Model> {
    // Walk providers in catalog order, deriving each provider's default
    // from the catalog (featured entry, compiled id when present, else the
    // first entry) so the result is always a model the catalog carries.
    let mut seen_providers = Vec::new();
    for model in available_models {
        if seen_providers.contains(&model.provider) {
            continue;
        }
        seen_providers.push(model.provider.clone());
        if let Some(default) = catalog_default_model(&model.provider, available_models) {
            return Some(default);
        }
    }
    None
}

pub(super) fn is_valid_thinking_level(value: &str) -> bool {
    matches!(
        value,
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

pub(super) fn parse_thinking_level(value: &str) -> Option<ThinkingLevel> {
    match value {
        "off" => Some(ThinkingLevel::Off),
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => None,
    }
}

pub(super) struct ParsedModelResult<'a> {
    pub(super) model: Option<&'a Model>,
    pub(super) thinking_level: Option<ThinkingLevel>,
    pub(super) warning: Option<String>,
}

/// `model:level` parsing; colon-suffixed ids (`vendor:exacto`) fall through
/// when the suffix is not a valid level.
pub(super) fn parse_model_pattern<'a>(
    pattern: &str,
    available_models: &'a [Model],
    strict: bool,
) -> ParsedModelResult<'a> {
    if let Some(exact) = fuzzy_exact(pattern, available_models) {
        return ParsedModelResult {
            model: Some(exact),
            thinking_level: None,
            warning: None,
        };
    }
    let Some(last_colon) = pattern.rfind(':') else {
        return ParsedModelResult {
            model: None,
            thinking_level: None,
            warning: None,
        };
    };
    let prefix = &pattern[..last_colon];
    let suffix = &pattern[last_colon + 1..];
    if is_valid_thinking_level(suffix) {
        let result = parse_model_pattern(prefix, available_models, strict);
        if result.model.is_some() {
            return ParsedModelResult {
                model: result.model,
                thinking_level: Some(parse_thinking_level(suffix).expect("validated")),
                warning: result.warning,
            };
        }
        return result;
    }
    if strict {
        return ParsedModelResult {
            model: None,
            thinking_level: None,
            warning: None,
        };
    }
    let result = parse_model_pattern(prefix, available_models, strict);
    if result.model.is_some() {
        return ParsedModelResult {
            model: result.model,
            thinking_level: None,
            warning: Some(format!(
                "Invalid thinking level \"{suffix}\" in pattern \"{pattern}\". Using default instead."
            )),
        };
    }
    result
}

/// Exact match first, then fuzzy (`tryMatchModel`).
pub(super) fn fuzzy_exact<'a>(pattern: &str, available_models: &'a [Model]) -> Option<&'a Model> {
    find_exact_model_reference_match(pattern, available_models)
        .or_else(|| fuzzy_match_model(pattern, available_models))
}

/// Glob match (`?*[]` patterns, case-insensitive) against provider/id and id.
pub(super) fn glob_matches(pattern: &str, model: &Model) -> bool {
    let full_id = format!("{}/{}", model.provider, model.id);
    let matcher = globset::Glob::new(pattern)
        .ok()
        .and_then(|glob| glob.compile_matcher().into());
    match matcher {
        Some(matcher) => matcher.is_match(&full_id) || matcher.is_match(&model.id),
        None => false,
    }
}

/// Resolve model patterns to scoped models: exact/fuzzy for plain patterns,
/// glob expansion for wildcard patterns; `pattern:level` applies a level.
#[must_use]
pub fn resolve_model_scope_from_models(
    patterns: &[String],
    available_models: &[Model],
) -> Vec<ScopedModel> {
    let mut scoped: Vec<ScopedModel> = Vec::new();
    for pattern in patterns {
        if pattern.contains('*') || pattern.contains('?') || pattern.contains('[') {
            let (glob_pattern, thinking_level) = match pattern.rfind(':') {
                Some(idx) if is_valid_thinking_level(&pattern[idx + 1..]) => {
                    (&pattern[..idx], parse_thinking_level(&pattern[idx + 1..]))
                }
                _ => (pattern.as_str(), None),
            };
            let matching: Vec<&Model> = available_models
                .iter()
                .filter(|model| {
                    let case_fold = glob_pattern.to_lowercase();
                    glob_matches(&case_fold, model) || glob_matches(glob_pattern, model)
                })
                .collect();
            if matching.is_empty() {
                eprintln!("Warning: No models match pattern \"{pattern}\"");
                continue;
            }
            for model in matching {
                if !scoped.iter().any(|sm| models_equal(&sm.model, model)) {
                    scoped.push(ScopedModel {
                        model: model.clone(),
                        thinking_level,
                    });
                }
            }
            continue;
        }
        let parsed = parse_model_pattern(pattern, available_models, false);
        if let Some(warning) = &parsed.warning {
            eprintln!("Warning: {warning}");
        }
        let Some(model) = parsed.model else {
            eprintln!("Warning: No models match pattern \"{pattern}\"");
            continue;
        };
        if !scoped.iter().any(|sm| models_equal(&sm.model, model)) {
            scoped.push(ScopedModel {
                model: model.clone(),
                thinking_level: parsed.thinking_level,
            });
        }
    }
    scoped
}

pub(super) fn models_equal(a: &Model, b: &Model) -> bool {
    a.provider == b.provider && a.id == b.id
}
