//! The session write lock: one live writer per session file.
//!
//! The session journal is read-modify-append: `next_seq` and
//! `next_compression_block_id` both answer "the next free number" by reading
//! the file. Two writers on one file answer identically, so two rows end up
//! sharing one ref (`m00043` naming two messages, `decompress` then returning
//! the wrong one) or two compression blocks sharing one id — and a duplicated
//! block id makes the journal permanently unfoldable and un-unfoldable
//! (`DuplicateBlockId`, served context unmasked forever). Worse, the flush
//! path rewrites the whole file from memory (`try_rewrite_file`), so the
//! second writer's rewrite silently deletes the first one's rows.
//!
//! The exclusion is an advisory `flock` on a sidecar `<session>.write-lock`,
//! NOT on the session file itself: every whole-file write lands by rename
//! (`platform::atomic_write`), which replaces the session's inode and would
//! silently drop a lock held on it. The sidecar's inode survives every
//! rewrite, and the kernel releases the lock when the last descriptor closes,
//! so a crashed holder never wedges a session (no mtime heuristic, no stale
//! reclaim window). The sidecar is left in place on release: removing it
//! would race a waiter that already opened this inode and is about to lock it.
//! It has no `.jsonl` extension, so session discovery skips it.
//!
//! Failure list, written before the code:
//! (1) a second live manager on the same file must be refused, not admitted;
//! (2) the file's own manager re-opening it must succeed: `exclusive` drops a
//!     previously held lock before taking the new one;
//! (3) a `kill -9`'d holder must not wedge the file: flock dies with the
//!     process;
//! (4) a not-yet-created session file must still be guarded (two writers
//!     racing to create one path) — the sidecar is locked whether or not the
//!     session file exists yet;
//! (5) a rewrite-by-rename must not drop the lock (it lives on the sidecar).

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// The sidecar a session file's write lock lives on.
pub(super) fn lock_path(session_file: &Path) -> PathBuf {
    let mut path = session_file.as_os_str().to_os_string();
    path.push(".write-lock");
    PathBuf::from(path)
}

/// Held for the life of the manager; released when dropped (or when the
/// process dies, which the kernel completes on its own).
#[derive(Debug)]
pub(super) struct WriterLock {
    // Only held for the descriptor: closing it releases the `flock`. There is
    // deliberately no `Drop` body (see the module doc on why the sidecar is
    // not removed).
    _file: File,
}

/// The result of asking for the session file's write exclusion.
#[derive(Debug)]
pub(super) enum Acquired {
    /// Nobody else holds it; this value now does.
    Held(WriterLock),
    /// Another live process holds it. A refusal, not an error.
    Busy,
}

/// Try to become the session file's only writer.
///
/// # Errors
///
/// Returns the sidecar's create/open error and the `flock` error as-is. A held
/// lock is [`Acquired::Busy`], never an error: the caller renders the refusal.
pub(super) fn acquire(session_file: &Path) -> io::Result<Acquired> {
    let path = lock_path(session_file);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(Acquired::Held(WriterLock { _file: file })),
        Err(std::fs::TryLockError::WouldBlock) => Ok(Acquired::Busy),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_and_the_first_reopens_afterward() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, "").unwrap();
        let first = acquire(&session).unwrap();
        assert!(matches!(first, Acquired::Held(_)));
        assert!(
            matches!(acquire(&session).unwrap(), Acquired::Busy),
            "a second holder must be refused"
        );
        drop(first);
        assert!(
            matches!(acquire(&session).unwrap(), Acquired::Held(_)),
            "the lock is released with its holder"
        );
    }

    #[test]
    fn a_rewrite_by_rename_keeps_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        std::fs::write(&session, "one\n").unwrap();
        let held = acquire(&session).unwrap();
        crate::platform::atomic_write(&session, "two\n", crate::platform::Durability::Fsync).unwrap();
        assert_eq!(std::fs::read_to_string(&session).unwrap(), "two\n");
        assert!(
            matches!(acquire(&session).unwrap(), Acquired::Busy),
            "a rename onto the session file must not drop the exclusion"
        );
        drop(held);
    }

    #[test]
    fn a_session_file_that_does_not_exist_yet_is_still_guarded() {
        // (4): two writers racing to create one path must not both win.
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("not-yet.jsonl");
        let first = acquire(&session).unwrap();
        assert!(matches!(first, Acquired::Held(_)));
        assert!(matches!(acquire(&session).unwrap(), Acquired::Busy));
        drop(first);
    }
}
