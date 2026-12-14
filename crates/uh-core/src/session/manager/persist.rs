//! The persist concern (moved with its concern): the entry index, the
//! rewrite/flush/notify plumbing, the durable append arm, and the atomic
//! session-file write (TS writeFileAtomicSync).

use super::{
    serialize_entry, AgentMessage, FileEntry, Path, SessionManager, SessionPersistListener,
};

impl SessionManager {
    pub(super) fn refresh_has_assistant_entry(&mut self, entries: &[FileEntry]) {
        self.has_assistant_entry = entries.iter().any(|entry| {
            matches!(
                entry,
                FileEntry::Message {
                    message: AgentMessage::Assistant(_),
                    ..
                }
            )
        });
    }

    pub(super) fn build_index(&mut self) {
        // The index rebuild follows a whole-file replacement (open, adopt,
        // hydrate): the memoized context describes the replaced entries.
        self.invalidate_context_cache();
        self.invalidate_block_scan();
        self.by_id.clear();
        self.leaf_id = None;
        // A whole-file replacement invalidates any retained-but-unpersisted
        // tip: its id may name a row absent from the new entries, which
        // would leave `active_context` serving an empty context.
        self.unpersisted_leaf_id = None;
        // Refs are derived state: the loader proved every row carries a
        // `seq`, so the next ordinal is one past the highest one on disk —
        // a reload renumbers nothing and a later append cannot collide with
        // a row written by an earlier run.
        //
        // The seed is the highest content `seq` on disk, so a clean reload
        // renumbers nothing and keeps the refs dense. It is *not* enough after a
        // crash repair dropped torn rows: the ordinals those rows carried are
        // gone from the file, yet a ref naming one may survive outside it (a
        // summary quoting `m00132`, an operator note). The watermark row the
        // attribution point journals (`custom/seq_watermark`) claims every
        // ordinal up to a reserved bound; a damaged open raises the seed to it
        // (see `set_session_file`) — a clean open must not, or every resume
        // would skip the unused tail of its chunk.
        //
        // `seq_watermark` rows are skipped: the reservation row spends the top
        // ordinal of the chunk it claims, so counting it would jump the refs of
        // every clean resume by a whole chunk.
        self.next_seq = self
            .file_entries
            .iter()
            .filter(|entry| crate::session::seq_watermark_through(entry).is_none())
            .filter_map(uh_types::session::FileEntry::seq)
            .max()
            .map_or(1, |seq| seq.saturating_add(1));
        // Ride the surviving reservation: the ordinals it claimed are spent,
        // so the attribution point re-claims only once it crosses the chunk.
        self.seq_reserved_through = self
            .file_entries
            .iter()
            .filter_map(crate::session::seq_watermark_through)
            .max()
            .unwrap_or(0);
        for (index, entry) in self.file_entries.iter().enumerate() {
            if matches!(entry, FileEntry::Header { .. }) {
                continue;
            }
            if let Some(id) = entry.id() {
                self.by_id.insert(id.to_string(), index);
                self.leaf_id = Some(id.to_string());
            }
        }
    }

    /// Raise the next ordinal to the floor a journaled reservation claims.
    ///
    /// Called by the two opens that cannot know which ordinals were already
    /// spent: the crash repair (it dropped the rows carrying them) and the fork
    /// (its read skips an unparsable row instead of repairing the source). Only
    /// the journaled claim survives both, so the ordinals it covers are treated as
    /// spent — a gap, never a collision.
    pub(super) fn raise_seq_floor_to_reservation(&mut self) {
        let watermark = self
            .file_entries
            .iter()
            .filter_map(crate::session::seq_watermark_through)
            .max()
            .unwrap_or(0);
        self.next_seq = self.next_seq.max(watermark.saturating_add(1));
        self.seq_reserved_through = self.seq_reserved_through.max(watermark);
    }

    pub(super) fn rewrite_file(&mut self) {
        if let Err(error) = self.try_rewrite_file() {
            tracing::error!(event = "session_persist_error", %error, "session rewrite failed");
        }
    }

    fn try_rewrite_file(&mut self) -> std::io::Result<()> {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        let Some(session_file) = &self.session_file else {
            return Ok(());
        };
        if !self.persist {
            return Ok(());
        }
        let mut content = String::new();
        for (index, entry) in self.file_entries.iter().enumerate() {
            if index > 0 {
                content.push('\n');
            }
            content.push_str(&serialize_entry(entry));
        }
        content.push('\n');
        if let Some(parent) = session_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        atomic_write_durable(session_file, &content)?;
        // The file on disk is exactly `file_entries` now, so the whole-file
        // block ordinal is known without a re-read: certify it.
        self.cache_block_ordinal(
            content.len() as u64,
            crate::context::max_block_ordinal(self.file_entries.iter()),
        );
        tracing::info!(
            event = "session_persisted",
            session_id = %self.session_id,
            bytes = content.len(),
            entries = self.file_entries.len(),
        );
        self.notify_persist_listeners();
        Ok(())
    }

