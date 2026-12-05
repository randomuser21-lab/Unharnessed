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
    /// that directory sync is best effort, so a filesystem that cannot sync
    /// a directory does not fail the write.
    Fsync,
}

/// Write `content` to `path` through a private temp file and a rename.
///
/// # Errors
///
/// Returns the temp-file create/write error, or the rename error when the
/// destination cannot be replaced.
pub fn atomic_write(path: &Path, content: &str, durability: Durability) -> std::io::Result<()> {
    let temp = PathBuf::from(format!("{}.tmp{}", path.display(), std::process::id()));
    {
        let mut options = fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp)?;
        file.write_all(content.as_bytes())?;
        if durability == Durability::Fsync {
            file.sync_all()?;
        }
    }
    crate::platform::rename_onto(&temp, path)?;
    if durability == Durability::Fsync {
        // Without this the fsynced temp inode can be lost on a hard crash
        // even though its bytes were flushed before the rename.
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
        }
    }
    Ok(())
}
