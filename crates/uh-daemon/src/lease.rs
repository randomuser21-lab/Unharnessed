//! Session leases (port of core/session-lease.ts).
//!
//! One process may host one runtime per canonical session file. A lease is a
//! directory `<agent-dir>/session-leases/<sha256(path)>.lock` containing
//! `owner.json`; acquisition is an atomic rename of a candidate directory, and
//! stale owners (dead pid, or a recycled pid whose start identity changed) are
//! reclaimed. A separate guard lock serializes lease updates: an advisory
//! kernel lock on `<lease>.guard`, released by the kernel when its holder
//! exits, so a guard is never left stale and a live holder is never stolen.

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const SESSION_LEASES_ENABLED_ENV: &str = "UNHARNESSED_INTERNAL_SESSION_LEASES";
pub const SESSION_LEASE_OWNER_ID_ENV: &str = "UNHARNESSED_INTERNAL_SESSION_LEASE_OWNER_ID";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseOwner {
    version: u32,
    token: String,
    pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    process_start_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_session_id: Option<String>,
    session_path: String,
    created_at: String,
}

/// Error matching the TS wire shape (`session_already_active`): `Display`
/// keeps the TS message byte-identical; the user-facing rendering lives in
/// [`crate::hold_refusal`] (the TS/Rust co-existence refusal).
#[derive(Debug, thiserror::Error)]
#[error("Session is already active in {owner}: {session_path}")]
pub struct SessionAlreadyActiveError {
    pub session_path: String,
    pub active_session_id: Option<String>,
    pub owner: String,
    /// The live holder's pid (the error is raised only against a live
    /// owner): what the refusal's holder classification resolves into a
    /// product flavor (this Rust build vs the TypeScript product).
    pub holder_pid: Option<u32>,
}

impl SessionAlreadyActiveError {
    fn for_owner(session_path: &str, owner: Option<&LeaseOwner>) -> Self {
        SessionAlreadyActiveError {
            session_path: session_path.to_string(),
            active_session_id: owner
                .and_then(|o| o.active_session_id.clone())
                .filter(|id| !id.is_empty()),
            // An owner without a session id is still identifiable by its
            // pid (the descriptive session-open error surfaces it).
            owner: owner
                .and_then(|o| o.active_session_id.clone())
                .filter(|id| !id.is_empty())
                .or_else(|| owner.map(|o| format!("another process (pid {})", o.pid)))
                .unwrap_or_else(|| "another process".to_string()),
            holder_pid: owner.map(|o| o.pid),
        }
    }
}

pub fn canonical_session_path(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(canonical) => canonical,
        Err(_) => match path.parent().map(std::path::Path::canonicalize) {
            Some(Ok(parent)) => parent.join(path.file_name().unwrap_or_default()),
            // Absolutize against the cwd: a relative fallback would mint
            // a different sha lease key for the same file reached via a
            // different relative form (or a different cwd).
            _ => std::env::current_dir().map_or_else(
                |_| path.to_path_buf(),
                |cwd| {
                    if path.is_absolute() {
                        path.to_path_buf()
                    } else {
                        cwd.join(path)
                    }
                },
            ),
        },
    }
}

/// `proc:<starttime>` start identity (TS `getProcessStartId`); shared with
/// uh-core through `uh_types::platform`.
#[must_use]
pub fn get_process_start_id(pid: u32) -> Option<String> {
    uh_types::platform::process::process_start_id(pid)
}

/// True only for a process that is actually running: zombies do not count.
/// Errors when the platform cannot answer (the caller treats an unverifiable
/// owner as alive rather than reclaiming its lease).
///
/// # Errors
///
/// Returns an error when the platform cannot answer the liveness check.
pub fn is_process_alive(pid: u32) -> anyhow::Result<bool> {
    uh_types::platform::process::is_process_alive(pid)
}

fn lease_directory(agent_dir: &Path, session_path: &Path) -> PathBuf {
    let canonical = canonical_session_path(session_path);
    let key = Sha256::digest(canonical.to_string_lossy().as_bytes())
        .iter()
        .fold(String::new(), |mut key, b| {
            use std::fmt::Write;
            write!(key, "{b:02x}").expect("write to String");
            key
        });
    agent_dir.join("session-leases").join(format!("{key}.lock"))
}

