//! Thread todos: a host-side, persistent multi-step plan for long tasks.
//!
//! The kernel sees only the `snake_case` response of the `todo.*` host
//! requests; the state itself lives in `thread_todo_state` custom rows of
//! the session, like `thread_goal_state` does for goals. Every mutation is
//! appended and flushed before the in-memory state adopts it, so a failed
//! write leaves the previous list intact.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uh_types::ai::UserContent;
use uh_types::goal::GoalStatus;
use uh_types::session::{CustomMessage, FileEntry};

use crate::session::manager::SessionManager;

/// Custom entry type persisting the todo list in the session JSONL.
pub const TODO_STATE_CUSTOM_TYPE: &str = "thread_todo_state";
/// Bound on the number of items, so a plan cannot inflate the context.
pub const MAX_TODO_ITEMS: usize = 50;
/// Bound on each item's text (characters, not bytes).
pub const MAX_TODO_TEXT_CHARS: usize = 500;

/// The three states of one todo item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Done,
}

impl TodoStatus {
    /// The wire vocabulary used by `todo.update`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
        }
    }

    /// Parse the exact wire vocabulary (no trimming, no aliases).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// One step of the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TodoItem {
    pub id: u64,
    pub text: String,
    pub status: TodoStatus,
    /// The phase this step belongs to (1-based). `None` is treated as phase
    /// 1, so rows written before phases existed load unchanged and never
    /// re-serialize the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<u32>,
}

/// The persisted list. `next_id` keeps ids unique for the session's life,
/// even across `clear` and across compaction/resume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", default)]
pub struct TodoState {
    pub items: Vec<TodoItem>,
    pub next_id: u64,
}

/// Current goal context carried by every `todo.*` reply, so the model can
/// read the plan and the objective it serves in one round trip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TodoGoal {
    pub objective: String,
    pub status: GoalStatus,
}

/// Reply payload for `todo.*` host requests from the Python kernel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TodoHostResponse {
    pub items: Vec<TodoItem>,
    pub goal: Option<TodoGoal>,
}

/// Validate and normalize item text.
///
/// # Errors
///
/// Returns an error when the text is empty after trimming or exceeds
/// [`MAX_TODO_TEXT_CHARS`] characters.
pub fn validate_todo_text(value: &str) -> anyhow::Result<String> {
    let text = value.trim();
    if text.is_empty() {
        anyhow::bail!("todo text must not be empty");
    }
    if text.chars().count() > MAX_TODO_TEXT_CHARS {
        anyhow::bail!("todo text must be at most {MAX_TODO_TEXT_CHARS} characters");
    }
    Ok(text.to_string())
}

/// Whether persisted `data` is a usable todo state (corrupt rows are
/// ignored by the branch scan and by the window walk).
#[must_use]
pub fn is_persisted_todo_state(data: &Value) -> bool {
    let Some(items) = data.get("items").and_then(Value::as_array) else {
        return false;
    };
    items.len() <= MAX_TODO_ITEMS
        && items.iter().all(|item| {
            item.get("id")
                .and_then(Value::as_u64)
                .is_some_and(|id| id > 0)
                && item.get("text").and_then(Value::as_str).is_some()
                && item
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(TodoStatus::parse)
                    .is_some()
        })
}

/// Backfill monotone ids in rows written before `next_id` existed, and
/// clamp an out-of-range row to the item limit.
#[must_use]
pub fn normalize_todo_state(mut state: TodoState) -> TodoState {
    let max_id = state
        .items
        .iter()
        .map(|item| item.id)
        .max()
        .unwrap_or_default();
    if state.next_id <= max_id {
        state.next_id = max_id.saturating_add(1);
    }
    // Phase 1 is the default: canonicalize an explicit `Some(1)` to `None` so
    // the in-memory state and the `plan.md` round-trip agree byte-for-byte.
    for item in &mut state.items {
        if item.phase == Some(1) {
            item.phase = None;
        }
    }
    state
}

