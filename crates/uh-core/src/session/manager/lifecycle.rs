//! The lifecycle concern (moved with its concern): the constructors,
//! the open/fork/new/materialize/adopt arm, and the fork's branch-copy
//! helpers (TS SessionManager.forkFrom).

use super::writer_lock;
use super::{
    capture_git_context, create_session_id, format_iso_now, get_session_file_path,
    load_entries_from_file, load_entries_reporting_damage, migrate_to_current_version, AgentMessage,
    FileEntry, HashMap,
    NewSessionOptions, Path, PathBuf, SessionHeader, SessionManager, CURRENT_SESSION_VERSION,
};

/// The fork's branch copy (TS `forkFrom`'s entry loop): drop the source
/// header and its `git_state` rows, re-linking any child whose parent was a
/// dropped row to the nearest kept ancestor. Re-parented entries round-trip
/// through their own JSON (TS `{ ...entry, parentId }`) so every other field
/// stays verbatim.
fn forked_branch_entries(entries: Vec<FileEntry>) -> Vec<FileEntry> {
    // git_state rows describe the source repo; the fork reports its own.
    let mut dropped_parent: HashMap<String, Option<String>> = HashMap::new();
    for entry in &entries {
        if matches!(entry, FileEntry::GitState { .. }) {
            if let Some(id) = entry.id() {
                dropped_parent.insert(id.to_string(), entry.parent_id().map(str::to_string));
            }
        }
    }
    // Resolve each dropped id to its nearest kept ancestor lazily — TS's
    // `liveParent`, memoized over the ACYCLIC walks: a parent chain shared
    // by many children costs one walk total. Cycles (malformed git_state
    // rows) stay per-child: their terminal depends on the walk's start, so
    // memoizing them would make the outcome depend on map iteration order.
    let mut resolved: HashMap<String, Option<String>> = HashMap::new();
    entries
        .into_iter()
        .filter(|entry| !matches!(entry, FileEntry::Header { .. } | FileEntry::GitState { .. }))
        .map(|entry| {
            let parent = entry.parent_id().map(str::to_string);
            let live = match &parent {
                // A dropped parent re-links to its resolved kept ancestor
                // (which may be None, re-rooting the entry); a kept parent
                // stays.
                Some(id) if dropped_parent.contains_key(id) => {
                    resolve_dropped_ancestor(&dropped_parent, &mut resolved, id)
                }
                other => other.clone(),
            };
            if entry.parent_id() == live.as_deref() {
                return entry;
            }
            let mut value = serde_json::to_value(&entry).unwrap_or_default();
            if let serde_json::Value::Object(map) = &mut value {
                map.insert(
                    "parentId".to_string(),
                    match &live {
                        Some(id) => serde_json::Value::from(id.clone()),
                        None => serde_json::Value::Null,
                    },
                );
            }
            serde_json::from_value(value).unwrap_or(entry)
        })
        .collect()
}

/// The nearest kept ancestor for one dropped `git_state` row: walk the
/// dropped parents until an id that survives the fork (or a null parent),
/// memoizing every ACYCLIC node the walk passed so shared chains resolve
/// once. A cycle (malformed `git_state` rows parenting at each other) stops
/// at the first repeated id WITHOUT memoizing: the terminal depends on the
/// walk's start, so caching it would make the outcome depend on which
/// child resolves first.
fn resolve_dropped_ancestor(
    dropped_parent: &HashMap<String, Option<String>>,
    resolved: &mut HashMap<String, Option<String>>,
    start: &str,
) -> Option<String> {
    let mut path: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut current = Some(start.to_string());
    while let Some(ref id) = current {
        if let Some(answer) = resolved.get(id.as_str()) {
            let answer = answer.clone();
            for node in path {
                resolved.insert(node, answer.clone());
            }
            return answer;
        }
        if !seen.insert(id.clone()) {
            // The first repeated id of THIS walk — the outcome for this
            // child, memoized for no one else. The cycle consists entirely
            // of DROPPED git_state ids, so there is no kept ancestor to
            // re-link to; returning the dropped id would leave the child
            // parented to a row that does not exist in the fork. Re-root
            // the child instead.
            return None;
        }
        if let Some(next) = dropped_parent.get(id.as_str()) {
            path.push(id.clone());
            current.clone_from(next);
        } else {
            let answer = Some(id.clone());
            for node in path {
                resolved.insert(node, answer.clone());
            }
            return answer;
        }
    }
    // The chain ends at a null parent: every node on it re-links to the
    // root.
    for node in path {
        resolved.insert(node, None);
    }
    None
}

