//! Reading the agent's JSON answers: the few accessors its settings
//! screen and its providers list share, so both read a field the same way,
//! and the two readers that turn an answer into a type.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::text::clean;

/// The text under `key`, made safe to put on the screen.
pub(crate) fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(clean)
}

/// Whether the flag under `key` is set to true.
pub(crate) fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool) == Some(true)
}

/// Why the agent refused a request: its own words (`data.details`, or
/// `data.reason`), else the error's message, else `otherwise`.
pub(crate) fn why(frame: &Value, otherwise: &str) -> String {
    clean(
        frame
            .pointer("/error/data/details")
            .or_else(|| frame.pointer("/error/data/reason"))
            .or_else(|| frame.pointer("/error/message"))
            .and_then(Value::as_str)
            .unwrap_or(otherwise),
    )
}

/// A field of one of the agent's answers, read so that a value of another
/// type is absent rather than fatal: the agent writes these shapes, and one
/// it wrote otherwise costs the field — or the row — never the answer around
/// it. An answer the client cannot read whole would show as an agent that
/// said nothing at all.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Given<T>(pub(crate) Option<T>);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Given<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Given(serde_json::from_value(value).ok()))
    }
}

impl Given<String> {
    /// The text it carried, empty when the agent wrote none: a field it may
    /// leave out reads as the empty string it does not show.
    pub(crate) fn said(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }
}

/// One of the agent's answers, or one row of one: an object, as the agent
/// writes them. A list written where an object belongs names none — serde's
/// own derive would otherwise fill the fields in order from it, reading a
/// row out of something that never was one — and a field of another type is
/// absent rather than fatal, as [`Given`] reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Object<T>(pub(crate) Option<T>);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Object(if value.is_object() {
            serde_json::from_value(value).ok()
        } else {
            None
        }))
    }
}
