//! `SessionManager` part 2: queries, branches, labels, status entries.
//! Port of the tail of core/session-manager.ts (getBranch/getTree/branch*).

use std::collections::HashSet;

use uh_types::session::{CustomMessageEntry, FileEntry, GitContext, GitStateEntry, LabelEntry};

use super::manager::SessionManager;
use super::CONTENT_ENTRY_TYPES;

impl SessionManager {
    /// True when the session holds user-meaningful content beyond the default
    /// creation prefix (`model_change`, `thinking_level_change`, `service_tier_change`).
    #[must_use]
    pub fn has_user_content(&self) -> bool {
        // Direct borrowed scan of the entry slice (`retained_entries()` is
        // `&self.file_entries`): `get_entries()` cloned every row just to
        // answer a presence question. Each of the three creation-prefix kinds
        // is skipped independently, at most once and in any order (`seen[i]`),
        // the way the old filter-then-skip did: non-content rows (header,
        // git/session state, unknown) never consume a prefix slot, and a
        // repeated kind or any other content row is user content.
        let mut seen = [false; 3];
        for entry in self.retained_entries() {
            if !CONTENT_ENTRY_TYPES.contains(&entry_type(entry)) {
                continue;
            }
            match entry {
                FileEntry::ModelChange { .. } => {
                    if seen[0] {
                        return true;
                    }
                    seen[0] = true;
                }
                FileEntry::ThinkingLevelChange { .. } => {
                    if seen[1] {
                        return true;
                    }
                    seen[1] = true;
                }
                FileEntry::ServiceTierChange { .. } => {
                    if seen[2] {
                        return true;
                    }
                    seen[2] = true;
                }
                _ => return true,
            }
        }
        false
    }

    /// Append a `git_state` row; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_git_state(&mut self, git: GitContext) -> std::io::Result<String> {
        let base = self.next_base()?;
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::GitState {
            payload: GitStateEntry { git },
            base,
        })?;
        Ok(id)
    }

    /// Append git state when it changed on the active branch.
    pub fn record_git_state_if_changed(&mut self) -> Option<String> {
        if !self.is_persisted() {
            return None;
        }
        let git = super::manager::capture_git_context(self.get_cwd())?;
        self.record_git_state_if_different(git)
    }

    /// Turn-boundary twin: three probes run concurrently instead of
    /// blocking the session worker three times in a row.
    pub async fn record_git_state_if_changed_async(&mut self) -> Option<String> {
        if !self.is_persisted() {
            return None;
        }
        let cwd = self.get_cwd().to_owned();
        let git = super::manager::capture_git_context_async(&cwd).await?;
        self.record_git_state_if_different(git)
    }

    fn record_git_state_if_different(&mut self, git: GitContext) -> Option<String> {
        if let Some(last) = self.active_git_context() {
            if git_contexts_equal(&last, &git) {
                return None;
            }
        }
        self.append_git_state(git).ok()
    }

    fn active_git_context(&self) -> Option<GitContext> {
        if let Some(context) = self.latest_git_context() {
            return Some(context);
        }
        match self.get_header() {
            Some(header) => header.git.clone(),
            None => None,
        }
    }

    /// Append a custom message entry; returns the new entry id.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    pub fn append_custom_message_entry(
        &mut self,
        custom_type: &str,
        content: uh_types::ai::UserContent,
        display: bool,
        details: Option<serde_json::Value>,
    ) -> std::io::Result<String> {
        let base = self.next_base()?;
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::CustomMessage {
            payload: CustomMessageEntry {
                custom_type: custom_type.to_string(),
                content,
                display,
                details,
                rest: serde_json::Map::default(),
            },
            base,
        })?;
        Ok(id)
    }

    /// Append a label change for a target entry.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the durable append fails.
    ///
    /// # Panics
    ///
    /// Asserts that the target entry exists.
    pub fn append_label_change(
        &mut self,
        target_id: &str,
        label: Option<&str>,
    ) -> std::io::Result<String> {
        assert!(
            self.get_entry_by_id(target_id).is_some(),
            "Entry {target_id} not found"
        );
        let base = self.next_base()?;
        let id = base.id.clone().unwrap_or_default();
        self.append_entry(FileEntry::Label {
            payload: LabelEntry {
                target_id: target_id.to_string(),
                label: label.map(str::to_string),
            },
            base,
        })?;
        self.apply_label_entry(target_id, label);
        Ok(id)
    }

    /// The ancestor path (file order) ending at `from_id` (default: leaf).
    pub fn get_branch(&self, from_id: Option<&str>) -> Vec<&FileEntry> {
        // An absent (or empty) leaf means the file's last row, the same
        // default `build_session_context` uses. After `reset_leaf()` the
        // durable leaf is None even though the served context still ends at
        // that row, so without this fallback the branch view would be empty
        // and `rewind_to` could never find a target.
        //
        // The walk borrows ids (`&str`) straight from the entries instead of
        // cloning a `String` per level, and resolves each step through the
        // memoized `by_id` index (O(1)) rather than a rescan. A corrupt file
        // can hold a parent cycle or an absurdly long chain; the `visited` set
        // already caps the walk at the distinct-id count, and `bound` is a
        // hard ceiling so a pathological file cannot heat the CPU.
        let start = from_id
            .filter(|id| !id.is_empty())
            .or_else(|| self.get_leaf_id().filter(|id| !id.is_empty()))
            .or_else(|| self.retained_entries().iter().rev().find_map(FileEntry::id));
        let bound = self.retained_entries().len();
        let mut path = Vec::new();
        let mut visited = HashSet::new();
        let mut current = start;
        while let Some(id) = current {
            // Stop at the first repeated id (cycle) or past the hard bound,
            // keeping the partial path collected so far. Match
            // `build_session_context` and `active_branch_entries`.
            if !visited.insert(id) || visited.len() > bound {
                break;
            }
            let Some(entry) = self.get_entry_by_id(id) else {
                break;
            };
            path.push(entry);
            current = entry.parent_id();
        }
        path.reverse();
        path
    }

    /// Move the leaf to `branch_from_id` (the session keeps its file).
    ///
    /// # Panics
    ///
    /// Asserts that the target entry exists.
    pub fn branch(&mut self, branch_from_id: &str) {
        assert!(
            self.get_entry_by_id(branch_from_id).is_some(),
            "Entry {branch_from_id} not found"
        );
        self.set_leaf_id(Some(branch_from_id));
    }

    /// Reset the leaf to the root (next append starts a new root branch).
    pub fn reset_leaf(&mut self) {
        self.set_leaf_id(None);
    }
}

