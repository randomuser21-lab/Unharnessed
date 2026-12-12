//! The session's configuration options, as the wire carries them.
//!
//! The agent publishes them (`config_option_update`) and answers with them
//! (`initialize`, `session/new`: the model and effort pickers read the current
//! value from here). `uh-daemon` builds them, `uh-tui` reads them, so the shape
//! is one type and `type` is a `String` on both ends rather than a literal only
//! the writing end could hold.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One selectable value (ACP `SessionConfigSelectOption`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionConfigSelectOption {
    pub value: String,
    pub name: String,
    /// The model details on a `model` value.
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// An option's current value: a select's value id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConfigValue {
    Select(String),
}

impl From<String> for ConfigValue {
    fn from(value: String) -> ConfigValue {
        ConfigValue::Select(value)
    }
}

/// One session configuration option (ACP `SessionConfigOption`): a `select`
/// with its values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionConfigOption {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub category: String,
    #[serde(rename = "currentValue")]
    pub current_value: ConfigValue,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<SessionConfigSelectOption>,
}

/// The model a `model` option names.
///
/// ACP's `currentValue` is a plain string, so the (provider, model) pair a
/// model choice needs rides in it as a JSON array — `["faux","faux-1"]`. Both
/// ends used to spell that encoding out by hand (the daemon writing it, the
/// screen parsing it back), which is one place too many to get it wrong; this
/// is that place. The settings take the same model as a `provider/model`
/// reference, so both spellings live here too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPair {
    pub provider: String,
    pub model: String,
}

impl ModelPair {
    #[must_use]
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> ModelPair {
        ModelPair {
            provider: provider.into(),
            model: model.into(),
        }
    }

    /// The option value: the serialized `[provider, model]` pair.
    #[must_use]
    pub fn to_wire(&self) -> String {
        serde_json::json!([self.provider, self.model]).to_string()
    }

    /// The model an option value names, or nothing when it is not a pair.
    /// Whitespace-padded and non-string members are not a pair.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<ModelPair> {
        let pair: Vec<String> = serde_json::from_str(value).ok()?;
        match pair.as_slice() {
            [provider, model] if !provider.is_empty() && !model.is_empty() => {
                Some(ModelPair::new(provider.clone(), model.clone()))
            }
            _ => None,
        }
    }

    /// The same model as the settings take it: `provider/model`. A provider id
    /// holds no `/`; a model id may, so the first one separates.
    #[must_use]
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    /// The model a `provider/model` reference names, or nothing when it is not
    /// one. The first `/` separates: `openai/gpt-4o`, `vendor/some/model`.
    #[must_use]
    pub fn from_reference(reference: &str) -> Option<ModelPair> {
        let (provider, model) = reference.split_once('/')?;
        (!provider.is_empty() && !model.is_empty()).then(|| ModelPair::new(provider, model))
    }
}

#[cfg(test)]
mod tests {
    use super::ModelPair;

    #[test]
    fn a_pair_round_trips_through_the_wire() {
        let pair = ModelPair::new("faux", "faux-1");
        assert_eq!(pair.to_wire(), r#"["faux","faux-1"]"#);
        assert_eq!(ModelPair::from_wire(&pair.to_wire()), Some(pair));
    }

    // What is not a pair, and must not be read as one: a bare id (the value
    // before the pair was introduced), a reference, a pair of one, a pair with
    // a non-string member, an empty provider or model, and nothing.
    #[test]
    fn what_is_not_a_pair_is_not_read_as_one() {
        for value in [
            "faux-1",
            "faux/faux-1",
            r#"["faux"]"#,
            r#"["faux",1]"#,
            r#"["","faux-1"]"#,
            r#"["faux",""]"#,
            r#"["faux","faux-1","extra"]"#,
            "",
        ] {
            assert_eq!(ModelPair::from_wire(value), None, "{value}");
        }
    }

    // A model id may hold a `/` — `vendor/some/model` — so the provider is
    // what comes before the FIRST one, and a reference must round-trip.
    #[test]
    fn a_reference_round_trips_and_splits_at_the_first_slash() {
        let pair = ModelPair::from_reference("vendor/some/model").expect("a reference");
        assert_eq!(pair.provider, "vendor");
        assert_eq!(pair.model, "some/model");
        assert_eq!(pair.reference(), "vendor/some/model");

        for value in ["faux-1", "/x", "faux/", ""] {
            assert_eq!(ModelPair::from_reference(value), None, "{value}");
        }
    }
}
