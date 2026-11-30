//! Thread todos: a host-side, persistent multi-step plan for long tasks.
//!
//! The kernel sees only the `snake_case` response of the `todo.*` host
//! requests; the state itself lives in `thread_todo_state` custom rows of
//! the session, like `thread_goal_state` does for goals. Every mutation is
//! appended and flushed before the in-memory state adopts it, so a failed
//! write leaves the previous list intact.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uh_types::goal::GoalStatus;
use uh_types::session::FileEntry;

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

    /// Rehydrate the list from the session's active branch.
    #[must_use]
    pub fn load_persisted(session: &SessionManager) -> Self {
        let state = session
            .active_todo_state()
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
        };
        let mut next = self.state.clone();
        next.next_id = self.state.next_id.saturating_add(1);
        next.items.push(item.clone());
        self.set_state(session, next)?;
        Ok(item)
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
