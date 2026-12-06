//! The print run's autonomous continuation loop — the in-run drive (the
//! #254 ambiguity, resolved against the TS binary).
//!
//! TS ruling (probed over the shared faux-provider harness,
//! `--mode json`): the autonomous continuation rides the agent
//! loop's natural-turn-end hook (`getContinuationMessages` -> the
//! autonomous arm of `_getContinuationMessages`), so the continuation
//! churns INSIDE the one prompt wait — `turn_end -> turn_start` with the
//! continuation user row's message pair between them, no
//! `agent_start`/`agent_end` between continuation turns, one
//! `agent_end` per prompt wait. What ends the loop: the driver's stop
//! decisions (a passing gate, an exhausted limit) or `/autonomous off` —
//! the stop never writes a row or a stream frame (the headless exit
//! contract reports it); a threshold compaction due at the settled turn
//! queues the continuation as a `followUp` admission (TS
//! `_queueAutonomousContinuationForThresholdCompaction`: the mint bumps
//! the budget ahead of the loop stop, the boundary compacts, the queued
//! turn runs post-compaction).
//!
//! The Rust mapping: the hook installed here runs the autonomous arm; the
//! driver's held continuation drains through the print boundary pair (the
//! queued `followUp` shape). Text mode runs the same loop silently; the
//! process exit contract stays the headless one.

use std::sync::Arc;

use uh_agent::agent::Agent;
use uh_agent::types::AgentMessage;
use uh_core::session_engine::engine::SessionEngine;
use uh_types::ai::Model;

use crate::headless_autonomous::HeadlessAutonomous;

/// Install the natural-turn-end continuation hook (TS
/// `_getContinuationMessages`): the autonomous arm mints the continuation
/// the loop runs as the next turn of the same run. A threshold compaction
/// due at the settled turn mints the owed continuation (budget bumped) and
/// holds it for the post-compaction admission; the run ends and the
/// boundary compacts.
pub(crate) fn wire_continuation_hook(
    engine: &Arc<SessionEngine>,
    agent: &Arc<Agent>,
    model: &Model,
    autonomous: &Arc<HeadlessAutonomous>,
) {
    crate::timed::timed_run_sync("continuation_hook", || {
        let weak_engine = Arc::downgrade(engine);
        let weak_autonomous = Arc::downgrade(autonomous);
        let model = Arc::new(model.clone());
        agent.set_continuation_hook(Some(Arc::new(move |context, _signal| {
            let weak_engine = weak_engine.clone();
            let weak_autonomous = weak_autonomous.clone();
            let model = Arc::clone(&model);
            Box::pin(async move {
                let (Some(engine), Some(autonomous)) =
                    (weak_engine.upgrade(), weak_autonomous.upgrade())
                else {
                    return Ok(Vec::new());
                };
                // The threshold arm: the crossing turn mints BEFORE the loop
                // stops (the mint bumps the budget); the boundary compacts,
                // and the driver runs the held turn as the post-compaction
                // turn.
                if engine.session.auto_compaction_due(&model).await {
                    if let Some(text) = autonomous.follow_up_text(&context.message).await {
                        autonomous.hold_threshold_continuation(text).await;
                    }
                    return Ok(Vec::new());
                }
                // The natural autonomous mint: the continuation user row
                // runs as the next turn of the same run (TS
                // pendingMessages).
                match autonomous.follow_up_text(&context.message).await {
                    Some(text) => Ok(vec![autonomous_continuation_row(&text)]),
                    None => Ok(Vec::new()),
                }
            }) as uh_agent::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
        })));
    });
}

/// The continuation user row for the agent loop (TS
/// `createAutonomousContinuationMessage`'s wire shape).
fn autonomous_continuation_row(text: &str) -> AgentMessage {
    uh_core::autonomous::autonomous_continuation_loop_row(text, uh_core::autonomous::now_millis())
}
