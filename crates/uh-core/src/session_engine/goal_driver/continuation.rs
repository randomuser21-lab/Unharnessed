//! Continuation minting: the consult that decides whether the goal owes the
//! next turn, its progress / no-progress gates and the mint rollback.

use uh_types::session::CustomMessage;

use crate::autonomous::now_millis;
use crate::goals::{create_goal_context_message, GoalContextKind, GoalState, GoalStatus};
use crate::session::manager::SessionManager;

use super::progress::{TurnFacts, COMMAND_WAIT_MS, CONTINUATION_NO_PROGRESS_CAP};
use super::GoalDriver;

impl GoalDriver {
    /// The continuation of a turn that just settled: what
    /// [`GoalDriver::next_continuation_message`] mints, once the turn is
    /// judged. `running_commands` holds when each `bash()` still running
    /// started (Unix ms). An idle turn counts toward `blocked`; a turn
    /// waiting on a command mints nothing and leaves the continuation owed.
    ///
    /// # Errors
    ///
    /// Returns an error when the goal state or its context message cannot be
    /// persisted or built.
    pub fn continuation_after_turn(
        &mut self,
        session: &mut SessionManager,
        last_turn: Option<&uh_agent::types::AssistantMessage>,
        running_commands: &[u64],
    ) -> anyhow::Result<Option<CustomMessage>> {
        if self.state.status != GoalStatus::Active {
            return Ok(None);
        }
        let facts = TurnFacts::read(session, running_commands);
        let message = self.mint_continuation(session, last_turn, Some(facts))?;
        // This boundary delivers: nothing stays owed behind it.
        if message.is_some() {
            self.owed_continuation = false;
            self.command_wait_until_ms = 0;
        }
        Ok(message)
    }

    /// Build the next continuation context, consuming one continuation
    /// slot. The state change persists (TS `_getGoalContinuationMessages`
    /// and `_maybeResumeGoalContinuationAfterRlmWork` both run the mint
    /// through `_setGoalState`, which appends the `thread_goal_state`
    /// entry before the continuation turn is admitted).
    ///
    /// # Errors
    ///
    /// Returns an error when the continuation-consumed goal state or its
    /// context message cannot be persisted or built.
    pub fn next_continuation_message(
        &mut self,
        session: &mut SessionManager,
        last_turn: Option<&uh_agent::types::AssistantMessage>,
    ) -> anyhow::Result<Option<CustomMessage>> {
        self.mint_continuation(session, last_turn, None)
    }

