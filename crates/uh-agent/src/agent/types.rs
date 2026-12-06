//! Public agent types: options, state snapshots, the queue mode, and the
//! prompt/steer input enums (the TS `agent.ts` type surface).

use std::collections::HashSet;
use std::sync::Arc;

use crate::agent_loop::{
    BeforeToolCallFn, ConvertToLlmFn, GetContinuationMessagesFn, OutputLimitMessageFn,
    ShouldStopAfterTurnFn, ShouldStopBeforeTurnFn, TransformContextFn,
};
use crate::stream::StreamFn;
use crate::types::{
    AgentMessage, AgentTool, ImageContent, Model, ThinkingLevel, ToolExecutionMode,
};

/// Queue drain mode (TS `QueueMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QueueMode {
    /// Drain every batch at once.
    All,
    /// Drain one batch per poll (default).
    #[default]
    OneAtATime,
}

/// Why [`Agent::continue_run`] refused to start a continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AgentContinueErrorCode {
    #[error("busy")]
    Busy,
    #[error("nothing-to-continue")]
    NothingToContinue,
}

/// Model that serves the LLM requests of a routed run, with per-request
/// fields clamped for it (TS `AgentModelOverride`). When set, every LLM
/// request for prompt and continuation runs uses this model with its own
/// thinking level, while the agent state keeps identifying the session
/// model for UI and persistence.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentModelOverride {
    pub model: Model,
    pub thinking_level: ThinkingLevel,
}

/// Typed precondition failure from [`Agent::continue_run`], so callers
/// classify by code instead of message text (TS `AgentContinueError`).
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct AgentContinueError {
    pub code: AgentContinueErrorCode,
    message: String,
}

impl AgentContinueError {
    pub(crate) fn new(code: AgentContinueErrorCode, message: impl Into<String>) -> Self {
        AgentContinueError {
            code,
            message: message.into(),
        }
    }
}

/// Snapshot of the public agent state (TS `AgentState`).
#[derive(Clone)]
pub struct AgentStateSnapshot {
    pub system_prompt: String,
    pub model: Model,
    pub thinking_level: ThinkingLevel,
    pub tools: Vec<Arc<dyn AgentTool>>,
    pub messages: Arc<Vec<AgentMessage>>,
    pub is_streaming: bool,
    pub streaming_message: Option<AgentMessage>,
    pub pending_tool_calls: HashSet<String>,
    pub error_message: Option<String>,
}

/// Initial state accepted by [`AgentOptions`].
#[derive(Default)]
pub struct AgentInitialState {
    pub system_prompt: Option<String>,
    /// The session model. `None` falls back to [`Model::unknown`], which is
    /// not routable: a host that omits it gets a first-turn failure instead
    /// of a working default.
    pub model: Option<Model>,
    pub thinking_level: Option<ThinkingLevel>,
    pub tools: Option<Vec<Arc<dyn AgentTool>>>,
    pub messages: Option<Vec<AgentMessage>>,
}

/// Options for constructing an [`Agent`] (TS `AgentOptions`).
///
/// Provider plumbing options of the TS type (`onPayload`, `onResponse`,
/// `transport`, `thinkingBudgets`) are provider-level concerns and land with
/// the `uh-ai` unification; the loop's request surface (temperature, max
/// tokens, reasoning, session id, API key) is carried by
/// [`crate::agent_loop::AgentLoopConfig`] / [`crate::stream::StreamRequestOptions`].
#[derive(Default)]
pub struct AgentOptions {
    pub initial_state: AgentInitialState,
    pub convert_to_llm: Option<ConvertToLlmFn>,
    pub transform_context: Option<TransformContextFn>,
    pub stream_fn: Option<StreamFn>,
    pub get_api_key: Option<crate::agent_loop::GetApiKeyFn>,
    pub before_tool_call: Option<BeforeToolCallFn>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    pub should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    pub get_continuation_messages: Option<GetContinuationMessagesFn>,
    pub output_limit_message: Option<OutputLimitMessageFn>,
    pub steering_mode: Option<QueueMode>,
    pub follow_up_mode: Option<QueueMode>,
    pub session_id: Option<String>,
    pub tool_execution: Option<ToolExecutionMode>,
}

