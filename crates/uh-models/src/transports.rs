//! The compiled transport table.
//!
//! The compiled model catalog (`uh_ai::models_generated`, ported from the TS
//! `models.generated.ts`) is the hand-maintained table of transports the
//! client implements, including the offline catalog entries compiled into
//! the binary. It only changes with a client release — the catalog can
//! select among these transports but never introduce one.

use std::sync::LazyLock;

use crate::Model;

/// The compiled catalog, shared as one immutable list (the TS
/// `installedModels`).
#[must_use]
pub fn compiled_models() -> &'static [Model] {
    static COMPILED: LazyLock<Vec<Model>> = LazyLock::new(|| {
        let mut models: Vec<Model> = uh_ai::models_generated::get_providers()
            .into_iter()
            .flat_map(uh_ai::models_generated::get_models)
            .cloned()
            .collect();
        models.shrink_to_fit();
        models
    });
    &COMPILED
}

/// Private routing ids are not shipped as compiled onboarding entries.
#[must_use]
fn is_private_catalog_id(model_id: &str) -> bool {
    let normalized = model_id.to_ascii_lowercase();
    normalized.starts_with("internal/")
        || normalized.starts_with("dev/")
        || normalized.contains(':')
}

/// The compiled offline catalog entries as a cached, shared slice (the
/// onboarding fallback before the first live catalog fetch). The filtered
/// set is computed once so the catalog chain borrows it on each resolve
/// instead of re-cloning every `Model`.
#[must_use]
pub fn offline_catalog_entries_slice() -> &'static [Model] {
    static OFFLINE: LazyLock<Vec<Model>> = LazyLock::new(|| {
        compiled_models()
            .iter()
            .filter(|model| model.provider == "prime-inference" && !is_private_catalog_id(&model.id))
            .cloned()
            .collect()
    });
    &OFFLINE
}

/// Owned form of [`offline_catalog_entries_slice`] for callers that consume
/// the entries by value (the bundled-asset join).
#[must_use]
pub fn offline_catalog_entries() -> Vec<Model> {
    offline_catalog_entries_slice().to_vec()
}
