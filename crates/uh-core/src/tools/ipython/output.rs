//! Background-output files: caps, owner-only creation, bounded appends,
//! and orphan-directory purging.

use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicU64;

// The kernel caps every stream at `DEFAULT_MAX_OUTPUT_CHARS` (64 KiB) before
// the host sees it, so a larger advertised file cap could never be reached:
// the output file was already truncated upstream and the "full output"
// message lied. Align the advertised caps with what the runtime delivers.
// Caveat: `append_final` bypasses this cap to flush a cell's trailing result
// and traceback, so a file can end up at ~64 KiB plus that one final flush.
// The advertised cap is therefore the streamed-output cap, not a hard file
// size; the flush is bounded upstream (kernel stream + result caps).
/// One session can hold at most `MAX_PARALLEL_CELLS` such files.
pub(super) const MAX_OUTPUT_FILE_BYTES: u64 =
    crate::kernel::shared::DEFAULT_MAX_OUTPUT_CHARS as u64;
pub(super) const MAX_OUTPUT_SESSION_BYTES: u64 =
    crate::session_engine::ipython_jobs::MAX_PARALLEL_CELLS as u64 * MAX_OUTPUT_FILE_BYTES;

pub(super) fn private_file_at(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Open `path` for appending with owner-only (0o600) permissions.
///
/// The mode is set at creation time via `mode(0o600)` (subject to the
/// umask, which only clears bits) instead of a separate `chmod` syscall, so
/// the hot streaming path does not pay for an extra `open`+`chmod` pair on
/// every chunk. The path-based [`private_file_at`] (with its explicit
/// `chmod`) is kept for the final flush, which must also tighten a file an
/// earlier run left world-readable.
pub(super) fn private_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

pub(super) fn append_bounded(
    file: &mut std::fs::File,
    bytes: &[u8],
    file_len: &AtomicU64,
    session_used: &AtomicU64,
) -> bool {
    use std::sync::atomic::Ordering;
    // The per-file length and the running session total are cached by the
    // caller (a fresh output file starts at zero; the session counter is
    // seeded once from the existing files), so the caps are enforced without
    // an O(files) `read_dir` + `metadata` storm on every streamed chunk.
    let len = bytes.len() as u64;
    let new_file = file_len.fetch_add(len, Ordering::Relaxed) + len;
    let new_session = session_used.fetch_add(len, Ordering::Relaxed) + len;
    if new_file > MAX_OUTPUT_FILE_BYTES || new_session > MAX_OUTPUT_SESSION_BYTES {
        file_len.fetch_sub(len, Ordering::Relaxed);
        session_used.fetch_sub(len, Ordering::Relaxed);
        return false;
    }
    let written = file.write_all(bytes).is_ok();
    if written {
        return true;
    }
    // The write failed (or the file could not be opened): undo the reservation
    // so the cached totals keep matching the bytes that actually landed on disk.
    file_len.fetch_sub(len, Ordering::Relaxed);
    session_used.fetch_sub(len, Ordering::Relaxed);
    false
}

/// Append a cell's final flush (trailing result and traceback) to its output
/// file, ignoring the per-file output cap. The streamed stdout may already
/// have filled the file, but a failing cell's traceback must still reach the
/// file instead of being silently dropped. The flush is bounded upstream (the
/// kernel caps streams and the result), so it cannot grow the file unbounded.
pub(super) fn append_final(path: &std::path::Path, bytes: &[u8], session_used: &AtomicU64) {
    if bytes.is_empty() {
        return;
    }
    if let Ok(mut file) = private_file_at(path) {
        if file.write_all(bytes).is_ok() {
            // The trailing flush bypasses `append_bounded`'s reservation, so
            // bump the shared session total by what actually landed on disk;
            // otherwise the 1 MiB session cap drifts and is never reached.
            session_used.fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Remove background-output directories an exited session left behind.
///
/// A directory is only removed when it contains nothing but an empty
/// `ipython-output` leaf: a job with a `.out` file still owns its directory,
/// so a live session's output is never deleted. Called from engine teardown
/// and Drop, where a killed engine cannot run `kill_all` itself.
pub fn purge_orphan_output_dirs() {
    let root = std::env::temp_dir().join("unharnessed-ipython");
    let Ok(sessions) = std::fs::read_dir(&root) else {
        return;
    };
    for session in sessions.flatten() {
        let dir = session.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        let children = children.flatten().collect::<Vec<_>>();
        let output = children
            .iter()
            .find(|entry| entry.file_name() == std::ffi::OsStr::new("ipython-output"));
        if children.len() > usize::from(output.is_some())
            || !output.is_some_and(|entry| entry.path().is_dir())
        {
            continue;
        }
        let Some(output) = output else {
            // An empty session directory (the output leaf was purged by
            // `kill_all`) is an orphan too.
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        };
        let has_file = std::fs::read_dir(output.path()).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "out"))
        });
        if !has_file {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
