//! Orphan-process journal: how the host tracks `bash()` children a kernel left
//! behind, so a killed/crashed kernel cannot leak process groups.
//!
//! The Python runtime journals every `bash()` process group under the kernel
//! pid (`kernelPid`) into the file named by `UNHARNESSED_INTERNAL_ORPHAN_PROCESS_JOURNAL`;
//! the host reaps those groups when the kernel dies without running its
//! shutdown hook.
//!
//! Ported from `core/orphan-process-journal.ts`.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::sync::OnceLock;

use serde_json::json;

/// Environment variable naming the journal file.
pub const ORPHAN_PROCESS_JOURNAL_ENV: &str = "UNHARNESSED_INTERNAL_ORPHAN_PROCESS_JOURNAL";

/// Process-wide journal path, published once at the first kernel spawn so
/// `journal_path()` (and the child's inherited environment) always resolves.
/// All kernels of one host share the file: records carry the owning pid and
/// the reaper filters by kernel pid, so one kernel cannot reap a sibling's
/// `bash()` groups.
static JOURNAL: OnceLock<Option<PathBuf>> = OnceLock::new();
/// Number of started kernels still using the journal. The file is removed
/// when the last one tears down - not per kernel, since siblings share it.
///
/// Reap-then-release invariant: a kernel that spawned a pid must
/// `reap_kernel_orphan_processes(pid)` (which records its groups inactive)
/// BEFORE its matching `release_journal`, and must not record or reap for
/// that pid afterwards. The last release deletes the shared file, so an
/// active record released without reaping would be discarded unreaped -
/// leaked process groups - and no sibling kernel reaps it (the reaper
/// filters records by kernel pid). The single release without a preceding
/// reap is the spawn-failure hand-back in `manager/startup.rs`, where no
/// kernel pid was ever spawned or recorded under that registration.
/// Verified call sites: `manager/teardown.rs` reaps each child pid first
/// and only then releases every outstanding registration.
static JOURNAL_USERS: AtomicUsize = AtomicUsize::new(0);
/// Serializes registration against last-user removal: without it, an
/// `acquire_journal` (count 0 -> 1) could land between another thread's
/// release decrement to zero and its `remove_file`, and the remover would
/// unlink the file the new kernel is about to write records into.
static JOURNAL_LIFECYCLE: Mutex<()> = Mutex::new(());

