//! The compiled transport table.
//!
//! The compiled model catalog (`uh_ai::models_generated`, ported from the TS
//! `models.generated.ts`) is the hand-maintained table of transports the
//! client implements: 42 `(provider, api, baseUrl)` tuples across 31 public
//! providers, plus the 110 offline Prime Inference entries (live-fetch
//! domain, one transport tuple of its own). It only changes with a client
//! release — the catalog can select among these transports but never
//! introduce one.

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

/// The compiled offline Prime Inference entries (the onboarding fallback
/// before the first credentialed fetch). Private ids (internal/, dev/, ids
/// containing `:`) never ship compiled.
#[must_use]
pub fn prime_inference_offline_entries() -> Vec<Model> {
    compiled_models()
        .iter()
        .filter(|model| {
            model.provider == "prime-inference"
                && !crate::prime_inference::is_private_prime_inference_model_id(&model.id)
        })
        .cloned()
        .collect()
}
