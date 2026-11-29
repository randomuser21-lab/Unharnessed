//! Private Prime Inference models (prime-inference-models.ts) and the
//! private-model id predicate (packages/ai prime-inference-model-catalog.ts).

use uh_types::ai::Model;

/// Private ids: `internal/*`, `dev/*`, or any id containing `:`.
#[must_use]
pub fn is_private_prime_inference_model_id(model_id: &str) -> bool {
    let normalized = model_id.to_lowercase();
    normalized.starts_with("internal/")
        || normalized.starts_with("dev/")
        || normalized.contains(':')
}

#[must_use]
pub fn is_private_prime_inference_model(model: &Model) -> bool {
    model.provider == "prime-inference" && is_private_prime_inference_model_id(&model.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_id_predicate() {
        assert!(is_private_prime_inference_model_id("internal/glm-5.2-fast"));
        assert!(is_private_prime_inference_model_id("DEV/x"));
        assert!(is_private_prime_inference_model_id("z-ai/glm:exacto"));
        assert!(!is_private_prime_inference_model_id("z-ai/glm-5.3"));
    }
}
