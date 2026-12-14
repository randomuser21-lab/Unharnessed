//! A message for the running turn, now rather than after it.
//!
//! `_unharnessed/session/steer` `{ sessionId, prompt, turn }` (the blocks
//! of a `session/prompt`, and the running turn's `promptTurnId`) steers
//! that turn: the agent reads the message before its next model call. It answers `{}` once the message waits;
//! when the agent takes it, a `turnStart` with origin `steer` (and its
//! `rewindTo`) says so, and what follows belongs to it. The turn may end
//! before taking it: the message goes with the turn, the client sends it
//! again. It is refused when that turn no longer runs or is being stopped
//! (`-32603`), and for blocks, images or a command that cannot join a turn
//! (`-32602`, `data.details`).

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::prompt::image_refusal_async;
use super::session::{prompt_block_error, AdmittedPrompt};
use super::types::PromptParams;
use super::{internal_error, jsonrpc, producer, AcpModeState, ConnectionState};

pub(super) const STEER: &str = "_unharnessed/session/steer";

pub(super) async fn handle_steer(
    id: Value,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    let turn = params.get("turn").and_then(Value::as_u64);
    let params = PromptParams::parse(&params);
    // Parse and the settings-backed image check happen BEFORE the state
    // lock: neither may stall cancel/close. The refusal frame is built
    // here and only sent (after the lock drops) when the steer is refused.
    let prompt = match AdmittedPrompt::parse(&params.prompt) {
        Ok(prompt) => prompt,
        Err(error) => {
            let _ = tx.send(prompt_block_error(&id, &error)).await;
            return;
        }
    };
    let image_refusal = image_refusal_async(&mode, &prompt.images).await;
    let refused = |details: String| {
        jsonrpc::error_response(
            &id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({ "details": details })),
        )
    };
    // Held while the message joins: the turn cannot end in between, its
    // end drops what it did not take. That atomicity is the lock's job;
    // sending the answer is not, so frames go out after the drop.
    let state = state.lock().await;
    let frame: Value = if !state
        .session
        .as_ref()
        .is_some_and(|entry| entry.session.id == params.session_id)
    {
        internal_error(&id, &format!("Unknown ACP session: {}", params.session_id))
    } else if let Some(details) = image_refusal {
        refused(details)
    } else {
        let entry = state.session.as_ref().expect("checked above");
        if state.session_close_in_flight
            || entry.prompt_task.is_none()
            || entry.session.cancel_requested()
            || turn != Some(entry.session.producer().active_prompt_turn().await)
        {
            internal_error(&id, "The turn is over: send it as a prompt.")
        } else {
            let images = prompt
                .images
                .iter()
                .map(|image| uh_agent::types::ImageContent {
                    data: image.data.clone(),
                    mime_type: image.mime_type.clone(),
                    rest: uh_types::JsonMap::new(),
                })
                .collect();
            match mode
                .engine
                .session
                .steer_message(&prompt.text, images)
                .await
            {
                Ok(message) => {
                    // Known before the agent can take it.
                    if let uh_agent::types::AgentMessage::Standard(
                        uh_agent::types::Message::User(user),
                    ) = &message
                    {
                        entry.session.steered(user.timestamp);
                    }
                    entry.session.agent().steer(message);
                    jsonrpc::response(&id, &json!({}))
                }
                Err(error) => refused(format!("{error:#}")),
            }
        }
    };
    drop(state);
    // `tx.send` for the refusal frames and `send_response` for the two
    // response-shaped frames both park by id when the frame is a response;
    // `send` on a response frame would bypass the parked responder, so
    // route every frame built here through `send_response` except the
    // parse-error frames above (which used `tx.send` historically via
    // prompt_block_error).
    let _ = tx.send_response(frame).await;
}
