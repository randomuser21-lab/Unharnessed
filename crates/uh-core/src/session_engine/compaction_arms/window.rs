//! The forcing scale's two pieces of ENGINE STATE around `compress`: the
//! window credit that makes the tool legitimate, and the notification queue
//! that makes the whole tranche observable.
//!
//! Design adapted from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported. The reference's proxy could not tell a fold the model was asked for
//! from one it took on its own: it only saw requests. Owning the loop, we know
//! exactly when a nudge went out, so `compress` is legitimate only inside the
//! window a nudge opened.
//!
//! # Window credit
//!
//! A window opens when a nudge goes out ([`WindowCredit::open`]) and lasts
//! [`WINDOW_TURNS`] model turns; every completed model turn spends one
//! ([`WindowCredit::tick`], from the loop's after-turn hook). A fold that
//! LANDED does not spend the credit — it refreshes it: folding is exactly what
//! the window asked for, so the next range is as legitimate as the first. A
//! call refused for any other reason (coverage too small, a protected range, a
//! batch that straddles a block) spends nothing either: a refusal is an answer,
//! not a fold.
//!
//! The state is engine state, never persisted: a restart starts with no window
//! (so a stale credit cannot outlive the turn that opened it) and the next
//! band crossing re-arms both the nudge and its window. The forced turn
//! (`context_compaction_request`) refreshes the window too: it is an explicit
//! invitation to fold, whether it came from the escalation or from `/compact`.
//!
//! Nothing here reveals a percentage: the band is a threshold (45 / 75 / 95),
//! and the refusal text names what to do, not how full the context is.
//!
//! # Notifications
//!
//! [`AcpNotification`] is the journal-shaped record of one folding event, and
//! [`NotificationSink`] is the one-shot queue a transport drains to publish it.
//! The queue is bounded: a transport that never drains (the plain print mode)
//! drops the oldest instead of growing without bound.

use std::sync::Mutex;

use crate::session_engine::compact_session::nudge::NudgeBand;

/// How many model turns a nudge's window stays open.
pub const WINDOW_TURNS: u32 = 20;

/// How many undrained notifications one session keeps: enough for a whole
/// burst of folds between two drains, bounded so a transport that never drains
/// cannot grow the queue forever.
const NOTIFICATION_BACKLOG: usize = 64;

/// The `compress` window: open right after a nudge (or a forced turn), spent
/// one model turn at a time.
#[derive(Debug, Default)]
pub struct WindowCredit {
    state: Mutex<WindowState>,
}

#[derive(Debug, Default, Clone, Copy)]
struct WindowState {
    open: bool,
    /// Model turns completed since the window opened.
    turns: u32,
}

impl WindowCredit {
    /// Open (or re-open) the window: a nudge went out, a forced turn was
    /// admitted, or a fold landed. Every path that legitimately invites the
    /// model to fold comes through here.
    pub fn open(&self) {
        let mut state = self.lock();
        state.open = true;
        state.turns = 0;
    }

    /// One model turn completed: spend one turn of the credit. The window
    /// closes once [`WINDOW_TURNS`] turns are gone.
    pub fn tick(&self) {
        let mut state = self.lock();
        if !state.open {
            return;
        }
        state.turns = state.turns.saturating_add(1);
        if state.turns >= WINDOW_TURNS {
            state.open = false;
            state.turns = 0;
        }
    }

