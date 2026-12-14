//! The append-only sink file: opened on the first record, rotated by the size
//! of the live file, one `write_all` per line.
//!
//! Durability is best effort, on purpose. Each line is one unbuffered
//! `write_all` to the kernel, so a panic or a normal return loses nothing the
//! sink had already accepted - but nothing is `fsync`ed, no `Drop` runs and
//! there is no flush at exit: a power loss can lose the tail of the file, and a
//! rename that never reached the disk. That matches a `RollingFileAppender`
//! (whose `flush` on a `File` is a no-op) and is the trade a diagnostic log
//! wants, not an oversight to "fix" by adding a `BufWriter` later.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::{ENV_LOG_KEEP, ENV_LOG_MAX_BYTES, KEEP, MAX_BYTES, MAX_KEEP};

/// How often one append reopens and relocks when a peer process rotated the log
/// between our `open()` and our lock.
const LOCK_ATTEMPTS: u32 = 4;

/// Appends skipped before an `open()` that failed is retried: a read-only or
/// missing log directory must not cost `create_dir_all` + `open` per event.
const OPEN_BACKOFF: u32 = 64;

/// Appends skipped before a rotation that failed is retried: a rotation that
/// cannot rename (a directory in the way, a read-only archive) used to pay the
/// whole chain per line.
const ROTATE_BACKOFF: u32 = 64;

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// The outcome of one non-blocking lock attempt on the live file.
enum LockOutcome {
    /// Lock held and the descriptor is still the live path.
    Locked,
    /// A peer rotated the live file away from under our descriptor.
    Rotated,
    /// A peer holds the lock right now (or the lock call failed): the
    /// caller drops the line instead of blocking.
    Blocked,
}

/// What only the sink mutex may touch.
struct Sink {
    /// The live file, `None` until the first append, after a write failure and
    /// after every rotation.
    live: Option<File>,
    /// Appends left before a failed `open()` is attempted again.
    open_backoff: u32,
    /// Appends left before a failed rotation is attempted again.
    rotate_backoff: u32,
}

/// The append-only file: opened on the first record, rotated by the size of
/// the live file, one `write_all` per line.
pub(crate) struct Writer {
    pub(crate) path: PathBuf,
    /// The live file and its backoff latches, only touched with this mutex
    /// held. The file's own length is the byte counter: every `append` reads
    /// it, so no cached total can drift from the disk (or from a peer process).
    state: Mutex<Sink>,
    max_bytes: u64,
    keep: u32,
    /// Lines dropped by an `open`, rotation or write failure.
    lost: AtomicU64,
}

impl Writer {
    /// The sink with the env-configured cap and archive count.
    pub(crate) fn new(path: PathBuf) -> Self {
        let keep = keep_from_env(env_u64(ENV_LOG_KEEP, u64::from(KEEP)));
        Self::with_limits(path, env_u64(ENV_LOG_MAX_BYTES, MAX_BYTES), keep)
    }

    /// The sink with an explicit cap and archive count (tests, E2E seam).
    pub(crate) fn with_limits(path: PathBuf, max_bytes: u64, keep: u32) -> Self {
        Self {
            path,
            state: Mutex::new(Sink {
                live: None,
                open_backoff: 0,
                rotate_backoff: 0,
            }),
            max_bytes,
            keep: keep.min(MAX_KEEP),
            lost: AtomicU64::new(0),
        }
    }

