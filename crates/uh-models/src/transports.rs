//! The compiled transport table.
//!
//! The compiled model catalog (`uh_ai::models_generated`, ported from the TS
//! `models.generated.ts`) is the hand-maintained table of transports the
//! client implements, including the offline catalog entries compiled into
//! the binary. It only changes with a client release — the catalog can
//! select among these transports but never introduce one.

use std::collections::HashSet;
use std::sync::LazyLock;

use crate::Model;

/// The compiled catalog, shared as one immutable list (the TS
/// `installedModels`). The entries are the generated `static` models, so the
/// list holds references and never copies a model.
#[must_use]
pub fn compiled_models() -> &'static [&'static Model] {
    static COMPILED: LazyLock<Vec<&'static Model>> = LazyLock::new(|| {
        let mut models: Vec<&'static Model> = uh_ai::models_generated::get_providers()
            .into_iter()
            .flat_map(uh_ai::models_generated::get_models)
            .collect();
        models.shrink_to_fit();
        models
    });
    &COMPILED
}

/// The compiled entries `models` does not already list, keyed by
/// `(provider, id)`. The chain (cache layer) and the bundled snapshot loader
/// both join the offline catalog through this one definition.
#[must_use]
pub fn missing_compiled_models(models: &[Model]) -> Vec<&'static Model> {
    let listed: HashSet<(&str, &str)> = models
        .iter()
        .map(|model| (model.provider.as_str(), model.id.as_str()))
        .collect();
    compiled_models()
        .iter()
        .copied()
        .filter(|model| !listed.contains(&(model.provider.as_str(), model.id.as_str())))
        .collect()
}
