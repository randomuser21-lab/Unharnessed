//! //! The assistant stream event protocol and its shared-accumulator handle.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::ai::{AssistantMessage, DoneStopReason, ErrorStopReason, ToolCall};

// ---------------------------------------------------------------------------
// Stream events
// ---------------------------------------------------------------------------

/// Event protocol for assistant message streams.
///
/// Streams emit `start` before partial updates, then terminate with either
/// `done` (success) or `error` (`stopReason` `"error"`/`"aborted"`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AssistantMessageEvent {
    Start {
        partial: PartialAssistantMessage,
    },
    TextStart {
        content_index: u64,
        partial: PartialAssistantMessage,
    },
    TextDelta {
        content_index: u64,
        delta: String,
        partial: PartialAssistantMessage,
    },
    TextEnd {
        content_index: u64,
        content: String,
        partial: PartialAssistantMessage,
    },
    ThinkingStart {
        content_index: u64,
        partial: PartialAssistantMessage,
    },
    ThinkingDelta {
        content_index: u64,
        delta: String,
        partial: PartialAssistantMessage,
    },
    ThinkingEnd {
        content_index: u64,
        content: String,
        partial: PartialAssistantMessage,
    },
    ToolcallStart {
        content_index: u64,
        partial: PartialAssistantMessage,
    },
    ToolcallDelta {
        content_index: u64,
        delta: String,
        partial: PartialAssistantMessage,
    },
    ToolcallEnd {
        content_index: u64,
        tool_call: ToolCall,
        partial: PartialAssistantMessage,
    },
    Done {
        reason: DoneStopReason,
        message: AssistantMessage,
    },
    Error {
        reason: ErrorStopReason,
        error: AssistantMessage,
    },
}

/// The `partial` message a streaming delta carries: the accumulator as it stands
/// when the delta was produced.
///
/// A delta is produced per token, so the partial is handed over by reference: a
/// clone bumps a reference count instead of deep-copying the whole accumulated
/// message (content blocks included), which made a long stream quadratic in the
/// number of deltas. The published message is never mutated afterwards (the
/// producer keeps its own accumulator), and the wire shape is unchanged:
/// serialization reads through the handle.
#[derive(Debug, Clone, PartialEq)]
pub struct PartialAssistantMessage(Arc<AssistantMessage>);

// The handle is the wire value: a delta's `partial` serializes (and parses) as
// the message it shares, so the stream's JSON shape is unchanged.
impl Serialize for PartialAssistantMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PartialAssistantMessage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AssistantMessage::deserialize(deserializer)
            .map(Arc::new)
            .map(Self)
    }
}

impl PartialAssistantMessage {
    /// Publish the accumulator as it stands for one delta.
    #[must_use]
    pub fn new(message: AssistantMessage) -> Self {
        Self(Arc::new(message))
    }

    /// Get exclusive access to the shared message for in-place mutation.
    ///
    /// This is the copy-on-write half of the streaming accumulator: when the
    /// previously published handle has already been consumed (refcount 1) the
    /// mutation is free; only a still-live snapshot forces a single deep clone.
    /// A per-token stream therefore stays O(N) instead of O(N^2).
    pub fn make_mut(&mut self) -> &mut AssistantMessage {
        Arc::make_mut(&mut self.0)
    }
}

impl std::ops::Deref for PartialAssistantMessage {
    type Target = AssistantMessage;

    fn deref(&self) -> &AssistantMessage {
        &self.0
    }
}

impl From<PartialAssistantMessage> for AssistantMessage {
    fn from(partial: PartialAssistantMessage) -> Self {
        Arc::unwrap_or_clone(partial.0)
    }
}
