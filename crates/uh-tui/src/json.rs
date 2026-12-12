//! Reading the agent's JSON answers: the one accessor the frames still need,
//! for the refusal an error carries.

use serde_json::Value;

use crate::text::clean;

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
