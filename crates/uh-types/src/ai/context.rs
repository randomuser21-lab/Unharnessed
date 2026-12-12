//! //! The provider request context: the tool table and the conversation handed
//! to a stream call.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ai::Message;

// ---------------------------------------------------------------------------
// Tools and context
// ---------------------------------------------------------------------------

/// Tool definition sent to providers. `parameters` is a TypeBox/JSON schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Opens the system-prompt line from which the prompt is per-session (the
/// conversation log path). Providers that place cache breakpoints end the
/// cached system block before it, so every session reuses the head.
pub const SESSION_TAIL_PREFIX: &str = "Conversation log: ";

/// Conversation context handed to a provider stream call.
///
/// Deserialization itself never enforces a size (the [`Message::Raw`]
/// catch-all keeps unknown shapes verbatim and a loader must not silently
/// drop session rows): the [`Context::bounded`] helper applies the
/// [`MAX_CONTEXT_MESSAGES`]/[`MAX_BLOCKS_PER_MESSAGE`]/
/// [`MAX_DIAGNOSTICS_PER_MESSAGE`] ceilings below as an explicit loader
/// decision, never as a silent load-time behavior.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
}

/// Defensive ceiling on the message rows of one [`Context`]. A 4 KiB row per
/// message would make this a ~400 MB context - far past any provider's
/// window; anything above it is a runaway producer, not a real session.
pub const MAX_CONTEXT_MESSAGES: usize = 100_000;

/// Defensive ceiling on the content blocks of one assistant message.
pub const MAX_BLOCKS_PER_MESSAGE: usize = 10_000;

/// Defensive ceiling on the diagnostics of one assistant message.
pub const MAX_DIAGNOSTICS_PER_MESSAGE: usize = 1_000;

/// Defensive ceiling on one base64 payload (an [`ImageContent`] `data`
/// string): its encoded size in bytes, applied by [`Context::bounded`] to
/// user-side image blocks. A 128 MiB encoded blob decodes to ~96 MiB of
/// source image, past anything a provider ships - above it the block is a
/// runaway producer, not a real attachment.
pub const MAX_BASE64_PAYLOAD_LEN: usize = 128 * 1024 * 1024;

impl Context {
    /// Defensive load-shape bounds applied to this context: truncates the
    /// message list to [`MAX_CONTEXT_MESSAGES`], each assistant message's
    /// content blocks to [`MAX_BLOCKS_PER_MESSAGE`], its diagnostics to
    /// [`MAX_DIAGNOSTICS_PER_MESSAGE`], and drops user-side image blocks
    /// whose base64 payload exceeds [`MAX_BASE64_PAYLOAD_LEN`]. Lossy by
    /// design - call it only when the loader has decided a bounded context
    /// is worth the truncation.
    #[must_use]
    pub fn bounded(mut self) -> Self {
        self.messages.truncate(MAX_CONTEXT_MESSAGES);
        for message in &mut self.messages {
            match message {
                Message::Assistant(assistant) => {
                    assistant.content.truncate(MAX_BLOCKS_PER_MESSAGE);
                    if let Some(diagnostics) = &mut assistant.diagnostics {
                        diagnostics.truncate(MAX_DIAGNOSTICS_PER_MESSAGE);
                    }
                }
                Message::User(user) => {
                    if let crate::ai::UserContent::Blocks(blocks) = &mut user.content {
                        blocks.retain(|block| match block {
                            crate::ai::UserContentBlock::Image(image) => {
                                image.data.len() <= MAX_BASE64_PAYLOAD_LEN
                            }
                            _ => true,
                        });
                    }
                }
                Message::ToolResult(_) | Message::Raw(_) => {}
            }
        }
        self
    }
}
