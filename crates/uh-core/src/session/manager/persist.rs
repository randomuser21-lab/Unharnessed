//! The persist concern (moved with its concern): the entry index, the
//! rewrite/flush/notify plumbing, the durable append arm, and the atomic
//! session-file write (TS writeFileAtomicSync).

use super::{
    serialize_entry, AgentMessage, FileEntry, Path, PathBuf, SessionManager,
    SessionPersistListener, Write,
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
        self.by_id.clear();
        self.labels_by_id.clear();
        self.label_timestamps_by_id.clear();
        self.leaf_id = None;
        // A whole-file replacement invalidates any retained-but-unpersisted
        // tip: its id may name a row absent from the new entries, which
        // would leave `active_context` serving an empty context.
        self.unpersisted_leaf_id = None;
        for (index, entry) in self.file_entries.iter().enumerate() {
            if matches!(entry, FileEntry::Header { .. }) {
                continue;
            }
            if let Some(id) = entry.id() {
                self.by_id.insert(id.to_string(), index);
                self.leaf_id = Some(id.to_string());
            }
            if let FileEntry::Label { payload, .. } = entry {
                if let Some(label) = &payload.label {
                    self.labels_by_id
                        .insert(payload.target_id.clone(), label.clone());
                    self.label_timestamps_by_id
                        .insert(payload.target_id.clone(), entry.timestamp().to_string());
                } else {
                    self.labels_by_id.remove(&payload.target_id);
                    self.label_timestamps_by_id.remove(&payload.target_id);
                }
            }
        }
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
        atomic_write(session_file, &content)?;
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
            listener(session_file);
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
        let is_session_state_or_info = matches!(
            self.file_entries[index],
            FileEntry::SessionState { .. } | FileEntry::SessionInfo { .. }
        );
        // Bootstrap deferral belongs to a whole-file rewrite: it leaves
        // `flushed = false`, and `flush_now` would then call
        // `try_rewrite_file`, which cannot run with a window attached (and
        // an adopted window's file already carries its header). A windowed
        // manager therefore appends straight to disk whether or not its
        // retained rows contain an assistant message. This keeps the flag
        // honest after `adopt_window` without sending a later `flush_now`
        // into the window-failing rewrite path.
        if self.window.is_none() && !self.has_assistant_entry && !is_session_state_or_info {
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
/// destination (the `writeFileAtomicSync` shape; the win32 destination-busy
/// retry rides along in `rename_onto`).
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
/// is TS-default (no fsync).
pub(super) fn atomic_write(path: &Path, content: &str) -> std::io::Result<()> {
    let temp = PathBuf::from(format!("{}.tmp{}", path.display(), std::process::id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
    }
    crate::platform::rename_onto(&temp, path)?;
    // The rename itself is only durable once the parent directory entry is
    // synced; without this the fsynced temp inode can be lost on a hard crash
    // even though its bytes were flushed before the rename. Best effort: a
    // filesystem that cannot sync a directory must not fail the rewrite.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}
