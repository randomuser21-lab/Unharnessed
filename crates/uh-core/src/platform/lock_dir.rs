//! Cross-process directory locks, byte-compatible with the TS product's
//! `proper-lockfile` 4.1.2 convention.
//!
//! The TS product (auth.json, settings.json, cron state, session-lease
//! guards) locks a file by creating an EMPTY DIRECTORY at `{file}.lock`,
//! bumping its mtime, and removing the directory on release. Staleness is
//! judged from that mtime alone - there is no pid or owner file. A regular
//! file at the lock path is not a valid lock in this protocol; it is removed
//! on acquisition (older Rust builds left flock files there, which broke TS
//! startup with ENOTDIR).
//!
//! Held locks are expected to be short (read-modify-write of one small JSON
//! document); long holds rely on the caller re-checking, as in the TS
//! product, whose sync lock keeps its mtime fresh via an unref'd timer.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

/// Minimum staleness threshold, like proper-lockfile's floor.
const MIN_STALE: Duration = Duration::from_secs(2);

/// The mtime bump proper-lockfile's precision probe writes: the next whole
/// second plus 5ms, so a millisecond-precision filesystem records a time
/// that is "not on the second".
fn probe_mtime() -> (i64, i64) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or_default(|duration| duration.as_millis() as i64);
    let seconds = (now_ms + 999).div_euclid(1000);
    (seconds, 5_000_000)
}

