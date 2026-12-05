//! Service-tier pricing for OpenAI-compatible completions.
//!
//! The Responses-specific stream hooks were removed with the subscription
//! providers; the price multiplier is still applied by the completions
//! stream when a proxy reports a service tier on an OpenAI-compatible
//! request.

use crate::types::Usage;

/// Multipliers per <https://developers.openai.com/api/docs/pricing>.
fn get_service_tier_cost_multiplier(model_id: &str, service_tier: Option<&str>) -> f64 {
    match service_tier {
        Some("flex") => 0.5,
        Some("priority") => {
            if model_id == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        _ => 1.0,
    }
}

/// Apply service-tier pricing multipliers to a usage block.
pub(crate) fn apply_service_tier_pricing(
    usage: &mut Usage,
    service_tier: Option<&str>,
    model_id: &str,
) {
    let multiplier = get_service_tier_cost_multiplier(model_id, service_tier);
    // The multiplier table is discrete; equality with the 1.0 sentinel is the no-op contract.
    #[allow(clippy::float_cmp)]
    if multiplier == 1.0 {
        return;
    }
    usage.cost.input = (usage.cost.input.as_f64() * multiplier).into();
    usage.cost.output = (usage.cost.output.as_f64() * multiplier).into();
    usage.cost.cache_read = (usage.cost.cache_read.as_f64() * multiplier).into();
    usage.cost.cache_write = (usage.cost.cache_write.as_f64() * multiplier).into();
    usage.cost.total = (usage.cost.input.as_f64()
        + usage.cost.output.as_f64()
        + usage.cost.cache_read.as_f64()
        + usage.cost.cache_write.as_f64())
    .into();
}
