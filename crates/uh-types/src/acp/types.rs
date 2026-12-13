//! ACP wire types: the method surface, `session/update` payload shapes,
//! and prompt-block parsing.
//!
//! The served surface: `initialize`, `session/new`, `session/prompt`,
//! `session/close` (requests), `session/cancel` (notification),
//! `session/set_config_option` (the model/effort pickers, TS #2455),
//! `session/list` and `session/load` (the saved conversations,
//! `history.rs`), and the outgoing `session/update` notification.
//! `session/resume`, `session/fork` and cwd adoption are not served.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `initialize` result payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: u64,
    pub agent_capabilities: AgentCapabilities,
    pub agent_info: AgentInfo,
    #[serde(rename = "_meta")]
    pub meta: Value,
}

/// What the agent can do, advertised in `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentCapabilities {
    pub load_session: bool,
    pub prompt_capabilities: PromptCapabilities,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_capabilities: Option<McpCapabilities>,
    pub session_capabilities: SessionCapabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCapabilities {
    pub image: bool,
    pub embedded_context: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpCapabilities {
    pub http: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionCapabilities {
    pub close: CloseCapability,
    pub list: ListCapability,
}

/// `{}`: present means `session/close` is served.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct CloseCapability {}

/// `{}`: present means `session/list` is served.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ListCapability {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentInfo {
    pub name: String,
    pub title: String,
    pub version: String,
}

/// The agent-facing classification of a tool call (`kind` field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpToolKind {
    #[serde(rename = "read")]
    Read,
    #[serde(rename = "edit")]
    Edit,
    #[serde(rename = "delete")]
    Delete,
    #[serde(rename = "move")]
    Move,
    #[serde(rename = "search")]
    Search,
    #[serde(rename = "execute")]
    Execute,
    #[serde(rename = "think")]
    Think,
    #[serde(rename = "fetch")]
    Fetch,
    #[serde(rename = "other")]
    Other,
}

impl AcpToolKind {
    /// The TS kind map: the model-facing tool is the Python REPL; bash is the
    /// secondary escape hatch.
    #[must_use]
    pub fn of_tool(tool_name: &str) -> AcpToolKind {
        match tool_name {
            "ipython" | "bash" => AcpToolKind::Execute,
            "read" => AcpToolKind::Read,
            "edit" | "write" => AcpToolKind::Edit,
            _ => AcpToolKind::Other,
        }
    }
}

/// The lifecycle status of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

/// The terminal stop reason of a `session/prompt` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AcpStopReason {
    #[serde(rename = "end_turn")]
    EndTurn,
    #[serde(rename = "max_tokens")]
    MaxTokens,
    #[serde(rename = "max_turn_requests")]
    MaxTurnRequests,
    #[serde(rename = "cancelled")]
    Cancelled,
}

/// The `session/prompt` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AcpStopReasonResponse {
    #[serde(rename = "stopReason")]
    pub stop_reason: AcpStopReason,
}

/// The `session/update` payload body (the `update` object).
///
/// Every variant carries its TS `sessionUpdate` tag; fields are the exact
/// wire names ACP clients read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "sessionUpdate")]
pub enum AcpSessionUpdate {
    /// One block of a prompt the user sent: text or an image
    /// (`session/load` replays them).
    #[serde(rename = "user_message_chunk")]
    UserMessageChunk {
        #[serde(rename = "messageId")]
        message_id: String,
        content: Value,
    },
    /// A streaming chunk of the assistant's visible answer.
    #[serde(rename = "agent_message_chunk")]
    AgentMessageChunk {
        #[serde(rename = "messageId")]
        message_id: String,
        content: TextBlock,
    },
    /// A streaming chunk of the assistant's reasoning.
    #[serde(rename = "agent_thought_chunk")]
    AgentThoughtChunk {
        #[serde(rename = "messageId")]
        message_id: String,
        content: TextBlock,
    },
    /// A tool call started executing.
    #[serde(rename = "tool_call")]
    ToolCall {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        title: String,
        kind: AcpToolKind,
        status: AcpToolStatus,
        #[serde(rename = "rawInput")]
        raw_input: Value,
    },
    /// A tool call progressed or finished.
    #[serde(rename = "tool_call_update")]
    ToolCallUpdate {
        #[serde(rename = "toolCallId")]
        tool_call_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<AcpToolStatus>,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<Vec<ToolCallContent>>,
        #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
        meta: Option<Value>,
    },
    /// Namespaced unharnessed state (compaction, quiescence, ...).
    #[serde(rename = "session_info_update")]
    SessionInfoUpdate {
        #[serde(rename = "_meta")]
        meta: Value,
    },
    /// The session's configuration options changed (TS #2455): the full
    /// set with current values, connection-scoped like the TS publish.
    #[serde(rename = "config_option_update")]
    ConfigOptionUpdate {
        #[serde(rename = "configOptions")]
        config_options: Vec<super::config_options::SessionConfigOption>,
    },
    /// The slash commands the session takes (`commands.rs`).
    #[serde(rename = "available_commands_update")]
    AvailableCommandsUpdate {
        #[serde(rename = "availableCommands")]
        available_commands: Vec<AvailableCommand>,
    },
}

