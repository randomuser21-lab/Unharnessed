//! //! Content blocks: the text/image/thinking/tool-call shapes and the
//! user/assistant block enums, with their tag-preserving serde impls.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::JsonMap;

// ---------------------------------------------------------------------------
// Content blocks
// ---------------------------------------------------------------------------

/// Text content block (`type: "text"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextContent {
    pub text: String,
    /// `OpenAI` Responses message metadata: a legacy id string or a
    /// [`TextSignatureV1`] JSON payload (TS wire key `textSignature`; the
    /// camelCase rename keeps the provider signature attached to the block
    /// across the uh-ai <-> uh-agent wire-shape round trips, which have no
    /// catch-all field to carry a dropped key through).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_signature: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// `OpenAI` Responses text signature payload (`textSignature` holds its JSON).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextSignatureV1 {
    pub v: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<TextSignaturePhase>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSignaturePhase {
    Commentary,
    FinalAnswer,
}

/// Thinking content block (`type: "thinking"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingContent {
    pub thinking: String,
    /// Provider reasoning item id (e.g. `OpenAI` Responses), or the encoded
    /// reasoning-details payload for redacted blocks. TS wire key
    /// `thinkingSignature`; the camelCase rename keeps the provider
    /// signature attached to the block across the uh-ai <-> uh-agent
    /// wire-shape round trips (uh-agent has no catch-all field, so a
    /// `snake_case` key was silently dropped there) and matches the TS
    /// product's session files and event frames.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_signature: Option<String>,
    /// True when the thinking content was redacted by safety filters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<bool>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Image content block (`type: "image"`); data is base64.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageContent {
    pub data: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Tool call content block (`type: "toolCall"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: JsonMap,
    /// Google-specific opaque signature for reusing thought context (TS
    /// wire key `thoughtSignature`; see [`ThinkingContent`] for why the
    /// camelCase rename must match uh-agent's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_signature: Option<String>,
    #[serde(flatten)]
    pub rest: JsonMap,
}

/// Content blocks allowed in user and tool-result messages.
///
/// The tagged forms (`type: "text"` / `type: "image"`) are the TS wire
/// contract, but live session files also carry text blocks written without a
/// `type` tag (earlier daemon builds persisted `{"text": ...}` directly), and
/// newer builds may write block kinds this version does not model. Any block
/// that is not a well-formed known variant is preserved verbatim as
/// [`UserContentBlock::Raw`] so a session load never fails on an unknown
/// shape and every entry round-trips losslessly - the same catch-all
/// contract [`crate::session::FileEntry`] applies to whole entries.
#[derive(Debug, Clone, PartialEq)]
pub enum UserContentBlock {
    Text(TextContent),
    Image(ImageContent),
    /// Un-modeled block: a missing or unknown `type` tag, or any other JSON
    /// shape that is not a known variant. Serialized verbatim.
    Raw(Value),
}

impl Serialize for UserContentBlock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serialize_tagged_block("text", text, serializer),
            Self::Image(image) => serialize_tagged_block("image", image, serializer),
            Self::Raw(value) => value.serialize(serializer),
        }
    }
}

/// Serialize a known block as its flat wire object: the `type` tag first,
/// then the content fields - the order the derived `#[serde(tag = "type")]`
/// form produces and the order the TS product writes.
fn serialize_tagged_block<T: Serialize, S: serde::Serializer>(
    tag: &str,
    content: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = serde_json::to_value(content)
        .map_err(|e| <S::Error as serde::ser::Error>::custom(e.to_string()))?;
    let Value::Object(entries) = value else {
        return Err(<S::Error as serde::ser::Error>::custom(
            "content block must serialize to an object",
        ));
    };
    // The tag goes first; the entries move into the new map, so an image
    // block's base64 payload is never copied a second time.
    let mut map = serde_json::Map::with_capacity(entries.len() + 1);
    map.insert("type".to_string(), Value::String(tag.to_string()));
    // Entries move in after the tag, but an entry carrying the tag key
    // itself (a `rest` field named "type") must not overwrite it.
    for (key, value) in entries {
        if key != "type" {
            map.insert(key, value);
        }
    }
    Value::Object(map).serialize(serializer)
}

impl<'de> Deserialize<'de> for UserContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return Ok(Self::Raw(value));
        };
        // A known tag whose payload does not decode degrades to `Raw` (the
        // verbatim block, tag included), never to an error: a corrupt block
        // must not fail the session load.
        let decoded = match kind {
            "text" => value
                .as_object()
                .and_then(|raw| decode_block_content::<TextContent>(raw).ok())
                .map(Self::Text),
            "image" => value
                .as_object()
                .and_then(|raw| decode_block_content::<ImageContent>(raw).ok())
                .map(Self::Image),
            _ => None,
        };
        Ok(decoded.unwrap_or(Self::Raw(value)))
    }
}