/// Quarantine a session file whose only copy is about to be truncated.
///
/// The copy sits next to the original as `<name>.bak`; an existing backup is
/// never overwritten, so a second truncation keeps the oldest transcription.
fn backup_session_file(path: &Path) -> std::io::Result<()> {
    let backup = path.with_extension("bak");
    match std::fs::hard_link(path, &backup) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) => std::fs::copy(path, &backup).map(|_| ()),
    }
}

/// The refusal a second live writer on one session file gets.
///
/// The exclusion is taken once, at construction, and held for the manager's
/// life (see [`super::writer_lock`]): the journal's ordinal and block-id
/// allocation answer "the next free number" from the file, and two live
/// writers answer it identically.
fn writer_lock_refusal(path: &Path) -> String {
    format!(
        "session {} is already open in another process ({} is held). Close it there, or pass \
         --continue in a second terminal only after the first session exits",
        path.display(),
        writer_lock::lock_path(path).display()
    )
}

impl SessionManager {
    /// Take -- or join -- the file's write exclusion.
    ///
    /// The manager handed back is `self` with the lock attached, or the
    /// clearly-named error a second live writer gets.
    ///
    /// # Errors
    ///
    /// Returns the refusal when another live process holds `session_file`.
    pub(crate) fn exclusive(mut self) -> anyhow::Result<Self> {
        let Some(path) = self.session_file.clone().filter(|_| self.persist) else {
            return Ok(self);
        };
        // (2): dropping the previous holder before taking the new one lets a
        // manager re-open its own file instead of deadlocking on itself.
        self.writer_lock = None;
        match writer_lock::acquire(&path) {
            Ok(writer_lock::Acquired::Held(lock)) => {
                self.writer_lock = Some(lock);
                Ok(self)
            }
            Ok(writer_lock::Acquired::Busy) => Err(anyhow::anyhow!(writer_lock_refusal(&path))),
            Err(error) => Err(anyhow::anyhow!(
                "could not lock session {} for writing: {error}",
                path.display()
            )),
        }
    }

    fn new_with(
        cwd: PathBuf,
        session_dir: PathBuf,
        session_file: Option<PathBuf>,
        persist: bool,
    ) -> Self {
        if persist && !session_dir.exists() {
            let _ = std::fs::create_dir_all(&session_dir);
        }
        let mut manager = Self {
            session_id: String::new(),
            session_file: None,
            session_dir,
            cwd,
            persist,
            flushed: false,
            has_assistant_entry: false,
            file_entries: Vec::new(),
            window: None,
            by_id: HashMap::new(),
            labels_by_id: HashMap::new(),
            leaf_id: None,
            unpersisted_leaf_id: None,
            next_seq: 1,
            reserving_seq: false,
            seq_reserved_through: 0,
            block_id_scan_length: std::sync::atomic::AtomicU64::new(0),
            block_id_scan_highest: std::sync::atomic::AtomicU64::new(0),
            persist_listeners: Vec::new(),
            writer_lock: None,
            context_cache: std::sync::OnceLock::new(),
            branch_cache: std::sync::OnceLock::new(),
        };
        match session_file {
            Some(file) => manager.set_session_file(file, None),
            None => {
                manager.new_session(&NewSessionOptions::default());
            }
        }
        manager
    }

    /// Create a persisted manager rooted at `session_dir`.
    #[must_use]
    pub fn persisted(cwd: &Path, session_dir: &Path) -> Self {
        Self::new_with(cwd.to_path_buf(), session_dir.to_path_buf(), None, true)
    }

    /// Create an in-memory (non-persisted) manager.
    #[must_use]
    pub fn in_memory(cwd: &Path) -> Self {
        Self::new_with(cwd.to_path_buf(), cwd.to_path_buf(), None, false)
    }

