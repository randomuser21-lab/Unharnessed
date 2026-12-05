//! Reading the agent's JSON answers: the few accessors its settings and its
//! providers screens share, so both read a field the same way.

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

/// Why the agent refused: its own words, else the error's message.
pub(crate) fn refused(frame: &Value) -> Option<String> {
    frame.get("error")?;
    Some(why(frame, "The agent refused, and did not say why."))
}
