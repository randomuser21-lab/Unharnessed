//! The `role`-tagged message surface: user, assistant and tool-result rows,
//! plus the assistant diagnostics they carry.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ai::{
    Api, AssistantContentBlock, Provider, StopReason, Usage, UserContent, UserContentBlock,
};
use crate::{JsNumber, JsonMap};

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// The `role`-tagged message surface: user, assistant and tool-result rows,
/// plus the assistant diagnostics they carry.
///
/// The tagged forms (`role: "user"` / `"assistant"` / `"toolResult"`) are the
/// session-file contract, but files written by newer builds may carry role
/// rows this version does not model. Any row that is not a well-formed known
/// variant is preserved verbatim as [`Message::Raw`] so a session load never
/// fails on an unknown role and every row round-trips losslessly - the same
/// catch-all contract [`crate::session::FileEntry`] applies to whole entries
/// and [`AssistantContentBlock`] applies to content blocks.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
    /// Un-modeled row: a missing or unknown `role` tag, or any other JSON
    /// shape that is not a known variant. Serialized verbatim.
    Raw(Value),
}

impl Serialize for Message {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::User(user) => serialize_tagged_row("user", user, serializer),
            Self::Assistant(assistant) => serialize_tagged_row("assistant", assistant, serializer),
            Self::ToolResult(tool_result) => {
                serialize_tagged_row("toolResult", tool_result, serializer)
            }
            Self::Raw(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Message {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Some(role) = value.get("role").and_then(Value::as_str) else {
            return Ok(Self::Raw(value));
        };
        // A known role whose payload does not decode degrades to `Raw` (the
        // verbatim row, tag included), never to an error: a corrupt row must
        // not fail the session load.
        let decoded = match role {
            "user" => value
                .as_object()
                .and_then(|raw| decode_row_content::<UserMessage>(raw).ok())
                .map(Self::User),
            "assistant" => value
                .as_object()
                .and_then(|raw| decode_row_content::<AssistantMessage>(raw).ok())
                .map(Self::Assistant),
            "toolResult" => value
                .as_object()
                .and_then(|raw| decode_row_content::<ToolResultMessage>(raw).ok())
                .map(Self::ToolResult),
            _ => None,
        };
        Ok(decoded.unwrap_or(Self::Raw(value)))
    }
}

/// Serialize a known row as its flat wire object: the `role` tag first, then
/// the payload fields - the order the derived `#[serde(tag = "role")]` form
/// produces and the order the TS product writes.
fn serialize_tagged_row<T: Serialize, S: serde::Serializer>(
    tag: &str,
    content: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = serde_json::to_value(content)
        .map_err(|e| <S::Error as serde::ser::Error>::custom(e.to_string()))?;
    let Value::Object(entries) = value else {
        return Err(<S::Error as serde::ser::Error>::custom(
            "message row must serialize to an object",
        ));
    };
    let mut map = serde_json::Map::with_capacity(entries.len() + 1);
    map.insert("role".to_string(), Value::String(tag.to_string()));
    // Entries move in after the tag, but an entry carrying the tag key
    // itself (a `rest` field named "role") must not overwrite it.
    for (key, value) in entries {
        if key != "role" {
            map.insert(key, value);
        }
    }
    Value::Object(map).serialize(serializer)
}

/// Decode a known row's payload from its raw object without its `role` tag,
/// copying nothing: the tag is filtered out of the map deserializer (the
/// derived tagged form consumed it the same way and never exposed it in
/// `rest`), so large payloads are not duplicated.
fn decode_row_content<T: serde::de::DeserializeOwned>(
    raw: &JsonMap,
) -> Result<T, serde_json::Error> {
    T::deserialize(serde::de::value::MapDeserializer::new(
        raw.iter()
            .filter(|(key, _)| key.as_str() != "role")
            .map(|(key, value)| (key.as_str(), value)),
    ))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: UserContent,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// One redacted provider/runtime diagnostic attached to an assistant message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessageDiagnostic {
    #[serde(rename = "type")]
    pub type_: String,
    pub timestamp: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<DiagnosticErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<JsonMap>,
}

/// Error info captured inside a diagnostic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticErrorInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    /// TS `string | number`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<DiagnosticCode>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DiagnosticCode {
    Str(String),
    Num(JsNumber),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<AssistantContentBlock>,
    pub api: Api,
    pub provider: Provider,
    pub model: String,
    /// Concrete `chunk.model` when different from the requested model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// Provider-specific response identifier, when exposed upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Redacted provider/runtime diagnostics for failures and recoveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Vec<AssistantMessageDiagnostic>>,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Provider's raw stop/finish reason when it mapped to `"error"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason_raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    pub tool_call_id: String,
    /// The tool's name. The product always writes it, but a session file
    /// from a foreign tool or an older build may omit it — the TS loader
    /// keeps such rows (an undefined name renders empty), so the field
    /// defaults instead of degrading the whole entry. An empty name is not
    /// re-serialized, keeping the round trip lossless against the source.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_name: String,
    pub content: Vec<UserContentBlock>,
    /// Structured details for logs or UI rendering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    #[serde(rename = "isError")]
    pub is_error: bool,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    #[serde(flatten)]
    pub rest: JsonMap,
}
