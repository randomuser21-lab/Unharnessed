//! `SessionManager`: the stateful session writer. Port of the class half of
//! core/session-manager.ts (create/new/append/persist, crash repair, index).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::writer_lock;

use uh_types::session::{
    AgentMessage, ChildUsageOrigin, EntryBase, FileEntry, GitContext, SessionHeader,
};

use super::{
    migrate_to_current_version, parse_session_entries, validate_entry_refs, CURRENT_SESSION_VERSION,
    SEQ_WATERMARK,
};

// The inline unit battery moved to the child module at the same tree
// position (session::manager::tests); its use-super glob keeps resolving
// through the facade bindings and re-exports (the session_store stage-1
// precedent).
#[cfg(test)]
mod tests;

// The append concern (the append family: messages, retained variants,
// changes, compactions, customs, child-usage attributions, session
// info/state - and the leaf/label mutators) moved to the child module at
// the same tree position (session::manager::append); every member keeps
// its pub/pub(crate) level (manager_ext.rs + the daemon callers resolve
// through the type). ZERO bumps.
mod append;

// The persist concern (the entry index, the rewrite/flush/notify plumbing,
// the durable append arm, and the atomic write) moved to the child module
// at the same tree position (session::manager::persist); the pub(super)
// bumps carry the cross-child callers (lifecycle/queries refresh +
// build_index + rewrite_file; append persist_entry; repair
// atomic_write_durable)
// and the binding row serves the repair child bare call. on_persist,
// is_persisted + flush_now keep their pub levels; try_rewrite_file +
// notify_persist_listeners stay private (child-internal callers).
mod persist;
use persist::atomic_write_durable;

// The queries concern (the derived state + accessor arm: the active
// context/history snapshot, the branch scans, the window-backed reads,
// and the getters) moved to the child module at the same tree position
// (session::manager::queries); every member keeps its pub level and the
// facade binding below serves the child super:: paths (active_context:
// SessionContext + build_session_context).
mod queries;
use super::{build_session_context, SessionContext};

// The lifecycle concern (the constructors, the open/fork/new/materialize/
// adopt arm, and the fork branch-copy helpers) moved to the child module
// at the same tree position (session::manager::lifecycle); every member
// keeps its pub level (external callers resolve through the type), the
// child resolves the facade re-exports/bindings via its use-super glob,
// and the `use super::window;` module binding serves the childrens
// super::window:: paths (open_windowed, adopt_window).
mod lifecycle;
use super::window;

// The id + timestamp mint (the session id minters, the session file
// path, and the ISO-8601 timestamps) moved to the child module at the
// same tree position (session::manager::ids); the re-exports keep the
// pub API paths stable (format_iso 8 + format_iso_now 5 external callers)
// and the bindings keep the constructors' + the append arm's bare calls
// in scope (get_session_file_path is session-internal).
mod ids;
use ids::{create_session_id, generate_id, get_session_file_path};
pub use ids::{format_iso, format_iso_now};

// The header + rlm-depth concern (the first-line header read and the
// RLM depth resolution) moved to the child module at the same tree
// position (session::manager::header); the re-export keeps the pub API
// path stable (discovery.rs) and the pub(super) bindings keep the
// constructors' bare calls in scope (set_session_file, new_session,
// fork_from, materialize_session_file).
mod header;
pub use header::read_session_header;

// The git-context concern (the quiet git probes and the header capture)
// moved to the child module at the same tree position
// (session::manager::git); the re-export keeps the pub API path stable
// (manager_ext.rs + the git-context integration tests) and the
// constructors bare calls.
mod git;
pub use git::{capture_git_context, capture_git_context_async};

// The crash-repair + load concern (the serialized entry wire, the
// bounded damage scan, the torn-tail repair, and the header-validating
// load) moved to the child module at the same tree position
// (session::manager::repair); the re-export keeps the pub API path stable
// (zero external callers - the find_most_recent_session_for_cwd
// precedent) and the bindings keep the bare-path callers in scope (the
// persist/append write arms + the test child).
mod repair;
pub use repair::load_entries_from_file;
pub(super) use repair::load_entries_reporting_damage;
use repair::serialize_entry;

/// A persist observer; must not break session writes (panics are contained).
pub type SessionPersistListener = Box<dyn Fn(&Path) + Send + Sync>;

