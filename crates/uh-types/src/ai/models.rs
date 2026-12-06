//! //! The model registry descriptor and the service-tier eligibility helpers.

use serde::{Deserialize, Serialize};

use crate::ai::{Api, ModelCompat, Provider, ServiceTier, ThinkingLevelMap};
use crate::JsNumber;

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    /// $/million tokens.
    pub input: JsNumber,
    pub output: JsNumber,
    pub cache_read: JsNumber,
    pub cache_write: JsNumber,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelInput {
    Text,
    Image,
}
/// Unified model descriptor for the model registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub name: String,
    pub api: Api,
    pub provider: Provider,
    #[serde(rename = "baseUrl")]
    pub base_url: String,
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level_map: Option<ThinkingLevelMap>,
    pub input: Vec<ModelInput>,
    pub cost: ModelCost,
    #[serde(rename = "contextWindow")]
    pub context_window: u64,
    #[serde(rename = "maxTokens")]
    pub max_tokens: u64,
    /// Flagship model surfaced above non-featured models of the same provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub featured: Option<bool>,
    /// Extra request headers. Ordered (`BTreeMap`): the model serializes
    /// into wire JSON (the model catalog) and unordered iteration would
    /// leak random key order into the bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::BTreeMap<String, String>>,
    /// Compatibility overrides; auto-detected from `baseUrl` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<ModelCompat>,
}

/// TS `supportsServiceTier` over the eligibility fields: whether a
/// provider accepts (and honors) a requested service tier. The Model-typed
/// [`supports_service_tier`] delegates here.
#[must_use]
fn supports_service_tier_fields(
    provider: &str,
    api: &str,
    model_id: &str,
    tier: ServiceTier,
) -> bool {
    if tier == ServiceTier::Default {
        return true;
    }
    let openai_responses = provider == "openai" && api == "openai-responses";
    if !openai_responses {
        return false;
    }
    // "auto" defers the tier choice to OpenAI and is valid for every model
    // there; "scale" is entitlement-gated, so pass it through for callers
    // that have it.
    if matches!(tier, ServiceTier::Auto | ServiceTier::Scale) {
        return true;
    }
    let eligible_id = model_id == "gpt-5.4"
        || model_id == "gpt-5.5"
        || model_id == "gpt-5.6"
        || model_id == "gpt-6-astra"
        || model_id.starts_with("gpt-5.6-");
    if tier == ServiceTier::Priority {
        return eligible_id;
    }
    // Flex processing is an API-key feature; the ChatGPT (Codex OAuth)
    // backend has no flex tier.
    tier == ServiceTier::Flex && eligible_id
}

/// TS `supportsServiceTier`: whether a model's provider accepts (and
/// honors) a requested tier. The single eligibility predicate behind the
/// `/tier` command, the settings row, and the `/fast` toggle (the TS
/// product keeps the same function in the shared AI package).
///
/// Crate-internal: the public surface is [`clamp_service_tier`] (the
/// `/tier` clamp) and [`supports_fast_mode`] (the `/fast` gate), which is
/// what the surfaces outside this crate call.
#[must_use]
pub(crate) fn supports_service_tier(model: &Model, tier: ServiceTier) -> bool {
    supports_service_tier_fields(&model.provider, &model.api, &model.id, tier)
}

/// TS `clampServiceTier`: clamp a requested tier to `default` when the
/// model does not support it. An absent model (a session with no resolved
/// model) clamps every non-default tier, exactly like the TS
/// `model == null` arm; an unset (`null`) preference passes through.
#[must_use]
pub fn clamp_service_tier(model: Option<&Model>, tier: Option<ServiceTier>) -> Option<ServiceTier> {
    match tier {
        None | Some(ServiceTier::Default) => tier,
        Some(tier) => model
            .is_some_and(|model| supports_service_tier(model, tier))
            .then_some(tier)
            .or(Some(ServiceTier::Default)),
    }
}

/// TS `supportsFastMode` (now `supportsServiceTier(model, "priority")`):
/// the fast-mode (priority) tier exists on the eligible ids served over
/// the `OpenAI` Responses APIs. Shared by the surfaces that gate the
/// `/fast` command on model eligibility.
#[must_use]
pub fn supports_fast_mode(model: &Model) -> bool {
    supports_service_tier(model, ServiceTier::Priority)
}

// The unit battery lives in the child module (ai::tests); its use-super