fn leases_enabled() -> bool {
    matches!(
        std::env::var(SESSION_LEASES_ENABLED_ENV).as_deref(),
        Ok("1" | "true" | "yes")
    )
}

fn read_owner(directory: &Path) -> Result<Option<LeaseOwner>> {
    let owner_path = directory.join("owner.json");
    let content = match fs::read_to_string(&owner_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let owner: LeaseOwner = serde_json::from_str(&content).map_err(|e| {
        anyhow!(
            "Corrupt session lease owner file: {} - {e}",
            owner_path.display()
        )
    })?;
    Ok(Some(owner))
}

fn owner_alive(owner: &LeaseOwner) -> bool {
    match is_process_alive(owner.pid) {
        Ok(true) => {}
        // A provably-dead owner is stale; an unverifiable one counts as
        // alive, like the TS lease (reclaiming a live owner is worse).
        Ok(false) => return false,
        Err(_) => return true,
    }
    match owner.process_start_id.as_deref() {
        None => true,
        Some(expected) => match get_process_start_id(owner.pid) {
            Some(current) => current == expected,
            // Unobservable identity counts as alive, like the TS lease.
            None => true,
        },
    }
}

/// How long a candidate/stale directory must sit untouched before a sweep
/// may remove it. A live acquire creates its candidate and renames it in
/// milliseconds, and `reclaim_stale` removes its rename target at once, so
/// anything this old is a crash orphan.
const ORPHANED_CANDIDATE_AGE: Duration = Duration::from_secs(60);

/// Minimum interval between whole-table sweeps triggered by an acquire.
/// The sweep reads and liveness-probes every lease; doing it on every
/// acquire made session opens O(table) each. The acquiring path still
/// reclaims its own contested directory inline, so throttling only delays
/// cleanup of *other* sessions' orphans.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

fn sweep_due(agent_dir: &Path) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static LAST_SWEEP: OnceLock<Mutex<HashMap<PathBuf, std::time::Instant>>> = OnceLock::new();
    let last = LAST_SWEEP.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = last
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    match map.get(agent_dir) {
        Some(at) if now.duration_since(*at) < SWEEP_INTERVAL => false,
        _ => {
            map.insert(agent_dir.to_path_buf(), now);
            true
        }
    }
}

/// Remove crash-orphaned candidate/stale directories older than
/// [`ORPHANED_CANDIDATE_AGE`] whose encoded owner pid is not alive.
fn sweep_orphaned_candidates(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let directory = entry.path();
        let Some(name) = directory
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
        else {
            continue;
        };
        let (marker, marker_len) = if let Some(at) = name.find(".lock.candidate-") {
            (at, ".lock.candidate-".len())
        } else if let Some(at) = name.find(".lock.stale-") {
            (at, ".lock.stale-".len())
        } else {
            continue;
        };
        let rest = &name[marker + marker_len..];
        let pid: Option<u32> = rest.split('-').next().and_then(|pid| pid.parse().ok());
        if pid.is_some_and(|pid| matches!(is_process_alive(pid), Ok(true))) {
            continue;
        }
        let aged = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| {
                modified
                    .elapsed()
                    .is_ok_and(|age| age >= ORPHANED_CANDIDATE_AGE)
            });
        if aged && fs::remove_dir_all(&directory).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Reclaim every lease in `agent_dir` whose owner is provably gone.
