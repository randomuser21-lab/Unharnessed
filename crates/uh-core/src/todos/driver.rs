//! The host-side owner of the plan: every transition persists before adoption.

use uh_types::session::FileEntry;

use super::plan::{read_plan_md, write_plan_md};

use crate::session::manager::SessionManager;

use super::types::{
    is_persisted_todo_state, normalize_todo_state, validate_todo_text, TodoItem, TodoState,
    TodoStatus, MAX_TODO_ITEMS, TODO_STATE_CUSTOM_TYPE,
};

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

    /// Append one pending step.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is invalid, the list is full, or the
    /// new state cannot be persisted.
    pub fn add(&mut self, session: &mut SessionManager, text: &str) -> anyhow::Result<TodoItem> {
        self.add_with_status(session, text, TodoStatus::Pending)
    }

    /// Append one step with an explicit initial status. This is what
    /// `todo.add(text, status=...)` calls, so a caller can create a step
    /// already marked `in_progress` or `done` without a follow-up
    /// `todo.update`.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is invalid, the list is full, or the
    /// new state cannot be persisted.
    pub fn add_with_status(
        &mut self,
        session: &mut SessionManager,
        text: &str,
        status: TodoStatus,
    ) -> anyhow::Result<TodoItem> {
        let text = validate_todo_text(text)?;
        if self.state.items.len() >= MAX_TODO_ITEMS {
            anyhow::bail!("todo list is full (at most {MAX_TODO_ITEMS} items)");
        }
        let item = TodoItem {
            id: self.state.next_id,
            text,
            status,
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
            tracing::error!(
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
