//! The phase gate and the model-facing plan blocks.

use uh_types::ai::UserContent;
use uh_types::session::CustomMessage;

use super::plan::{render_plan_md, PLAN_BLOCK_HEADER, TODO_RESTORED_CUSTOM_TYPE};
use super::types::{item_phase, TodoState, TodoStatus};

/// A phase gate: the checkpoint that governs advancing from one phase of the
/// plan to the next. A plan advances only through an open gate, i.e. only
/// once every step of the current phase is `done`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseGate {
    /// The active phase: the lowest phase with a not-done step, or the
    /// highest phase present when every step is done. `0` for an empty plan.
    pub current_phase: u32,
    /// Ids of the current phase's steps that are not yet `done` (the
    /// gate's blockers). Empty when the gate is open.
    pub blockers: Vec<u64>,
    /// Whether every step of the current phase is `done`, so the plan may
    /// advance (or is complete). Always `true` for an empty plan.
    pub open: bool,
    /// The next phase number when the gate is open and a later phase exists.
    pub next_phase: Option<u32>,
}

/// Compute the phase gate for a plan. Pure and deterministic.
#[must_use]
pub fn phase_gate(state: &TodoState) -> PhaseGate {
    if state.items.is_empty() {
        return PhaseGate {
            current_phase: 0,
            blockers: Vec::new(),
            open: true,
            next_phase: None,
        };
    }
    let mut phases: Vec<u32> = state.items.iter().map(item_phase).collect();
    phases.sort_unstable();
    phases.dedup();
    // `items` is non-empty here, so `phases` is too; the fallback is
    // unreachable but keeps the function panic-free.
    let highest = phases.last().copied().unwrap_or(1);
    // The active phase is the lowest one still holding a not-done step.
    let current = phases
        .iter()
        .copied()
        .find(|phase| {
            state
                .items
                .iter()
                .any(|item| item_phase(item) == *phase && item.status != TodoStatus::Done)
        })
        .unwrap_or(highest);
    let blockers: Vec<u64> = state
        .items
        .iter()
        .filter(|item| item_phase(item) == current && item.status != TodoStatus::Done)
        .map(|item| item.id)
        .collect();
    let open = blockers.is_empty();
    let next_phase = open
        .then(|| phases.iter().copied().find(|phase| *phase > current))
        .flatten();
    PhaseGate {
        current_phase: current,
        blockers,
        open,
        next_phase,
    }
}

/// The verbatim plan block spliced into a compaction summary and shown after
/// a resume. `None` for an empty plan, so sessions that never wrote a step
/// keep byte-identical compaction behaviour.
#[must_use]
pub fn plan_block(state: Option<&TodoState>) -> Option<String> {
    let state = state?;
    if state.items.is_empty() {
        return None;
    }
    let body = render_plan_md(state);
    let block = format!(
        "{PLAN_BLOCK_HEADER}\nThe following plan is preserved verbatim. It was written by the agent from tool evidence; keep it authoritative and do not paraphrase it.\n\n{body}"
    );
    tracing::debug!(
        event = "plan_summarized",
        count = state.items.len(),
        chars = block.chars().count(),
    );
    Some(block)
}

/// Guidance passed to the summarizer so its own text agrees with the plan.
#[must_use]
pub fn compaction_instructions(state: &TodoState) -> Option<String> {
    plan_block(Some(state)).map(|block| {
        format!(
            "A thread plan exists for this session. Preserve every step below verbatim, with its id, phase and status. Do not rewrite, merge, omit or contradict any of them. If a step is now done, keep the step and its id and update only its status.\n\n{block}"
        )
    })
}

/// The next-turn row a resumed session receives when it revives a plan.
#[must_use]
pub fn restored_notice(state: &TodoState) -> Option<CustomMessage> {
    let block = plan_block(Some(state))?;
    let gate = phase_gate(state);
    let gate_line = if state.items.is_empty() {
        String::new()
    } else if gate.open {
        format!(
            "\n\nPhase {} is complete; the plan may advance to the next phase.",
            gate.current_phase
        )
    } else {
        format!(
            "\n\nPhase {} is in progress; {} step(s) still block the gate: {}.",
            gate.current_phase,
            gate.blockers.len(),
            gate.blockers
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let content = format!(
        "[thread-plan-restored]\n\nYour plan was restored from the previous session. Read `await todo.list()` for the authoritative list; the steps below are preserved verbatim.{gate_line}\n\n{block}"
    );
    Some(CustomMessage {
        custom_type: TODO_RESTORED_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(serde_json::json!({
            "items": state.items.len(),
            "current_phase": gate.current_phase,
            "gate_open": gate.open,
        })),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64),
        rest: serde_json::Map::default(),
    })
}
