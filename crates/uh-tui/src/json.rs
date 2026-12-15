//! Reading the agent's JSON answers: the one accessor the frames still need
//! (the refusal an error carries), and the two readers that turn an answer
//! into a type.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::text::clean;

/// Why the agent refused a request: its own words (`data.details`, or
/// `data.reason`), else the error's message, else `otherwise`.
pub(crate) fn why(frame: &Value, otherwise: &str) -> String {
    // Each pointer is read on its own: one present but not a string (a
    // number where words belong) spends its own chance, not the ones
    // after it. Internal tags are stripped as on every other surface a
    // daemon text is shown on (`acp::prose` keeps what a fenced block
    // quotes), and controls are cleaned.
    let raw = [
        "/error/data/details",
        "/error/data/reason",
        "/error/message",
    ]
    .iter()
    .find_map(|pointer| frame.pointer(pointer).and_then(Value::as_str))
    .unwrap_or(otherwise);
    clean(&crate::acp::prose(raw))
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::why;

    // How a refusal could lose the agent's actionable words: `details`
    // present but not a string masks the message behind it; `reason`
    // behind a non-string `details` is never reached; a tag carried in
    // the words reaches the screen whole.
    #[test]
    fn why_falls_past_a_non_string_details_to_the_words_after_it() {
        let frame = json!({ "error": { "code": -1, "message": "the message",
            "data": { "details": 42 } } });
        assert_eq!(why(&frame, "otherwise"), "the message");
        let frame = json!({ "error": { "code": -1, "message": "the message",
            "data": { "details": 42, "reason": "the reason" } } });
        assert_eq!(why(&frame, "otherwise"), "the reason");
        let frame = json!({ "error": { "code": -32603, "message": "Internal error",
            "data": { "details": "one session per connection" } } });
        assert_eq!(why(&frame, "otherwise"), "one session per connection");
        let frame = json!({ "error": { "code": -1 } });
        assert_eq!(why(&frame, "otherwise"), "otherwise");
    }

    #[test]
    fn why_strips_an_internal_tag_from_the_agents_words() {
        let frame = json!({ "error": { "code": -1,
            "message": "< acp tokens=\"1\" type=\"x\">m00001< /acp>refused here" } });
        assert_eq!(why(&frame, "otherwise"), "refused here");
    }
}
