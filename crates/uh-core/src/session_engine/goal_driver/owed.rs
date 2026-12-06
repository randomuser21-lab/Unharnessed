//! The owed-continuation state machine: the wait behind a running `bash()`,
//! the backoff wake and the one-shot take.

use uh_types::session::CustomMessage;

use crate::autonomous::now_millis;
use crate::goals::GoalStatus;
use crate::session::manager::SessionManager;

use super::GoalDriver;

impl GoalDriver {
    /// TS `_getGoalContinuationMessages`'s quiescence arm: the natural
    /// turn end defers the continuation while a command runs. The mint
    /// consumes nothing while it waits; the wake delivers it
    /// (`take_owed_continuation`).
    ///
    /// TS arms only when nothing is already queued
    /// (`_goalContinuationAwaitsRlmWork ||= !hasQueuedMessages()`): a
    /// minted-but-unadmitted continuation IS this boundary's queued
    /// delivery, so arming beside it would leave the flag set when the
    /// pending mint admits — a later settle would deliver a SECOND
    /// continuation for the same boundary. The pending guard makes the
    /// arm a no-op instead.
    pub fn mark_continuation_owed(&mut self) {
        if self.pending_continuation() {
            return;
        }
        self.owed_continuation = true;
    }

    /// Whether a continuation is currently owed behind a command
    /// (TS `_goalContinuationAwaitsRlmWork`).
    #[must_use]
    pub fn owes_continuation(&self) -> bool {
        self.owed_continuation
    }

    /// Whether the owed continuation can go now: the commands ended or their
    /// window closed, and no other gate would refuse the mint.
    #[must_use]
    pub fn owed_continuation_due(&self, command_running: bool) -> bool {
        let now = now_millis();
        self.owed_continuation
            && self.state.status == GoalStatus::Active
            && !self.pending_continuation()
            && now >= self.no_progress_backoff_until_ms
            && now >= self.parked_refusal_until_ms
            && (!command_running || now >= self.command_wait_until_ms)
    }

    /// The earliest instant every mint gate is open, on the same Unix-ms
    /// clock [`GoalDriver::owed_continuation_due`] tests at `now`. Surfacing
    /// the command-wait deadline alone would advertise a wake in the past
    /// while a backoff or parked-refusal window keeps the take refused.
    fn owed_continuation_gate_until(&self) -> u64 {
        self.command_wait_until_ms
            .max(self.no_progress_backoff_until_ms)
            .max(self.parked_refusal_until_ms)
    }

    /// When the owed continuation goes even if a command still runs: an idle
    /// host wakes at this instant. The advertised instant mirrors every gate
    /// in [`GoalDriver::owed_continuation_due`] (the command's start-derived
    /// deadline plus the backoff and parked windows) and stays strictly
    /// ahead of this clock reading: `next_wake` turns it into a
    /// `sleep_until`, and a past deadline would spin while another gate (a
    /// pending mint, say) still refuses the take. A wake already due is
    /// delivered at the top of `take_due_wake` before this is consulted, so
    /// the one-shot delivery is never delayed or duplicated here.
    #[must_use]
    pub fn owed_continuation_wake_at(&self) -> Option<u64> {
        if !self.owed_continuation || self.state.status != GoalStatus::Active {
            return None;
        }
        Some(
            self.owed_continuation_gate_until()
                .max(now_millis().saturating_add(1)),
        )
    }

    /// TS `_maybeResumeGoalContinuationAfterRlmWork`: deliver the owed
    /// continuation once, consuming one slot. Clears the flag — an
    /// inactive goal drops the deferral (minting nothing), a live one
    /// mints; a failed mint restores the deferral so the boundary
    /// retries. `None` when no continuation was owed or the goal
    /// cannot mint.
    ///
    /// # Errors
    ///
    /// Returns the mint error of the owed continuation (the deferral is
    /// restored for the next boundary).
    pub fn take_owed_continuation(
        &mut self,
        session: &mut SessionManager,
        last_turn: Option<&uh_agent::types::AssistantMessage>,
    ) -> anyhow::Result<Option<CustomMessage>> {
        let owed = self.owed_continuation;
        if !owed {
            return Ok(None);
        }
        // A pending continuation holds the deferral: the owed boundary
        // delivers once the previous mint is admitted, never beside it.
        if self.pending_continuation() {
            return Ok(None);
        }
        self.owed_continuation = false;
        match self.next_continuation_message(session, last_turn) {
            Ok(None) => {
                // The mint refused for progress reasons (the goal
                // finished, the pending guard, or the backoff window):
                // an inactive goal drops the deferral (TS); a live goal
                // in backoff keeps it, so a later boundary after the
                // window still delivers the owed continuation. The
                // command wait is NOT re-dated here: it stays anchored to
                // the command's start, and `owed_continuation_wake_at`
                // advertises the still-open gate on that same clock, so
                // the re-owed take lands once the gate opens instead of
                // being pushed another ten minutes out or lost in the
                // past.
                if self.state.status == GoalStatus::Active {
                    self.owed_continuation = true;
                }
                Ok(None)
            }
            Ok(message) => {
                self.command_wait_until_ms = 0;
                Ok(message)
            }
            Err(error) => {
                // A failed mint (the durable continuation slot never landed)
                // restores the deferral: the natural boundary retries instead
                // of silently dropping the owed continuation.
                self.owed_continuation = true;
                Err(error)
            }
        }
    }

    /// The minted continuation's surface admitted it (the queue push or
    /// the in-run handoff): the pending guard releases, so the next
    /// boundary may mint again. TS clears `_goalContinuationAwaitsRlmWork`
    /// at the same point (`_admitSessionInput`'s follow-up admission).
    pub fn continuation_consumed(&mut self) {
        self.pending_continuation = false;
    }

    /// Whether a minted continuation is still waiting for its surface's
    /// admission (the pending-never-re-arms guard).
    #[must_use]
    pub fn pending_continuation(&self) -> bool {
        self.pending_continuation
    }

    /// Arm the pending guard: one minted continuation is owed to the
    /// calling surface until it admits the turn.
    pub(super) fn mark_continuation_pending(&mut self) {
        self.pending_continuation = true;
    }
}
