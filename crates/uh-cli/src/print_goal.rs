//! The print run's goal continuation loop — the #252 residue: the print
//! driver runs the same in-run continuation the TS session hosts inside one
//! `promptAndWait`.
//!
//! TS ruling (probed against the installed TS binary, `--mode json
//! --goal <objective> [--goal-token-budget <n>] -p <prompt>` over the shared
//! faux-provider harness): the seeded goal's context row rides the first
//! turn; every settled turn's usage publishes a `goal_update`; the agent
//! loop's continuation hook (`getContinuationMessages`) mints one
//! goal-context turn per natural turn end INSIDE the same agent run, so the
//! continuation turns surface as `turn_end -> goal_update -> turn_start`
//! segments with no `agent_start`/`agent_end` between them; the turn that
//! crosses the token budget queues a `[goal: budget-limit]` wrap-up steer as
//! session input (`goal_update` with `budget_limited`, then a
//! `session_action_update` with the queued steering preview), the loop ends,
//! and the queue drains the steer as its own run (preparing/committing/
//! running phase frames); a failed terminal assistant message fails the
//! goal after the run's compaction arms (`goal_update` with `error`).
//!
//! The Rust mapping: the uh-core engine owns the goal arms
//! ([`SessionEngine`]'s boundary methods); this surface owns the print
//! stream — the usage-accounting subscription (message-end recording plus
//! the `goal_update` frames), the in-loop continuation hook installed on the
//! agent (the natural mint, with the threshold/requested-compaction stops
//! deferring to the turn boundary like TS `_shouldStopForThresholdCompaction`),
//! and the driver's queue arms (the budget steer and the threshold-held
//! continuation run as the print invocation's follow-up turns with the
//! TS action-phase frames). Text mode runs the same loop silently.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::sync::Mutex;
use uh_agent::agent::Agent;
use uh_agent::types::{AgentEvent, AgentMessage, Message};
use uh_core::session_engine::engine::SessionEngine;
use uh_core::session_engine::goal_boundary::custom_message_to_loop_row;
use uh_core::session_engine::goal_driver::UsageOutcome;
use uh_types::session::CustomMessage;

/// Where the boundary's json events go: stdout in the product, a captured
/// buffer in tests (the same sink contract `print_boundary` uses).
pub(crate) type EventSink = std::sync::Arc<dyn Fn(&Value) + Send + Sync>;
use crate::timed::timed_run;

/// TS `compactRlmText(text, 160)`: collapse whitespace, cap at 160 chars
/// with a trailing `...` (the session-action label form).
fn compact_rlm_text(text: &str, max_length: usize) -> String {
    let compact: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= max_length {
        return compact;
    }
    let keep = max_length.saturating_sub(3).min(compact.len());
    // Truncate on a char boundary: the byte cap can land inside a
    // multi-byte character.
    let mut boundary = keep;
    while boundary > 0 && !compact.is_char_boundary(boundary) {
        boundary -= 1;
    }
    let mut head = compact[..boundary].to_string();
    while head.ends_with(char::is_whitespace) {
        head.pop();
    }
    format!("{head}...")
}

/// The queue lane a minted goal turn was queued through (the TS session
/// action's schedule): the preview array it rides in the queue snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueLane {
    /// The budget-limit wrap-up steer (`_queuePreparedPrompt("steer", ...)`).
    Steering,
    /// The threshold-compaction continuation (`_createPreparedTurnAction(
    /// "followUp", ...)`, TS `_queueGoalContinuationForThresholdCompaction`).
    FollowUp,
}

/// The goal arm's consult outcome for the composed natural-turn-end hook.
pub(crate) enum NaturalContinuation {
    /// Queued session input owns the boundary (the armed budget steer): no
    /// turn mints, the run ends so the queue drains.
    QueuedInput,
    /// A threshold compaction is due: the loop stops (any owed mint is held
    /// for the post-compaction admission), the boundary compacts.
    ThresholdDue,
    /// The goal minted its next continuation row (the hook runs it inside
    /// the same agent run).
    GoalRow(Box<uh_agent::types::AgentMessage>),
    /// No goal work owns the boundary: the autonomous arm may consult.
    FallThrough,
}

/// One queued goal turn's stream bookkeeping.
struct QueuedGoalTurn {
    message: CustomMessage,
    lane: QueueLane,
}

/// The text of one custom row's content (the TS `normalizeMessageContent`
/// text form: the plain text, or the text blocks joined).
fn custom_message_text(message: &CustomMessage) -> String {
    match &message.content {
        uh_types::ai::UserContent::Text(text) => text.clone(),
        uh_types::ai::UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                uh_types::ai::UserContentBlock::Text(text) => text.text.clone(),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// The print run's goal surface: the usage-accounting publication, the
/// armed budget steer, the threshold-held continuation, and the queue-phase
/// frames the drained turns stream.
pub(crate) struct PrintGoalSurface {
    json_mode: bool,
    sink: EventSink,
    /// Whether the latest settled turn's usage crossed the goal budget (the
    /// wrap-up steer's arming; the driver consumes it).
    budget_crossed: AtomicBool,
    /// The armed budget steer (queued at the crossing turn's message end,
    /// TS `_shouldStopAfterTurn`'s budget arm).
    queued: Mutex<Option<QueuedGoalTurn>>,
    /// The label of the action the driver is admitting (the `running` frame
    /// the agent's `agent_start` completes; `None` when nothing is active).
    active_label: Mutex<Option<String>>,
    /// The next queued-turn drain completes its `running` frame at the
    /// loop's `turn_start` instead of `agent_start` (the TS order the
    /// session-command continuation drain shows, probed against the TS
    /// binary; the steer drain keeps the `agent_start` position).
    running_frame_at_turn_start: AtomicBool,
    /// The last `session_action_update` snapshot emitted (TS `_emitQueueUpdate`
    /// stays silent on an unchanged projection).
    last_action_snapshot: Mutex<Value>,
    /// The last goal state published as a `goal_update` (the publish dedupe).
    last_published_goal: Mutex<uh_types::goal::GoalState>,
}
// The goal surface's methods (the usage-accounting publication, the queue
// arms, and the driver continuation loop) live in the child module; the type
// and its helpers stay here.
mod surface;

#[cfg(test)]
mod tests;