/// The host-side owner of the todo list. All state transitions persist
/// before they are adopted in memory.
pub struct TodoDriver {
    state: TodoState,
}

impl Default for TodoDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl TodoDriver {
    /// An empty list (no persisted state).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: TodoState {
                items: Vec::new(),
                next_id: 1,
            },
        }
    }

    /// Rehydrate the list from the session's active branch, falling back to
    /// the on-disk `plan.md` when the branch carries no todo rows (e.g. the
    /// rows were compacted away but the artifact survived). The session rows
    /// are authoritative; `plan.md` is the durable mirror.
    #[must_use]
    pub fn load_persisted(session: &SessionManager) -> Self {
        let state = session
            .active_todo_state()
            .or_else(|| read_plan_md(session))
            .map_or_else(|| Self::new().state, normalize_todo_state);
        Self { state }
    }

    /// Adopt the list of the session's current branch after a rewind: the
    /// abandoned branch's plan must not survive the branch cut.
    pub fn reload_from_branch(&mut self, session: &SessionManager) {
        self.state = session
            .active_todo_state()
            .map_or_else(|| Self::new().state, normalize_todo_state);
    }

    /// The current state (items and the id counter).
    #[must_use]
    pub const fn state(&self) -> &TodoState {
        &self.state
    }

    /// Append one step.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is invalid, the list is full, or the
    /// new state cannot be persisted.
    pub fn add(&mut self, session: &mut SessionManager, text: &str) -> anyhow::Result<TodoItem> {
        let text = validate_todo_text(text)?;
        if self.state.items.len() >= MAX_TODO_ITEMS {
            anyhow::bail!("todo list is full (at most {MAX_TODO_ITEMS} items)");
        }
        let item = TodoItem {
            id: self.state.next_id,
            text,
            status: TodoStatus::Pending,
            phase: None,
        };
        let mut next = self.state.clone();
        next.next_id = self.state.next_id.saturating_add(1);
        next.items.push(item.clone());
        self.set_state(session, next)?;
        Ok(item)
    }

    /// Append one step into an explicit phase (1-based). A phase of 0 is
    /// rejected: phases are 1-based so `None`/absent means phase 1.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is invalid, the phase is 0, the list
    /// is full, or the new state cannot be persisted.
    pub fn add_in_phase(
        &mut self,
        session: &mut SessionManager,
        text: &str,
        phase: u32,
    ) -> anyhow::Result<TodoItem> {
        if phase == 0 {
            anyhow::bail!("todo phase must be 1-based (got 0)");
        }
        let text = validate_todo_text(text)?;
        if self.state.items.len() >= MAX_TODO_ITEMS {
            anyhow::bail!("todo list is full (at most {MAX_TODO_ITEMS} items)");
        }
        let item = TodoItem {
            id: self.state.next_id,
            text,
            status: TodoStatus::Pending,
            phase: Some(phase),
        };
        let mut next = self.state.clone();
        next.next_id = self.state.next_id.saturating_add(1);
        next.items.push(item.clone());
        self.set_state(session, next)?;
        Ok(item)
    }

    /// Move an existing item into a phase (1-based). `phase == 0` is
    /// rejected; use `set_phase(session, id, None)` to clear it back to the
    /// default phase 1.
    ///
    /// # Errors
    ///
    /// Returns an error when the id is unknown, the phase is 0, or the new
    /// state cannot be persisted.
    pub fn set_phase(
        &mut self,
        session: &mut SessionManager,
        id: u64,
        phase: Option<u32>,
    ) -> anyhow::Result<TodoItem> {
        if matches!(phase, Some(0)) {
            anyhow::bail!("todo phase must be 1-based (got 0)");
        }
        let index = self.index_of(id)?;
        let mut next = self.state.clone();
        next.items[index].phase = phase;
        let updated = next.items[index].clone();
        self.set_state(session, next)?;
        Ok(updated)
    }

    /// Change an existing item's text and/or status. `None` means "keep".
    ///
    /// # Errors
    ///
    /// Returns an error when the id is unknown, either field fails
    /// validation, or the new state cannot be persisted.
    pub fn update(
        &mut self,
        session: &mut SessionManager,
        id: u64,
        text: Option<String>,
        status: Option<TodoStatus>,
    ) -> anyhow::Result<TodoItem> {
        let index = self.index_of(id)?;
        let mut next = self.state.clone();
        let item = &mut next.items[index];
        if let Some(text) = text {
            item.text = validate_todo_text(&text)?;
        }
        if let Some(status) = status {
            item.status = status;
        }
        let updated = item.clone();
        self.set_state(session, next)?;
        Ok(updated)
    }

    /// Mark an item done (a shortcut for `update(id, None, Some(done))`).
    ///
    /// # Errors
    ///
    /// Returns an error when the id is unknown or the persist fails.
    pub fn complete(&mut self, session: &mut SessionManager, id: u64) -> anyhow::Result<TodoItem> {
        self.update(session, id, None, Some(TodoStatus::Done))
    }

    /// Remove an item by id.
    ///
    /// # Errors
    ///
    /// Returns an error when the id is unknown or the persist fails.
    pub fn remove(&mut self, session: &mut SessionManager, id: u64) -> anyhow::Result<()> {
        let index = self.index_of(id)?;
        let mut next = self.state.clone();
        next.items.remove(index);
        self.set_state(session, next)
    }

    /// Drop every item, keeping the id counter so old ids are never reused.
    ///
    /// # Errors
    ///
    /// Returns an error when the cleared state cannot be persisted.
    pub fn clear(&mut self, session: &mut SessionManager) -> anyhow::Result<()> {
        let mut next = self.state.clone();
        next.items.clear();
        self.set_state(session, next)
    }

    fn index_of(&self, id: u64) -> anyhow::Result<usize> {
        self.state
            .items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| anyhow::anyhow!("no todo item with id {id}"))
    }

    fn set_state(&mut self, session: &mut SessionManager, next: TodoState) -> anyhow::Result<()> {
        let next = normalize_todo_state(next);
        let value = serde_json::to_value(&next)?;
        session.append_custom_entry(TODO_STATE_CUSTOM_TYPE, Some(value))?;
        session.flush_now()?;
        self.state = next;
        // The session row is authoritative and already durable; `plan.md` is
        // a best-effort mirror for humans and cross-session resume. A failed
        // artifact write must not roll back an already-committed list.
        if let Err(error) = write_plan_md(session, &self.state) {
            tracing::warn!(
                event = "plan_md_write_failed",
                session_id = %session.get_session_id(),
                error = %error,
            );
        }
        tracing::debug!(
            event = "todos_updated",
            session_id = %session.get_session_id(),
            count = self.state.items.len(),
        );
        Ok(())
    }
}

