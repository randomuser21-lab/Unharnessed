//! The queries concern (moved with its concern): the derived state +
//! accessor arm - the active context and history snapshot, the branch
//! scans, the window-backed reads, and the getters.

use std::sync::Arc;

use super::{FileEntry, Path, SessionHeader, SessionManager, SessionTree};

impl SessionManager {
    /// The active compacted context without hydrating old message bodies.
    ///
    /// An attached window contributes only its walk-resolved settings
    /// overlay: the transcript comes from `file_entries` (the one-copy
    /// authority since `adopt_window` moves the walk's trees in). The
    /// window's own trees are detached at adoption, so asking the window
    /// for a context would walk an empty window.
    ///
    /// The memo is shared, not copied: a repeat read (the usage report on
    /// every settled message) is a refcount bump instead of a deep clone
    /// of every message on the branch. The value is immutable once
    /// published, so a caller that holds its `Arc` across a write keeps a
    /// consistent snapshot — re-call after a mutation for a fresh one.
    #[must_use]
    pub fn active_context(&self) -> Arc<super::SessionContext> {
        let leaf_id = self.served_leaf_id();
        let revision = self.file_entries.len() as u64;
        // The cache is a `OnceLock` because the read takes `&self`: the
        // invalidation arms take `&mut self` and clear it, so a stale memo
        // can only be served when no write happened since it was built.
        if let Some((cached_revision, cached_leaf, context)) = self.context_cache.get() {
            if *cached_revision == revision && cached_leaf.as_deref() == leaf_id {
                return Arc::clone(context);
            }
        }
        let mut context = super::build_session_context(&self.file_entries, leaf_id);
        if let Some(window) = &self.window {
            if !window.full_history() {
                let settings = window.settings();
                context.thinking_level.clone_from(&settings.thinking_level);
                context.service_tier = settings.service_tier;
                context.model.clone_from(&settings.model);
            }
        }
        // The settings overlay must be applied *before* the wrap: an `Arc`
        // is immutable, so the build stays `mut` and the sharing starts
        // here. `Arc::clone` into the memo, `context` out of it.
        let context = Arc::new(context);
        let _ =
            self.context_cache
                .set((revision, leaf_id.map(str::to_string), Arc::clone(&context)));
        context
    }

    /// The tip the served views walk from. A retained row whose disk write
    /// failed stays visible to the model, while `next_base` keeps using the
    /// durable `leaf_id` for parent links. Branch reads and
    /// the context resolve this the same way so usage, cost and settings
    /// cannot disagree about which turn is active.
    fn served_leaf_id(&self) -> Option<&str> {
        self.unpersisted_leaf_id
            .as_deref()
            .or_else(|| self.get_leaf_id())
    }

    /// Drop the memoized [`Self::active_context`]; every arm that changes
    /// the entries or the leaf must call it.
    pub(super) fn invalidate_context_cache(&mut self) {
        self.context_cache = std::sync::OnceLock::new();
    }

    /// Loaded current-context records; not a whole-history view.
    #[must_use]
    pub fn retained_entries(&self) -> &[FileEntry] {
        &self.file_entries
    }

    /// What the active branch has cost, in dollars: every reply (with the
    /// child usage attributed to it) and every compaction and branch
    /// summary loaded. A windowed load adds the replies older than its
    /// window, from its stats.
    #[must_use]
    pub fn branch_cost(&self) -> f64 {
        let older = self
            .window
            .as_ref()
            .filter(|window| !window.full_history())
            .map_or(0.0, |window| window.older_path_stats().cost);
        older + self.branch_usage_totals().0
    }

