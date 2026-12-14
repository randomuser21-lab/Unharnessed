//! The dynamic compaction's ACP observability: the three `context_*` events
//! (a block folded, a nudge armed, the forced turn admitted) and the
//! `_meta.unharnessed.context` state carried beside the assistant message.
//!
//! # Why a drain seam
//!
//! The events are produced in uh-core, where the decisions are made (the
//! boundary seam that arms a nudge, the loop seam that admits the forced turn,
//! the `compress` executor that journals a block), and the session engine knows
//! nothing about ACP transports. So uh-core queues typed
//! [`AcpNotification`]s on the [`AcpRuntime`] and the transport drains them
//! here, publishing one `session_info_update` per event.
//!
//! A drain is a take: each event reaches the client exactly once, however many
//! times the seams below run. A refused or no-op `compress` queues nothing (the
//! executor only queues on a journaled block), so an event never announces a
//! fold that wrote nothing.
//!
//! The `_meta.unharnessed.context` payload is read from
//! [`acp_context_status_for_meta`] — the same numbers `acp_status` renders, from
//! the same walk — so a client gauge and the model's own readout cannot
//! disagree, without paying for the one part of that walk this payload never
//! reads (the foldable plan, measured at 7.5 ms per assistant message on a
//! 1 000-row session and 34.8 ms on a 5 000-row one; 25 µs and 138 µs without
//! it).
//!
//! Design adapted from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported.

use uh_core::session_engine::compact_session::acp::acp_context_status_for_meta;
use uh_core::session_engine::compact_session::nudge::NudgeBand;
use uh_core::session_engine::compaction_arms::AcpNotification;
use uh_core::session_engine::engine::SessionEngine;

use super::events::AcpEngineEvent;
use super::meta::UnharnessedEventPhase;
use super::meta::{self, UnharnessedContextMeta, UnharnessedSessionMeta};
use super::producer::UpdateProducer;
use super::types::AcpSessionUpdate;

/// The band as the threshold it is: `45` or `75`. Never the context's fill —
/// the percentage of the context consumed is not an observable.
#[must_use]
pub(super) fn band_percent(band: NudgeBand) -> u64 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = (band.ratio() * 100.0).round() as u64;
    percent
}

/// Drain every queued folding event and publish it as one ACP update.
///
/// Called at the seams that can produce them (before a prompt is admitted,
/// after a settled turn's compaction arms, and after each loop event), so the
/// client sees a fold or a nudge as soon as the engine made it while each one
/// is still published exactly once.
pub(super) async fn publish_context_notifications(
    engine: &SessionEngine,
    producer: &UpdateProducer,
    turn_id: u64,
) {
    let Some(runtime) = engine.session.acp_runtime() else {
        return;
    };
    for notification in runtime.notifications().drain() {
        let event = match notification {
            AcpNotification::Fold {
                block_id,
                run_id,
                refs,
                tokens_before,
                tokens_after,
                gain,
            } => AcpEngineEvent::ContextFold {
                block_id,
                run_id,
                refs,
                tokens_before,
                tokens_after,
                gain,
            },
            AcpNotification::Nudge { band, text } => AcpEngineEvent::ContextNudge {
                band: band_percent(band),
                text,
            },
            AcpNotification::CompactionRequest { band, escalation } => {
                AcpEngineEvent::ContextCompactionRequest {
                    band: band.map(band_percent),
                    escalation,
                }
            }
        };
        if !producer.publish_engine_event(&event, turn_id).await {
            // The drain already took this event; a failed publish loses
            // it. Log it instead of silently dropping a drained event.
            tracing::warn!(
                event = "context_notification_lost",
                "a drained context notification could not be published"
            );
        }
    }
}

/// Publish `_meta.unharnessed.context` for the assistant message that just
/// settled: the served estimate, the window, the active block ids, what they
/// save and the band the estimate sits in.
///
/// A no-op when the session runs without the dynamic compaction runtime (there
/// is nothing to report), and when the readout cannot be taken.
pub(super) async fn publish_context_meta(
    engine: &SessionEngine,
    producer: &UpdateProducer,
    turn_id: u64,
) {
    let Some(runtime) = engine.session.acp_runtime() else {
        return;
    };
    let status = {
        let session = runtime.session.lock().await;
        // The lean readout: this payload takes four numbers off the walk and
        // never looks at `status.foldable`, which is the expensive half (it
        // clones every served and masked message and runs the planner over
        // them). Only the `acp_status` TEXT needs the plan (perf C1).
        acp_context_status_for_meta(runtime, &session)
    };
    let saved_tokens = status.saved_tokens();
    let band = status.band().map(band_percent);
    let update = AcpSessionUpdate::SessionInfoUpdate {
        meta: meta::unharnessed_meta(&UnharnessedSessionMeta {
            context: Some(UnharnessedContextMeta {
                estimate_tokens: status.estimate_tokens,
                window: status.window,
                blocks: status.blocks,
                saved_tokens,
                band,
            }),
            ..Default::default()
        }),
    };
    producer
        .publish(&update, turn_id, UnharnessedEventPhase::Event, None)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The band is the threshold it names, and the two bands are exactly the
    /// ones the forcing scale uses (the `45 / 75` of the contract; the raw
    /// window's top is preempted by the engine's own threshold compaction).
    #[test]
    fn bands_render_as_their_thresholds() {
        assert_eq!(band_percent(NudgeBand::EarlyGrowth), 45);
        assert_eq!(band_percent(NudgeBand::Eager), 75);
    }
}