/// One slash command, typed as `/<name>` at the start of a prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvailableCommand {
    pub name: String,
    pub description: String,
    /// What to type after the name, when it takes something.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<AvailableCommandInput>,
    /// `{ "unharnessed": { "kind": "command" | "prompt" | "skill" } }`; a
    /// skill's also says its `source`.
    ///
    /// Absent reads as no namespace at all: ACP's `_meta` is optional by
    /// definition, so an entry that says nothing under it is still a command.
    #[serde(rename = "_meta", default)]
    pub meta: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AvailableCommandInput {
    pub hint: String,
}

impl AcpSessionUpdate {
    /// Serialize to the wire value. `ToolCallUpdate::meta` carries a
    /// namespaced `_meta` payload (see [`meta::unharnessed_meta`]); the
    /// producer merges its correlation fields into that payload afterwards.
    ///
    /// # Panics
    ///
    /// Never for a value built from these structs: every field serializes.
    #[must_use]
    pub fn to_bare_value(&self) -> Value {
        serde_json::to_value(self).expect("session updates serialize")
    }
}

/// `{ "type": "text", "text": ... }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextBlock {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

impl TextBlock {
    pub fn new(text: impl Into<String>) -> Self {
        TextBlock {
            kind: "text".to_string(),
            text: text.into(),
        }
    }
}

/// `{ "type": "content", "content": { ... } }` — the tool-call update shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallContent {
    #[serde(rename = "type")]
    pub kind: String,
    pub content: TextBlock,
}

impl ToolCallContent {
    pub fn new(text: impl Into<String>) -> Self {
        ToolCallContent {
            kind: "content".to_string(),
            content: TextBlock::new(text),
        }
    }
}

/// A prompt whose blocks could not be admitted. Each message is surfaced
/// to the client as `invalid params` `data.reason` by `prompt_block_error`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromptBlockError {
    #[error("image block requires base64 `data` and `mimeType` strings")]
    InvalidImage,
    #[error("text block requires a string `text` field")]
    InvalidText,
    #[error("resource_link block requires a string `uri` field")]
    InvalidResourceLink,
    #[error("embedded blob resources are not supported")]
    UnsupportedBlob,
    #[error("embedded resource block has no text or uri to show the model")]
    EmptyResource,
    #[error("unsupported prompt block type: {0}")]
    UnsupportedBlock(String),
    #[error("prompt block must be an object")]
    InvalidBlock,
}