pub(crate) struct MutableAgentState {
    pub(crate) system_prompt: String,
    pub(crate) model: Model,
    pub(crate) thinking_level: ThinkingLevel,
    pub(crate) tools: Vec<Arc<dyn AgentTool>>,
    pub(crate) messages: Arc<Vec<AgentMessage>>,
    pub(crate) is_streaming: bool,
    pub(crate) streaming_message: Option<Arc<AgentMessage>>,
    pub(crate) pending_tool_calls: HashSet<String>,
    pub(crate) error_message: Option<String>,
}

impl Default for MutableAgentState {
    fn default() -> Self {
        MutableAgentState {
            system_prompt: String::new(),
            model: Model::unknown(),
            thinking_level: ThinkingLevel::Off,
            tools: Vec::new(),
            messages: Arc::new(Vec::new()),
            is_streaming: false,
            streaming_message: None,
            pending_tool_calls: HashSet::new(),
            error_message: None,
        }
    }
}

/// Port of TS `PendingMessageQueue`.
pub(crate) struct PendingMessageQueue {
    pub(crate) mode: QueueMode,
    pub(crate) batches: Vec<Vec<AgentMessage>>,
}

impl PendingMessageQueue {
    pub(crate) fn new(mode: QueueMode) -> Self {
        PendingMessageQueue {
            mode,
            batches: Vec::new(),
        }
    }

    pub(crate) fn enqueue(&mut self, message: AgentMessageBatch) {
        match message {
            AgentMessageBatch::Single(message) => self.batches.push(vec![message]),
            AgentMessageBatch::Batch(messages) => {
                if !messages.is_empty() {
                    self.batches.push(messages);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn has_items(&self) -> bool {
        !self.batches.is_empty()
    }

    pub(crate) fn drain(&mut self) -> Vec<AgentMessage> {
        if self.mode == QueueMode::All {
            let drained: Vec<AgentMessage> = self.batches.drain(..).flatten().collect();
            return drained;
        }
        if !self.batches.is_empty() {
            return self.batches.remove(0);
        }
        Vec::new()
    }

    pub(crate) fn clear(&mut self) {
        self.batches.clear();
    }
}

/// One or a batch of messages queued through `steer`/`followUp`.
// The `Single` variant mirrors the TS union member shape; the queue paths
// only build and drain batches, so boxing both arms would add an allocation
// the queue never needs.
#[allow(clippy::large_enum_variant)]
pub enum AgentMessageBatch {
    Single(AgentMessage),
    Batch(Vec<AgentMessage>),
}

impl From<AgentMessage> for AgentMessageBatch {
    fn from(message: AgentMessage) -> Self {
        AgentMessageBatch::Single(message)
    }
}

impl From<Vec<AgentMessage>> for AgentMessageBatch {
    fn from(messages: Vec<AgentMessage>) -> Self {
        AgentMessageBatch::Batch(messages)
    }
}

/// Prompt input: a message, a batch of messages, or text with optional images
/// (TS `prompt` overloads).
pub enum AgentPromptInput {
    Messages(Vec<AgentMessage>),
    Text {
        text: String,
        images: Vec<ImageContent>,
    },
}

impl AgentPromptInput {
    pub fn text(text: impl Into<String>) -> Self {
        AgentPromptInput::Text {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

impl From<&str> for AgentPromptInput {
    fn from(text: &str) -> Self {
        AgentPromptInput::text(text)
    }
}

impl From<AgentMessage> for AgentPromptInput {
    fn from(message: AgentMessage) -> Self {
        AgentPromptInput::Messages(vec![message])
    }
}

impl From<Vec<AgentMessage>> for AgentPromptInput {
    fn from(messages: Vec<AgentMessage>) -> Self {
        AgentPromptInput::Messages(messages)
    }
}