/// Set up the host-owned journal and register one kernel as a user.
///
/// The path is process-scoped (and truncated on first use, so a recycled pid
/// cannot inherit another process's records), created under an owner-only
/// directory with an owner-only file mode, and published to the environment
/// before the kernel is spawned. `None` means setup failed; tracking then
/// stays best-effort just as it was before the journal was wired.
#[must_use]
pub fn acquire_journal() -> Option<PathBuf> {
    // Held across path publication and the user-count increment so a
    // concurrent last-user `release_journal` cannot remove the file in
    // between (see `JOURNAL_USERS`).
    let _lifecycle = JOURNAL_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = JOURNAL.get_or_init(|| {
        let path = std::env::temp_dir()
            .join("unharnessed-orphans")
            .join(format!("{}.jsonl", std::process::id()));
        if let Some(parent) = path.parent() {
            if crate::platform::perms::create_dir_all_private(parent).is_err() {
                return None;
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        crate::platform::perms::set_private_mode(&mut options);
        let Ok(file) = options.open(&path) else {
            return None;
        };
        // Exact bits despite the umask, and tightens a pre-existing file.
        if crate::platform::perms::restrict_file(&path).is_err() {
            return None;
        }
        drop(file);
        std::env::set_var(ORPHAN_PROCESS_JOURNAL_ENV, &path);
        Some(path)
    });
    let Some(path) = path else {
        return None;
    };
    JOURNAL_USERS.fetch_add(1, Ordering::SeqCst);
    Some(path.clone())
}

/// Unregister one kernel and, when the last one is gone, remove the journal.
///
/// Pair every `acquire_journal` with exactly one release, and reap before
/// releasing (see the reap-then-release invariant on `JOURNAL_USERS`):
/// called from the kernel manager's teardown after reaping, so no active
/// record is discarded with the file. The decrement and the conditional
/// removal run under `JOURNAL_LIFECYCLE`, atomically against a concurrent
/// `acquire_journal` incrementing the count back from zero.
pub fn release_journal() {
    let _lifecycle = JOURNAL_LIFECYCLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if JOURNAL_USERS.fetch_sub(1, Ordering::SeqCst) != 1 {
        return;
    }
    if let Some(Some(path)) = JOURNAL.get() {
        let _ = std::fs::remove_file(path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveOrphanProcess {
    pub pid: i32,
    pub kernel_pid: Option<i32>,
    /// Missing on identity-free records: old journals or host writes whose
    /// start-id query failed. Identity-free records cannot prove the pid still
    /// names the journaled process; on POSIX the group-scoped kill stays
    /// best-effort safe, so they may still be reaped.
    pub process_start_id: Option<String>,
}

fn journal_path() -> Option<std::path::PathBuf> {
    let path = std::env::var(ORPHAN_PROCESS_JOURNAL_ENV).ok()?;
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

/// Pid-reuse identity (`proc:<starttime>`), shared with uh-daemon through
/// `uh_types::platform::process`.
#[must_use]
pub fn get_process_start_id(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    uh_types::platform::process::process_start_id(pid as u32)
}

/// Record a process as active/inactive in the journal. Best-effort: process
/// tracking must never make a successfully spawned command fail.
pub fn record_orphan_process_state(pid: i32, active: bool) {
    let Some(path) = journal_path() else {
        return;
    };
    if pid <= 0 {
        return;
    }
    let process_start_id = if active {
        get_process_start_id(pid)
    } else {
        None
    };
    let record = json!({
        "version": 1,
        "pid": pid,
        "ownerPid": std::process::id(),
        "active": active,
        "recordedAt": iso8601_now(),
    });
    let record = match process_start_id {
        Some(id) => {
            let mut map = record;
            map["processStartId"] = json!(id);
            map
        }
        None => record,
    };
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    crate::platform::perms::set_private_mode(&mut options);
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    let _ = writeln!(file, "{record}");
    let _ = file.sync_all();
}

fn iso8601_now() -> String {
    // RFC3339 UTC timestamp with second precision; the field is informational.
    // `time`'s well-known Rfc3339 renders a whole-second instant without a
    // fractional part and with a `Z` suffix, matching the previous hand-rolled
    // formatting byte for byte.
    let now = time::OffsetDateTime::now_utc();
    let whole_seconds = now.replace_nanosecond(0).unwrap_or(now);
    whole_seconds
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Read the still-active orphan processes recorded by this host process.
///
/// # Errors
///
/// Returns an error when the journal file cannot be read (a missing file is
/// an empty record; malformed or partial lines are skipped).
///
/// # Panics
///
/// The `pid` field of a record is unwrapped, but only after the validity
/// filter guarantees it is a positive integer, so the unwraps are
/// unreachable.
pub(crate) fn read_active_orphan_processes(
    path: &Path,
) -> anyhow::Result<Vec<ActiveOrphanProcess>> {
    let owner_pid = i64::from(std::process::id());
    let contents = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut latest: HashMap<i64, serde_json::Value> = HashMap::new();
    for line in contents.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<serde_json::Value>(line) else {
            // A crash can truncate only the final append.
            continue;
        };
        let valid = record["version"] == 1
            && record["pid"].as_i64().is_some_and(|p| p > 0)
            && record["ownerPid"].as_i64() == Some(owner_pid)
            && record["active"].is_boolean()
            && record["recordedAt"].is_string();
        if valid {
            latest.insert(record["pid"].as_i64().unwrap(), record);
        }
    }
    let mut out: Vec<ActiveOrphanProcess> = latest
        .into_values()
        .filter(|record| record["active"].as_bool() == Some(true))
        .map(|record| ActiveOrphanProcess {
            pid: record["pid"].as_i64().unwrap() as i32,
            kernel_pid: record["kernelPid"].as_i64().map(|p| p as i32),
            process_start_id: record["processStartId"].as_str().map(str::to_string),
        })
        .collect();
    out.sort_by_key(|o| o.pid);
    Ok(out)
}

/// True when the record's pid identity still matches the live process, so
/// killing it cannot hit a reused pid.
#[must_use]
pub(crate) fn is_orphan_process_identity_current(orphan: &ActiveOrphanProcess) -> bool {
    match &orphan.process_start_id {
        None => false,
        Some(recorded) => get_process_start_id(orphan.pid).as_deref() == Some(recorded.as_str()),
    }
}

fn should_reap(orphan: &ActiveOrphanProcess) -> bool {
    match orphan.process_start_id {
        // Identity-free records: POSIX keeps the best-effort kill.
        None => true,
        Some(_) => is_orphan_process_identity_current(orphan),
    }
}

/// Kill a journaled orphan: its process group first (`bash()` children are
/// group-contained), then the bare pid.
#[must_use]
pub(crate) fn kill_orphan_process(pid: i32) -> bool {
    crate::platform::process::kill_process_group_or_pid(pid)
}

/// Kill still-active `bash()` children journaled by the given kernel pid;
/// sibling kernels' records are untouched.
pub fn reap_kernel_orphan_processes(kernel_pid: i32) {
    let Some(path) = journal_path() else {
        return;
    };
    if kernel_pid <= 0 {
        return;
    }
    let Ok(orphans) = read_active_orphan_processes(&path) else {
        return;
    };
    for orphan in orphans {
        if orphan.kernel_pid != Some(kernel_pid) || orphan.pid == kernel_pid {
            continue;
        }
        if !should_reap(&orphan) {
            continue;
        }
        if kill_orphan_process(orphan.pid) {
            record_orphan_process_state(orphan.pid, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_start_id_reads_the_platform_ladder() {
        // Linux answers from /proc (`proc:`); macOS/BSD answer
        // `ps:<lstart>` - the same ladder TS `getProcessStartId` walks.
        let id = get_process_start_id(std::process::id() as i32);
        let id = id.expect("own pid must be readable");
        assert!(id.starts_with("proc:") || id.starts_with("ps:"));
    }
}