    /// Open an existing session file (repair + migrate), or a fresh one.
    ///
    /// # Panics
    ///
    /// Panics when the file exists but cannot be admitted (unreadable, or
    /// written before the entry-ref format): returning an empty manager with
    /// `session_file: None` would make every later append succeed in memory
    /// and never reach the disk, which is the one ambiguity this layer must
    /// not have. A resume that wants the refusal as an error goes through
    /// [`Self::open_windowed`], which validates before calling this.
    #[must_use]
    pub fn open(cwd: &Path, session_dir: &Path, session_file: &Path) -> Self {
        Self::new_with(
            cwd.to_path_buf(),
            session_dir.to_path_buf(),
            Some(session_file.to_path_buf()),
            true,
        )
    }

    /// Open an existing session file as its only live writer.
    ///
    /// The resuming entry point of a real session file: the write exclusion
    /// is taken before the file is repaired or appended to, so a second
    /// `uh --continue` on the same session is refused up front instead of
    /// journalling a second writer's rows next to the first's.
    ///
    /// # Errors
    ///
    /// Returns the refusal when another live process holds the file, or the
    /// lock's I/O error.
    pub fn open_exclusive(
        cwd: &Path,
        session_dir: &Path,
        session_file: &Path,
    ) -> anyhow::Result<Self> {
        // A non-existent file opens like `open` does: nothing to exclude and
        // nothing to repair.
        Self::open(cwd, session_dir, session_file).exclusive()
    }

    /// TS `SessionManager.forkFrom`: copy a source session file into a
    /// fresh session under `target_cwd`, parented at the source. The
    /// source's `git_state` entries are dropped — they describe the source
    /// repo, and the fork must report its own target context — with their
    /// children re-linked to the nearest kept ancestor (TS `liveParent`).
    /// The new header carries the source path as `parentSession`, the
    /// resolved RLM depth, and the TARGET cwd's git context.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error string when the source session file is
    /// not a regular file, is empty or invalid, has no header, or when the
    /// forked session file cannot be flushed.
    pub fn fork_from(
        source_path: &Path,
        target_cwd: &Path,
        session_dir: &Path,
    ) -> Result<Self, String> {
        // A non-regular source (a FIFO or a device) blocks the copy's read
        // until a writer appears; the fork reads regular files, so reject
        // the rest up front. A missing path falls through to the
        // empty-or-invalid contract (TS loadEntriesFromFile).
        if let Ok(metadata) = std::fs::metadata(source_path) {
            if !metadata.is_file() {
                return Err(format!(
                    "Cannot fork: source session file is not a regular file: {}",
                    source_path.display()
                ));
            }
        }
        // Read-only: repairing would REWRITE the source (dropping a torn
        // row mid-append into a live file); the copy just skips a torn
        // tail like TS's `loadEntriesFromFile` (read + parse, no repair).
        let mut entries = load_entries_from_file(source_path, false).map_err(|error| {
            format!(
                "Cannot fork: cannot read source session file {}: {error}",
                source_path.display()
            )
        })?;
        if entries.is_empty() {
            return Err(format!(
                "Cannot fork: source session file is empty or invalid: {}",
                source_path.display()
            ));
        }
        if !entries
            .iter()
            .any(|entry| matches!(entry, FileEntry::Header { .. }))
        {
            return Err(format!(
                "Cannot fork: source session has no header: {}",
                source_path.display()
            ));
        }
        migrate_to_current_version(&mut entries);

        let mut forked = Self::persisted(target_cwd, session_dir);
        // A fresh unique id + header (TS `createUniqueSessionFileTarget`):
        // the fork's git context is captured from the TARGET cwd, and the
        // source rides along as `parentSession`.
        forked.new_session(&NewSessionOptions {
            id: None,
            parent_session: Some(source_path.display().to_string()),
        });
        let branch = forked_branch_entries(entries);
        let branch_len = branch.len();
        // The copied rows' assistant entries keep the append path durable
        // from the first new entry (TS writes the whole fork synchronously):
        // one predicate for the durable-append rule.
        forked.refresh_has_assistant_entry(&branch);
        forked.adopt_entries(branch);
        // The source was read without repairing it, so a row the parse skipped
        // (a torn tail) is simply absent from the copy while its ordinal stays
        // spent in the source. The journaled reservation is the only surviving
        // record of those ordinals: re-issuing one would rename a row a summary
        // in the fork already quotes.
        forked.raise_seq_floor_to_reservation();
        forked.flush_now().map_err(|error| error.to_string())?;
        tracing::info!(
            event = "session_forked",
            source = %source_path.display(),
            session_id = %forked.session_id,
            entries = branch_len,
        );
        Ok(forked)
    }

