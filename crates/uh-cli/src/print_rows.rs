//! Durable-row helpers shared by the print surfaces: the settled assistant
//! row the turn loop reads back, and the wire shape of one custom row for
//! the json event stream.

use uh_core::session_engine::engine::SessionEngine;
use uh_types::session::CustomMessage;

/// The latest settled assistant message of the loop state, if any.
pub(crate) async fn latest_assistant_row(
    engine: &SessionEngine,
) -> Option<uh_agent::types::AssistantMessage> {
    let state = engine.session.agent().state().await;
    state
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            uh_agent::types::AgentMessage::Standard(uh_agent::types::Message::Assistant(
                assistant,
            )) => Some(assistant.clone()),
            _ => None,
        })
}

/// The wire shape of one durable custom row for the json event stream: the
/// custom message in the shared message wire form.
pub(crate) fn custom_row_wire_value(row: &CustomMessage) -> serde_json::Value {
    match serde_json::to_value(uh_types::session::AgentMessage::Custom(row.clone())) {
        Ok(value) => value,
        Err(error) => {
            tracing::error!(
                target: "harness.cli",
                event = "cli_row_serialize_failed",
                error_len = error.to_string().len(),
            );
            serde_json::Value::Null
        }
    }
}
