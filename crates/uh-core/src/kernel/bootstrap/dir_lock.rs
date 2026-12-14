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
    Acquired(Option<(u64, u64)>),
    Busy,
}

/// The lock file's `(dev, ino)` identity at acquisition time. A successor
/// lock published after ours was reclaimed is a different file, so the
/// guard's drop can tell "still mine" from "a successor's" by identity
/// alone — the pid in the content cannot (it is the same pid for every
/// lock this process ever takes).
fn lock_identity_of(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn identity_is_current(recorded: Option<(u64, u64)>, current: Option<(u64, u64)>) -> bool {
    matches!((recorded, current), (Some(a), Some(b)) if a == b)
}

/// Read a lock's owner content: the file itself, or the `pid` file of a
/// legacy directory lock.
fn read_lock_owner(lock_path: &Path) -> Option<String> {
    if lock_path.is_dir() {
        std::fs::read_to_string(lock_path.join("pid")).ok()
    } else {
        std::fs::read_to_string(lock_path).ok()
    }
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
        return Ok(DirLockAttempt::Acquired(lock_identity_of(lock_path)));
    }
    // Judge the incumbent: dead owner (or no owner readable) means stale.
    // The raw owner content is kept beside the parsed pid: on platforms
    // without a file identity it is the fallback witness that the aside
    // file is the incarnation judged, not a successor's.
    let (judge, judged_raw) = match std::fs::read_to_string(lock_path) {
        Ok(raw) => {
            let pid = strict_pid(Some(&raw));
            (pid, Some(raw))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(&temp_path);
            return Ok(DirLockAttempt::Busy);
        }
        Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => {
            // Legacy directory lock from the old protocol.
            let pid_file = lock_path.join("pid");
            match std::fs::read_to_string(pid_file) {
                Ok(raw) => {
                    let pid = strict_pid(Some(&raw));
                    (pid, Some(raw))
                }
                Err(_) => (None, None),
            }
        }
        Err(_) => (None, None),
    };
    // The identity of the exact file incarnation judged stale. The rename
    // below races a lock release + successor acquisition: without this
    // witness, renaming aside at that moment displaces the SUCCESSOR's
    // live lock and deleting it lets two bootstraps rebuild one venv.
    let judged_identity = lock_identity_of(lock_path);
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
                // Delete the displaced file ONLY when it is still the
                // incarnation judged stale: same (dev, ino) identity (or,
                // where no identity is available, identical owner content)
                // AND still stale on its own terms. Anything else is a
                // successor's live lock that landed between the judge and
                // the rename — put it back instead of deleting it.
                let aside_identity = lock_identity_of(&aside_path);
                let identity_matches = identity_is_current(judged_identity, aside_identity)
                    || (judged_identity.is_none()
                        && aside_identity.is_none()
                        && judged_raw.is_some()
                        && read_lock_owner(&aside_path).as_ref() == judged_raw.as_ref());
                let still_stale = match judge {
                    None => lock_missing_pid_is_stale(&aside_path),
                    Some(pid) => !crate::platform::process::pid_exists(pid),
                };
                if identity_matches && still_stale {
                    if aside_path.is_dir() {
                        let _ = std::fs::remove_dir_all(&aside_path);
                    } else {
                        let _ = std::fs::remove_file(&aside_path);
                    }
                } else if aside_path.is_dir() {
                    // Legacy directory lock: rename back only into a free
                    // slot (never over a successor's lock).
                    if !lock_path.exists() {
                        let _ = std::fs::rename(&aside_path, lock_path);
                    }
                } else if std::fs::hard_link(&aside_path, lock_path).is_ok() {
                    // Restored: the successor's lock is whole again. On
                    // EEXIST a third lock already owns the slot; the aside
                    // copy is left in place rather than destroyed — it is
                    // the displaced successor's only remaining witness.
                    let _ = std::fs::remove_file(&aside_path);
                }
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
            DirLockAttempt::Acquired(identity) => {
                struct Guard(PathBuf, Option<(u64, u64)>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        // Remove only our own incarnation: if this lock was
                        // reclaimed and a successor published its own file
                        // here, deleting by path would free a LIVE
                        // successor's lock (double venv rebuild).
                        let current = lock_identity_of(&self.0);
                        let mine = identity_is_current(self.1, current)
                            || (self.1.is_none()
                                && current.is_none()
                                && read_lock_owner(&self.0).is_some_and(|raw| {
                                    strict_pid(Some(&raw)) == Some(std::process::id())
                                }));
                        if mine {
                            let _ = std::fs::remove_file(&self.0);
                        }
                    }
                }
                return Ok(Guard(lock_dir, identity));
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

#[cfg(test)]
mod tests {
    use super::identity_is_current;

    // Failure cases from the stale-lock findings: the drop guard and the
    // aside verification must never act on a successor's incarnation.
    #[test]
    fn successor_incarnation_is_not_current() {
        // Our lock reclaimed, a successor's file published in its place:
        // a different (dev, ino) must not read as ours.
        assert!(!identity_is_current(Some((1, 10)), Some((1, 11))));
        assert!(!identity_is_current(Some((1, 10)), Some((2, 10))));
    }

    #[test]
    fn own_incarnation_is_current() {
        assert!(identity_is_current(Some((7, 42)), Some((7, 42))));
    }

    #[test]
    fn missing_identity_never_matches() {
        assert!(!identity_is_current(None, Some((1, 10))));
        assert!(!identity_is_current(Some((1, 10)), None));
        assert!(!identity_is_current(None, None));
    }
}