    /// Open only the compacted active window off the async executor. Use
    /// `active_context` until `ensure_full_history` completes before accessing
    /// historical entries, navigation, or exporting.
    ///
    /// The production resume open (the CLI's `open_session_file`): a file the
    /// window reader admits (current schema, terminated tail, unambiguous
    /// ancestry) opens in O(retained suffix) instead of a whole-file parse;
    /// anything else falls back to the ordinary full open. The manager is
    /// persisted and joined to the window through the same one-copy
    /// [`Self::adopt_window`] the daemon engine uses.
    ///
    /// # Errors
    ///
    /// Returns an error when the blocking open task fails to join, and when
    /// the full reader refuses the file (a session written before the
    /// entry-ref format): the refusal reaches the caller instead of a silent
    /// empty session. A window the reader declines for any other reason is
    /// not an error: the full open answers instead.
    pub async fn open_windowed(
        cwd: &Path,
        session_dir: &Path,
        session_file: &Path,
    ) -> anyhow::Result<Self> {
        let cwd = cwd.to_owned();
        let session_dir = session_dir.to_owned();
        let path = session_file.to_owned();
        tokio::task::spawn_blocking(move || {
            let Some(window) = super::window::WindowedSessionStore::open(&path)? else {
                // The window already declines every shape the repair fixes
                // (torn/zero row, generation mismatch, unterminated tail), so
                // repairing here only duplicated the tail scan + parse on a
                // clean resume. The fallback open repairs anyway.
                // Read the file before building anything on top of it: the
                // full open refuses a pre-ref or unreadable session by
                // panicking (see [`Self::open`]), and a resume must surface
                // that as an error instead of an empty session the operator
                // would then append to. A file the loader admits (or an empty
                // or missing one) opens normally here.
                load_entries_from_file(&path, false)?;
                return Self::open(&cwd, &session_dir, &path).exclusive();
            };
            let mut manager = Self::persisted(&cwd, &session_dir);
            manager.session_id = match window.entries().first() {
                Some(FileEntry::Header { header }) => header.id.clone(),
                _ => unreachable!("window validates header"),
            };
            manager.session_file = Some(path);
            // The production adoption path: one-copy move (the test
            // constructor rides the same detach semantics the daemon's
            // engine uses).
            manager.adopt_window(window);
            // The window proved the file appendable; the exclusion proves
            // nobody else is appending to it. Taken last so the two refusal
            // paths above (unreadable / pre-ref) keep their own message.
            manager = manager.exclusive()?;
            tracing::info!(
                event = "session_resumed",
                session_id = %manager.session_id,
                entries = manager.file_entries.len(),
                windowed = true,
            );
            Ok(manager)
        })
        .await?
    }
    /// Adopt a verified read-only window into an externally persisted manager.
    /// The adopted file is complete and appendable (the window's boundary
    /// proves real message history), so the manager joins with the same
    /// durable-append invariants the test constructor installs: rows go
    /// straight to disk — never deferred behind the bootstrap rule, whose
    /// `flushed = false` would later send `flush_now` into the
    /// window-failing rewrite path.
    pub fn adopt_window(&mut self, mut window: super::window::WindowedSessionStore) {
        // One-copy adoption: the walk's parsed trees move in (no `to_vec`
        // clone), and the raw JSONL lines drop here — the file itself is the
        // durable raw copy, and a second resident typed copy plus the raw
        // lines measured ~29.5MiB of wire-equivalent duplication on the
        // 10MiB canonical fixture (worker-rss census, 2026-09-26). The
        // window stays attached for its snapshot/settings/metadata state;
        // `active_context` walks `file_entries` with the window's settings
        // overlay, so the served context is unchanged.
        let (entries, _raw_entries) = window.take_retained();
        // Derive the bootstrap flag from the adopted rows: an all-bootstrap
        // window (header + settings/custom rows only) must not claim an
        // assistant message it never carried. `persist_entry` keeps windowed
        // managers on the durable-append path regardless of this flag, so a
        // deleted session file cannot be recreated as a headerless stub and
        // a later `flush_now` cannot fall into the rewrite assertion.
        self.refresh_has_assistant_entry(&entries);
        self.file_entries = entries;
        self.build_index();
        self.leaf_id = Some(window.leaf_id().to_owned());
        self.flushed = true;
        self.window = Some(window);
    }

