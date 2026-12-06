//! Generation-certified active session windows. Cold reads scan metadata to root;
//! warm reads touch only the canonical header and the retained transcript suffix.
//! JSONL remains authoritative; historical consumers explicitly hydrate.

use std::path::{Path, PathBuf};

use super::window_cache::{self, Snapshot};
pub use super::window_cache::{append_cached, flush as flush_cache, sync_pending, AppendOwnership};
use uh_types::session::FileEntry;

use super::{build_session_context, SessionContext};

mod entries;
mod older_path;
mod open;
mod read_stats;
mod reverse_lines;
mod snapshot;

pub use older_path::WindowStats;
pub use read_stats::WindowReadStats;
pub(super) use snapshot::update_snapshot;

const CHUNK_BYTES: usize = 64 * 1024;
/// Upper bound on the retained transcript suffix a warm snapshot open will
/// pull into memory. A session whose retained window grows past this cap
/// falls back to the bounded reverse-scan `open` path instead of reading the
/// whole suffix into a `String`, keeping peak RSS O(cap) rather than
/// O(session size) on every open/resume.
const MAX_WINDOW_BYTES: u64 = 8 * 1024 * 1024;

/// An active compacted window plus verified settings from its older ancestry.
/// The underlying JSONL is never rewritten by this reader.
pub struct WindowedSessionStore {
    path: PathBuf,
    entries: Vec<FileEntry>,
    metadata_entries: Vec<String>,
    message_count: usize,
    first_user_message: Option<serde_json::Value>,
    leaf_id: String,
    settings: SessionContext,
    full: bool,
    snapshot: Snapshot,
    reads: WindowReadStats,
    /// The retained typed rows were handed to the owning
    /// [`super::manager::SessionManager`] ([`Self::take_retained`]): the
    /// window still folds appends into its snapshot stats and serves its
    /// settings/metadata lookups, but its transcript context is the
    /// manager's `file_entries`. Keeping a second resident copy of the
    /// retained bodies here measured as ~29.5MiB of wire-equivalent
    /// duplication on the 10MiB canonical fixture (worker-rss census,
    /// 2026-09-26); the raw JSONL lines were an even larger second copy
    /// that the manager discarded on adoption, so they are no longer
    /// retained at all — the file itself is the durable raw copy.
    detached: bool,
}

impl WindowedSessionStore {
    /// Move the retained typed rows out for a one-copy adoption
    /// ([`super::manager::SessionManager::adopt_window`]): the manager owns
    /// the parsed trees from here on. Raw JSONL lines are no longer retained
    /// — the file itself is the durable raw copy — so the second tuple slot
    /// stays empty (kept only for the adoption call site's shape). The
    /// window keeps its snapshot/settings/metadata state, so lookups and
    /// append-time stats stay exact; a detached window's transcript context
    /// comes from the owning manager's entries ([`Self::context`] asserts
    /// this).
    pub fn take_retained(&mut self) -> (Vec<FileEntry>, Vec<String>) {
        self.detached = true;
        (std::mem::take(&mut self.entries), Vec::new())
    }

    /// Whether [`Self::take_retained`] handed the bodies to the manager.
    #[must_use]
    pub fn retained_detached(&self) -> bool {
        self.detached
    }

    /// Whether [`Self::ensure_full_history`] rehydrated the whole file.
    #[must_use]
    pub fn full_history(&self) -> bool {
        self.full
    }

    /// The walk-resolved settings (the owning manager's context overlay
    /// source while this window is attached).
    #[must_use]
    pub fn settings(&self) -> &SessionContext {
        &self.settings
    }