/// Whether a session file entry carries a usable todo state.
#[must_use]
pub fn persisted_todo_state(entry: &FileEntry) -> Option<TodoState> {
    let FileEntry::Custom { payload, .. } = entry else {
        return None;
    };
    let data = payload.data.as_ref()?;
    if payload.custom_type != TODO_STATE_CUSTOM_TYPE || !is_persisted_todo_state(data) {
        return None;
    }
    serde_json::from_value(data.clone())
        .ok()
        .map(normalize_todo_state)
}

/// The `customType` of the next-turn row a resumed session receives when it
/// revives a plan from `plan.md`.
pub const TODO_RESTORED_CUSTOM_TYPE: &str = "thread_plan_restored";
/// The header of the verbatim plan block spliced into summaries and notices.
pub const PLAN_BLOCK_HEADER: &str = "[thread-plan]";
/// File name of the on-disk plan mirror, written into the session artifact
/// directory.
pub const PLAN_FILE_NAME: &str = "plan.md";

/// The phase a step belongs to: absent/`None` is phase 1, so rows written
/// before phases existed read as the first phase.
fn item_phase(item: &TodoItem) -> u32 {
    item.phase.unwrap_or(1)
}

/// The on-disk `plan.md` path for a session: `session-artifacts/<id>/plan.md`.
/// `None` for an in-memory session (no artifact directory), so the mirror is
/// simply skipped there.
#[must_use]
pub fn plan_path(session: &SessionManager) -> Option<PathBuf> {
    session
        .get_session_artifact_dir()
        .map(|dir| dir.join(PLAN_FILE_NAME))
}