// The `libc::timespec` field names are the syscall's own vocabulary -
// the struct-literal shorthand below is the point of the params.
#[allow(clippy::similar_names)]
fn set_mtime(path: &Path, tv_sec: i64, tv_nsec: i64) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    // Lock paths come from agent-dir joins, but keep the NUL case an error
    // instead of truncating the path inside libc.
    let path_c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let times = [
        libc::timespec { tv_sec, tv_nsec },
        libc::timespec { tv_sec, tv_nsec },
    ];
    // Relative lock paths (a relative agent dir) resolve against the
    // process cwd through AT_FDCWD.
    let result = unsafe { libc::utimensat(libc::AT_FDCWD, path_c.as_ptr(), times.as_ptr(), 0) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// An exclusive cross-process lock on `{path}.lock`, released on drop by
/// removing the directory it created.
#[derive(Debug)]
pub struct LockDir {
    path: PathBuf,
    /// `(device, inode)` of the directory this guard created: a lock
    /// reclaimed and re-created by another process has another identity and
    /// is not ours to remove (the mtime alone cannot tell a takeover from a
    /// refreshed hold).
    identity: (u64, u64),
    /// The mtime this guard last wrote, as the filesystem recorded it. A
    /// different value at release means another holder touched the lock
    /// since: removing it would delete theirs.
    mtime: Mutex<(i64, i64)>,
}

/// The error of an operation on a lock another process took over.
fn taken_over(path: &Path) -> io::Error {
    io::Error::other(format!("lock was taken over: {}", path.display()))
}

impl LockDir {
    /// Lock path for the guarded file.
    #[must_use]
    pub fn path_for(file: &Path) -> PathBuf {
        let mut path = file.as_os_str().to_os_string();
        path.push(".lock");
        PathBuf::from(path)
    }

    /// Acquire exclusively: create `{file}.lock` as an empty directory and
    /// bump its mtime. A fresh lock held by another process surfaces as
    /// [`io::ErrorKind::WouldBlock`] (the TS protocol's ELOCKED); callers
    /// own retry policy. A lock older than `stale_after` is removed and
    /// retried once, so a crashed holder cannot wedge the file.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::WouldBlock`] when a fresh lock is held by
    /// another process, and any underlying I/O error (missing parent,
    /// permissions, stale-reclaim failures) as-is.
    pub fn acquire(file: &Path, stale_after: Duration) -> io::Result<Self> {
        let started = std::time::Instant::now();
        let result = Self::acquire_inner(file, stale_after);
        let wait_ms = started.elapsed().as_millis() as u64;
        match &result {
            Ok(_) => tracing::debug!(event = "lock_acquire", path = %file.display(), wait_ms),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => tracing::debug!(
                event = "lock_acquire",
                path = %file.display(),
                wait_ms,
                outcome = "contended"
            ),
            Err(error) => tracing::warn!(
                event = "lock_acquire",
                path = %file.display(),
                wait_ms,
                error = %error
            ),
        }
        result
    }

    fn acquire_inner(file: &Path, stale_after: Duration) -> io::Result<Self> {
        let path = Self::path_for(file);
        let stale_after = stale_after.max(MIN_STALE);
        match Self::create(&path) {
            Ok(guard) => Ok(guard),
            // Only an existing path is a lock collision; any other failure
            // (missing parent, permissions) is a real error, like the TS
            // protocol's non-EEXIST path - never masked as contention.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Self::judge_and_reclaim(&path, stale_after)?;
                // The judge path removed (or raced away) the incumbent: one
                // fresh attempt; a reappearing rival is contention.
                match Self::create(&path) {
                    Ok(guard) => Ok(guard),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!("Lock file is already being held: {}", path.display()),
                        ))
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// The mkdir is the acquisition signal: EEXIST is the only collision.
    fn create(path: &Path) -> io::Result<Self> {
        fs::create_dir(path)?;
        let created = Self::adopt(path);
        if created.is_err() {
            // Never leave a lock artifact behind a failed probe.
            let _ = fs::remove_dir(path);
        }
        created
    }

    /// Record the identity and mtime of the directory just created, after
    /// writing the freshness probe.
    fn adopt(path: &Path) -> io::Result<Self> {
        let (sec, nanos) = probe_mtime();
        set_mtime(path, sec, nanos)?;
        let metadata = fs::symlink_metadata(path)?;
        Ok(LockDir {
            path: path.to_path_buf(),
            identity: (metadata.dev(), metadata.ino()),
            mtime: Mutex::new((metadata.mtime(), metadata.mtime_nsec())),
        })
    }

    /// Bump the lock's mtime so a long hold (a paused or swapped-out holder)
    /// is not judged stale, and fail when the directory is no longer the one
    /// this guard created. Call it before each write under the lock.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the lock directory is gone, or an error
    /// when another process took it over.
    pub fn refresh(&self) -> io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if (metadata.dev(), metadata.ino()) != self.identity {
            return Err(taken_over(&self.path));
        }
        let (sec, nanos) = probe_mtime();
        set_mtime(&self.path, sec, nanos)?;
        let metadata = fs::symlink_metadata(&self.path)?;
        // Re-check: a takeover between the first stat and the bump must not
        // be recorded as ours.
        if (metadata.dev(), metadata.ino()) != self.identity {
            return Err(taken_over(&self.path));
        }
        *self.mtime.lock().unwrap_or_else(PoisonError::into_inner) =
            (metadata.mtime(), metadata.mtime_nsec());
        Ok(())
    }

    /// Whether the lock directory is still the one this guard created: same
    /// identity, and an mtime this guard wrote (a reclaimed lock may reuse the
    /// inode, but not its mtime).
    #[must_use]
    pub fn still_held(&self) -> bool {
        let expected = *self.mtime.lock().unwrap_or_else(PoisonError::into_inner);
        fs::symlink_metadata(&self.path).is_ok_and(|metadata| {
            (metadata.dev(), metadata.ino()) == self.identity
                && (metadata.mtime(), metadata.mtime_nsec()) == expected
        })
    }

    /// Decide the fate of an incumbent at `path`. Returns only when the
    /// incumbent was removed (or vanished) and acquisition may be retried;
    /// surfaces `WouldBlock` while a live or not-yet-stale lock holds it.
    fn judge_and_reclaim(path: &Path, stale_after: Duration) -> io::Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            // Removed meanwhile: retry the create.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if metadata.is_file() {
            // A regular file is not a lock in this protocol (a pre-compat
            // Rust build or foreign artifact): remove it and retry - but
            // only when no live flock holder guards it, so a concurrently
            // running pre-compat binary is not clobbered mid-write.
            if Self::legacy_flock_held(path) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("Lock file is already being held: {}", path.display()),
                ));
            }
            match fs::remove_file(path) {
                Ok(()) => return Ok(()),
                // A racing reclaim removed it first: retry the create.
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            }
        }
        if metadata.is_dir() {
            let modified = metadata.modified()?;
            let age = std::time::SystemTime::now()
                .duration_since(modified)
                .unwrap_or_default();
            if age > stale_after {
                // Stale: remove and let the caller retry.
                match fs::remove_dir(path) {
                    Ok(()) => return Ok(()),
                    // A racing holder released it first.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
        }
        // Live lock: contention.
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            format!("Lock file is already being held: {}", path.display()),
        ))
    }

    /// True while another process holds the pre-compat flock on a legacy
    /// lock FILE. Its absence (or an unopenable path) means nobody guards
    /// it, so the artifact can be reclaimed safely.
    fn legacy_flock_held(path: &Path) -> bool {
        use std::os::unix::io::AsRawFd;
        let Ok(file) = fs::OpenOptions::new().write(true).open(path) else {
            return false;
        };
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
            && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock)
    }

    /// Release: remove the lock directory this guard created. A missing
    /// directory means someone else already reclaimed it (e.g. a stale
    /// takeover) - matching the TS release, which tolerates ENOENT. A
    /// directory whose identity or mtime is no longer ours belongs to a new
    /// holder and is left alone. Other failures are surfaced to the trace
    /// log; `Drop` cannot propagate.
    pub fn release(&self) {
        let metadata = match fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(
                    event = "lock_release",
                    path = %self.path.display(),
                    "failed to release lock: {error}"
                );
                return;
            }
        };
        if (metadata.dev(), metadata.ino()) != self.identity {
            tracing::warn!(
                event = "lock_release",
                path = %self.path.display(),
                "lock was taken over; not removing it"
            );
            return;
        }
        // TOCTOU: re-read right before the removal. A different mtime means
        // another holder refreshed or re-created the lock since this guard
        // last wrote it; removing it would delete theirs.
        let expected = *self.mtime.lock().unwrap_or_else(PoisonError::into_inner);
        match fs::symlink_metadata(&self.path) {
            Ok(metadata)
                if (metadata.dev(), metadata.ino()) == self.identity
                    && (metadata.mtime(), metadata.mtime_nsec()) == expected => {}
            Ok(_) => {
                tracing::warn!(
                    event = "lock_release",
                    path = %self.path.display(),
                    "lock changed since it was acquired; not removing it"
                );
                return;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(
                    event = "lock_release",
                    path = %self.path.display(),
                    "failed to release lock: {error}"
                );
                return;
            }
        }
        match fs::remove_dir(&self.path) {
            Ok(()) => tracing::debug!(event = "lock_release", path = %self.path.display()),
            // Released by someone else first: the TS release tolerates it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                event = "lock_release",
                path = %self.path.display(),
                "failed to release lock: {error}"
            ),
        }
    }
}

