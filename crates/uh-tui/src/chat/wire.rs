//! The wire as this screen reads it: the names it dispatches on, and the few
//! fields of a frame the contract's own types (`uh_types::acp`) do not name.
//!
//! ACP frames carry the method as a string (`{"method","params"}` for a
//! notification, `{"id","result"}` for an answer), so the names below are
//! compared as constants rather than spelled out at each `match`.

use serde_json::Value;
use uh_types::acp::meta::UNHARNESSED_META_NAMESPACE;

// The methods, as the contract's own module doc names them.
pub(super) const INITIALIZE: &str = "initialize";
pub(super) const SESSION_NEW: &str = "session/new";
pub(super) const SESSION_LOAD: &str = "session/load";
pub(super) const SESSION_PROMPT: &str = "session/prompt";
pub(super) const SESSION_CANCEL: &str = "session/cancel";
pub(super) const SESSION_LIST: &str = "session/list";
pub(super) const SET_CONFIG_OPTION: &str = "session/set_config_option";
pub(super) const SESSION_UPDATE: &str = "session/update";

// How a turn ended, a reasoning block's edge, a command's severity and what
// woke the agent: strings in the contract (`UnharnessedTurnEndMeta`,
// `UnharnessedThinkingMeta`, `UnharnessedCommandMeta`,
// `UnharnessedTurnStartMeta`).
pub(super) const TURN_CANCELLED: &str = "cancelled";
pub(super) const TURN_FAILED: &str = "failed";
pub(super) const THINKING_START: &str = "start";
pub(super) const THINKING_END: &str = "end";
pub(super) const SEVERITY_ERROR: &str = "error";
pub(super) const SEVERITY_WARNING: &str = "warning";
pub(super) const WAKE_BASH: &str = "bash";
pub(super) const WAKE_IPYTHON: &str = "ipython";
pub(super) const WAKE_QUOTA: &str = "quota";

// The kernel's own requests and notifications (`crates/uh-daemon/src/acp/kernel.rs`).
pub(super) const KERNEL_CHANGED: &str = "_unharnessed/kernel/changed";
pub(super) const KERNEL_RESTORED: &str = "_unharnessed/kernel/restored";
pub(super) const KERNEL_TAIL: &str = "_unharnessed/kernel/tail";
pub(super) const KERNEL_PREVIEW: &str = "_unharnessed/kernel/preview";

/// The unharnessed payload of a frame (`_meta`), as it came, for the fields
/// the contract does not name yet.
pub(super) fn raw_meta(value: &Value) -> &Value {
    (value.get("_meta"))
        .and_then(|meta| meta.get(UNHARNESSED_META_NAMESPACE))
        .unwrap_or(&Value::Null)
}

/// The `sessionUpdate` tag of the commands list. Its payload is read by
/// `slash.rs`, which takes the body as it came and skips what it cannot use.
pub(super) const AVAILABLE_COMMANDS_UPDATE: &str = "available_commands_update";

/// The session option ids the screen acts on (`SessionConfigOption.id`, a
/// string in the contract).
pub(super) const OPTION_MODEL: &str = "model";
pub(super) const OPTION_THOUGHT_LEVEL: &str = "thought_level";

/// A count of a body the contract has no reader for.
pub(super) fn count(body: &Value, key: &str) -> Option<u64> {
    body.get(key).and_then(Value::as_u64)
}

/// A string field of a body the contract has no reader for: the `id`/`result`
/// envelope of a JSON-RPC frame is the frame's own, and `session/new`'s result
/// has no type.
pub(super) fn field<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body.get(key).and_then(Value::as_str)
}

/// A flag of a body the contract has no reader for.
pub(super) fn flag(body: &Value, key: &str) -> bool {
    body.get(key).and_then(Value::as_bool) == Some(true)
}

/// The fold payload of a `_meta.unharnessed` object, as it came: the screen
/// reads a `refs` written as a string too, which the contract's list is not.
pub(super) fn fold_value(raw: &Value) -> Option<&Value> {
    (raw.get("context_fold")).filter(|fold| !fold.is_null())
}