/// Decode a known block's content from its raw object without its `type`
/// tag, copying nothing: the tag is filtered out of the map deserializer
/// (the derived tagged form consumed it the same way and never exposed it
/// in `rest`), so a multi-megabyte base64 image is not duplicated.
fn decode_block_content<T: serde::de::DeserializeOwned>(
    raw: &JsonMap,
) -> Result<T, serde_json::Error> {
    T::deserialize(serde::de::value::MapDeserializer::new(
        raw.iter()
            .filter(|(key, _)| key.as_str() != "type")
            .map(|(key, value)| (key.as_str(), value)),
    ))
}

impl UserContentBlock {
    /// Text carried by this block for provider payload conversion: the modeled
    /// text, or the `text` string of an un-modeled block (live session files
    /// carry bare `{"text": ...}` blocks with no `type` tag, and a provider
    /// prompt must not silently lose them). Image blocks and raw blocks
    /// without a `text` field return `None`. TS display paths stay
    /// tag-strict ([`UserContent::text`] does not use this helper).
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(content) => Some(content.text.as_str()),
            Self::Image(_) => None,
            Self::Raw(raw) => raw.get("text").and_then(Value::as_str),
        }
    }

    /// Base64 image data and mime type carried by this block for provider
    /// payload conversion: the modeled image, or the `data`/`mimeType`
    /// fields of an un-modeled block.
    pub fn image(&self) -> Option<(&str, &str)> {
        match self {
            Self::Image(content) => Some((content.data.as_str(), content.mime_type.as_str())),
            Self::Text(_) => None,
            Self::Raw(raw) => {
                let data = raw.get("data").and_then(Value::as_str)?;
                let mime_type = raw.get("mimeType").and_then(Value::as_str)?;
                Some((data, mime_type))
            }
        }
    }
}

/// Content blocks allowed in assistant messages.
///
/// The tagged forms (`type: "text"` / `type: "thinking"` / `type: "toolCall"`)
/// are the TS wire contract, but provider streams and session files written by
/// newer builds may carry block kinds this version does not model. Any block
/// that is not a well-formed known variant is preserved verbatim as
/// [`AssistantContentBlock::Raw`] so an assistant message never fails on an
/// unknown shape and every block round-trips losslessly - the same catch-all
/// contract [`UserContentBlock`] applies to user/tool-result blocks.
#[derive(Debug, Clone, PartialEq)]
pub enum AssistantContentBlock {
    Text(TextContent),
    Thinking(ThinkingContent),
    ToolCall(ToolCall),
    /// Un-modeled block: a missing or unknown `type` tag, or any other JSON
    /// shape that is not a known variant. Serialized verbatim.
    Raw(Value),
}

impl Serialize for AssistantContentBlock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serialize_tagged_block("text", text, serializer),
            Self::Thinking(thinking) => serialize_tagged_block("thinking", thinking, serializer),
            Self::ToolCall(tool_call) => serialize_tagged_block("toolCall", tool_call, serializer),
            Self::Raw(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AssistantContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            return Ok(Self::Raw(value));
        };
        // A known tag whose payload does not decode degrades to `Raw` (the
        // verbatim block, tag included), never to an error: a corrupt block
        // must not fail the message load.
        let decoded = match kind {
            "text" => value
                .as_object()
                .and_then(|raw| decode_block_content::<TextContent>(raw).ok())
                .map(Self::Text),
            "thinking" => value
                .as_object()
                .and_then(|raw| decode_block_content::<ThinkingContent>(raw).ok())
                .map(Self::Thinking),
            "toolCall" => value
                .as_object()
                .and_then(|raw| decode_block_content::<ToolCall>(raw).ok())
                .map(Self::ToolCall),
            _ => None,
        };
        Ok(decoded.unwrap_or(Self::Raw(value)))
    }
}

/// User/tool-result content: a plain string or a list of text/image blocks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UserContent {
    Text(String),
    Blocks(Vec<UserContentBlock>),
}

impl UserContent {
    /// Concatenated text of all text blocks (string content is returned as-is).
    ///
    /// Tag-strict like the TS text extraction (`block.type === "text"`):
    /// un-modeled [`UserContentBlock::Raw`] blocks contribute nothing here
    /// even when they carry a bare `text` field.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            UserContent::Text(text) => text.clone(),
            UserContent::Blocks(blocks) => {
                // One buffer filled in place: the old
                // `filter_map(..).collect::<Vec<_>>().join(" ")` allocated
                // the whole text twice (plus one `String` per text block).
                let mut out = String::new();
                for block in blocks {
                    if let UserContentBlock::Text(text) = block {
                        if !out.is_empty() {
                            out.push(' ');
                        }
                        out.push_str(&text.text);
                    }
                }
                out
            }
        }
    }
}