    fn notify_persist_listeners(&self) {
        let Some(session_file) = &self.session_file else {
            return;
        };
        for listener in &self.persist_listeners {
            // The doc on `SessionPersistListener` promises panics are
            // contained: this runs after the row reached disk but before
            // the append arms index it, so a listener panic would orphan
            // the on-disk row from the in-memory tip. Catch per listener
            // and keep notifying the rest.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                listener(session_file);
            }));
            if result.is_err() {
                tracing::warn!(
                    event = "session_persist_listener_panicked",
                    path = %session_file.display(),
                    "a session persist listener panicked; the write stands and later listeners still run"
                );
            }
        }
    }
    pub fn on_persist(&mut self, listener: SessionPersistListener) {
        self.persist_listeners.push(listener);
    }

    #[must_use]
    pub fn is_persisted(&self) -> bool {
        self.persist
    }
    /// Fold this turn's appended rows into one fsync (S2 batching).
    pub(crate) fn sync_pending(&self) -> std::io::Result<()> {
        match &self.session_file {
            Some(path) => super::window::sync_pending(path),
            None => Ok(()),
        }
    }

    /// Force-write all in-memory entries immediately (pre-model durability).
    ///
    /// A retained row whose append failed is retried here even when the
    /// manager is already flushed and the file exists: those two facts only
    /// describe the rows that *were* written, so they must not suppress the
    /// force-write that heals the gap.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error when the session file rewrite
    /// (or the retry of an unpersisted row) fails; unpersisted or
    /// already-flushed managers without a retained gap succeed without
    /// touching the disk.
    pub fn flush_now(&mut self) -> std::io::Result<()> {
        if !self.persist || self.session_file.is_none() {
            return Ok(());
        }
        let retry_index = self.unpersisted_leaf_id.as_deref().and_then(|id| {
            self.by_id.get(id).copied().or_else(|| {
                self.file_entries
                    .iter()
                    .position(|entry| entry.id() == Some(id))
            })
        });
        if let Some(index) = retry_index {
            if self.window.is_some() {
                // `try_rewrite_file` requires a hydrated manager; with a
                // window attached, retry the single row through the durable
                // append path instead.
                self.persist_entry(index)?;
            } else {
                // Rewrite the whole file so the retained row keeps its
                // position in the parent chain: a bare append would place
                // it after rows written later.
                self.try_rewrite_file()?;
            }
            // The row reached disk, so it can now serve as a durable parent
            // and tip like any other successfully appended row.
            if let Some(id) = self.file_entries[index].id().map(str::to_string) {
                self.by_id.insert(id.clone(), index);
                self.leaf_id = Some(id);
            }
            self.unpersisted_leaf_id = None;
            self.invalidate_context_cache();
            self.flushed = true;
            return Ok(());
        }
        self.sync_pending()?;
        if self.flushed && self.session_file.as_ref().is_some_and(|path| path.exists()) {
            return Ok(());
        }
        self.try_rewrite_file()?;
        self.flushed = true;
        Ok(())
    }
    pub(super) fn persist_entry(&mut self, index: usize) -> std::io::Result<()> {
        if !self.persist || self.session_file.is_none() {
            return Ok(());
        }
        // Bootstrap deferral belongs to a whole-file rewrite: it leaves
        // `flushed = false`, and `flush_now` would then call
        // `try_rewrite_file`, which cannot run with a window attached (and
        // an adopted window's file already carries its header). A windowed
        // manager therefore appends straight to disk whether or not its
        // retained rows contain an assistant message. This keeps the flag
        // honest after `adopt_window` without sending a later `flush_now`
        // into the window-failing rewrite path.
        if self.window.is_none() && !self.has_assistant_entry {
            self.flushed = false;
            return Ok(());
        }
        let file_exists = self.session_file.as_ref().is_some_and(|path| path.exists());
        if self.window.is_none() && (!self.flushed || !file_exists) {
            // Recover from the session file disappearing under a live session:
            // append would recreate a headerless stub.
            self.try_rewrite_file()?;
            self.flushed = true;
        } else {
            let entry = serialize_entry(&self.file_entries[index]);
            if let Some(session_file) = &self.session_file {
                let mut line = entry.into_bytes();
                line.push(b'\n');
                // The manager owns the canonical runtime lease for its
                // session file for the whole append, so certify the live
                // snapshot incrementally instead of evicting it. Eviction
                // here made every resumed window cold-read the whole file.
                super::window::append_cached(
                    session_file,
                    &line,
                    super::window::AppendOwnership::SessionLeaseHeld,
                )?;
            }
            self.notify_persist_listeners();
        }
        Ok(())
    }
}

/// Atomic session-file write: private temp + fsync + rename onto the
/// destination (the `writeFileAtomicSync` shape).
///
/// The fsync is the port's deliberate session durability strengthening, not
/// TS parity: the TS session rewrites and repairs pass no `fsync` option
/// (session-manager.ts `_rewriteFile`/`_repairTornTail`), and the port
/// instead promises that a row the append path made durable
/// (`window::append_cached`'s per-row sync) is never regressed by the
/// rewrite that replaces it — a non-synced rename onto the destination can
/// zero the file on a hard crash, the window TS tolerates through
/// repair-on-open. Disclosed in the atomic-write durability audit: the
/// session family keeps its fsync; every other `atomic_write` family site
/// is TS-default (no fsync). The parent-directory sync after the rename is
/// part of that contract: `atomic_write` logs and returns its failure
/// instead of discarding it, so a landed-but-possibly-undurable rename is
/// never reported to this caller as a successful durable write.
pub(super) fn atomic_write_durable(path: &Path, content: &str) -> std::io::Result<()> {
    crate::platform::atomic_write(path, content, crate::platform::Durability::Fsync)
}
