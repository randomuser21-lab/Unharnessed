//! Cross-process bootstrap lock for the kernel venv, ported from
//! `utils/dir-lock.ts`: a `link(2)`-published lock file whose owner is a
//! live pid; stale locks are renamed aside, verified, then reclaimed.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::venv::{
    BOOTSTRAP_LOCK_NAME, BOOTSTRAP_LOCK_RETRY_MAX_MS, BOOTSTRAP_LOCK_RETRY_MS,
    BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS,
};

/// A `link(2)`-published lock file: born with owner content, EEXIST the only
/// collision signal; stale locks are renamed aside, verified, then reclaimed.
/// Ported from `utils/dir-lock.ts`.
pub(crate) enum DirLockAttempt {
    Acquired,
    Busy,
}

fn strict_pid(raw: Option<&str>) -> Option<u32> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let parsed: u32 = trimmed.parse().ok()?;
    (parsed > 0).then_some(parsed)
}

fn try_acquire_dir_lock(lock_path: &Path) -> anyhow::Result<DirLockAttempt> {
    std::fs::create_dir_all(lock_path.parent().unwrap_or(Path::new("/")))?;
    let token = format!("{}-{}", std::process::id(), uuid::Uuid::new_v4());
    let temp_path = lock_path.with_file_name(format!(
        "{}.candidate-{}",
        lock_path.file_name().unwrap_or_default().to_string_lossy(),
        token
    ));
    {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        crate::platform::perms::set_private_mode(&mut options);
        let mut file = options.open(&temp_path)?;
        writeln!(file, "{}", std::process::id())?;
    }
    // The primary signal: link() publishing the candidate under the lock path.
    if std::fs::hard_link(&temp_path, lock_path).is_ok() {
        let _ = std::fs::remove_file(&temp_path);
        return Ok(DirLockAttempt::Acquired);
    }
    // Judge the incumbent: dead owner (or no owner readable) means stale.
    let judge = match std::fs::read_to_string(lock_path) {
        Ok(raw) => strict_pid(Some(&raw)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&temp_path);
            return Ok(DirLockAttempt::Busy);
        }
        Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => {
            // Legacy directory lock from the old protocol.
            let pid_file = lock_path.join("pid");
            match std::fs::read_to_string(pid_file) {
                Ok(raw) => strict_pid(Some(&raw)),
                Err(_) => None,
            }
        }
        Err(_) => None,
    };
    let stale = match judge {
        None => lock_missing_pid_is_stale(lock_path),
        Some(pid) => !crate::platform::process::pid_exists(pid),
    };
    let result = if stale {
        let aside_path = lock_path.with_file_name(format!(
            "{}.stale-{}",
            lock_path.file_name().unwrap_or_default().to_string_lossy(),
            token
        ));
        match std::fs::rename(lock_path, &aside_path) {
            Ok(()) => {
                let _ = std::fs::remove_file(&aside_path);
                DirLockAttempt::Busy
            }
            Err(_) => DirLockAttempt::Busy,
        }
    } else {
        DirLockAttempt::Busy
    };
    let _ = std::fs::remove_file(&temp_path);
    Ok(result)
}

fn lock_missing_pid_is_stale(lock_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(lock_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    std::time::SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age.as_millis() as u64 > BOOTSTRAP_LOCK_STALE_WITHOUT_PID_MS)
}

/// Ceiling on the cross-process wait: a live-but-wedged owner, or a recycled
/// pid that keeps the lock looking fresh, must not block the bootstrap forever.
const BOOTSTRAP_LOCK_WAIT_TIMEOUT_MS: u64 = 30 * 60 * 1000;

/// Serialize concurrent bootstraps across processes on the same venv.
pub(crate) async fn acquire_bootstrap_lock(venv: &Path) -> anyhow::Result<impl Drop> {
    let lock_dir = venv.with_file_name(format!(
        "{}{}",
        venv.file_name().unwrap_or_default().to_string_lossy(),
        BOOTSTRAP_LOCK_NAME
    ));
    std::fs::create_dir_all(lock_dir.parent().unwrap_or(Path::new("/")))?;
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(BOOTSTRAP_LOCK_WAIT_TIMEOUT_MS);
    // Exponential backoff: start tight (10ms) so a lock freed moments ago is
    // taken quickly, then double up to a 1s cap so a long wait costs ~1800
    // wakeups instead of 18000, while the overall timeout is unchanged.
    let mut backoff_ms = BOOTSTRAP_LOCK_RETRY_MS;
    loop {
        match try_acquire_dir_lock(&lock_dir)? {
            DirLockAttempt::Acquired => {
                struct Guard(PathBuf);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_file(&self.0);
                    }
                }
                return Ok(Guard(lock_dir));
            }
            DirLockAttempt::Busy => {
                if std::time::Instant::now() >= deadline {
                    return Err(anyhow::anyhow!(
                        "kernel bootstrap lock at {} stayed busy for {BOOTSTRAP_LOCK_WAIT_TIMEOUT_MS}ms",
                        lock_dir.display()
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(BOOTSTRAP_LOCK_RETRY_MAX_MS);
            }
        }
    }
}
