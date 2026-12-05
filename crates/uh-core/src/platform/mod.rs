//! uh-core platform wall: every OS-specific behavior behind cfg-gated
//! modules sharing one signature per platform (MISSION.md,
//! Windows-readiness).
//!
//! Unix and Windows implementations live behind the same signatures.
//! Call sites in the session engine never branch on `cfg` themselves.

mod atomic;
pub mod browser;
pub mod lock_dir;
pub mod perms;
pub mod process;
mod rename;
pub mod shell;

pub use lock_dir::LockDir;
pub use perms::{file_mode, is_executable, restrict_dir, restrict_file, set_private_mode};
pub use process::{
    kill_pid, kill_process_group_or_pid, pid_exists, set_no_window, termination_signal, Signal,
};
// The rename-onto-destination primitive (bounded win32 destination-busy
// retry, TS `renameOntoSync`).
pub use atomic::{atomic_write, Durability};
pub use rename::rename_onto;
pub use shell::{get_shell_config, KernelShells, ShellConfig};

/// Short, log-safe rendering of an error or path: bounded to `max` bytes so a
/// diagnostic line never carries a whole response body.
#[must_use]
pub(crate) fn brief(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Park the current thread for `delay` without starving a Tokio runtime.
///
/// The settings and auth storage locks retry synchronously (the trait methods
/// that call them, and their callers, are sync), but those callers run on a
/// multi-threaded Tokio runtime: a plain `thread::sleep` parks a runtime worker
/// for the whole backoff (10 x 20ms on contention, up to 45s waiting on a
/// peer's refresh) and the runtime can schedule nothing else on that worker.
/// Inside a multi-thread runtime we hand the worker back with `block_in_place`
/// and drive the async timer, so the runtime spawns a replacement and keeps
/// making progress; on a current-thread runtime (no spare worker to free) and
/// outside any runtime (tests, embedded hosts) it stays a plain
/// `thread::sleep`. The retry counts and the deadline are unchanged.
pub(crate) fn retry_sleep(delay: std::time::Duration) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle)
            if handle.runtime_flavor()
                == tokio::runtime::RuntimeFlavor::MultiThread =>
        {
            tokio::task::block_in_place(|| handle.block_on(tokio::time::sleep(delay)))
        }
        _ => std::thread::sleep(delay),
    }
}