    #[must_use]
    pub fn has_non_bootstrap_entries(&self) -> bool {
        self.snapshot.non_bootstrap
    }
    #[must_use]
    pub fn read_stats(&self) -> &WindowReadStats {
        &self.reads
    }
    #[must_use]
    pub fn compaction_count(&self) -> usize {
        self.snapshot.compaction_count
    }
    #[must_use]
    pub fn goal_state(&self) -> Option<&crate::goals::GoalState> {
        self.snapshot.goal.as_ref()
    }
    /// The compacted branch's hydrated todo list (latest older-path row).
    #[must_use]
    pub fn todo_state(&self) -> Option<&crate::todos::TodoState> {
        self.snapshot.todo.as_ref()
    }
    /// The compacted branch's hydrated task ledger (latest older-path row).
    #[must_use]
    pub fn ledger_state(&self) -> Option<&crate::ledger::LedgerState> {
        self.snapshot.ledger.as_ref()
    }
    /// Whether the active branch already carries the Anthropic subscription
    /// warning's shown marker (the once-per-session-lifecycle gate's
    /// hydrated read; [`crate::session::ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE`]).
    #[must_use]
    pub fn anthropic_warning_shown(&self) -> bool {
        self.snapshot.anthropic_warning_shown
    }
    #[must_use]
    pub fn has_thinking_level(&self) -> bool {
        self.snapshot.thinking_present
    }
    #[must_use]
    pub fn has_service_tier(&self) -> bool {
        self.snapshot.tier_present
    }
    /// Fold a newly persisted linear entry without hydrating historical bodies.
    ///
    /// Borrows the caller's row: a detached window (the production state after
    /// [`Self::take_retained`]) only reads it for stats/leaf bookkeeping, so a
    /// full 32KiB message body would otherwise be cloned into a value that is
    /// immediately dropped. An attached window still keeps its own copy.
    pub fn append_entry(&mut self, entry: &FileEntry) {
        if !self.detached {
            if let FileEntry::ChildUsageAttributed { payload, .. } = entry {
                // The full reader folds attributions at parse time; a live
                // append must fold into the retained assistant copy too, or
                // `context()` serves stale usage until reopen. A detached
                // window holds no bodies: the owning manager's own append
                // folds its copy (the manager is the one-copy authority
                // after `take_retained`).
                for retained in self.entries.iter_mut().rev() {
                    if retained.id() == Some(payload.target_id.as_str()) {
                        if let FileEntry::Message {
                            message: uh_types::session::AgentMessage::Assistant(assistant),
                            ..
                        } = retained
                        {
                            assistant.usage = payload.aggregate_usage;
                        }
                        break;
                    }
                }
            }
        }
        update_snapshot(&mut self.snapshot, entry);
        self.settings
            .thinking_level
            .clone_from(&self.snapshot.thinking);
        self.settings.service_tier = self.snapshot.tier;
        self.settings.model.clone_from(&self.snapshot.model);
        if let Some(id) = entry.id() {
            id.clone_into(&mut self.leaf_id);
        }
        if !self.detached {
            self.entries.push(entry.clone());
        }
    }

    /// Retained file-order entries, including the original header.
    #[must_use]
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// Older non-message records, in file order, for persisted metadata
    /// consumers. These are not a complete ancestor chain.
    #[must_use]
    pub fn metadata_entries(&self) -> &[String] {
        &self.metadata_entries
    }

    #[must_use]
    pub fn older_path_stats(&self) -> &WindowStats {
        &self.snapshot.stats
    }

    #[must_use]
    pub fn message_count(&self) -> usize {
        self.message_count
    }

    #[must_use]
    pub fn first_user_message(&self) -> Option<&serde_json::Value> {
        self.first_user_message.as_ref()
    }

    #[must_use]
    pub fn leaf_id(&self) -> &str {
        &self.leaf_id
    }

    #[must_use]
    pub fn source_path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_full_history(&self) -> bool {
        self.full
    }

    /// Model context with settings resolved across the entire active ancestry.
    ///
    /// # Panics
    ///
    /// Panics when this window handed its bodies to the owning manager
    /// ([`Self::take_retained`]): a detached window serves lookups and
    /// append-time stats only — its transcript context is the manager's
    /// `file_entries` (the one-copy authority), never a re-walk of the
    /// (absent) retained rows. `ensure_full_history` re-arms the bodies
    /// and with them this constructor.
    #[must_use]
    pub fn context(&self) -> SessionContext {
        assert!(
            !self.detached,
            "a detached window's transcript context comes from the owning manager"
        );
        let mut context = build_session_context(&self.entries, Some(&self.leaf_id));
        if !self.full {
            context
                .thinking_level
                .clone_from(&self.settings.thinking_level);
            context.service_tier = self.settings.service_tier;
            context.model.clone_from(&self.settings.model);
        }
        context
    }

    /// Hydrate off the async executor; I/O and task failures reach the caller.
    /// This store is read-only: disk appends are included, while the selected
    /// leaf remains pinned. Mutable stores must merge their own pending rows
    /// rather than replacing their state with this snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when reading the session file fails or the blocking
    /// read task fails to join; an already-full store succeeds without
    /// touching the disk.
    pub async fn ensure_full_history(&mut self) -> anyhow::Result<()> {
        if self.full {
            return Ok(());
        }
        let path = self.path.clone();
        let entries = tokio::task::spawn_blocking(move || {
            std::fs::read_to_string(path).map(|text| super::parse_session_entries(&text))
        })
        .await??;
        self.entries = entries;
        self.full = true;
        // Re-hydrated bodies re-arm the retained copies this constructor
        // reloaded (and with them `context()`), exactly like a fresh walk.
        self.detached = false;
        Ok(())
    }
}

#[cfg(test)]
use snapshot::test_raw_lines;

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