/// Split ACP prompt blocks into the text and images the agent accepts.
///
/// Image, embedded-resource, and resource-link blocks are advertised in
/// `initialize`, so they must actually reach the model: dropping them
/// silently would let a client believe a pasted screenshot was accepted.
/// Embedded text resources become context the model can read; a resource
/// with no text still contributes its uri, like a resource link. A block
/// carrying content this agent cannot represent is rejected, never dropped
/// silently. An unrecognised block with no content fields is harmless
/// forward-compatible metadata and is ignored.
///
/// # Errors
///
/// The first block the agent cannot take: a text or image block whose fields
/// are not the strings the contract names, or an image in a prompt the session
/// takes no images in.
pub fn parse_prompt_blocks(
    prompt: &[Value],
) -> Result<(String, Vec<ImageBlock>), PromptBlockError> {
    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<ImageBlock> = Vec::new();
    for block in prompt {
        let Some(object) = block.as_object() else {
            return Err(PromptBlockError::InvalidBlock);
        };
        let kind = object.get("type").and_then(Value::as_str);
        match kind {
            Some("text") => match object.get("text").and_then(Value::as_str) {
                Some(text) => texts.push(text.to_string()),
                None => return Err(PromptBlockError::InvalidText),
            },
            Some("image") => {
                let data = object.get("data").and_then(Value::as_str);
                let mime_type = object.get("mimeType").and_then(Value::as_str);
                match (data, mime_type) {
                    (Some(data), Some(mime_type)) => images.push(ImageBlock {
                        data: data.to_string(),
                        mime_type: mime_type.to_string(),
                    }),
                    _ => return Err(PromptBlockError::InvalidImage),
                }
            }
            Some("resource") => {
                let resource = object.get("resource");
                let text = resource.and_then(|r| r.get("text")).and_then(Value::as_str);
                let uri = resource.and_then(|r| r.get("uri")).and_then(Value::as_str);
                if let Some(text) = text {
                    let uri = uri.map_or_default(|uri| format!("{uri}\n"));
                    texts.push(format!("{uri}{text}"));
                } else if resource.and_then(|r| r.get("blob")).is_some() {
                    // A blob is user content too: keeping only its uri
                    // would still lose what the client pasted.
                    return Err(PromptBlockError::UnsupportedBlob);
                } else if let Some(uri) = uri {
                    texts.push(uri.to_string());
                } else {
                    return Err(PromptBlockError::EmptyResource);
                }
            }
            Some("resource_link") => match object.get("uri").and_then(Value::as_str) {
                Some(uri) => texts.push(uri.to_string()),
                None => return Err(PromptBlockError::InvalidResourceLink),
            },
            // An unknown kind is fine when it carries no recognisable
            // content: there is nothing of the user's to lose. If it does,
            // refuse it instead of answering a prompt the model never saw.
            _ => {
                let carries_content = ["text", "data", "uri", "resource", "blob", "content"]
                    .iter()
                    .any(|key| object.contains_key(*key));
                if carries_content {
                    return Err(PromptBlockError::UnsupportedBlock(
                        kind.unwrap_or("(missing)").to_string(),
                    ));
                }
            }
        }
    }
    Ok((texts.join("\n"), images))
}

/// An image block admitted into a prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageBlock {
    pub data: String,
    pub mime_type: String,
}

/// The `session/new` request params.
#[derive(Debug, Clone, PartialEq)]
pub struct NewSessionParams {
    pub cwd: Option<String>,
    pub mcp_servers: Vec<Value>,
}

impl NewSessionParams {
    /// Parse `session/new` params. Unknown fields are ignored, matching the
    /// TS SDK's tolerance of forward-compatible params; a known field of the
    /// wrong JSON kind is an `invalid params` detail, not silently absent.
    pub fn parse(params: &Value) -> Result<NewSessionParams, String> {
        let cwd = match params.get("cwd") {
            None => None,
            Some(Value::String(cwd)) => Some(cwd.clone()),
            Some(_) => return Err("cwd must be a string".to_string()),
        };
        let mcp_servers = match params.get("mcpServers") {
            // The SDK schema declares the field `DefaultOnNull`: an explicit
            // `null` is an empty list, not a wrong kind.
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(servers)) => servers.clone(),
            Some(_) => return Err("mcpServers must be an array".to_string()),
        };
        Ok(NewSessionParams { cwd, mcp_servers })
    }
}

/// The `session/prompt` request params.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptParams {
    pub session_id: String,
    pub prompt: Vec<Value>,
    /// A side question (`/btw`): the turn answers it but leaves the session
    /// log and live context unchanged (`_meta.unharnessedTui.side`).
    pub side: bool,
}

impl PromptParams {
    pub fn parse(params: &Value) -> PromptParams {
        PromptParams {
            session_id: params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            prompt: params
                .get("prompt")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            side: params
                .get("_meta")
                .and_then(|meta| meta.get(super::meta::UNHARNESSED_TUI_NAMESPACE))
                .and_then(|tui| {
                    serde_json::from_value::<super::meta::UnharnessedTuiMeta>(tui.clone()).ok()
                })
                .and_then(|tui| tui.side)
                .unwrap_or(false),
        }
    }
}

/// The `session/set_config_option` request params.
#[derive(Debug, Clone, PartialEq)]
pub struct SetConfigOptionParams {
    pub session_id: String,
    pub config_id: String,
    pub value: Value,
}

