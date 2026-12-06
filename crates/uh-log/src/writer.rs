//! The append-only sink file: opened on the first record, rotated by the byte
//! counter, one `write_all` per line.

use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::{ENV_LOG_KEEP, ENV_LOG_MAX_ARCHIVES, ENV_LOG_MAX_BYTES, KEEP, MAX_BYTES};

// ---------------------------------------------------------------------------
// Sink
// ---------------------------------------------------------------------------

/// The append-only file: opened on the first record, rotated by the byte
/// counter, one `write_all` per line.
pub(crate) struct Writer {
    pub(crate) path: PathBuf,
    file: Mutex<Option<Arc<File>>>,
    bytes: AtomicU64,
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
            bytes: AtomicU64::new(0),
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
        let len = line.len() as u64;
        if self.bytes.fetch_add(len, Ordering::Relaxed) + len > self.max_bytes {
            self.rotate(&mut guard);
        }
        if guard.is_none() && !self.open(&mut guard) {
            return;
        }
        let Some(file) = guard.as_ref() else {
            return;
        };
        let mut handle = &**file;
        let _ = handle.write_all(line.as_bytes());
    }

    /// Open the log, creating its directory. `false` when it stays closed.
    fn open(&self, guard: &mut Option<Arc<File>>) -> bool {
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
                let size = file.metadata().map_or(0, |meta| meta.len());
                *guard = Some(Arc::new(file));
                // A restart must not re-rotate the archives it inherits: the
                // counter resumes at the size the archives already occupy,
                // capped so a huge history cannot delay the first rotation
                // forever.
                let archives = env_u64(ENV_LOG_MAX_ARCHIVES, u64::from(self.keep));
                let mut inherited: u64 = 0;
                for index in 1..=archives {
                    let Some(slot) = u32::try_from(index).ok() else {
                        break;
                    };
                    inherited = inherited.saturating_add(
                        std::fs::metadata(self.archive(slot)).map_or(0, |meta| meta.len()),
                    );
                }
                self.bytes.store(
                    size.saturating_add(inherited).min(self.max_bytes),
                    Ordering::Relaxed,
                );
                true
            }
            Err(_) => false,
        }
    }

    /// Move the full log to the next numbered archive (`.1` newest, `.keep`
    /// oldest) and drop the one past the retention. A failed rotation keeps
    /// appending: the log is never lost, only capped.
    fn rotate(&self, guard: &mut Option<Arc<File>>) {
        *guard = None;
        for index in (1..=self.keep).rev() {
            let from = self.archive(index - 1);
            let to = self.archive(index);
            if index == self.keep {
                // The oldest slot is dropped, not renamed onto: the rename
                // fails on Windows when the destination exists.
                let _ = std::fs::remove_file(&to);
            }
            if from.exists() && std::fs::rename(&from, &to).is_err() {
                break;
            }
        }
        self.bytes.store(0, Ordering::Relaxed);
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