/// Options for creating a new session.
#[derive(Default)]
pub struct NewSessionOptions {
    pub id: Option<String>,
    pub parent_session: Option<String>,
}

/// The stateful session writer/reader.
// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target): `persist`, `flushed` and
// `has_assistant_entry` are the ported durability flags, and `reserving_seq`
// is the ordinal reservation's re-entrancy guard (the reservation row is an
// append, and an append is what asks for an ordinal).
#[allow(clippy::struct_excessive_bools)]
pub struct SessionManager {
    session_id: String,
    session_file: Option<PathBuf>,
    session_dir: PathBuf,
    cwd: PathBuf,
    persist: bool,
    flushed: bool,
    has_assistant_entry: bool,
    file_entries: Vec<FileEntry>,
    window: Option<super::window::WindowedSessionStore>,
    by_id: HashMap<String, usize>,
    labels_by_id: HashMap<String, String>,
    leaf_id: Option<String>,
    /// A retained row whose durable write failed: it stays in `file_entries`
    /// and must stay in the served context, but it is not the durable tip
    /// that the next row parents to. Only `active_context` reads it.
    unpersisted_leaf_id: Option<String>,
    /// The next entry ordinal to attribute (`seq`). Derived from the loaded
    /// rows by [`Self::build_index`] (max `seq` + 1) and advanced only by
    /// `next_base`, the single attribution point, so a ref is handed out
    /// once per row and never re-used across appends, reloads or forks.
    next_seq: u64,
    /// Re-entrancy guard for the ordinal reservation: the reservation row is
    /// itself an append (`next_base`), and it must not reserve again.
    reserving_seq: bool,
    /// The highest ordinal a journaled [`SEQ_WATERMARK`] row already covers.
    /// Seeded from the loaded rows by [`Self::build_index`] and advanced by
    /// the attribution point, so a session writes one reservation per chunk
    /// instead of one per row.
    seq_reserved_through: u64,
    /// The whole-file block-ordinal scan, memoized by file length (see
    /// [`Self::next_compression_block_id`]). Atomics because the allocator is a
    /// `&self` read taken under the session lock: a torn pair only costs a
    /// re-parse, never an answer from a stale scan.
    block_id_scan_length: std::sync::atomic::AtomicU64,
    block_id_scan_highest: std::sync::atomic::AtomicU64,
    persist_listeners: Vec<SessionPersistListener>,
    /// The cross-process exclusion held on `session_file`'s write lock for
    /// the life of this manager (see [`writer_lock`]). `None` for an
    /// in-memory manager or a file that could not be locked.
    ///
    /// The lock is the ONLY thing that makes the journal's ordinal and block
    /// id allocation (`next_seq`, `next_compression_block_id`) sound: both
    /// read the file and answer "the next free number", which two live
    /// writers on one file answer identically — two rows then carry one ref,
    /// or two compression blocks one id, and the journal can never be folded
    /// or unfolded again.
    writer_lock: Option<writer_lock::WriterLock>,
    /// The last [`build_session_context`](super::build_session_context)
    /// result and the entry/leaf state it was built from: the usage report
    /// (and any other `active_context` caller) re-reads the context on
    /// every settled message, and rebuilding it walks every entry of the
    /// branch and clones every message. The cache is invalidated by the
    /// append/reindex/replace arms, so a read that follows a write
    /// rebuilds; a read that follows a read is served from here.
    ///
    /// The key is `(file_entries.len(), served leaf)`, so it only notices a
    /// mutation that appends a row or moves the leaf. **Any other mutation
    /// that changes the rendered context must call
    /// [`Self::invalidate_context_cache`]** (it is `pub(crate)` for that
    /// reason: a masking set held outside `file_entries` flips the rendered
    /// context without appending anything, and the memo would keep serving
    /// the pre-masking snapshot to the provider).
    context_cache:
        std::sync::OnceLock<(u64, Option<String>, std::sync::Arc<super::SessionContext>)>,
    /// The served branch's rows, root-first, and the entry state it was
    /// built from (`file_entries` length + served leaf): every branch
    /// getter (cost, cache, settings scans) re-read it, and walking the
    /// parent chain per getter is O(n) each time. The append/reindex/
    /// replace/leaf arms drop it through `invalidate_context_cache`, so a
    /// memo can only be served when no write happened since it was built.
    branch_cache: std::sync::OnceLock<(u64, Option<String>, std::sync::Arc<[usize]>)>,
}