    /// Switch to a different session file (resume/branch).
    ///
    /// # Panics
    ///
    /// The `unwrap` on the session file path is guarded by the existence
    /// check right above it, so it cannot fail.
    ///
    /// Panics when the existing file cannot be admitted (see [`Self::open`]):
    /// the load failure used to be logged, the path unset and an in-memory
    /// session returned, so the caller could not tell a resumed session from
    /// a session that will never be written.
    pub fn set_session_file(
        &mut self,
        session_file: PathBuf,
        preloaded_entries: Option<Vec<FileEntry>>,
    ) {
        self.window = None;
        self.session_file = Some(session_file);
        // Set by the crash repair: the highest `seq` on disk is no longer the
        // highest one the file ever carried, so the ordinal seed below has to
        // honour the reservation too.
        let mut damaged_open = false;
        if self.session_file.as_ref().is_some_and(|path| path.exists()) {
            let path = self.session_file.clone().unwrap();
            let mut entries = match preloaded_entries {
                Some(entries) => entries,
                None => match load_entries_reporting_damage(&path, self.persist) {
                    Ok((entries, damaged)) => {
                        damaged_open = damaged;
                        entries
                    }
                    // Unreadable is not empty: truncating here would destroy
                    // the transcription over a transient EIO, and starting a
                    // silent in-memory session would fake a successful resume.
                    // The refusal is therefore unstoppable on this path too.
                    Err(error) => panic!(
                        "refusing to open session {}: {error}",
                        path.display()
                    ),
                },
            };
            self.refresh_has_assistant_entry(&entries);

            // Empty or corrupted (no valid header): truncate and start fresh.
            if entries.is_empty() {
                let explicit_path = path;
                // The transcription about to be dropped is the only copy:
                // quarantine it beside the file before the rewrite lands.
                if let Err(error) = backup_session_file(&explicit_path) {
                    tracing::warn!(
                        event = "session_backup_failed",
                        path = %explicit_path.display(),
                        "session backup failed: {error}"
                    );
                }
                self.new_session(&NewSessionOptions::default());
                self.session_file = Some(explicit_path);
                self.rewrite_file();
                self.flushed = true;
                return;
            }
            let header_id = entries.iter().find_map(|entry| match entry {
                FileEntry::Header { header } => Some(header.id.clone()),
                _ => None,
            });
            self.session_id = header_id.unwrap_or_else(create_session_id);

            let should_rewrite = migrate_to_current_version(&mut entries);
            self.file_entries = entries;
            if should_rewrite {
                self.rewrite_file();
            }
            self.build_index();
            if damaged_open {
                // `build_index` seeded `next_seq` from the highest surviving
                // row; the rows the repair dropped carried higher ordinals
                // that a summary or an operator note may still quote, so the
                // journaled reservation (`custom/seq_watermark`) is the floor.
                self.raise_seq_floor_to_reservation();
            }
            tracing::info!(
                event = "session_loaded",
                session_id = %self.session_id,
                entries = self.file_entries.len(),
            );
            self.flushed = true;
        } else {
            let explicit_path = self.session_file.clone();
            self.new_session(&NewSessionOptions::default());
            self.session_file = explicit_path;
        }
    }

