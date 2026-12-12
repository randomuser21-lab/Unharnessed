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
