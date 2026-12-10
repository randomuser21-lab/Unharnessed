//! Atomic file replacement: private temp file + rename onto the destination
//! (the `writeFileAtomicSync` shape; the win32 destination-busy retry rides
//! along in `rename_onto`), with an explicit durability contract.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// How durable the replacement is across a hard crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// The TS default (`writeFileAtomicSync` without `options.fsync`): no
    /// fsync. The atomic rename still means a reader never sees a torn file;
    /// a hard crash leaves either the previous file (before the rename) or
    /// the new file (after it).
    TsDefault,
    /// Fsync the temp before the rename and the parent directory after it.
    /// The rename itself is only durable once the directory entry is synced;
    /// a failed directory sync is therefore returned as an error (and logged),
    /// never silently discarded - claiming `Fsync` durability while the
    /// rename may vanish in a crash would be false.
    Fsync,
}

/// Write `content` to `path` through a private temp file and a rename.
///
/// # Errors
///
/// Returns the temp-file create/write error, or the rename error when the
/// destination cannot be replaced. With [`Durability::Fsync`] on Unix it
/// also returns the parent-directory open/sync error after the rename: the
/// new file is in place, but its rename is not known to be durable.
pub fn atomic_write(path: &Path, content: &str, durability: Durability) -> std::io::Result<()> {
    // One temp per writer: a pid-only name lets two threads of this process
    // truncate each other's temp and publish a torn document (`models.json`
    // has no process lock). `create_new` turns a collision into an error
    // instead of a silent overwrite.
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = PathBuf::from(format!(
        "{}.{}-{}.tmp",
        path.display(),
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        file.write_all(content.as_bytes())?;
        if durability == Durability::Fsync {
            file.sync_all()?;
        }
    }
    // Tighten the temp before it is published: the rename preserves the
    // temp's mode/ACLs, so restricting only the destination afterwards
    // would leave an exposure window (and on Windows the temp - hence the
    // destination - would otherwise keep the parent directory's inherited
    // ACLs, since `set_private_mode` is Unix-only). On failure the temp
    // holds the full new content, so it is removed rather than left
    // behind next to the destination.
    if let Err(error) = crate::platform::perms::restrict_file(&temp) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    crate::platform::rename_onto(&temp, path)?;
    if durability == Durability::Fsync {
        // Without this the fsynced temp inode can be lost on a hard crash
        // even though its bytes were flushed before the rename.
        #[cfg(unix)]
        sync_parent_dir(path)?;
    }
    Ok(())
}

/// Fsync `path`'s parent directory so the preceding rename is durable.
///
/// A failed open or sync is logged and returned, not discarded: the rename
/// has already landed, so success must not be reported for a write whose
/// directory entry may not survive a crash. (A `syncfs` fallback was
/// considered and rejected: it flushes the whole filesystem - including
/// unrelated writers - to paper over a per-directory failure that callers
/// such as the session rewrite already retry on their next flush.)
///
/// # Errors
///
/// Returns the parent-directory open or `sync_all` error.
#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    // A bare filename has an empty parent; its directory is the cwd.
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        Some(_) => Path::new("."),
        None => return Ok(()),
    };
    let sync_result = fs::File::open(parent).and_then(|dir| dir.sync_all());
    if let Err(error) = sync_result {
        tracing::error!(
            event = "atomic_write_dir_sync_failed",
            path = %path.display(),
            parent = %parent.display(),
            %error,
            "parent directory sync failed after rename; rename may not be durable"
        );
        return Err(error);
    }
    Ok(())
}
