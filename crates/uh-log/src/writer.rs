//! The append-only sink file: opened on the first record, rotated by the size
//! of the live file, one `write_all` per line.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::{ENV_LOG_KEEP, ENV_LOG_MAX_BYTES, KEEP, MAX_BYTES};

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// The append-only file: opened on the first record, rotated by the size of
/// the live file, one `write_all` per line.
pub(crate) struct Writer {
    pub(crate) path: PathBuf,
    /// The open live file. The file's own length is the byte counter: every
    /// `append` reads it, so no cached total can drift from the disk.
    file: Mutex<Option<File>>,
    max_bytes: u64,
    keep: u32,
}

impl Writer {
    /// The sink with the env-configured cap and archive count.
    pub(crate) fn new(path: PathBuf) -> Self {
        let keep = u32::try_from(env_u64(ENV_LOG_KEEP, u64::from(KEEP))).unwrap_or(u32::MAX);
        Self::with_limits(path, env_u64(ENV_LOG_MAX_BYTES, MAX_BYTES), keep)
    }

    /// The sink with an explicit cap and archive count (tests, E2E seam).
    pub(crate) fn with_limits(path: PathBuf, max_bytes: u64, keep: u32) -> Self {
        Self {
            path,
            file: Mutex::new(None),
            max_bytes,
            keep,
        }
    }

    /// Append one line. Every failure is swallowed: a broken log must never
    /// break the operation being logged.
    pub(crate) fn append(&self, line: &str) {
        let Ok(mut guard) = self.file.lock() else {
            return;
        };
        if guard.is_none() && !self.open(&mut guard) {
            return;
        }
        if self.over_cap(&guard, line.len() as u64) {
            self.rotate(&mut guard);
            if !self.open(&mut guard) {
                return;
            }
        }
        let Some(file) = guard.as_ref() else {
            return;
        };
        let mut handle = file;
        let _ = handle.write_all(line.as_bytes());
    }

    /// Whether `len` more bytes would pass the cap. The live file's own length
    /// is the counter, so the first line of a freshly opened file is counted
    /// and the archives are not; an empty live file never rotates, so a record
    /// longer than the cap costs one oversized line instead of a rotation per
    /// line.
    fn over_cap(&self, guard: &Option<File>, len: u64) -> bool {
        guard.as_ref().is_some_and(|file| {
            let size = file.metadata().map_or(0, |meta| meta.len());
            size > 0 && size.saturating_add(len) > self.max_bytes
        })
    }

    /// Open the log, creating its directory. `false` when it stays closed.
    fn open(&self, guard: &mut Option<File>) -> bool {
        if let Some(parent) = self.path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                return false;
            }
        }
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            Ok(file) => {
                *guard = Some(file);
                true
            }
            Err(_) => false,
        }
    }

    /// Move the full log to the next numbered archive (`.1` newest, `.keep`
    /// oldest) and drop the one past the retention. A failed rotation keeps
    /// appending: the log is never lost, only capped.
    fn rotate(&self, guard: &mut Option<File>) {
        *guard = None;
        if self.keep == 0 {
            // No archive wanted: the live file itself is the generation that
            // goes, otherwise the empty rename range below makes the rotation
            // a no-op and the live file grows without bound after the cap.
            let _ = std::fs::remove_file(&self.path);
            return;
        }
        for index in (1..=self.keep).rev() {
            let from = self.archive(index - 1);
            let to = self.archive(index);
            if index == self.keep {
                // The oldest slot is dropped, not renamed onto.
                let _ = std::fs::remove_file(&to);
            }
            if from.exists() && std::fs::rename(&from, &to).is_err() {
                break;
            }
        }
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

/// A non-negative `u64` env override, or the default when unset or bogus.
fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(default)
}
