//! Process control: signals, process groups.
//!
//! libc `kill` / `process_group(0)`. Signatures that report outcomes return
//! `bool` where callers treat "unproven" conservatively (a kill that could
//! not be proven reports false, matching the TS `killOrphanProcess`
//! contract).

/// Termination signal for [`kill_pid`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Graceful stop (SIGTERM).
    Term,
    /// Forcible stop (SIGKILL).
    Kill,
}

/// Signal a single pid. Returns true only when the signal was delivered,
/// proving the pid was alive at signal time.
#[must_use]
pub fn kill_pid(pid: i32, signal: Signal) -> bool {
    if pid <= 0 {
        return false;
    }
    let sig = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    unsafe { libc::kill(pid, sig) == 0 }
}

/// Kill a process and all its children: the process group first (`bash()`
/// children run detached in a new group), then the bare pid as fallback.
/// Returns true when either signal was delivered (TS `killProcessTree`).
#[must_use]
pub fn kill_process_group_or_pid(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    unsafe {
        if libc::kill(-pid, libc::SIGKILL) == 0 {
            return true;
        }
    }
    unsafe { libc::kill(pid, libc::SIGKILL) == 0 }
}

/// Cheap `kill(pid, 0)` existence probe; counts zombies as existing.
#[must_use]
pub fn pid_exists(pid: u32) -> bool {
    // A pid_t is an i32: values above i32::MAX (only reachable from a
    // corrupt pidfile) would wrap to a negative kill target. They cannot
    // name a live process: report absent instead of probing a wrapped pid.
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// The signal number that terminated a child, when it was signaled
/// (`ExitStatus::signal`).
#[must_use]
pub fn termination_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}