///
/// `release()` only knows its own token and `acquire_runtime_session_lease`
/// only reclaimed the one path it was re-acquiring; a killed/crashed holder
/// left its directory behind forever. This sweeps the whole table so one
/// session open also cleans up the other abandoned sessions. A pid that is
/// still alive - including a live pid whose recorded start identity still
/// matches - is never touched; an unverifiable liveness answer counts as
/// alive. Returns the number of directories reclaimed.
#[must_use]
pub fn reclaim_orphaned_leases(agent_dir: &Path) -> usize {
    let root = agent_dir.join("session-leases");
    let mut reclaimed = sweep_orphaned_candidates(&root);
    let Ok(entries) = fs::read_dir(&root) else {
        return reclaimed;
    };
    for entry in entries.flatten() {
        let directory = entry.path();
        // Only settled leases (`<hash>.lock`) are owners. Candidate and
        // `.stale-*` rename targets are transient and picked up by their
        // own code paths.
        if !directory.is_dir()
            || !directory
                .file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with(".lock"))
        {
            continue;
        }
        // Cheap hint only: a live owner is never worth a guard round-trip.
        // The decision is re-made under the guard - the table is shared, so
        // the owner can change between this read and the lock.
        let maybe_stale = match read_owner(&directory) {
            Ok(Some(owner)) => !owner_alive(&owner),
            // A missing or unreadable owner is not provably dead: an
            // acquirer may have created the directory but not written
            // owner.json yet. Its own contention path handles that.
            _ => false,
        };
        if maybe_stale
            && with_lease_guard(&directory, GuardWait::Fast, || {
                // Re-read under the guard: two concurrent opens after a
                // crash both saw the dead owner, but one may already have
                // installed its own live lease. Reclaiming it then would
                // delete a live writer's ownership record.
                let stale = match read_owner(&directory) {
                    Ok(Some(owner)) => !owner_alive(&owner),
                    _ => false,
                };
                Ok(stale && reclaim_stale(&directory))
            })
            .unwrap_or(false)
        {
            reclaimed += 1;
        }
    }
    reclaimed
}

/// Whether a failed candidate-onto-lease-directory rename means the lease
/// directory already exists (TS `isRenameTargetContention`).
///
/// Renaming onto an existing directory raises EEXIST/ENOTEMPTY. A permission
/// problem is never contention: it is a real error and must propagate.
fn is_rename_target_contention(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty
    )
}