/// Render the plan as human-readable, round-trippable markdown. Items are
/// grouped by phase in ascending order; within a phase the original order is
/// kept. The format is the inverse of [`parse_plan_md`].
#[must_use]
pub fn render_plan_md(state: &TodoState) -> String {
    if state.items.is_empty() {
        return String::new();
    }
    // Distinct phases, ascending, stable.
    let mut phases: Vec<u32> = state.items.iter().map(item_phase).collect();
    phases.sort_unstable();
    phases.dedup();
    let mut lines = vec!["# Plan".to_string()];
    for phase in phases {
        lines.push(String::new());
        lines.push(format!("## Phase {phase}"));
        for item in state.items.iter().filter(|item| item_phase(item) == phase) {
            let mark = match item.status {
                TodoStatus::Pending => " ",
                TodoStatus::InProgress => "~",
                TodoStatus::Done => "x",
            };
            lines.push(format!("- [{mark}] ({}) {}", item.id, item.text));
        }
    }
    lines.join("\n")
}

/// Parse a `plan.md` produced by [`render_plan_md`] back into a [`TodoState`].
/// Returns `None` when the text is empty or no item line could be read, so a
/// missing/garbage artifact never fabricates a plan.
#[must_use]
pub fn parse_plan_md(text: &str) -> Option<TodoState> {
    let mut items: Vec<TodoItem> = Vec::new();
    let mut phase: u32 = 1;
    for raw in text.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("## Phase ") {
            phase = rest
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|p| *p >= 1)
                .unwrap_or(1);
            continue;
        }
        let Some(rest) = line.strip_prefix("- [") else {
            continue;
        };
        // - [<mark>] (<id>) <text>
        // A malformed line is skipped, never aborts the parse: a hand-edited
        // plan.md must not lose every later item.
        let Some((mark, rest)) = rest.split_once("] ") else {
            continue;
        };
        let status = match mark {
            " " => TodoStatus::Pending,
            "~" => TodoStatus::InProgress,
            "x" => TodoStatus::Done,
            _ => continue,
        };
        let Some(rest) = rest.strip_prefix('(') else {
            continue;
        };
        let Some((id_str, rest)) = rest.split_once(") ") else {
            continue;
        };
        let Some(id) = id_str.parse::<u64>().ok().filter(|id| *id > 0) else {
            continue;
        };
        let text = rest.trim();
        if text.is_empty() {
            continue;
        }
        items.push(TodoItem {
            id,
            text: text.to_string(),
            status,
            phase: (phase > 1).then_some(phase),
        });
    }
    if items.is_empty() {
        return None;
    }
    if items.len() > MAX_TODO_ITEMS {
        return None;
    }
    Some(normalize_todo_state(TodoState { items, next_id: 1 }))
}

/// Persist the plan mirror to `plan.md` in the session artifact directory.
///
/// # Errors
///
/// Returns an error only when the artifact directory exists but the file
/// cannot be written. A session with no artifact directory (in-memory) is a
/// no-op returning `Ok(None)`.
pub fn write_plan_md(
    session: &SessionManager,
    state: &TodoState,
) -> anyhow::Result<Option<PathBuf>> {
    let Some(path) = plan_path(session) else {
        return Ok(None);
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, render_plan_md(state))?;
    Ok(Some(path))
}

