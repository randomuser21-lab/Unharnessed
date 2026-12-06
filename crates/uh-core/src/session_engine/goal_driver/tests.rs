//! The goal driver's test battery (split out of the parent module: the
//! driver's core lifecycle and the progress child each stay under the
//! repo's file-size bar).

use super::*;
use crate::goals::{
    empty_goal_state, GoalState, GoalStatus, GOAL_STATE_CUSTOM_TYPE,
    MAX_THREAD_GOAL_OBJECTIVE_CHARS,
};
use crate::session::manager::SessionManager;
use std::fmt::Write as _;
use uh_types::ai::UserContent;

/// The latest persisted goal state with the terminal row reverted:
/// the newest ACTIVE streak-3 row (the interrupted-transition shape).
pub(super) fn session_rows_with_reverted_terminal(session: &mut SessionManager) -> GoalState {
    let mut state = session.active_goal_state().unwrap_or_else(empty_goal_state);
    if state.status == GoalStatus::Error {
        // Roll the terminal row back to its pre-finish shape: the
        // streak-3 Active row the persist left as the newest.
        state = GoalState {
            active: true,
            status: GoalStatus::Active,
            last_reason: None,
            last_error: None,
            ..state
        };
    }
    state
}

pub(super) fn persisted_session() -> SessionManager {
    let dir = tempfile::TempDir::new().unwrap();
    let session_dir = dir.path().join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    let mut session = SessionManager::in_memory(dir.path());
    session.materialize_session_file(Some(session_dir));
    session
}

/// A failed provider turn in the uh-agent wire shape (the mint's
/// progress-check input), carrying the `provider_stream_failure`
/// diagnostic the classification reads.
pub(super) fn test_error_turn(
    kind: &str,
    status: Option<u16>,
    error: &str,
    timestamp: i64,
) -> uh_agent::types::AssistantMessage {
    uh_agent::types::AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: Some(vec![uh_agent::types::AssistantMessageDiagnostic {
            kind: "provider_stream_failure".to_string(),
            timestamp: 0,
            error: None,
            details: Some(serde_json::json!({
                "kind": kind,
                "status": status,
            })),
        }]),
        usage: uh_agent::types::Usage::zero(),
        stop_reason: uh_agent::types::StopReason::Error,
        stop_reason_raw: None,
        error_message: Some(error.to_string()),
        timestamp,
    }
}

/// A turn that settled without output and without a provider failure
/// (an abort conversion's corpse, or a degenerate empty settle).
pub(super) fn test_empty_turn(timestamp: i64) -> uh_agent::types::AssistantMessage {
    uh_agent::types::AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_agent::types::Usage::zero(),
        stop_reason: uh_agent::types::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp,
    }
}

/// A turn that produced output: progress.
pub(super) fn test_progress_turn(timestamp: i64) -> uh_agent::types::AssistantMessage {
    uh_agent::types::AssistantMessage {
        content: vec![uh_agent::types::AssistantContent::Text(
            uh_agent::types::TextContent {
                text: "made progress".to_string(),
                text_signature: None,
            },
        )],
        api: String::new(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_agent::types::Usage::zero(),
        stop_reason: uh_agent::types::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp,
    }
}

/// A failed provider turn in the session wire shape (the durable
/// row the stale-row scan reads).
pub(super) fn wire_error_turn(
    kind: &str,
    status: Option<u16>,
    error: &str,
    timestamp: u64,
) -> uh_types::ai::AssistantMessage {
    uh_types::ai::AssistantMessage {
        content: Vec::new(),
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: Some(vec![uh_types::ai::AssistantMessageDiagnostic {
            type_: "provider_stream_failure".to_string(),
            timestamp: 0,
            error: None,
            details: Some(
                serde_json::json!({
                    "kind": kind,
                    "status": status,
                })
                .as_object()
                .cloned()
                .unwrap_or_default(),
            ),
        }]),
        usage: uh_types::ai::Usage::default(),
        stop_reason: uh_types::ai::StopReason::Error,
        stop_reason_raw: None,
        error_message: Some(error.to_string()),
        timestamp,
        rest: serde_json::Map::default(),
    }
}

pub(super) fn usage(input: u64, output: u64) -> uh_types::ai::Usage {
    uh_types::ai::Usage {
        input,
        output,
        ..Default::default()
    }
}

// The goal-driver tests are grouped by the concern they exercise; the
// fixtures above are shared by all seven.
mod continuation;
mod lifecycle;
mod mint;
mod persistence;
mod reload;
mod timer;
mod usage;
