//! The goal commands: `/goal` start, clear, pause, resume, complete and block.
//! Each validates its input, writes one durable row and leaves the machine in
//! the status the command names.

use uh_types::session::CustomMessage;

use crate::autonomous::now_millis;
use crate::goals::{
    create_goal_context_message, empty_goal_state, validate_goal_budget, validate_goal_objective,
    GoalContextKind, GoalState, GoalStatus,
};
use crate::session::manager::SessionManager;

use super::progress;
use super::GoalDriver;

impl GoalDriver {
    /// Start a new goal (validates objective and budget).
    ///
    /// # Errors
    ///
    /// Returns an error when the objective or budget fails validation, or
    /// when the new goal state cannot be persisted.
    pub fn start(
        &mut self,
        session: &mut SessionManager,
        objective_text: &str,
        token_budget: Option<u64>,
    ) -> anyhow::Result<GoalState> {
        let objective = validate_goal_objective(objective_text)?;
        let budget = validate_goal_budget(token_budget)?;
        let now = now_millis();
        let goal = GoalState {
            active: true,
            status: GoalStatus::Active,
            goal_id: Some(uuid::Uuid::new_v4().to_string()),
            objective: Some(objective),
            token_budget: budget,
            tokens_used: 0,
            time_used_seconds: 0,
            continuations_used: 0,
            created_at: Some(now),
            // A fresh goal never inherits the previous goal's no-progress
            // streak: its own three-strike budget starts at 0.
            no_progress_streak: Some(0),
            no_progress_turn_ms: None,
            idle_streak: Some(0),
            updated_at: Some(now),
            last_reason: None,
            last_error: None,
        };
        let previous_accounted = std::mem::take(&mut self.accounted_messages);
        let previous_owed = self.owed_continuation;
        let previous_command_wait = self.command_wait_until_ms;
        let previous_relaunched_beside = self.relaunched_beside_a_command;
        let previous_pending = self.pending_continuation();
        // TS `_startGoal`: a fresh goal starts with no owed continuation
        // (and no pending one — `_clearQueuedGoalContexts` drops the queued
        // contexts with the state change) — and with a fresh no-progress
        // streak: a replacement goal never inherits the terminal goal's
        // strikes.
        self.owed_continuation = false;
        self.command_wait_until_ms = 0;
        self.relaunched_beside_a_command = None;
        // The new goal's commands are not the finished one's leftovers.
        self.completed_unhandled = false;
        let previous_streak = self.no_progress_streak;
        let previous_backoff = self.no_progress_backoff_until_ms;
        let previous_parked = self.parked_refusal_until_ms;
        let previous_counted = self.counted_no_progress_turn_ms;
        self.no_progress_streak = 0;
        self.no_progress_backoff_until_ms = 0;
        self.parked_refusal_until_ms = 0;
        self.counted_no_progress_turn_ms = None;
        self.continuation_consumed();
        if let Err(error) = self.set_state(session, goal) {
            // A failed start leaves the previous goal's bookkeeping intact
            // (the no-progress cap included).
            self.accounted_messages = previous_accounted;
            self.owed_continuation = previous_owed;
            self.command_wait_until_ms = previous_command_wait;
            self.relaunched_beside_a_command = previous_relaunched_beside;
            self.no_progress_streak = previous_streak;
            self.no_progress_backoff_until_ms = previous_backoff;
            self.parked_refusal_until_ms = previous_parked;
            self.counted_no_progress_turn_ms = previous_counted;
            if previous_pending {
                self.mark_continuation_pending();
            }
            return Err(error);
        }
        Ok(self.state_with_creation_elapsed())
    }

    /// Clear the goal entirely (empty state).
    ///
    /// # Errors
    ///
    /// Returns an error when the cleared goal state cannot be persisted.
    pub fn clear(&mut self, session: &mut SessionManager) -> anyhow::Result<()> {
        self.set_state(session, empty_goal_state())?;
        // TS `_clearGoal` routes through `_clearQueuedGoalContexts`, which
        // drops any owed or pending continuation with the queued contexts.
        self.owed_continuation = false;
        self.continuation_consumed();
        Ok(())
    }