    pub(super) fn mint_continuation(
        &mut self,
        session: &mut SessionManager,
        last_turn: Option<&uh_agent::types::AssistantMessage>,
        facts: Option<TurnFacts>,
    ) -> anyhow::Result<Option<CustomMessage>> {
        if self.state.status != GoalStatus::Active || self.state.objective.is_none() {
            return Ok(None);
        }
        // SANCTIONED DIVERGENCE (the 402 diagnosis, operator ruling): the
        // mint checks progress. TS `_getGoalContinuationMessages` mints
        // whenever the goal is Active — whether the previous turn
        // produced 2,000 tokens of work or an empty 402 corpse is
        // invisible to it, so a dead provider drove the operator's
        // 64-continuation hot loop. The just-settled turn now gates the
        // mint: a provider failure finishes the goal (mirroring
        // `finish_for_terminal_message`), a no-output turn counts toward
        // the consecutive cap with backoff, and only a turn that produced
        // output continues the loop.
        if let Some(turn) = last_turn {
            if !self.progress_gate(session, turn, facts)? {
                return Ok(None);
            }
        }

        // The cap enforcement is UNCONDITIONAL: a restored goal already at
        // the cap (a restart or a failed terminal persist between the
        // streak row and the error row) finishes at the FIRST consult —
        // the examined-turn gate must not shield a cap that already
        // struck from the terminal transition.
        if self.state.status == GoalStatus::Active
            && self.no_progress_streak >= CONTINUATION_NO_PROGRESS_CAP
        {
            let reason =
                "Goal continuation cap reached: consecutive turns made no progress".to_string();
            self.set_state(
                session,
                GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    no_progress_streak: Some(self.no_progress_streak),
                    last_reason: Some(reason.clone()),
                    last_error: Some(reason),
                    ..self.state.clone()
                },
            )?;
            return Ok(None);
        }
        // Hard continuation cap. `continuations_used` is the durable mint
        // counter, so a restored goal already at the cap finishes at the
        // first consult (restarts cannot un-cap it). The no-progress and
        // idle caps only catch turns that do nothing; a model that keeps
        // calling tools is progress forever, so an unbounded-budget goal
        // needs this bounded ceiling too.
        if self.state.status == GoalStatus::Active
            && self.state.continuations_used >= self.max_continuations
        {
            let reason = format!(
                "Goal continuation cap reached: {} continuations used (limit {})",
                self.state.continuations_used, self.max_continuations
            );
            self.set_state(
                session,
                GoalState {
                    active: false,
                    status: GoalStatus::Error,
                    last_reason: Some(reason.clone()),
                    last_error: Some(reason),
                    ..self.state.clone()
                },
            )?;
            return Ok(None);
        }
        // The backoff gate (and the parked-refusal window): a consult
        // inside either window mints nothing; the next boundary after the
        // window re-mints (the goal stays Active — a delay, not a death).
        // The parked window never reaches `backoff_wake_at` — no probe
        // wake is ever scheduled for a parked session.
        let now = now_millis();
        if now < self.no_progress_backoff_until_ms || now < self.parked_refusal_until_ms {
            return Ok(None);
        }
        // The model is waiting on a command: no relaunch now. It goes when
        // the last command ends, or at the end of the window for one that
        // never does ([`GoalDriver::owed_continuation_due`]).
        if facts.is_some_and(|facts| self.continuation_waits(facts, last_turn)) {
            self.mark_continuation_owed();
            if self.owed_continuation && self.command_wait_until_ms == 0 {
                // Date the wait from the command's own start, not from
                // this settle boundary. A `bash("sleep 700")` that began
                // before the boundary has already spent part of its
                // ten-minute window: dating from the boundary would push
                // the owed wake past the command's end (or past a `-p`
                // limit) and silently drop it. The newest running command
                // is the one this turn waited behind. If that window has
                // already elapsed, the continuation is due now — a
                // deadline must never be advertised in the past.
                let started_at = facts
                    .and_then(|facts| facts.command_started_ms)
                    .unwrap_or(now);
                self.command_wait_until_ms = started_at.saturating_add(COMMAND_WAIT_MS).max(now);
            }
            return Ok(None);
        }
        // The pending-never-re-arms contract: a continuation minted but
        // not yet admitted by its surface blocks every further mint —
        // exactly one continuation per owed boundary, never duplicates
        // (the operator's dock saw one boundary deliver several "Goal
        // continuation" turns).
        if self.pending_continuation() {
            return Ok(None);
        }
        self.set_state(
            session,
            GoalState {
                continuations_used: self.state.continuations_used + 1,
                last_reason: None,
                last_error: None,
                ..self.state.clone()
            },
        )?;
        let message = create_goal_context_message(&self.state, GoalContextKind::Continuation).ok();
        // The mint is owed to the calling surface until it admits the
        // turn ([`GoalDriver::continuation_consumed`]); a rollback
        // un-mints it.
        if message.is_some() {
            self.mark_continuation_pending();
        }
        Ok(message)
    }

    /// Roll back one just-minted continuation (TS `_getContinuationMessages`
    /// restores the goal snapshot when new session input arrived during the
    /// mint; the threshold-cancel rollback decrements the same way): the
    /// next boundary re-mints instead of double-counting.
    ///
    /// # Errors
    ///
    /// Returns an error when the rolled-back goal state cannot be
    /// persisted.
    pub fn rollback_continuation_mint(
        &mut self,
        session: &mut SessionManager,
    ) -> anyhow::Result<()> {
        if self.state.continuations_used == 0 {
            // The rolled-back mint never reaches a turn: the pending guard
            // releases with the slot.
            self.continuation_consumed();
            return Ok(());
        }
        let rolled_back = self.set_state(
            session,
            GoalState {
                continuations_used: self.state.continuations_used - 1,
                ..self.state.clone()
            },
        );
        // The rolled-back mint never reaches a turn, so its pending
        // guard releases on both outcomes (`set_state` persists before
        // assigning, so a failed write leaves the slot charged at the
        // mint's increment — in memory and on disk, consistently). The
        // CALLER must drop the re-owe on that failure branch: the slot
        // stays spent, and a re-minted follow-up would double-charge
        // the eventual turn.
        self.continuation_consumed();
        rolled_back
    }
}
