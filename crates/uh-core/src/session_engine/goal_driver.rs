//! The goal driver: goal-state lifecycle, usage accounting, budget limits,
//! and continuation context. Port of the goal machinery in agent-session.ts
//! (the `_goalState` half), with persistence via `thread_goal_state` custom
//! entries and the branch-seed/reload rules.

use crate::goals::GoalState;

/// The goal timer's contract (operator ruling 2026-09-28):
/// `time_used_seconds` is the goal's AGE — the plain wall clock since
/// the goal's creation, computed fresh from `created_at` on every read.
/// Nothing folds and nothing accumulates: the pre-ruling
/// `accounting_started_at` anchor compounded each accounting write's
/// elapsed-since-anchor onto the persisted `time_used_seconds` (the
/// operator's 2h-old goal read 73h; the orchestrator's 1.4h goal read
/// 242.8h across 388 persisted rows), so the anchor machinery is deleted
/// entirely — `created_at` is set once at [`GoalDriver::start`] and never
/// re-based, making the stale-anchor class structurally impossible.
///
/// TS divergence (agent-session.ts `_goalWithAccountedWallClock`): TS
/// re-baselines an `_goalAccountingStartedAt` anchor at each accounting
/// fold and charges only active-status wall clock. The creation-based
/// ruling is simpler and deliberately different: a paused or idle goal
/// still displays its age, and the timer never depends on any anchor.
#[must_use]
pub fn creation_elapsed_seconds(created_at: Option<u64>, now: u64) -> u64 {
    created_at.map_or(0, |created| now.saturating_sub(created) / 1000)
}

/// What happened after accounting one assistant turn's usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageOutcome {
    Accounted,
    /// The goal hit its token budget and moved to `budget_limited`.
    BudgetReached,
    /// The goal was not active; usage was ignored.
    Ignored,
}

/// Built-in hard ceiling on continuations minted for one goal. A goal with no
/// token budget otherwise loops forever whenever the model keeps producing
/// output (any tool call counts as progress for the no-progress caps). Large
/// enough for a legitimately long goal; override with settings
/// `goal.maxContinuations`.
pub const DEFAULT_GOAL_MAX_CONTINUATIONS: u64 = 200;

pub struct GoalDriver {
    state: GoalState,
    /// Hard ceiling on `continuations_used` (see the constant above).
    max_continuations: u64,
    /// Ids of assistant messages already counted (double-counting guard).
    accounted_messages: std::collections::HashSet<String>,
    /// A continuation owed behind a running `bash()` (TS
    /// `_goalContinuationAwaitsRlmWork`, there behind RLM descendants).
    /// In-memory only (never persisted, never rehydrated): a restart kills
    /// the kernel and its commands.
    owed_continuation: bool,
    /// When the owed continuation goes even though a command still runs
    /// (epoch ms; 0 outside a wait). Dated from the running command's own
    /// start, never from the settle boundary that noticed it, so a wake
    /// owed ten minutes after the command began is not pushed past a
    /// long command's end. Mirrored by
    /// [`GoalDriver::owed_continuation_wake_at`].
    command_wait_until_ms: u64,
    /// The last turn that worked beside an older command and was relaunched
    /// at once (its timestamp): the next one in a row waits
    /// ([`GoalDriver::continuation_waits`]). In-memory, like the wait.
    relaunched_beside_a_command: Option<i64>,
    /// The goal completed and its host has not yet stopped the commands it
    /// left running ([`GoalDriver::take_completed`]). In-memory.
    completed_unhandled: bool,
    /// A minted continuation its surface has not admitted yet. While set,
    /// no mint site mints or re-arms another (the
    /// pending-never-re-arms contract: exactly one continuation per owed
    /// boundary — a queued-but-unconsumed continuation never duplicates).
    /// The surface releases it at admission
    /// ([`GoalDriver::continuation_consumed`]); a rollback or a goal
    /// going inactive drops it with the mint. In-memory only (never
    /// persisted, never rehydrated).
    pending_continuation: bool,
    /// The consecutive-no-progress continuation bookkeeping (the hot-loop
    /// killer, the 402 diagnosis's (b)): a mint consult that finds the
    /// just-settled turn produced no output counts once (keyed by the
    /// turn's timestamp), arms the doubling backoff window, and at the
    /// cap finishes the goal. A progress turn resets the streak. In-memory
    /// only: the restart paths are guarded by the stale-row handling at
    /// rehydration and the mint's own progress check re-derives from the
    /// just-settled turn.
    no_progress_streak: u32,
    no_progress_backoff_until_ms: u64,
    /// The quota-park corpse's refusal window (in-memory; separate from
    /// the backoff window so the wake machinery never schedules a probe
    /// into a parked session — the park's own wake owns the retry): a
    /// re-consult of the parked corpse, or of the older row the
    /// pair-drop exposes, refuses inside it.
    parked_refusal_until_ms: u64,
    /// The last turn the streak counted (the re-consult dedup): adopted
    /// from the durable `no_progress_turn_ms` so a restart never
    /// re-counts the same corpse.
    counted_no_progress_turn_ms: Option<i64>,
}

use crate::autonomous::now_millis;

mod progress;

pub use progress::{
    terminal_provider_failure, turn_produced_no_output, GOAL_BACKOFF_WAKE_MARKER_TEXT,
};

// The driver's regions: persistence, the state views and write primitives,
// the commands, usage accounting, continuation minting and the owed-continuation
// machine. Each is one `impl GoalDriver` block over the fields declared above;
// the inherent method surface is unchanged.
mod commands;
mod continuation;
mod owed;
mod persistence;
mod state;
mod usage;

impl Default for GoalDriver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