    /// The loaded branch's own spend: every reply (with the child usage
    /// attributed to it) and every compaction and branch summary loaded.
    /// Split out of [`Self::branch_cost`] so a caller that already walked the
    /// branch (the usage report) folds these rows without a second walk.
    fn branch_cost_loaded<'a>(entries: impl IntoIterator<Item = &'a FileEntry>) -> f64 {
        entries
            .into_iter()
            .map(|entry| match entry {
                FileEntry::Message {
                    message: uh_types::session::AgentMessage::Assistant(assistant),
                    ..
                } => assistant.usage.cost.total.as_f64(),
                FileEntry::Compaction { payload, .. } => {
                    payload.usage.map_or(0.0, |usage| usage.cost.total.as_f64())
                }
                _ => 0.0,
            })
            .sum()
    }

    /// How the active branch's loaded replies reused the provider's
    /// cache, as `(reusable, reused, saved)`. A reply's request extends the
    /// one before it, so all of that earlier request (`input + cacheRead +
    /// cacheWrite`) is reusable, and the reply's `cacheRead` is what it
    /// reused: new content (a tool result) counts in neither, a pause past
    /// the cache's lifetime shows as reusable tokens not reused. A model,
    /// thinking-level or compaction change starts the chain over (the cache
    /// cannot carry across it). `saved` is the dollars every cache read
    /// saved, compaction summaries included, at each request's own recorded
    /// prices (its input cost per input token, less what its cache reads
    /// cost), so a model switch does not reprice the past.
    #[must_use]
    pub fn branch_cache(&self) -> (u64, u64, f64) {
        self.branch_usage_totals().1
    }

    /// The cache-reuse fold over an already-walked active branch. Split out of
    /// [`Self::branch_cache`] so the usage report folds the rows of its single
    /// walk instead of walking the branch a second time.
    #[must_use]
    fn branch_cache_loaded<'a>(
        entries: impl IntoIterator<Item = &'a FileEntry>,
    ) -> (u64, u64, f64) {
        let (mut reusable, mut reused, mut saved) = (0, 0, 0.0);
        let mut previous: Option<u64> = None;
        for entry in entries {
            let (usage, reply) = match entry {
                FileEntry::Message {
                    message: uh_types::session::AgentMessage::Assistant(assistant),
                    ..
                } => (&assistant.usage, true),
                FileEntry::Compaction { payload, .. } => {
                    previous = None;
                    match &payload.usage {
                        Some(usage) => (usage, false),
                        None => continue,
                    }
                }
                FileEntry::ModelChange { .. } | FileEntry::ThinkingLevelChange { .. } => {
                    previous = None;
                    continue;
                }
                _ => continue,
            };
            if usage.input > 0 {
                let full = usage.cost.input.as_f64() * usage.cache_read as f64 / usage.input as f64;
                saved += (full - usage.cost.cache_read.as_f64()).max(0.0);
            }
            let sent = usage.input + usage.cache_read + usage.cache_write;
            // A reply with no usage (an abort, a failure) leaves the chain as is.
            if !reply || sent == 0 {
                continue;
            }
            if let Some(previous) = previous {
                let available = previous.min(sent);
                reusable += available;
                reused += usage.cache_read.min(available);
            }
            previous = Some(sent);
        }
        (reusable, reused, saved)
    }

    /// The active branch's cost and cache-reuse fold over ONE walk of the
    /// branch. The usage report asks for both on every settled message, so a
    /// single walk (one branch Vec + id `HashSet`) feeds both folds.
    #[must_use]
    pub(crate) fn branch_usage_totals(&self) -> (f64, (u64, u64, f64)) {
        let branch = self.active_branch_entries();
        let cost = Self::branch_cost_loaded(branch.iter().copied());
        let cache = Self::branch_cache_loaded(branch.iter().copied());
        (cost, cache)
    }

    pub fn has_thinking_level(&self) -> bool {
        // A non-full-history window's snapshot already folded every on-path
        // `ThinkingLevelChange` (a superset of the retained rows the branch
        // walk would scan) and `update_snapshot` keeps it in sync with each
        // appended change, so its answer is authoritative: skip the branch
        // walk's Vec + id `HashSet` allocation. A full-history session has no
        // such snapshot and still walks the branch.
        if let Some(window) = &self.window {
            if !window.full_history() {
                return window.has_thinking_level();
            }
            if window.has_thinking_level() {
                return true;
            }
        }
        self.active_branch_entries()
            .iter()
            .any(|entry| matches!(entry, FileEntry::ThinkingLevelChange { .. }))
    }

    pub fn has_service_tier(&self) -> bool {
        // Same snapshot short-circuit as `has_thinking_level`: a
        // non-full-history window's `tier_present` already covers every
        // on-path `ServiceTierChange` and stays synced on append, so it
        // answers without the branch walk's allocation.
        if let Some(window) = &self.window {
            if !window.full_history() {
                return window.has_service_tier();
            }
            if window.has_service_tier() {
                return true;
            }
        }
        self.active_branch_entries()
            .iter()
            .any(|entry| matches!(entry, FileEntry::ServiceTierChange { .. }))
    }

    fn active_branch_entries(&self) -> Vec<&FileEntry> {
        let mut branch = Vec::new();
        let mut visited = std::collections::HashSet::new();
        // Same served tip as `active_context`: a retained-but-unpersisted
        // row is part of the active branch for cost/cache/settings scans
        // even though it is deliberately absent from the durable id index.
        let mut id = self.served_leaf_id();
        while let Some(current_id) = id {
            let index = self.by_id.get(current_id).copied().or_else(|| {
                self.file_entries
                    .iter()
                    .position(|entry| entry.id() == Some(current_id))
            });
            let Some(index) = index else {
                break;
            };
            // A corrupt file can hold a parent cycle; opening must not hang.
            if !visited.insert(index) {
                break;
            }
            let entry = &self.file_entries[index];
            branch.push(entry);
            id = entry.parent_id();
        }
        branch.reverse();
        branch
    }

    #[must_use]
    pub fn active_goal_state(&self) -> Option<crate::goals::GoalState> {
        if let Some(window) = &self.window {
            return window.goal_state().cloned();
        }
        self.active_branch_entries().iter().rev().find_map(|entry| {
            let FileEntry::Custom { payload, .. } = entry else {
                return None;
            };
            let data = payload.data.as_ref()?;
            if payload.custom_type != crate::goals::GOAL_STATE_CUSTOM_TYPE
                || !crate::goals::is_persisted_goal_state(data)
            {
                return None;
            }
            serde_json::from_value(data.clone())
                .ok()
                .map(crate::goals::normalize_goal_state)
        })
    }

    /// The branch's latest persisted todo list: the windowed snapshot's
    /// hydrated value, else a newest-first scan over the active branch's
    /// custom entries.
    #[must_use]
    pub fn active_todo_state(&self) -> Option<crate::todos::TodoState> {
        if let Some(window) = &self.window {
            return window.todo_state().cloned();
        }
        self.active_branch_entries()
            .iter()
            .rev()
            .find_map(|entry| crate::todos::persisted_todo_state(entry))
    }

    /// The branch's latest persisted task ledger: the windowed snapshot's
    /// hydrated value, else a newest-first scan over the active branch's
    /// custom entries.
    #[must_use]
    pub fn active_ledger_state(&self) -> Option<crate::ledger::LedgerState> {
        if let Some(window) = &self.window {
            return window.ledger_state().cloned();
        }
        self.active_branch_entries()
            .iter()
            .rev()
            .find_map(|entry| crate::ledger::persisted_ledger_state(entry))
    }

    /// The branch's newest un-resumed quota park, reachable without
    /// hydration (TS `_restoreQuotaPark`'s scan, newest first): the
    /// loaded active branch entries first, then — for a windowed store —
    /// the window's pre-boundary metadata records.
    #[must_use]
    pub fn latest_quota_park(
        &self,
    ) -> Option<crate::session_engine::provider_park::PersistedQuotaPark> {
        use crate::session_engine::provider_park::{scan_quota_park_entries, BranchParkScan};
        // Both scans borrow the branch: no deep clone of its rows just to
        // read ids/status. The windowed fallback below reads the older
        // metadata records line by line.
        let branch = self.active_branch_entries();
        match scan_quota_park_entries(&branch) {
            BranchParkScan::Park(park) => return Some(park),
            // A newer resume entry ends the episode; older records cannot
            // restore a park behind it.
            BranchParkScan::Resumed => return None,
            BranchParkScan::None => {}
        }
        let window = self.window.as_ref()?;
        for line in window.metadata_entries().iter().rev() {
            let Ok(entry) = serde_json::from_str::<FileEntry>(line) else {
                continue;
            };
            match scan_quota_park_entries(&[&entry]) {
                BranchParkScan::Park(park) => return Some(park),
                BranchParkScan::Resumed => return None,
                BranchParkScan::None => {}
            }
        }
        None
    }

    /// Newest `git_state` reachable without hydration: the loaded active
    /// branch first, then the window's pre-boundary metadata (newest first).
    pub(crate) fn latest_git_context(&self) -> Option<uh_types::session::GitContext> {
        let on_branch = self.active_branch_entries().iter().rev().find_map(|entry| {
            if let FileEntry::GitState { payload, .. } = entry {
                Some(payload.git.clone())
            } else {
                None
            }
        });
        if on_branch.is_some() {
            return on_branch;
        }
        // metadata_entries is file order; the newest wins.
        self.window
            .as_ref()?
            .metadata_entries()
            .iter()
            .rev()
            .find_map(|line| match serde_json::from_str::<FileEntry>(line) {
                Ok(FileEntry::GitState { payload, .. }) => Some(payload.git),
                _ => None,
            })
    }

    /// The restore-resurrection guard over this branch (the 402
    /// diagnosis's (d)): `Some(failure_text)` when the branch's newest
    /// goal-state row is `active` but a terminal provider failure
    /// (stop reason `error`, not the quota-park class) settled after it
    /// — the interrupted terminal settle's stale-active marker. A
    /// rehydrating driver adopts the failure as the goal's terminal
    /// state instead of resurrecting the active row.
    #[must_use]
    pub fn stale_active_goal_failure(&self) -> Option<String> {
        let branch = self.active_branch_entries();
        crate::goals::stale_active_goal_failure(&branch)
    }

    pub fn has_non_bootstrap_entries(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(super::window::WindowedSessionStore::has_non_bootstrap_entries)
            || self.file_entries.iter().any(|entry| {
                !matches!(
                    entry,
                    FileEntry::Header { .. }
                        | FileEntry::ModelChange { .. }
                        | FileEntry::ThinkingLevelChange { .. }
                        | FileEntry::ServiceTierChange { .. }
                )
            })
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_full_history(&self) -> bool {
        self.window.is_none()
    }

    /// Hydrate before historical reads or mutation. Loading uses a blocking
    /// worker; the selected leaf is retained and disk appends are preserved.
    ///
    /// # Errors
    ///
    /// Returns an error when the full-history hydration of the windowed
    /// store fails. A manager without a window is already hydrated and
    /// succeeds without touching the disk.
    pub async fn ensure_full_history(&mut self) -> anyhow::Result<()> {
        let Some(window) = self.window.as_mut() else {
            return Ok(());
        };
        window.ensure_full_history().await?;
        let mut entries = window.entries().to_vec();
        let loaded_ids: std::collections::HashSet<String> = entries
            .iter()
            .filter_map(|entry| entry.id().map(str::to_owned))
            .collect();
        entries.extend(
            self.file_entries
                .iter()
                .filter(|entry| entry.id().is_some_and(|id| !loaded_ids.contains(id)))
                .cloned(),
        );
        let durable_leaf = self.leaf_id.clone();
        let served_leaf = self
            .unpersisted_leaf_id
            .clone()
            .or_else(|| durable_leaf.clone());
        self.refresh_has_assistant_entry(&entries);
        self.file_entries = entries;
        self.build_index();
        // `build_index` derives the tip from the merged rows, so an
        // unpersisted retained row would wrongly become the durable parent
        // here. Keep the last row actually written on disk instead.
        self.leaf_id = durable_leaf;
        // Keep the served tip only while its row survived the merge:
        // hydration must not drop the disclosure the operator was told
        // about, but must not pin a leaf that no longer exists either.
        self.unpersisted_leaf_id = served_leaf.filter(|id| {
            self.by_id.contains_key(id) && self.leaf_id.as_deref() != Some(id.as_str())
        });
        self.window = None;
        Ok(())
    }
    /// Session artifact directory (`dirname(sessionDir)/session-artifacts/<id>`,
    /// TS `getSessionArtifactDir`); only persisted sessions have one.
    #[must_use]
    pub fn get_session_artifact_dir(&self) -> Option<std::path::PathBuf> {
        self.persist
            .then(|| {
                self.session_dir
                    .parent()
                    .map(|root| root.join("session-artifacts"))
            })
            .flatten()
            .map(|root| root.join(&self.session_id))
    }

    #[must_use]
    pub fn get_cwd(&self) -> &Path {
        &self.cwd
    }

    #[must_use]
    pub fn get_session_dir(&self) -> &Path {
        &self.session_dir
    }

    #[must_use]
    pub fn get_session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn get_session_file(&self) -> Option<&Path> {
        self.session_file.as_deref()
    }

    /// Entries excluding the session header (TS `getEntries()`).
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    #[must_use]
    pub fn get_entries(&self) -> Vec<FileEntry> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.file_entries
            .iter()
            .filter(|entry| !matches!(entry, FileEntry::Header { .. }))
            .cloned()
            .collect()
    }

    /// All entries including the header (whole-file views).
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    #[must_use]
    pub fn get_all_entries(&self) -> &[FileEntry] {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        &self.file_entries
    }

    #[must_use]
    pub fn get_leaf_id(&self) -> Option<&str> {
        self.leaf_id.as_deref()
    }

    #[must_use]
    pub fn get_header(&self) -> Option<&SessionHeader> {
        self.file_entries.iter().find_map(|entry| match entry {
            FileEntry::Header { header } => Some(header),
            _ => None,
        })
    }

    #[must_use]
    pub fn get_session_name(&self) -> Option<String> {
        if let Some(window) = &self.window {
            return self
                .file_entries
                .iter()
                .rev()
                .find_map(|entry| match entry {
                    FileEntry::SessionInfo { payload, .. } => Some(payload.name.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    window
                        .metadata_entries()
                        .iter()
                        .rev()
                        .find_map(|raw| match serde_json::from_str::<FileEntry>(raw).ok()? {
                            FileEntry::SessionInfo { payload, .. } => Some(payload.name),
                            _ => None,
                        })
                        .flatten()
                });
        }
        self.file_entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                FileEntry::SessionInfo { payload, .. } => Some(payload.name.clone()),
                _ => None,
            })
            .flatten()
    }
    /// The session tree (branch children + label state) over current entries.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    #[must_use]
    pub fn get_tree(&self) -> SessionTree {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        SessionTree::build(&self.file_entries)
    }
    /// Look up an entry by id (file position index).
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    #[must_use]
    pub fn get_entry_by_id(&self, id: &str) -> Option<&FileEntry> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.by_id.get(id).map(|&index| &self.file_entries[index])
    }

    /// The active label for a target entry id.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    #[must_use]
    pub fn get_label(&self, target_id: &str) -> Option<String> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.labels_by_id.get(target_id).cloned()
    }

    /// The timestamp of the label entry that set the target's active label.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    #[must_use]
    pub fn get_label_timestamp(&self, target_id: &str) -> Option<String> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        self.label_timestamps_by_id.get(target_id).cloned()
    }
}