    /// Pause the goal (no-op when not active).
    ///
    /// # Errors
    ///
    /// Returns an error when the paused goal state cannot be persisted.
    pub fn pause(&mut self, session: &mut SessionManager, reason: &str) -> anyhow::Result<()> {
        if self.state.status != GoalStatus::Active {
            return Ok(());
        }
        self.set_state(
            session,
            GoalState {
                active: false,
                status: GoalStatus::Paused,
                last_reason: Some(reason.to_string()),
                last_error: None,
                ..self.state.clone()
            },
        )?;
        // TS `_pauseGoal` routes through `_clearQueuedGoalContexts`, which
        // drops any owed or pending continuation with the queued contexts —
        // after the durable write, so a failed persist keeps the previous
        // goal's deferral exactly as it was.
        self.owed_continuation = false;
        self.continuation_consumed();
        Ok(())
    }

    /// Resume a paused/blocked/budget-limited goal, its idle turns forgotten.
    /// Returns the continuation context message when the goal becomes active
    /// again.
    ///
    /// # Errors
    ///
    /// Returns an error when the resumed goal state or its continuation
    /// message cannot be persisted.
    pub fn resume(
        &mut self,
        session: &mut SessionManager,
    ) -> anyhow::Result<Option<CustomMessage>> {
        if self.state.objective.is_none() {
            return Ok(None);
        }
        if !matches!(
            self.state.status,
            GoalStatus::Paused | GoalStatus::Blocked | GoalStatus::BudgetLimited
        ) {
            return Ok(None);
        }
        let exhausted = self
            .state
            .token_budget
            .is_some_and(|budget| self.state.tokens_used >= budget);
        let next_status = if exhausted {
            GoalStatus::BudgetLimited
        } else {
            GoalStatus::Active
        };
        self.set_state(
            session,
            GoalState {
                active: next_status == GoalStatus::Active,
                status: next_status,
                // TS `_resumeGoal`: the reason is only set for an exhausted
                // budget (which stays budget_limited); a live resume clears it.
                last_reason: exhausted.then(|| "Goal token budget already reached".to_string()),
                last_error: None,
                idle_streak: Some(0),
                ..self.state.clone()
            },
        )?;
        if next_status == GoalStatus::Active {
            return Ok(
                create_goal_context_message(&self.state, GoalContextKind::Continuation).ok(),
            );
        }
        Ok(None)
    }

    /// Complete the goal (host `goal.complete()`).
    ///
    /// # Errors
    ///
    /// Returns an error when the completed goal state cannot be persisted.
    pub fn complete(&mut self, session: &mut SessionManager) -> anyhow::Result<()> {
        if self.state.objective.is_none() || self.state.status == GoalStatus::Idle {
            return Ok(());
        }
        let completing = self.state.status != GoalStatus::Complete;
        self.set_state(
            session,
            GoalState {
                active: false,
                status: GoalStatus::Complete,
                last_reason: Some("Goal achieved".to_string()),
                last_error: None,
                ..self.state.clone()
            },
        )?;
        self.completed_unhandled |= completing;
        Ok(())
    }

    /// Whether the goal completed since the last call: the host then stops
    /// the commands it left running, so none of them wakes a session whose
    /// work is done.
    pub fn take_completed(&mut self) -> bool {
        std::mem::take(&mut self.completed_unhandled)
    }

    /// Block the active goal (host `goal.block()`): it stops relaunching and
    /// waits for the user (no-op when not active). The reason is capped like
    /// the one the idle counter writes.
    ///
    /// # Errors
    ///
    /// Returns an error when the blocked goal state cannot be persisted.
    pub fn block(&mut self, session: &mut SessionManager, reason: &str) -> anyhow::Result<()> {
        if self.state.status != GoalStatus::Active {
            return Ok(());
        }
        self.set_state(
            session,
            GoalState {
                active: false,
                status: GoalStatus::Blocked,
                last_reason: Some(progress::capped_reason(reason)),
                last_error: None,
                ..self.state.clone()
            },
        )
    }
}
