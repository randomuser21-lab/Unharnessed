//! //! The model registry descriptor and the service-tier eligibility helpers.

use serde::{Deserialize, Serialize};

use crate::ai::{Api, ModelCompat, Provider, ThinkingLevelMap};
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
    /// Un-modeled input modality: any other string a model catalog carries
    /// (a newer product may add modalities this build does not know). Kept
    /// so a future catalog never rejects the whole [`Model`]; round-trips
    /// as `"other"`.
    #[serde(other)]
    Other,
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
    /// Lenient on load: keys this build does not model (a catalog written by
    /// a newer product) are dropped instead of failing the whole [`Model`] -
    /// the forward-compatibility contract [`ModelInput::Other`] applies to
    /// values. Serialization stays exact.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_lenient_thinking_level_map"
    )]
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

/// Deserialize a [`ThinkingLevelMap`] leniently: keys this build does not
/// model (a catalog written by a newer product) are dropped instead of
/// failing the whole [`Model`] - the forward-compatibility contract
/// [`ModelInput::Other`] applies to values. Values stay strict (a wire
/// string or null, nothing else), so genuine corruption still surfaces.
fn deserialize_lenient_thinking_level_map<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ThinkingLevelMap>, D::Error> {
    let Some(entries) = Option::<serde_json::Map<String, serde_json::Value>>::deserialize(
        deserializer,
    )?
    else {
        return Ok(None);
    };
    let mut map = ThinkingLevelMap::new();
    for (key, value) in entries {
        let Ok(level) = serde_json::from_value::<crate::ai::ModelThinkingLevel>(
            serde_json::Value::String(key),
        ) else {
            continue; // un-modeled level key: dropped, never fails the Model
        };
        let mapped = match value {
            serde_json::Value::String(text) => Some(text),
            serde_json::Value::Null => None,
            other => {
                return Err(serde::de::Error::custom(format!(
                    "thinking level map values must be a string or null, got {other}"
                )));
            }
        };
        map.insert(level, mapped);
    }
    Ok(Some(map))
}

// The unit battery lives in the child module (ai::tests); its use-super
