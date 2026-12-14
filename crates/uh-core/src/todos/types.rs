//! The persisted plan model: items, state, and host replies.

use serde::{Deserialize, Serialize};
use serde_json::Value;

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

/// Reply payload for `todo.*` host requests from the Python kernel.
///
/// Every reply carries the full `items` list, so one round trip shows the
/// whole plan. `id` is the id of the item the request created or changed
/// (set by `todo.add`), so a caller can do `new_id = (await todo.add(...))["id"]`
/// instead of digging the last element out of `items`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TodoHostResponse {
    pub items: Vec<TodoItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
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
    // One line only: plan.md renders one item per line, so a newline (or any
    // other control character) in the text would parse back as forged items
    // or phases on the plan.md fallback path.
    if text.chars().any(char::is_control) {
        anyhow::bail!("todo text must be a single line without control characters");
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
/// clamp an out-of-range row to the item limit: duplicate ids (keep the
/// first), id 0 and items past [`MAX_TODO_ITEMS`] are dropped, so the
/// invariants the driver relies on (unique positive ids, bounded list)
/// hold for every loaded state, not only freshly built ones.
#[must_use]
pub fn normalize_todo_state(mut state: TodoState) -> TodoState {
    let mut seen = std::collections::HashSet::new();
    state
        .items
        .retain(|item| item.id > 0 && seen.insert(item.id));
    state.items.truncate(MAX_TODO_ITEMS);
    // An item carrying u64::MAX would saturate `next_id` at MAX and the next
    // add would reuse the id: remap it to the smallest unused positive id.
    if state.items.iter().any(|item| item.id == u64::MAX) {
        let used: std::collections::HashSet<u64> = state.items.iter().map(|item| item.id).collect();
        let mut spare = 1u64;
        while spare != u64::MAX && used.contains(&spare) {
            spare += 1;
        }
        for item in &mut state.items {
            if item.id == u64::MAX {
                item.id = spare;
            }
        }
    }
    let max_id = state
        .items
        .iter()
        .map(|item| item.id)
        .max()
        .unwrap_or_default();
    if state.next_id <= max_id {
        // max_id < u64::MAX here (remapped above), so this cannot saturate.
        state.next_id = max_id.saturating_add(1);
    }
    if state.next_id == 0 {
        state.next_id = 1;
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

/// The phase a step belongs to: absent/`None` is phase 1, so rows written
/// before phases existed read as the first phase.
pub(super) fn item_phase(item: &TodoItem) -> u32 {
    item.phase.unwrap_or(1)
}