impl SetConfigOptionParams {
    /// Parse `session/set_config_option` params. The value stays raw: the
    /// handler treats a non-string value as an invalid option (the TS
    /// handler's `typeof value === "string"` gate).
    pub fn parse(params: &Value) -> SetConfigOptionParams {
        SetConfigOptionParams {
            session_id: params
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            config_id: params
                .get("configId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            value: params.get("value").cloned().unwrap_or(Value::Null),
        }
    }
}

/// A bare `{ "sessionId": ... }` params reader shared by close and cancel.
pub fn session_id_params(params: &Value) -> String {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// The initialize result with the served capability set.
#[must_use]
pub fn initialize_result(product_version: &str) -> InitializeResult {
    InitializeResult {
        protocol_version: 1,
        agent_capabilities: AgentCapabilities {
            load_session: true,
            prompt_capabilities: PromptCapabilities {
                image: true,
                embedded_context: true,
            },
            mcp_capabilities: Some(McpCapabilities { http: true }),
            session_capabilities: SessionCapabilities {
                close: CloseCapability::default(),
                list: ListCapability::default(),
            },
        },
        agent_info: AgentInfo {
            name: "unharnessed".to_string(),
            title: "Unharnessed".to_string(),
            version: product_version.to_string(),
        },
        meta: super::meta::unharnessed_meta(&super::meta::UnharnessedSessionMeta::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_result_matches_the_served_surface() {
        let value = serde_json::to_value(initialize_result("9.9.9")).unwrap();
        assert_eq!(
            value,
            json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": { "image": true, "embeddedContext": true },
                    "mcpCapabilities": { "http": true },
                    "sessionCapabilities": { "close": {}, "list": {} },
                },
                "agentInfo": { "name": "unharnessed", "title": "Unharnessed", "version": "9.9.9" },
                "_meta": { "unharnessed": {} },
            })
        );
    }

    #[test]
    fn tool_kind_map_matches_the_ts_map() {
        assert_eq!(AcpToolKind::of_tool("ipython"), AcpToolKind::Execute);
        assert_eq!(AcpToolKind::of_tool("bash"), AcpToolKind::Execute);
        assert_eq!(AcpToolKind::of_tool("read"), AcpToolKind::Read);
        assert_eq!(AcpToolKind::of_tool("edit"), AcpToolKind::Edit);
        assert_eq!(AcpToolKind::of_tool("write"), AcpToolKind::Edit);
        assert_eq!(AcpToolKind::of_tool("fetch"), AcpToolKind::Other);
    }

    #[test]
    fn prompt_blocks_split_text_and_images() {
        let prompt = json!([
            { "type": "text", "text": "hello" },
            { "type": "image", "data": "AAAA", "mimeType": "image/png" },
            { "type": "resource", "resource": { "uri": "file:///x", "text": "body" } },
            { "type": "resource_link", "uri": "https://example" },
            { "type": "unknown", "nonsense": true },
        ]);
        let (text, images) = parse_prompt_blocks(prompt.as_array().unwrap()).unwrap();
        assert_eq!(text, "hello\nfile:///x\nbody\nhttps://example");
        assert_eq!(
            images,
            vec![ImageBlock {
                data: "AAAA".into(),
                mime_type: "image/png".into()
            }]
        );
    }

    #[test]
    fn malformed_image_block_is_rejected() {
        let prompt = json!([{ "type": "image", "data": "AAAA" }]);
        let error = parse_prompt_blocks(prompt.as_array().unwrap()).unwrap_err();
        assert_eq!(error, PromptBlockError::InvalidImage);
    }

    #[test]
    fn embedded_resource_without_text_keeps_its_uri() {
        let prompt = json!([{ "type": "resource", "resource": { "uri": "file:///x" } }]);
        let (text, images) = parse_prompt_blocks(prompt.as_array().unwrap()).unwrap();
        assert_eq!(text, "file:///x");
        assert_eq!(images.len(), 0);
    }

    #[test]
    fn content_bearing_blocks_that_cannot_be_shown_are_rejected() {
        let cases = [
            (
                json!([{ "type": "unknown", "text": "hello" }]),
                PromptBlockError::UnsupportedBlock("unknown".to_string()),
            ),
            (
                json!([{ "nonsense": true, "text": "hello" }]),
                PromptBlockError::UnsupportedBlock("(missing)".to_string()),
            ),
            (
                json!([{ "type": "resource", "resource": { "uri": "file:///x", "blob": "AAA" } }]),
                PromptBlockError::UnsupportedBlob,
            ),
            (
                json!([{ "type": "resource", "resource": {} }]),
                PromptBlockError::EmptyResource,
            ),
            (
                json!([{ "type": "resource_link" }]),
                PromptBlockError::InvalidResourceLink,
            ),
            (json!([{ "type": "text" }]), PromptBlockError::InvalidText),
            (json!(["not an object"]), PromptBlockError::InvalidBlock),
        ];
        for (prompt, expected) in cases {
            assert_eq!(
                parse_prompt_blocks(prompt.as_array().unwrap()),
                Err(expected),
                "{prompt}"
            );
        }
    }

    #[test]
    fn config_option_update_carries_the_ts_tag_and_payload() {
        let update = AcpSessionUpdate::ConfigOptionUpdate {
            config_options: vec![super::super::config_options::SessionConfigOption {
                id: "model".to_string(),
                name: "Model".to_string(),
                kind: "select".to_string(),
                category: "model".to_string(),
                current_value: r#"["faux","faux-1"]"#.to_string().into(),
                options: vec![super::super::config_options::SessionConfigSelectOption {
                    value: r#"["faux","faux-1"]"#.to_string(),
                    name: "Faux Model (faux)".to_string(),
                    meta: None,
                }],
            }],
        };
        let value = update.to_bare_value();
        assert_eq!(value["sessionUpdate"], "config_option_update");
        assert_eq!(value["configOptions"][0]["id"], "model");
        assert_eq!(value["configOptions"][0]["type"], "select");
        assert_eq!(
            value["configOptions"][0]["currentValue"],
            r#"["faux","faux-1"]"#
        );
        assert_eq!(
            value["configOptions"][0]["options"][0]["value"],
            r#"["faux","faux-1"]"#
        );
    }

    #[test]
    fn update_variants_carry_the_ts_tags() {
        let chunk = AcpSessionUpdate::AgentMessageChunk {
            message_id: "m1".into(),
            content: TextBlock::new("hi"),
        };
        assert_eq!(
            chunk.to_bare_value()["sessionUpdate"],
            "agent_message_chunk"
        );
        let call = AcpSessionUpdate::ToolCall {
            tool_call_id: "t1".into(),
            title: "Python cell".into(),
            kind: AcpToolKind::Execute,
            status: AcpToolStatus::InProgress,
            raw_input: json!({ "code": "1+1" }),
        };
        let value = call.to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call");
        assert_eq!(value["kind"], "execute");
        assert_eq!(value["status"], "in_progress");
        let update = AcpSessionUpdate::ToolCallUpdate {
            tool_call_id: "t1".into(),
            status: Some(AcpToolStatus::Completed),
            content: Some(vec![ToolCallContent::new("42")]),
            meta: None,
        };
        let value = update.to_bare_value();
        assert_eq!(value["sessionUpdate"], "tool_call_update");
        assert_eq!(value["status"], "completed");
        assert_eq!(value["content"][0]["type"], "content");
        assert_eq!(value["content"][0]["content"]["text"], "42");
    }
}

/// One saved conversation, as `session/list` answers it (`history.rs`).
///
/// The file (`_meta.unharnessed.path`) is what makes a row openable, so it is
/// required: a row without it is not a conversation the client can do anything
/// with, and the reader skips that row rather than the whole list. `cwd` and
/// `updatedAt` are the daemon's to send and the client's to show when it has
/// them; a row that carries neither is still a conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListEntry {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<SessionListEntryMeta>,
}

