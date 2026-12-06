//! Goal-state persistence: rehydrate the driver from the session branch and
//! adopt the newest durable row (the restore-resurrection guards).

use crate::goals::{empty_goal_state, normalize_goal_state, GoalState, GoalStatus};
use crate::session::manager::SessionManager;

use super::GoalDriver;

impl GoalDriver {
    /// Rehydrate the driver from the session branch (latest persisted
    /// entry). The restore-resurrection guard (the 402 diagnosis's (d)):
    /// an `active` newest row whose trailing turn failed on a provider
    /// error (the terminal finish never persisted — a worker death or
    /// restart interrupted the settle) adopts the failure as the goal's
    /// terminal state instead of resurrecting the loop; the resume sites
    /// then deliver no continuations into the dead provider.
    #[must_use]
    pub fn load_persisted(session: &SessionManager) -> Self {
        let mut state = Self::latest_persisted_state(session);
        if state.status == GoalStatus::Active {
            if let Some(error) = session.stale_active_goal_failure() {
                state = GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    last_reason: Some(error.clone()),
                    last_error: Some(error),
                    ..state
                };
            }
        }
        Self::restore_persisted(state)
    }

    /// The branch's latest valid persisted goal state (TS
    /// `_loadPersistedGoalState`: newest-first scan over the branch's
    /// custom entries; `emptyGoalState()` when no valid entry exists).
    pub fn latest_persisted_state(session: &SessionManager) -> GoalState {
        session.active_goal_state().unwrap_or_else(empty_goal_state)
    }

    /// Reload the goal state from the session's current branch, once the
    /// conversation went back to an earlier message: the branch's latest
    /// persisted entry adopts as-is, even when it is older — the goal
    /// state follows the branch cut. The timer needs no anchor work here —
    /// the creation-based contract reads the adopted state's `created_at`
    /// directly (see [`creation_elapsed_seconds`]' divergence note).
    pub fn reload_from_branch(&mut self, session: &SessionManager) {
        let reloaded = Self::latest_persisted_state(session);
        // The previous goal's pending mint and its armed deferral belong to
        // the abandoned branch — keeping either would block (or
        // mis-deliver) the adopted goal's continuations until the next
        // pause/start/clear. Every other state-adoption site drops both
        // with the replaced goal; the branch reload does the same.
        self.continuation_consumed();
        self.owed_continuation = false;
        self.command_wait_until_ms = 0;
        self.relaunched_beside_a_command = None;
        // The adopted goal's own durable streak applies (a different goal
        // never inherits the previous goal's strikes); the backoff window
        // does not survive the move.
        self.no_progress_streak = reloaded.no_progress_streak.unwrap_or(0);
        self.no_progress_backoff_until_ms = 0;
        self.parked_refusal_until_ms = 0;
        self.counted_no_progress_turn_ms = reloaded.no_progress_turn_ms;
        // The restore-resurrection guard (the 402 diagnosis's (d)) applies
        // to the branch move exactly as it does to `load_persisted`: an
        // adopted `active` row with a terminal provider failure settled
        // after it never resurrects — going back onto the branch must not
        // revive a goal whose provider died before the settle's error row
        // landed.
        self.state = if reloaded.status == GoalStatus::Active {
            match session.stale_active_goal_failure() {
                Some(error) => GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    last_reason: Some(error.clone()),
                    last_error: Some(error),
                    ..reloaded
                },
                None => reloaded,
            }
        } else {
            reloaded
        };
    }

    /// Adopt an already-persisted goal state without re-persisting it: a
    /// recovery rebuild continues the durable state verbatim (the
    /// `thread_goal_state` row already records it, and the creation-based
    /// timer reads the adopted `created_at` — no anchor, no downtime
    /// accrual beyond the age the ruling defines).
    #[must_use]
    pub fn restore_persisted(state: GoalState) -> Self {
        let mut driver = Self::new();
        driver.restore_from_persisted(state);
        driver
    }

    /// [`GoalDriver::restore_persisted`]'s in-place form, for the driver
    /// behind the session's shared handle: adopts the persisted state
    /// without re-persisting (the durable row already exists) and without
    /// resetting the per-message double-counting guard (a fresh build
    /// starts it empty anyway). The mint bookkeeping (the owed flag, the
    /// pending guard) stays quiescent: descendant quiescence and a
    /// queued-but-unconsumed continuation are live-session facts.
    pub fn restore_from_persisted(&mut self, state: GoalState) {
        self.state = normalize_goal_state(state);
        // The no-progress streak is durable: a rebuilt driver adopts the
        // persisted strikes (a worker restart cannot reset the streak and
        // un-cap a degenerate loop). The backoff window itself is not —
        // a restart outlives it, so the next consult passes the gate.
        self.no_progress_streak = self.state.no_progress_streak.unwrap_or(0);
        self.no_progress_backoff_until_ms = 0;
        self.parked_refusal_until_ms = 0;
        self.counted_no_progress_turn_ms = self.state.no_progress_turn_ms;
        self.owed_continuation = false;
        self.command_wait_until_ms = 0;
        self.relaunched_beside_a_command = None;
        self.continuation_consumed();
    }
}