    /// Create a new session; returns the session file path when persisting.
    ///
    /// # Panics
    ///
    /// Panics when an explicit session id is requested while persisting and
    /// a session file for that id already exists.
    pub fn new_session(&mut self, options: &NewSessionOptions) -> Option<PathBuf> {
        self.invalidate_context_cache();
        let mut session_id = options.id.clone().unwrap_or_else(create_session_id);
        let mut session_file: Option<PathBuf> = None;
        if self.persist {
            if options.id.is_some() {
                let candidate = get_session_file_path(&self.session_dir, &session_id);
                assert!(
                    !candidate.exists(),
                    "Session file already exists for id \"{session_id}\": {}",
                    candidate.display()
                );
                session_file = Some(candidate);
            } else {
                session_id = create_session_id();
                let mut candidate = get_session_file_path(&self.session_dir, &session_id);
                let mut attempts = 0;
                while candidate.exists() && attempts < 100 {
                    session_id = create_session_id();
                    candidate = get_session_file_path(&self.session_dir, &session_id);
                    attempts += 1;
                }
                session_file = Some(candidate);
            }
        }

        self.session_id = session_id;
        let timestamp = format_iso_now();
        let git = self
            .persist
            .then(|| capture_git_context(&self.cwd))
            .flatten();
        let header = FileEntry::Header {
            header: SessionHeader {
                id: self.session_id.clone(),
                version: Some(CURRENT_SESSION_VERSION),
                timestamp,
                cwd: self.cwd.display().to_string(),
                parent_session: options.parent_session.clone(),
                rlm_depth: None,
                git,
                rest: uh_types::JsonMap::new(),
            },
        };
        self.file_entries = vec![header];
        self.window = None;
        self.has_assistant_entry = false;
        self.by_id.clear();
        self.labels_by_id.clear();
        self.leaf_id = None;
        self.unpersisted_leaf_id = None;
        self.flushed = false;
        if self.persist {
            self.session_file.clone_from(&session_file);
        }
        tracing::info!(
            event = "session_created",
            session_id = %self.session_id,
            cwd = %self.cwd.display(),
            persist = self.persist,
        );
        session_file
    }
    /// Materialize an in-memory session into a persisted file.
    ///
    /// # Panics
    ///
    /// Asserts that the manager holds no windowed store: hydrate the full
    /// session history first.
    pub fn materialize_session_file(&mut self, session_dir: Option<PathBuf>) -> PathBuf {
        assert!(
            self.window.is_none(),
            "hydrate full session history before this operation"
        );
        if let Some(session_file) = self.session_file.clone() {
            return session_file;
        }
        let dir = session_dir
            .or_else(|| {
                (!self.session_dir.as_os_str().is_empty()).then(|| self.session_dir.clone())
            })
            .unwrap_or_else(|| self.cwd.join("sessions"));
        let _ = std::fs::create_dir_all(&dir);
        let previous_header = self.get_header().cloned();
        let session_id = create_session_id();
        let target = get_session_file_path(&dir, &session_id);
        self.session_dir = dir;
        self.session_id.clone_from(&session_id);
        self.session_file = Some(target.clone());
        self.persist = true;
        let timestamp = format_iso_now();
        let git = capture_git_context(&self.cwd);
        let header = FileEntry::Header {
            header: SessionHeader {
                id: session_id,
                version: Some(CURRENT_SESSION_VERSION),
                timestamp,
                cwd: self.cwd.display().to_string(),
                parent_session: previous_header
                    .as_ref()
                    .and_then(|header| header.parent_session.clone()),
                rlm_depth: None,
                git,
                rest: uh_types::JsonMap::new(),
            },
        };
        let rest = std::mem::take(&mut self.file_entries);
        let has_assistant = rest.iter().any(|entry| {
            matches!(
                entry,
                FileEntry::Message {
                    message: AgentMessage::Assistant(_),
                    ..
                }
            )
        });
        self.file_entries = vec![header];
        self.file_entries.extend(rest);
        self.has_assistant_entry = has_assistant;
        self.rewrite_file();
        self.flushed = true;
        target
    }
    /// Adopt a durable branch as this session's entries (TS
    /// `createBranchedSession`'s in-memory case, and the engine's
    /// post-navigation context rebuild): keeps the header, replaces every
    /// entry with the given chain, and re-indexes so the leaf is the last
    /// adopted entry. In-memory only — the caller owns any persistence.
    pub fn adopt_entries(&mut self, entries: Vec<FileEntry>) {
        // The caller supplies the complete selected branch after explicit navigation.
        self.window = None;
        let header = self
            .file_entries
            .iter()
            .position(|entry| matches!(entry, FileEntry::Header { .. }));
        match header {
            Some(index) => {
                self.file_entries.truncate(index + 1);
                self.file_entries.extend(entries);
            }
            None => {
                self.file_entries = entries;
            }
        }
        self.build_index();
    }
}
