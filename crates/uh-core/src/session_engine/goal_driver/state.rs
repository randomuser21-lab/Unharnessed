//! The driver's read-only views, the goal timer view and the two state-write
//! primitives every other region writes through.

use crate::autonomous::now_millis;
use crate::goals::{
    empty_goal_state, normalize_goal_state, GoalState, GoalStatus, GOAL_STATE_CUSTOM_TYPE,
};
use crate::session::manager::SessionManager;

use super::{creation_elapsed_seconds, GoalDriver, DEFAULT_GOAL_MAX_CONTINUATIONS};

impl GoalDriver {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: empty_goal_state(),
            max_continuations: DEFAULT_GOAL_MAX_CONTINUATIONS,
            accounted_messages: std::collections::HashSet::default(),
            owed_continuation: false,
            command_wait_until_ms: 0,
            relaunched_beside_a_command: None,
            completed_unhandled: false,
            pending_continuation: false,
            no_progress_streak: 0,
            no_progress_backoff_until_ms: 0,
            parked_refusal_until_ms: 0,
            counted_no_progress_turn_ms: None,
        }
    }

    #[must_use]
    pub fn state(&self) -> &GoalState {
        &self.state
    }

    /// Override the hard continuation ceiling (settings
    /// `goal.maxContinuations`). Zero keeps the built-in default: a
    /// non-positive setting must never cap a goal at zero continuations.
    pub fn set_max_continuations(&mut self, max: u64) {
        self.max_continuations = if max == 0 {
            DEFAULT_GOAL_MAX_CONTINUATIONS
        } else {
            max
        };
    }

    /// The served goal state: `time_used_seconds` reads the goal's
    /// creation-based age, computed fresh from `created_at` on every read
    /// (so an actively pursued goal's timer ticks live, an idle goal never
    /// compounds, and a paused goal shows its age). A state without
    /// `created_at` (a pre-contract row normalized before the backfill)
    /// keeps its last persisted `time_used_seconds`.
    #[must_use]
    pub fn state_with_creation_elapsed(&self) -> GoalState {
        let mut served = self.state.clone();
        if let Some(created_at) = served.created_at {
            served.time_used_seconds = creation_elapsed_seconds(Some(created_at), now_millis());
        }
        served
    }

    /// The borrowing form of [`GoalDriver::state_with_creation_elapsed`] for
    /// the hot serve paths: refresh the served timer in place and hand back
    /// `&self.state`, cloning neither the objective nor any of the other
    /// unchanged fields. Callers that must own the value clone at their own
    /// boundary; the owned form above stays available for immutable callers.
    pub fn state_with_creation_elapsed_mut(&mut self) -> &GoalState {
        if let Some(created_at) = self.state.created_at {
            self.state.time_used_seconds = creation_elapsed_seconds(Some(created_at), now_millis());
        }
        &self.state
    }

    /// Whether the branch may be seeded with an initial goal: only bootstrap
    /// entries (model/thinking changes) and no prior persisted goal.
    #[must_use]
    pub fn is_branch_seedable(session: &SessionManager) -> bool {
        !session.has_non_bootstrap_entries()
    }

    pub(super) fn set_state(
        &mut self,
        session: &mut SessionManager,
        next: GoalState,
    ) -> anyhow::Result<()> {
        self.set_state_mut(session, |state| *state = next)
    }

    /// The in-place form of [`GoalDriver::set_state`] for the per-turn scalar
    /// bumps: apply `mutate` to the live state, then run the same
    /// normalization, creation-age and single-serialization durability
    /// boundary as `set_state`. Nothing is cloned just to override one
    /// scalar — the objective string and all other unchanged fields stay put
    /// and are serialized once, straight from `&self.state`.
    pub(super) fn set_state_mut(
        &mut self,
        session: &mut SessionManager,
        mutate: impl FnOnce(&mut GoalState),
    ) -> anyhow::Result<()> {
        mutate(&mut self.state);
        let now = now_millis();
        self.state.updated_at = Some(now);
        self.state.active = self.state.status == GoalStatus::Active;
        if self.state.created_at.is_none()
            && (self.state.goal_id.is_some() || self.state.objective.is_some())
        {
            self.state.created_at = self.state.updated_at;
        }
        // The creation-based timer: every durable row carries the goal's
        // age at the write — `time_used_seconds` recomputes from
        // `created_at` (never accumulates), so a rehydrated session serves
        // the same contract the live read does.
        let normalized = match self.state.created_at {
            Some(created_at) => GoalState {
                time_used_seconds: creation_elapsed_seconds(Some(created_at), now),
                ..self.state.clone()
            },
            None => self.state.clone(),
        };
        let normalized = normalize_goal_state(normalized);
        let value = serde_json::to_value(&normalized)?;
        session.append_custom_entry(GOAL_STATE_CUSTOM_TYPE, Some(value))?;
        session.flush_now()?;
        // A goal leaving the active state drops its pending mint with the
        // queued contexts (TS `_clearQueuedGoalContexts` at the pause/
        // complete/clear state changes): a continuation owed to a dead
        // goal never wedges the next one's mint. Nor does one still owed
        // behind a command.
        if normalized.status != GoalStatus::Active {
            self.continuation_consumed();
            self.owed_continuation = false;
            self.command_wait_until_ms = 0;
            self.relaunched_beside_a_command = None;
        }
        self.state = normalized;
        Ok(())
    }

    /// The current consecutive-no-output-turn streak (the durable cap
    /// counter); the in-module tests read it directly.
    #[cfg(test)]
    #[must_use]
    pub fn no_progress_streak(&self) -> u32 {
        self.no_progress_streak
    }

    /// The armed no-progress backoff window's deadline, when the goal is
    /// Active and the window is still open: an idle in-process host wakes
    /// at this instant (`session_engine::wakes`, the 402 diagnosis's (b)
    /// — without it, the refusal would stall the goal until an unrelated
    /// boundary event, and the advertised 10s/20s/40s retry would never
    /// run).
    #[must_use]
    pub fn backoff_wake_at(&self) -> Option<u64> {
        let until = self.no_progress_backoff_until_ms;
        (self.state.status == GoalStatus::Active && until > now_millis()).then_some(until)
    }

    /// Whether the goal drives session wake-ups.
    #[must_use]
    pub fn owns_continuation_wakeup(&self) -> bool {
        self.state.status == GoalStatus::Active && self.state.objective.is_some()
    }

    /// The active objective, when set and active.
    #[must_use]
    pub fn active_objective(&self) -> Option<String> {
        (self.state.status == GoalStatus::Active)
            .then(|| self.state.objective.clone())
            .flatten()
    }
}