    /// Whether a fold is legitimate right now.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.lock().open
    }

    /// The model turns left in the window (`0` when it is closed). Read by the
    /// refusal text's own tests and the diagnostics, never by the model.
    #[must_use]
    pub fn turns_left(&self) -> u32 {
        let state = self.lock();
        if state.open {
            WINDOW_TURNS.saturating_sub(state.turns)
        } else {
            0
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WindowState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One folding event, in the shape a transport publishes it. A payload never
/// carries entry content: a block's summary is not an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpNotification {
    /// One block was journaled: what it covers, what it cost, what it saved.
    Fold {
        block_id: String,
        /// The tool call id that produced the block (the journal row's
        /// `runId`), so a transport can tie the event to its receipt.
        run_id: String,
        /// The covered rows' persisted refs, in branch order.
        refs: Vec<String>,
        /// The covered rows' token estimate.
        tokens_before: u64,
        /// The stored summary's token estimate.
        tokens_after: u64,
        /// `tokens_before - tokens_after`, the fold's net gain.
        gain: u64,
    },
    /// A nudge was armed for the next request: the band it fired in and the
    /// exact text that request's tail will carry.
    Nudge { band: NudgeBand, text: String },
    /// The forced turn was admitted: the band it was issued in, and whether it
    /// was the engine's escalation (`true`) or the user's own `/compact`
    /// (`false`).
    CompactionRequest {
        band: Option<NudgeBand>,
        escalation: bool,
    },
}

impl AcpNotification {
    /// The block id the event names, when it names one: what a dropped-event
    /// log line has to say to be actionable.
    #[must_use]
    pub fn block_id(&self) -> &str {
        match self {
            Self::Fold { block_id, .. } => block_id,
            Self::Nudge { .. } | Self::CompactionRequest { .. } => "",
        }
    }
}

/// The one-shot queue of [`AcpNotification`]s a transport drains.
#[derive(Debug, Default)]
pub struct NotificationSink {
    queue: Mutex<Vec<AcpNotification>>,
}

impl NotificationSink {
    /// Queue one event. A full backlog drops its oldest entry: an undrained
    /// sink is a transport that does not publish them, and the newest events
    /// are the ones that describe the session it would show.
    ///
    /// The drop is LOGGED (errors C8): it is loss by construction, and until
    /// now it was also loss by silence — nothing else in the build reads this
    /// queue, so the only observable of a dropped event was the event that
    /// never arrived.
    pub fn push(&self, notification: AcpNotification) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.len() >= NOTIFICATION_BACKLOG {
            if let Some(dropped) = queue.first() {
                tracing::warn!(
                    event = "context_notification_dropped",
                    block_id = dropped.block_id(),
                    backlog = NOTIFICATION_BACKLOG,
                    "the notification backlog is full: the oldest folding event was dropped "
                );
            }
            queue.remove(0);
        }
        queue.push(notification);
    }

    /// Take every queued event, in publication order. The drain empties the
    /// queue, so an event reaches a transport exactly once.
    #[must_use]
    pub fn drain(&self) -> Vec<AcpNotification> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *queue)
    }

    /// Drain nothing, just look: the diagnostics and the tests read this.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Failure list for this module (written before the code; one case each).
    ///
    /// 1. The window is open before anything opened it.
    /// 2. A window stays open past [`WINDOW_TURNS`] `tick`s (C5).
    /// 3. A closed window is re-opened by a `tick`.
    /// 4. `open` on an already open window does not reset the turn count.
    /// 5. A drain returns the same event twice (E1's queue half).
    /// 6. The queue grows without bound when nothing drains it.

    #[test]
    fn a_fresh_window_is_closed() {
        assert!(!WindowCredit::default().is_open());
    }

    #[test]
    fn the_window_closes_after_the_last_turn() {
        let credit = WindowCredit::default();
        credit.open();
        for turn in 1..WINDOW_TURNS {
            credit.tick();
            assert!(credit.is_open(), "still open after {turn} turn(s)");
        }
        credit.tick();
        assert!(!credit.is_open(), "closed after {WINDOW_TURNS} turns");
        assert_eq!(credit.turns_left(), 0);
    }

    #[test]
    fn tick_never_opens_a_closed_window() {
        let credit = WindowCredit::default();
        credit.tick();
        assert!(!credit.is_open());
    }

    #[test]
    fn open_resets_the_turn_count() {
        let credit = WindowCredit::default();
        credit.open();
        credit.tick();
        credit.tick();
        assert_eq!(credit.turns_left(), WINDOW_TURNS - 2);
        credit.open();
        assert_eq!(credit.turns_left(), WINDOW_TURNS);
    }

    #[test]
    fn a_drain_is_a_one_shot_take() {
        let sink = NotificationSink::default();
        sink.push(AcpNotification::Fold {
            block_id: "b1".to_string(),
            run_id: "call_7".to_string(),
            refs: vec!["m00004".to_string()],
            tokens_before: 1_400,
            tokens_after: 40,
            gain: 1_360,
        });
        assert_eq!(sink.drain().len(), 1);
        assert_eq!(sink.drain(), Vec::new());
        assert!(sink.is_empty());
    }

    #[test]
    fn the_backlog_is_bounded() {
        let sink = NotificationSink::default();
        for index in 0..(NOTIFICATION_BACKLOG + 10) {
            sink.push(AcpNotification::CompactionRequest {
                band: None,
                escalation: index.is_multiple_of(2),
            });
        }
        let drained = sink.drain();
        assert_eq!(drained.len(), NOTIFICATION_BACKLOG);
        // The oldest went, the newest stayed.
        assert_eq!(
            drained.last(),
            Some(&AcpNotification::CompactionRequest {
                band: None,
                escalation: (NOTIFICATION_BACKLOG + 9).is_multiple_of(2),
            })
        );
    }
}