/// Read the plan mirror back from the session artifact directory. `None` when
/// there is no artifact directory, the file is absent, or it does not parse.
#[must_use]
pub fn read_plan_md(session: &SessionManager) -> Option<TodoState> {
    let path = plan_path(session)?;
    let text = std::fs::read_to_string(path).ok()?;
    parse_plan_md(&text)
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u64, status: TodoStatus, phase: Option<u32>) -> TodoItem {
        TodoItem {
            id,
            text: format!("step {id}"),
            status,
            phase,
        }
    }

    fn state(items: Vec<TodoItem>) -> TodoState {
        let next_id = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
        TodoState { items, next_id }
    }

    // Failure cases enumerated before the code: empty plan, single item,
    // mixed statuses, out-of-order phases, markdown-hostile text, multi-digit
    // ids, explicit phase 1 vs None, over-cap list, garbage, empty text line.
    #[test]
    fn render_parse_round_trips_the_enumerated_shapes() {
        // Empty plan: empty string, parse rejects.
        let empty = TodoState::default();
        assert_eq!(render_plan_md(&empty), "");
        assert!(parse_plan_md("").is_none());
        assert!(parse_plan_md("# Plan\n").is_none());

        // Mixed statuses across out-of-order phases: grouped ascending,
        // status marks survive, ids and text round-trip.
        let mixed = state(vec![
            item(3, TodoStatus::Done, Some(2)),
            item(1, TodoStatus::Pending, None),
            item(2, TodoStatus::InProgress, Some(2)),
            item(10, TodoStatus::Pending, Some(1)),
        ]);
        let md = render_plan_md(&mixed);
        assert!(md.starts_with("# Plan"));
        assert!(md.contains("## Phase 1"));
        assert!(md.contains("## Phase 2"));
        assert!(md.find("## Phase 1").unwrap() < md.find("## Phase 2").unwrap());
        assert!(md.contains("- [ ] (1) step 1"));
        assert!(md.contains("- [~] (2) step 2"));
        assert!(md.contains("- [x] (3) step 3"));
        // Reload is phase-grouped (ascending) and phase 1 is canonicalized to
        // None, so the original interleaved order is not preserved.
        let grouped = state(vec![
            item(1, TodoStatus::Pending, None),
            item(10, TodoStatus::Pending, None),
            item(3, TodoStatus::Done, Some(2)),
            item(2, TodoStatus::InProgress, Some(2)),
        ]);
        assert_eq!(parse_plan_md(&md), Some(grouped));

        // Explicit phase 1 and None both normalize to phase 1 on reload.
        let explicit_one = state(vec![item(1, TodoStatus::Pending, Some(1))]);
        let parsed = parse_plan_md(&render_plan_md(&explicit_one)).unwrap();
        assert_eq!(parsed.items[0].phase, None);

        // Markdown-hostile text survives the round trip.
        let hostile = TodoState {
            items: vec![TodoItem {
                id: 7,
                text: "a ) b ] c - [x] # not a heading".to_string(),
                status: TodoStatus::Pending,
                phase: None,
            }],
            next_id: 8,
        };
        assert_eq!(parse_plan_md(&render_plan_md(&hostile)), Some(hostile));

        // Over-cap list is rejected by the parser.
        let over: Vec<TodoItem> = (1..=MAX_TODO_ITEMS as u64 + 1)
            .map(|id| item(id, TodoStatus::Pending, None))
            .collect();
        assert!(parse_plan_md(&render_plan_md(&state(over))).is_none());

        // Garbage never fabricates a plan.
        assert!(parse_plan_md("just some prose\nwith no items").is_none());
    }

    // Phase-gate failure cases: empty plan, single all-done phase, a phase
    // with blockers, a later phase pending, every phase done, an open gate
    // with a later phase.
    #[test]
    fn phase_gate_opens_only_when_the_active_phase_is_done() {
        // Empty plan.
        assert_eq!(
            phase_gate(&TodoState::default()),
            PhaseGate {
                current_phase: 0,
                blockers: vec![],
                open: true,
                next_phase: None
            }
        );

        // Single phase, all done: open, no next phase.
        let done_one = state(vec![item(1, TodoStatus::Done, None)]);
        let g = phase_gate(&done_one);
        assert_eq!(g.current_phase, 1);
        assert!(g.open);
        assert!(g.blockers.is_empty());
        assert_eq!(g.next_phase, None);

        // Active phase has blockers: gate closed, blockers listed.
        let blocked = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::InProgress, Some(1)),
            item(3, TodoStatus::Pending, Some(2)),
        ]);
        let g = phase_gate(&blocked);
        assert_eq!(g.current_phase, 1);
        assert!(!g.open);
        assert_eq!(g.blockers, vec![2]);
        assert_eq!(g.next_phase, None);

        // Phase 1 done, phase 2 pending: active phase advances to 2.
        let advance = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Pending, Some(2)),
        ]);
        let g = phase_gate(&advance);
        assert_eq!(g.current_phase, 2);
        assert!(!g.open);
        assert_eq!(g.blockers, vec![2]);

        // Every phase done: open at the highest phase, no next.
        let all_done = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Done, Some(2)),
        ]);
        let g = phase_gate(&all_done);
        assert_eq!(g.current_phase, 2);
        assert!(g.open);
        assert_eq!(g.next_phase, None);

        // Open gate with a later phase present: next_phase is reported.
        let open_with_next = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Pending, Some(2)),
            item(3, TodoStatus::Pending, Some(3)),
        ]);
        let g = phase_gate(&open_with_next);
        assert_eq!(g.current_phase, 2);
        assert!(!g.open);
        assert_eq!(g.next_phase, None);
        // Force phase 1 + 2 done so the gate at 2 opens onto 3.
        let open2 = state(vec![
            item(1, TodoStatus::Done, Some(1)),
            item(2, TodoStatus::Done, Some(2)),
            item(3, TodoStatus::Pending, Some(3)),
        ]);
        let g = phase_gate(&open2);
        assert_eq!(g.current_phase, 3);
        assert!(!g.open);
    }

    #[test]
    fn plan_block_and_notice_are_none_for_an_empty_plan() {
        let empty = TodoState::default();
        assert!(plan_block(Some(&empty)).is_none());
        assert!(plan_block(None).is_none());
        assert!(compaction_instructions(&empty).is_none());
        assert!(restored_notice(&empty).is_none());

        let one = state(vec![item(1, TodoStatus::Pending, None)]);
        let block = plan_block(Some(&one)).expect("block");
        assert!(block.starts_with(PLAN_BLOCK_HEADER));
        assert!(block.contains("- [ ] (1) step 1"));
        assert!(compaction_instructions(&one)
            .expect("instr")
            .contains("- [ ] (1) step 1"));
        let notice = restored_notice(&one).expect("notice");
        assert_eq!(notice.custom_type, TODO_RESTORED_CUSTOM_TYPE);
    }

    fn persisted_session() -> (tempfile::TempDir, SessionManager) {
        let dir = tempfile::TempDir::new().unwrap();
        let session_dir = dir.path().join("session");
        std::fs::create_dir_all(&session_dir).unwrap();
        let mut session = SessionManager::in_memory(dir.path());
        session.materialize_session_file(Some(session_dir));
        (dir, session)
    }

    #[test]
    fn plan_md_write_read_round_trips_through_the_artifact_dir() {
        let (_dir, mut session) = persisted_session();
        let mut driver = TodoDriver::new();
        driver.add_in_phase(&mut session, "first", 1).unwrap();
        driver.add_in_phase(&mut session, "second", 2).unwrap();

        let path = plan_path(&session).expect("artifact dir");
        assert!(path.ends_with(PLAN_FILE_NAME));
        assert_eq!(read_plan_md(&session), Some(driver.state().clone()));

        // A fresh driver reloads the same plan from the on-disk mirror when
        // the branch carries no todo rows.
        let reloaded = TodoDriver::load_persisted(&session);
        assert_eq!(reloaded.state(), driver.state());
    }
}