/// The `_meta` of one saved conversation: where its file is, and whether it is
/// the one open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListEntryMeta {
    pub unharnessed: SessionListEntryMetaInner,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListEntryMetaInner {
    /// The file `--unharnessed-resume` takes.
    pub path: String,
    /// Absent unless this is the conversation the agent holds.
    #[serde(default)]
    pub current: bool,
    /// The format the file is written in, and whether this build loads it.
    ///
    /// A session folder accumulates files older builds wrote (a v3 header over
    /// rows that carry no entry `seq`), which no resume opens. Without this
    /// field a listed row was indistinguishable from a loadable one, and the
    /// operator found out when a resume refused the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<SessionFormat>,
}

/// The session format of one saved conversation file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFormat {
    /// The header's `version`; absent on a file that never carried one (v1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// This build loads the file rather than refusing it: the same answer the
    /// `--continue` selection makes. `false` is a file to delete and replace,
    /// never one to open.
    pub loadable: bool,
}

/// One provider row, as `_unharnessed/providers/list` answers it.
///
/// The daemon builds these rows and the models menu shows them; `uh-daemon`
/// held a private copy of the shape, which is how a writer and a reader drift.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderEntry {
    pub id: String,
    pub name: String,
    /// A usable credential for this provider exists in the configuration.
    #[serde(default)]
    pub connected: bool,
    /// A local server's address and the models it serves, from `models.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<LocalEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalEntry {
    pub base_url: String,
    pub models: Vec<String>,
}

/// The error member of a JSON-RPC answer.
///
/// `data` stays a `Value`: its shape is the failing method's own (`details` for
/// a refusal, `reason` for a rejected prompt block), and a client shows its
/// text rather than modelling every method's refusals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}
