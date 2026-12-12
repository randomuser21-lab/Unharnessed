//! //! Token usage and the stream stop reasons.

use serde::{Deserialize, Serialize};

use crate::JsNumber;

// ---------------------------------------------------------------------------
// Usage and stop reasons
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCost {
    pub input: JsNumber,
    pub output: JsNumber,
    pub cache_read: JsNumber,
    pub cache_write: JsNumber,
    pub total: JsNumber,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub total_tokens: u64,
    pub cost: UsageCost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    Stop,
    Length,
    /// Terminal reason of a turn that ended in tool calls. Deserialization
    /// also accepts the raw `OpenAI` wire value `tool_calls` (TS's loader
    /// keeps any `stopReason` string, so a session file written by the TS
    /// product or a foreign tool never loses its assistant rows). The alias
    /// stays read-only by design: emitting the wire form on write would
    /// rewrite every session row carrying the canonical `toolUse`, breaking
    /// the byte-exact lossless round-trip contract the crate tests
    /// (`assistant_message_roundtrip_and_unknown_fields`,
    /// `session_jsonl_roundtrip`) - the symmetrization the review asked for
    /// is answered by the [`StopReason::Unknown`] variant instead, which
    /// keeps foreign stopReason strings from failing the message at all.
    #[serde(alias = "tool_calls")]
    ToolUse,
    Error,
    Aborted,
    /// Un-modeled stop reason: any other `stopReason` string a provider or a
    /// session file carries. The message survives (the raw string belongs to
    /// [`crate::ai::AssistantMessage::stop_reason_raw`] when the producer
    /// sets it); the variant round-trips as `"unknown"`.
    #[serde(other)]
    Unknown,
}

/// Terminal reason of a successful stream (`done` events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneStopReason {
    Stop,
    Length,
    ToolUse,
}

/// Terminal reason of a failed stream (`error` events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorStopReason {
    Aborted,
    Error,
}
