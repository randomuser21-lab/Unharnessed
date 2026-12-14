//! The `plan.md` mirror: path, render, parse, and read/write.

use std::path::PathBuf;

use crate::session::manager::SessionManager;

use super::types::{
    item_phase, normalize_todo_state, TodoItem, TodoState, TodoStatus, MAX_TODO_ITEMS,
};

/// The `customType` of the next-turn row a resumed session receives when it
/// revives a plan from `plan.md`.
pub const TODO_RESTORED_CUSTOM_TYPE: &str = "thread_plan_restored";
/// The header of the verbatim plan block spliced into summaries and notices.
pub const PLAN_BLOCK_HEADER: &str = "[thread-plan]";
/// File name of the on-disk plan mirror, written into the session artifact
/// directory.
pub const PLAN_FILE_NAME: &str = "plan.md";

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
            // One item per line: collapse any control character (incl. a
            // newline from a hand-built or legacy state) to a space, so the
            // rendered line can never forge extra items or phases when
            // plan.md is parsed back.
            let text: String = item
                .text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            lines.push(format!("- [{mark}] ({}) {}", item.id, text.trim()));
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
    crate::platform::atomic_write(
        &path,
        &render_plan_md(state),
        crate::platform::Durability::TsDefault,
    )?;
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