pub(super) fn entry_type(entry: &FileEntry) -> &'static str {
    match entry {
        FileEntry::Header { .. } => "session",
        FileEntry::Message { .. } => "message",
        FileEntry::ThinkingLevelChange { .. } => "thinking_level_change",
        FileEntry::ServiceTierChange { .. } => "service_tier_change",
        FileEntry::ModelChange { .. } => "model_change",
        FileEntry::Compaction { .. } => "compaction",
        FileEntry::Custom { .. } => "custom",
        FileEntry::ChildUsageAttributed { .. } => "child_usage_attributed",
        FileEntry::CustomMessage { .. } => "custom_message",
        FileEntry::Label { .. } => "label",
        FileEntry::SessionInfo { .. } => "session_info",
        FileEntry::SessionState { .. } => "session_state",
        FileEntry::GitState { .. } => "git_state",
        FileEntry::Unknown { .. } => "unknown",
    }
}

fn git_contexts_equal(left: &GitContext, right: &GitContext) -> bool {
    left.commit == right.commit && left.branch == right.branch && left.repo_url == right.repo_url
}

#[cfg(test)]
mod tests {
    use crate::session::manager::SessionManager;
    use uh_types::session::AgentMessage;

    fn assistant() -> AgentMessage {
        AgentMessage::Assistant(uh_types::ai::AssistantMessage {
            content: vec![],
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: uh_types::ai::Usage::default(),
            stop_reason: uh_types::ai::StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    #[test]
    fn branch_keeps_the_abandoned_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let mut manager = SessionManager::persisted(tmp.path(), &dir);
        let a = manager.append_message(user("first")).unwrap();
        let b = manager.append_message(assistant()).unwrap();
        // The branch counts the writer's ordinal reservation as the row it is
        // (W17 J1 journals it before the first attribution); the payload rows
        // are the two messages.
        let payload_rows = |manager: &SessionManager| {
            manager
                .get_branch(None)
                .into_iter()
                .filter(|entry| crate::session::seq_watermark_through(entry).is_none())
                .count()
        };
        assert_eq!(payload_rows(&manager), 2);
        // Branch from a: the path is just [a].
        manager.branch(&a);
        assert_eq!(payload_rows(&manager), 1);
        // Append after branching creates a sibling of b.
        let c = manager.append_message(user("again")).unwrap();
        assert_eq!(payload_rows(&manager), 2);
        assert!(manager.get_entry_by_id(&c).is_some());
        // b still exists (sibling branch).
        assert!(manager.get_entry_by_id(&b).is_some());
    }

    #[test]
    fn user_content_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(tmp.path());
        // Creation prefix only: no user content.
        manager.append_model_change("openai", "m").unwrap();
        manager.append_thinking_level_change("medium").unwrap();
        assert!(!manager.has_user_content());
        manager.append_message(user("real content")).unwrap();
        assert!(manager.has_user_content());
    }

    #[test]
    fn labels_on_active_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let mut manager = SessionManager::in_memory(tmp.path());
        let a = manager.append_message(user("first")).unwrap();
        let label_entry = manager.append_label_change(&a, Some("checkpoint")).unwrap();
        assert!(manager.get_entry_by_id(&label_entry).is_some());
        assert_eq!(manager.get_label(&a).as_deref(), Some("checkpoint"));
        // Clear the label.
        manager.append_label_change(&a, None).unwrap();
        assert_eq!(manager.get_label(&a), None);
    }
}
