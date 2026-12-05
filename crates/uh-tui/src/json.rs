//! Reading the agent's JSON answers: the few accessors its settings and its
//! providers screens share, so both read a field the same way.

use serde_json::Value;

use crate::text::clean;

/// The text under `key`, made safe to put on the screen.
pub fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(clean)
}

/// Whether the flag under `key` is set to true.
pub fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool) == Some(true)
}

/// Why the agent refused: its own words, else the error's message.
pub fn refused(frame: &Value) -> Option<String> {
    let error = frame.get("error")?;
    let why = error
        .pointer("/data/details")
        .and_then(Value::as_str)
        .or_else(|| error.get("message").and_then(Value::as_str))
        .unwrap_or("The agent refused, and did not say why.");
    Some(clean(why))
}