impl Drop for LockDir {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lock_of(file: &Path) -> PathBuf {
        LockDir::path_for(file)
    }

    #[test]
    fn lock_is_an_empty_directory_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, "{}").unwrap();
        {
            let _guard = LockDir::acquire(&file, MIN_STALE).unwrap();
            let path = lock_of(&file);
            let metadata = std::fs::metadata(&path).unwrap();
            assert!(metadata.is_dir(), "lock must be a directory");
            assert!(std::fs::read_dir(&path).unwrap().next().is_none());
        }
        assert!(!lock_of(&file).exists(), "release removes the directory");
    }

    #[test]
    fn mtime_matches_the_proper_lockfile_probe_shape() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, "{}").unwrap();
        let _guard = LockDir::acquire(&file, MIN_STALE).unwrap();
        let modified = std::fs::metadata(lock_of(&file))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        // Ceil to the next second plus 5ms, so millisecond-precision
        // filesystems never record a time "on the second".
        assert_eq!(modified.as_millis() % 1000, 5);
        assert!(
            modified.as_millis()
                >= std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
        );
    }

    #[test]
    fn second_acquire_reports_contention() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        std::fs::write(&file, "{}").unwrap();
        let _guard = LockDir::acquire(&file, MIN_STALE).unwrap();
        let error = LockDir::acquire(&file, MIN_STALE).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn stale_lock_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, "{}").unwrap();
        let stale = lock_of(&file);
        std::fs::create_dir(&stale).unwrap();
        // Age it past the staleness threshold.
        set_mtime(&stale, 1, 0).unwrap();
        let guard = LockDir::acquire(&file, MIN_STALE).unwrap();
        let metadata = std::fs::metadata(&stale).unwrap();
        assert!(metadata.is_dir());
        drop(guard);
        assert!(!stale.exists());
    }

    /// How it can fail: a lock reclaimed and re-created by another process
    /// (a different directory) is refreshed or removed by the old guard,
    /// clobbering the new holder.
    #[test]
    fn a_taken_over_lock_is_neither_refreshed_nor_released() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, "{}").unwrap();
        let guard = LockDir::acquire(&file, MIN_STALE).unwrap();
        // Replace the lock directory with another one (a different inode),
        // as a stale takeover does.
        let takeover = dir.path().join("takeover");
        std::fs::create_dir(&takeover).unwrap();
        std::fs::rename(&takeover, lock_of(&file)).unwrap();
        assert!(!guard.still_held());
        assert!(guard.refresh().is_err());
        drop(guard);
        assert!(
            lock_of(&file).exists(),
            "the new holder's lock must survive the old guard's drop"
        );
        std::fs::remove_dir(lock_of(&file)).unwrap();
    }

    /// How it can fail: a long hold (paused, swapped out) is judged stale
    /// because nothing renews its mtime.
    #[test]
    fn refresh_renews_a_long_hold() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, "{}").unwrap();
        let guard = LockDir::acquire(&file, MIN_STALE).unwrap();
        // Age the lock as a long pause would, then renew it.
        set_mtime(&lock_of(&file), 1, 0).unwrap();
        guard.refresh().unwrap();
        let metadata = std::fs::metadata(lock_of(&file)).unwrap();
        assert!(
            metadata.mtime() > 1,
            "refresh must move the mtime past the aged value"
        );
        assert!(guard.still_held(), "the refreshed lock is still ours");
    }

    #[test]
    fn legacy_lock_file_is_removed_not_choked_on() {
        // A pre-compat Rust build left flock FILES at the lock path; the TS
        // product rmdir()s them and dies with ENOTDIR. Acquision must heal
        // the artifact instead of failing.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, "{}").unwrap();
        std::fs::write(lock_of(&file), "legacy flock artifact").unwrap();
        let guard = LockDir::acquire(&file, MIN_STALE).unwrap();
        assert!(std::fs::metadata(lock_of(&file)).unwrap().is_dir());
        drop(guard);
        assert!(!lock_of(&file).exists());
    }
}
