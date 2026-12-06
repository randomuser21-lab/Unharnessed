//! Shared helpers and imports for the faux provider test modules.

use serde_json::Map;

pub(super) use super::super::*;
pub(super) use crate::event_stream::AssistantMessageEventExt;
pub(super) use crate::faux::content::estimate_tokens;
pub(super) use crate::registry::get_api_provider;
pub(super) use crate::stream::{complete, stream};
pub(super) use crate::types::{
    AssistantContent, AssistantMessageEvent, Context, ErrorStopReason, ImageContent, Message,
    Model, StopReason, StreamOptions, TextContent, Tool, ToolCall, ToolResultMessage, UserMessage,
    UserMessageContent, UserOrToolContent,
};

pub(super) fn user_text(text: &str) -> Message {
    Message::User(UserMessage {
        content: UserMessageContent::Text(text.to_string()),
        timestamp: 0,
        rest: Map::default(),
    })
}

pub(super) fn text_msg(text: &str) -> FauxResponseStep {
    FauxResponseStep::Message(faux_assistant_message(
        vec![faux_text(text)],
        FauxAssistantMessageOptions::default(),
    ))
}

pub(super) fn register() -> FauxProviderRegistration {
    register_faux_provider(RegisterFauxProviderOptions::default())
}

pub(super) async fn event_types(model: &Model, context: &Context) -> Vec<&'static str> {
    let events = stream(model, context, None).unwrap().collect().await;
    events
        .iter()
        .map(crate::event_stream::AssistantMessageEventExt::event_type)
        .collect()
}