    /// Append one line. Every failure is swallowed: a broken log must never
    /// break the operation being logged.
    pub(crate) fn append(&self, line: &str) {
        // A panic under the lock (the filesystem calls are the only code that
        // can panic there) used to poison the mutex and switch the whole sink
        // off for the rest of the process: recover the guard and keep logging.
        let mut sink = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.append_locked(&mut sink, line) {
            self.lost.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// One append under the process mutex and the advisory file lock. `false`
    /// when the line was dropped.
    fn append_locked(&self, sink: &mut Sink, line: &str) -> bool {
        if sink.live.is_none() && sink.open_backoff > 0 {
            // The last `open()` failed: skip the retry for a while instead of
            // paying a `create_dir_all` plus an `open` on every event.
            sink.open_backoff -= 1;
            return false;
        }
        for _ in 0..LOCK_ATTEMPTS {
            if !self.open(sink) {
                sink.open_backoff = OPEN_BACKOFF;
                return false;
            }
            sink.open_backoff = 0;
            // The TUI and the ACP child it spawns are the same binary with the
            // same agent directory, so two processes append here: the lock
            // keeps their writes and their rotations apart.
            match self.lock_live(sink) {
                LockOutcome::Locked => {}
                LockOutcome::Rotated => {
                    // A peer rotated the file away from under our descriptor.
                    sink.live = None;
                    continue;
                }
                LockOutcome::Blocked => {
                    // A peer holds the lock (possibly stopped mid-append):
                    // drop this line (counted as lost by `append`) instead
                    // of blocking the emitting thread under the sink mutex.
                    return false;
                }
            }
            if self.over_cap(sink, line.len() as u64) {
                if sink.rotate_backoff == 0 {
                    let rotated = self.rotate(sink);
                    sink.rotate_backoff = if rotated { 0 } else { ROTATE_BACKOFF };
                    // The rotation closed the live file whether it renamed
                    // anything or not: the next attempt reopens and relocks.
                    continue;
                }
                // A rotation just failed: keep appending (the log is never
                // lost) and retry the chain in `ROTATE_BACKOFF` events.
                sink.rotate_backoff -= 1;
            }
            let Some(file) = sink.live.as_mut() else {
                return false;
            };
            let wrote = write_line(file, line);
            // The advisory lock must never outlive the append: a peer would
            // wait on it until this process exits.
            let _ = file.unlock();
            if !wrote {
                // A failed write may have left a partial record (a full disk
                // cuts mid-line) and the descriptor may be dead: drop it so the
                // next append reopens, and count the line instead of losing it
                // silently.
                sink.live = None;
            }
            return wrote;
        }
        false
    }

    /// The lines this sink dropped: an unwritable directory, a full disk, a
    /// failed rotation. Zero while every event landed.
    pub(crate) fn lost_lines(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Try to take the exclusive advisory lock on the live file and confirm
    /// the descriptor is still the path. Never blocks: a peer process stopped
    /// mid-append (SIGSTOP) holds the flock indefinitely, and waiting on it
    /// under the sink mutex would hang every tracing caller in this process,
    /// including the agent loop. `Blocked` drops the line (counted lost);
    /// `Rotated` means a peer moved the file since we opened it (appending
    /// to the archive would hide the line from every reader of the
    /// directory), so the caller reopens.
    fn lock_live(&self, sink: &mut Sink) -> LockOutcome {
        let Some(live) = sink.live.as_ref() else {
            return LockOutcome::Rotated;
        };
        match live.try_lock() {
            Ok(()) => {
                if is_live(&self.path, live) {
                    LockOutcome::Locked
                } else {
                    let _ = live.unlock();
                    LockOutcome::Rotated
                }
            }
            Err(std::fs::TryLockError::WouldBlock) => LockOutcome::Blocked,
            Err(std::fs::TryLockError::Error(_)) => LockOutcome::Blocked,
        }
    }

    /// Whether `len` more bytes would pass the cap. The live file's own length
    /// is the counter, so the first line of a freshly opened file is counted
    /// and the archives are not; an empty live file never rotates, so a record
    /// longer than the cap costs one oversized line instead of a rotation per
    /// line.
    fn over_cap(&self, sink: &Sink, len: u64) -> bool {
        sink.live.as_ref().is_some_and(|file| {
            let size = file.metadata().map_or(0, |meta| meta.len());
            size > 0 && size.saturating_add(len) > self.max_bytes
        })
    }

    /// Open the log, creating its directory. `false` when it stays closed, and
    /// a no-op when it is already open.
    fn open(&self, sink: &mut Sink) -> bool {
        if sink.live.is_some() {
            return true;
        }
        if let Some(parent) = self.path.parent() {
            // The entries carry tool paths and arguments: owner-only, whatever
            // the umask says.
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            if builder.create(parent).is_err() {
                return false;
            }
        }
        // Refuse a pre-planted symlink (or non-regular file) at the live
        // path: following it would append harness records to whatever it
        // points at. `symlink_metadata` inspects the link itself instead
        // of its target.
        if let Ok(meta) = std::fs::symlink_metadata(&self.path) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return false;
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        // `mode` only applies to the creation; an existing file keeps its own.
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&self.path) {
            Ok(file) => {
                // Confirm the descriptor we just opened is still the
                // regular file the path names (not a symlink swapped in
                // after the check above): dev+ino from `symlink_metadata`
                // describe the path entry itself, never a link target.
                let opened = file.metadata();
                let current = std::fs::symlink_metadata(&self.path);
                match (opened, current) {
                    (Ok(opened), Ok(current))
                        if opened.dev() == current.dev()
                            && opened.ino() == current.ino()
                            && current.is_file() =>
                    {
                        sink.live = Some(file);
                        self.purge();
                        true
                    }
                    _ => false,
                }
            }
            Err(_) => false,
        }
    }

    /// Remove the archives past the retention: a `keep` lowered between two
    /// runs used to leave `.3`..`.5` on disk for the lifetime of the machine,
    /// so `(keep + 1) X cap` was not a real disk bound.
    fn purge(&self) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        let Some(name) = self.path.file_name().and_then(|name| name.to_str()) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let file = entry.file_name();
            let index = file
                .to_str()
                .and_then(|file| file.strip_prefix(name))
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.parse::<u32>().ok());
            if index.is_some_and(|index| index > self.keep) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Move the full log to the next numbered archive (`.1` newest, `.keep`
    /// oldest) and drop the one past the retention. `false` when a rename
    /// failed and the chain is only partly shifted: the caller keeps appending
    /// (the log is never lost) and backs off before trying the chain again.
    fn rotate(&self, sink: &mut Sink) -> bool {
        sink.live = None;
        if self.keep == 0 {
            // No archive wanted: the live file itself is the generation that
            // goes, otherwise the empty rename range below makes the rotation
            // a no-op and the live file grows without bound after the cap.
            return std::fs::remove_file(&self.path).map_or_else(
                |error| error.kind() == std::io::ErrorKind::NotFound,
                |()| true,
            );
        }
        for index in (1..=self.keep).rev() {
            let from = self.archive(index - 1);
            let to = self.archive(index);
            if index == self.keep {
                // The oldest slot is dropped, not renamed onto.
                let _ = std::fs::remove_file(&to);
            }
            if from.exists() && std::fs::rename(&from, &to).is_err() {
                return false;
            }
        }
        true
    }

    /// The archive path for a generation: `harness.jsonl.1` .. `.keep`, and
    /// `harness.jsonl.0` for the live file.
    fn archive(&self, index: u32) -> PathBuf {
        if index == 0 {
            return self.path.clone();
        }
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }
}

/// Whether the open descriptor is still the file the path names.
fn is_live(path: &Path, live: &File) -> bool {
    // `symlink_metadata`, not `metadata`: a symlink planted at the path
    // must not make some other file look like our live descriptor.
    let (Ok(opened), Ok(current)) = (live.metadata(), std::fs::symlink_metadata(path)) else {
        return false;
    };
    opened.dev() == current.dev() && opened.ino() == current.ino()
}

/// One line, and on failure one newline so a partial record cannot swallow the
/// next one. `false` when the write failed.
fn write_line(file: &mut File, line: &str) -> bool {
    if file.write_all(line.as_bytes()).is_ok() {
        return true;
    }
    let _ = file.write_all(b"\n");
    false
}

/// The archive count an env value asks for: the default when it does not fit a
/// `u32`, and clamped to `MAX_KEEP` otherwise, so the rotation loop stays
/// bounded whatever the environment says.
pub(crate) fn keep_from_env(value: u64) -> u32 {
    u32::try_from(value).map_or(KEEP, |keep| keep.min(MAX_KEEP))
}

/// A non-negative `u64` env override, or the default when unset or bogus.
pub(crate) fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(default)
}
