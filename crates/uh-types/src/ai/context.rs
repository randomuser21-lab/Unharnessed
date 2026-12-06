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
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
}