fn reclaim_stale(directory: &Path) -> bool {
    let stale = directory.with_extension(format!(
        "lock.stale-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    match fs::rename(directory, &stale) {
        Ok(()) => {
            let _ = fs::remove_dir_all(&stale);
            true
        }
        // The lease path is already free: nothing to reclaim.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// The wait budget of a `ThroughStale` guard acquisition: the old stale
/// window, kept as the bound a live-but-slow holder is given.
const STALE_GUARD_AFTER: Duration = Duration::from_secs(5);

/// Attempts before a fast guard acquisition surfaces its failure: the TS
/// `withLeaseGuard` budget of 100 retries at ~12ms.
const FAST_GUARD_ATTEMPTS: u32 = 100;

/// Wait past the budget, covering the retry cadence of the final attempts.
const THROUGH_STALE_SLACK: Duration = Duration::from_millis(500);

/// How long a guard acquisition waits for a foreign holder.
#[derive(Clone, Copy)]
enum GuardWait {
    /// The fast budget. The release and append paths hold the guard only
    /// for their own sub-millisecond bookkeeping, so a guard that stays
    /// busy for longer belongs to a genuinely stuck peer and surfaces
    /// as a failure instead of stalling the caller.
    Fast,
    /// The open path's longer budget: a peer that is merely slow (a big
    /// lease-table sweep under the guard) must not fail a session open.
    ThroughStale,
}

/// Serialize lease-directory mutations with a kernel file lock.
///
/// The guard is the persistent `<lease>.guard` lock file, held through an
/// advisory kernel lock ([`fs::File::try_lock`]): the kernel drops the lock
/// when its holder exits, so a killed holder can never leave a stale guard,
/// and a live holder is never stolen no matter how slow it is. The file is
/// never removed - unlinking it would race a waiter locked on the old inode
/// against a newcomer creating a fresh one. `GuardWait` picks the retry
/// budget.
fn with_lease_guard<T>(
    directory: &Path,
    wait: GuardWait,
    action: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let guard = PathBuf::from(format!("{}.guard", directory.display()));
    let deadline = match wait {
        GuardWait::Fast => None,
        GuardWait::ThroughStale => {
            Some(std::time::Instant::now() + STALE_GUARD_AFTER + THROUGH_STALE_SLACK)
        }
    };
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&guard)?;
    let mut attempt = 0u32;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                attempt += 1;
                let exhausted = match deadline {
                    Some(deadline) => std::time::Instant::now() >= deadline,
                    None => attempt >= FAST_GUARD_ATTEMPTS,
                };
                if exhausted {
                    return Err(anyhow!(
                        "Could not coordinate session lease: {}",
                        directory.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10 + u64::from(attempt % 5)));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let result = action();
    let _ = file.unlock();
    result
}

/// A held session lease; release removes the directory when still owned.
#[derive(Debug)]
pub struct SessionLease {
    pub session_path: PathBuf,
    /// The path form the holder opened the file by: the process's window
    /// and scan caches key the file by it, so the release flushes both
    /// under it (`session_path` is the canonical identity; a symlinked
    /// sessions dir or macOS `/var` makes the two differ).
    opened_path: PathBuf,
    directory: PathBuf,
    token: String,
    released: std::sync::atomic::AtomicBool,
}

impl SessionLease {
    pub fn release(&self) {
        use std::sync::atomic::Ordering;
        if self.released.load(Ordering::SeqCst) {
            return;
        }
        tracing::info!(
            event = "lease_released",
            path = %self.session_path.display(),
            owner = %self.token
        );
        // Fold any rows appended since the last turn boundary into one fsync
        // before giving up ownership: a clean close must not leave the
        // session file's tail only in the page cache.
        let _ = uh_core::session::window::sync_pending(&self.opened_path);
        let _ = uh_core::session::window::flush_cache(&self.opened_path);
        // Mark the lease released only once the guard round-trip actually
        // succeeded: marking it first (even on a failed guard) would leave a
        // live-owner directory behind forever - no later release retries -
        // and refuse every session on the connection. The fast budget covers
        // the normal case; a slow live holder gets one longer retry, and a
        // final failure is logged rather than silently keeping the hold.
        let released = with_lease_guard(&self.directory, GuardWait::Fast, || {
            self.release_under_guard();
            Ok(())
        })
        .or_else(|_| {
            with_lease_guard(&self.directory, GuardWait::ThroughStale, || {
                self.release_under_guard();
                Ok(())
            })
        });
        if released.is_ok() {
            self.released.store(true, Ordering::SeqCst);
        } else {
            tracing::error!(
                event = "lease_release_failed",
                path = %self.session_path.display(),
                owner = %self.token
            );
        }
    }

    /// Remove the lease directory when it is still ours (token check), so a
    /// replacement lease acquired by another process in the gap is kept.
    fn release_under_guard(&self) {
        if let Ok(Some(owner)) = read_owner(&self.directory) {
            if owner.token == self.token {
                reclaim_stale(&self.directory);
            }
        }
    }
}

/// Last resort: the ACP teardown gives its lease up explicitly on the
/// blocking pool, but a lease dropped on a runtime worker still releases
/// here (fsync plus guard retries), so the hold is never silently kept.
impl Drop for SessionLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// Acquire the lease for one session file. Returns `None` when leases are
/// disabled (default) or `session_path` is empty.
///
/// # Errors
///
/// Returns an error when the runtime acquire fails (another live owner
/// holds the lease, the lease guard stays busy past its wait budget, or
/// the lease directory or owner files cannot be created); the `Ok(None)`
/// answers never error.
pub fn acquire_session_lease(
    session_path: Option<&Path>,
    agent_dir: &Path,
) -> Result<Option<SessionLease>> {
    let Some(session_path) = session_path.filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(None);
    };
    if !leases_enabled() {
        return Ok(None);
    }
    acquire_runtime_session_lease(session_path, agent_dir).map(Some)
}

/// Acquire mandatory runtime ownership before opening or writing a session.
/// The runtime acquire the daemon's workers use (ungated by the test
/// env flag): the CLI print-mode guard shares it so a resume either
/// atomically owns the file's runtime lease or answers the refusal -
/// no observe-then-open window for a second writer.
///
/// # Errors
///
/// Returns an error when another live owner already holds the lease
/// (`SessionAlreadyActiveError`), when the lease guard stays busy past
/// its wait budget, or when the lease directory or owner files cannot be
/// created.
pub fn acquire_runtime_session_lease(
    session_path: &Path,
    agent_dir: &Path,
) -> Result<SessionLease> {
    let canonical = canonical_session_path(session_path);
    let root = agent_dir.join("session-leases");
    fs::create_dir_all(&root)?;
    // Acquisitions sweep the shared table (throttled): a crashed session's
    // lease is not reclaimed by its own dead `release()`, so without this
    // pass the directory accumulates forever. Never reclaims a live owner,
    // and this path's own contested directory is still reclaimed inline
    // below, so throttling cannot block a relaunch.
    if sweep_due(agent_dir) {
        let _ = reclaim_orphaned_leases(agent_dir);
    }
    let directory = lease_directory(agent_dir, &canonical);

    // The open path outlasts the stale window: a guard left by a holder
    // killed mid-mutation can never be released by its dead owner, and
    // failing the relaunch while the stale reclaim is still seconds away
    // would leave a kill -9'd session unrevivable for the whole window.
    with_lease_guard(&directory, GuardWait::ThroughStale, || {
        for _ in 0..3 {
            let token = uuid::Uuid::new_v4().to_string();
            let candidate = directory.with_extension(format!(
                "lock.candidate-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&candidate)?;
            let owner = LeaseOwner {
                version: 1,
                token: token.clone(),
                pid: std::process::id(),
                process_start_id: get_process_start_id(std::process::id()),
                active_session_id: std::env::var(SESSION_LEASE_OWNER_ID_ENV).ok(),
                session_path: canonical.to_string_lossy().to_string(),
                created_at: crate::util::now_iso(),
            };
            let owner_path = candidate.join("owner.json");
            fs::write(&owner_path, serde_json::to_string_pretty(&owner)? + "\n")?;
            match fs::rename(&candidate, &directory) {
                Ok(()) => {
                    tracing::info!(
                        event = "lease_acquired",
                        path = %canonical.display(),
                        owner = std::process::id()
                    );
                    return Ok(SessionLease {
                        session_path: canonical.clone(),
                        opened_path: session_path.to_path_buf(),
                        directory: directory.clone(),
                        token,
                        released: std::sync::atomic::AtomicBool::new(false),
                    });
                }
                Err(error) => {
                    let _ = fs::remove_dir_all(&candidate);
                    if error.kind() == std::io::ErrorKind::NotFound {
                        continue;
                    }
                    if is_rename_target_contention(&error) {
                        match read_owner(&directory)? {
                            Some(existing) if owner_alive(&existing) => {
                                tracing::warn!(
                                    event = "lease_conflict",
                                    path = %canonical.display(),
                                    owner = existing.pid
                                );
                                return Err(SessionAlreadyActiveError::for_owner(
                                    &canonical.to_string_lossy(),
                                    Some(&existing),
                                )
                                .into());
                            }
                            _ => {
                                reclaim_stale(&directory);
                                continue;
                            }
                        }
                    }
                    return Err(error.into());
                }
            }
        }
        match read_owner(&directory)? {
            Some(owner) if owner_alive(&owner) => Err(SessionAlreadyActiveError::for_owner(
                &canonical.to_string_lossy(),
                Some(&owner),
            )
            .into()),
            _ => Err(anyhow!(
                "Could not acquire session lease: {}",
                canonical.display()
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_start_id_reflects_the_platform_ladder() {
        // Linux answers from /proc (`proc:`); macOS/BSD answer
        // `ps:<lstart>` - the same ladder TS `getProcessStartId` walks.
        let start = get_process_start_id(std::process::id());
        assert!(start.is_some());
        let id = start.unwrap();
        assert!(id.starts_with("proc:") || id.starts_with("ps:"));
        assert!(get_process_start_id(0).is_none());
    }

    #[test]
    fn runtime_lease_is_mandatory_and_shared_until_last_owner_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}").unwrap();
        let lease = std::sync::Arc::new(acquire_runtime_session_lease(&path, dir.path()).unwrap());
        let shared = lease.clone();
        assert!(acquire_runtime_session_lease(&path, dir.path()).is_err());
        drop(lease);
        assert!(acquire_runtime_session_lease(&path, dir.path()).is_err());
        drop(shared);
        let next = acquire_runtime_session_lease(&path, dir.path()).unwrap();
        assert_eq!(next.session_path, canonical_session_path(&path));
    }

    #[test]
    fn lease_conflicts_and_releases() {
        let dir = std::env::temp_dir().join(format!("uh-lease-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var(SESSION_LEASES_ENABLED_ENV, "1");
        let session = dir.join("s.jsonl");
        std::fs::write(&session, "{}").unwrap();
        let lease = acquire_session_lease(Some(&session), &dir)
            .unwrap()
            .unwrap();
        // Second holder conflicts.
        let err = acquire_session_lease(Some(&session), &dir).unwrap_err();
        assert!(err.to_string().contains("already active"));
        lease.release();
        // Released lease can be acquired again.
        let second = acquire_session_lease(Some(&session), &dir)
            .unwrap()
            .unwrap();
        second.release();
        std::env::remove_var(SESSION_LEASES_ENABLED_ENV);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A guard held by another thread is waited for, never stolen, and the
    /// open proceeds once the holder releases: the kernel lock carries no
    /// stale state to reclaim, so waiting is the only correct behavior.
    #[test]
    fn create_path_waits_for_a_held_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let directory = lease_directory(dir.path(), &canonical_session_path(&path));
        std::fs::create_dir_all(directory.parent().unwrap()).unwrap();
        let guard = format!("{}.guard", directory.display());
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&guard)
            .unwrap();
        held.lock().unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            held.unlock().unwrap();
        });
        let started = std::time::Instant::now();
        let lease = acquire_runtime_session_lease(&path, dir.path()).unwrap();
        let elapsed = started.elapsed();
        holder.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(250),
            "the held guard was not waited for: {elapsed:?}"
        );
        // Generous ceiling: only a scheduler stall between iterations can
        // stretch the wait past the holder's own release.
        assert!(
            elapsed < STALE_GUARD_AFTER + THROUGH_STALE_SLACK + Duration::from_secs(10),
            "the open overran its deadline: {elapsed:?}"
        );
        lease.release();
    }

    /// A guard held by a live owner is never stolen: the open path waits
    /// out its deadline and fails, leaving the holder's lock file intact.
    #[test]
    fn held_guard_of_a_live_owner_is_never_stolen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let lease = acquire_runtime_session_lease(&path, dir.path()).unwrap();
        let guard = format!("{}.guard", lease.directory.display());
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&guard)
            .unwrap();
        held.lock().unwrap();
        // Outlast the open path's deadline: the open must give up first.
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(6));
            held.unlock().unwrap();
        });
        let started = std::time::Instant::now();
        let error = acquire_runtime_session_lease(&path, dir.path()).unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            error
                .to_string()
                .contains("Could not coordinate session lease"),
            "unexpected error: {error}"
        );
        assert!(
            elapsed >= STALE_GUARD_AFTER,
            "the wait was cut short: {elapsed:?}"
        );
        assert!(
            elapsed < STALE_GUARD_AFTER + THROUGH_STALE_SLACK + Duration::from_secs(10),
            "the wait overran its deadline: {elapsed:?}"
        );
        assert!(
            std::fs::metadata(&guard).is_ok(),
            "the live owner's guard was removed"
        );
        holder.join().unwrap();
        lease.release();
    }

    /// The fast guard budget stays bounded: a held guard surfaces as a
    /// failure after about `FAST_GUARD_ATTEMPTS` instead of parking the
    /// release and append paths on a stuck peer.
    #[test]
    fn fast_guard_wait_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        std::fs::write(&path, "{}\n").unwrap();
        let directory = lease_directory(dir.path(), &canonical_session_path(&path));
        std::fs::create_dir_all(directory.parent().unwrap()).unwrap();
        let guard = format!("{}.guard", directory.display());
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&guard)
            .unwrap();
        held.lock().unwrap();
        let started = std::time::Instant::now();
        let error = with_lease_guard(&directory, GuardWait::Fast, || Ok(())).unwrap_err();
        let elapsed = started.elapsed();
        held.unlock().unwrap();
        assert!(
            error
                .to_string()
                .contains("Could not coordinate session lease"),
            "unexpected guard error: {error}"
        );
        // 100 attempts at 10-14ms each: a floor well under the real
        // cadence, and a ceiling under the long budget.
        assert!(
            elapsed >= Duration::from_millis(500),
            "the fast budget was cut short: {elapsed:?}"
        );
        assert!(
            elapsed < STALE_GUARD_AFTER,
            "the fast budget outlived the long one: {elapsed:?}"
        );
    }

    #[test]
    fn rename_target_contention_covers_exist_and_not_empty() {
        // TS: EEXIST and ENOTEMPTY are contention; a permission problem is
        // a real error and must propagate instead.
        for kind in [
            std::io::ErrorKind::AlreadyExists,
            std::io::ErrorKind::DirectoryNotEmpty,
        ] {
            let error = std::io::Error::from(kind);
            assert!(is_rename_target_contention(&error));
        }
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::Other,
        ] {
            let error = std::io::Error::from(kind);
            assert!(!is_rename_target_contention(&error));
        }
    }
}
