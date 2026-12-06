//! Usage accounting: fold one assistant turn's tokens into the goal budget,
//! and the terminal-message finish that reads the same turn.

use crate::goals::{goal_token_delta_for_usage, GoalState, GoalStatus};
use crate::session::manager::SessionManager;

use super::{GoalDriver, UsageOutcome};

impl GoalDriver {
    /// Account one assistant turn's usage. Double-counts are suppressed by
    /// message id. Returns whether the budget was reached.
    ///
    /// # Errors
    ///
    /// Returns an error when the accounted goal state cannot be persisted.
    pub fn record_assistant_usage(
        &mut self,
        session: &mut SessionManager,
        message_id: &str,
        usage: &uh_types::ai::Usage,
    ) -> anyhow::Result<UsageOutcome> {
        if self.state.status != GoalStatus::Active {
            return Ok(UsageOutcome::Ignored);
        }
        // The double-counting guard stays open until the state is durable:
        // a failed persist must let the retry account this message again.
        if self.accounted_messages.contains(message_id) {
            return Ok(UsageOutcome::Ignored);
        }
        let token_delta = goal_token_delta_for_usage(usage.input as i64, usage.output as i64);
        let previous_tokens = self.state.tokens_used;
        let tokens_used = previous_tokens + token_delta;
        let budget_reached = self
            .state
            .token_budget
            .is_some_and(|budget| tokens_used >= budget);
        let outcome = if budget_reached {
            // Cold, once-per-goal path: keep the by-value write so the token
            // bump and the terminal status land in ONE durable row.
            let token_budget = self.state.token_budget;
            let budget_reason = token_budget
                .map(|budget| format!("Reached {budget} token goal budget"))
                .unwrap_or_default();
            let next_goal = GoalState {
                tokens_used,
                ..self.state.clone()
            };
            self.set_state(
                session,
                GoalState {
                    active: false,
                    status: GoalStatus::BudgetLimited,
                    last_reason: Some(budget_reason),
                    last_error: None,
                    ..next_goal
                },
            )?;
            UsageOutcome::BudgetReached
        } else {
            // Hot, every-turn path: bump the one scalar in place and
            // serialize once — no clone of the objective or other fields.
            if let Err(error) = self.set_state_mut(session, |state| state.tokens_used = tokens_used)
            {
                // The guard stays open and the in-memory counter rolls back:
                // the retry must account this message exactly once.
                self.state.tokens_used = previous_tokens;
                return Err(error);
            }
            UsageOutcome::Accounted
        };
        // Account the message only after the durable write lands.
        self.accounted_messages.insert(message_id.to_string());
        Ok(outcome)
    }

    /// Terminal-assistant handling: `aborted` keeps the goal, `error` fails it.
    ///
    /// # Errors
    ///
    /// Returns an error when the terminal goal state cannot be persisted.
    pub fn finish_for_terminal_message(
        &mut self,
        session: &mut SessionManager,
        stop_reason: uh_types::ai::StopReason,
        error_message: Option<&str>,
    ) -> anyhow::Result<()> {
        use uh_types::ai::StopReason;
        if self.state.status != GoalStatus::Active {
            return Ok(());
        }
        if let StopReason::Error = stop_reason {
            let reason = error_message
                .filter(|message| !message.is_empty())
                .unwrap_or("Assistant response failed");
            self.set_state(
                session,
                GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    last_reason: Some(reason.to_string()),
                    last_error: Some(reason.to_string()),
                    ..self.state.clone()
                },
            )?;
        }
        Ok(())
    }
}
