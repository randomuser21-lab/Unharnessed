//! Going back to an earlier prompt, to send it again changed.
//!
//! `_unharnessed/session/rewind` `{ sessionId, to }` takes the conversation
//! back to `to`, where it stood before a prompt (its turn's
//! `turnStart.rewindTo`): the next prompt follows it. What came after stays
//! in the session file on a branch of its own; the todo state follows the
//! branch, and the kernel keeps what it holds. It answers `{}`, or is
//! refused: while a turn runs (`-32603`), or when `to` is not in the
//! conversation (`-32602`, `data.details`).

use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::types::session_id_params;
use super::{internal_error, jsonrpc, producer, AcpModeState, ConnectionState};

pub(super) const REWIND: &str = "_unharnessed/session/rewind";

pub(super) async fn handle_rewind(
    id: Value,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    let session_id = session_id_params(&params);
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // Held during the rewind itself: no prompt or wake turn starts
    // meanwhile. The response frames are built under the lock and sent
    // after it drops - queueing awaits channel capacity, which must not
    // stall cancel/close behind a non-reading client.
    enum Outcome {
        Frame(Value),
        Done(std::sync::Arc<super::usage::UsageReporter>),
    }
    let state = state.lock().await;
    let outcome = if !state
        .session
        .as_ref()
        .is_some_and(|entry| entry.session.id == session_id)
    {
        Outcome::Frame(internal_error(
            &id,
            &format!("Unknown ACP session: {session_id}"),
        ))
    } else if state.session_close_in_flight
        || state
            .session
            .as_ref()
            .is_some_and(|entry| entry.prompt_task.is_some())
    {
        Outcome::Frame(internal_error(
            &id,
            "The agent is working: stop it before going back.",
        ))
    } else {
        let entry = state.session.as_ref().expect("checked above");
        match mode.engine.rewind_to(&to).await {
            Ok(()) => Outcome::Done(std::sync::Arc::clone(&entry.session.usage)),
            Err(error) => Outcome::Frame(jsonrpc::error_response(
                &id,
                jsonrpc::INVALID_PARAMS,
                "Invalid params",
                Some(&json!({ "details": format!("{error:#}") })),
            )),
        }
    };
    drop(state);
    match outcome {
        Outcome::Frame(frame) => {
            let _ = tx.send_response(frame).await;
        }
        Outcome::Done(usage) => {
            usage.changed().await;
            let _ = tx.send_response(jsonrpc::response(&id, &json!({}))).await;
        }
    }
}
