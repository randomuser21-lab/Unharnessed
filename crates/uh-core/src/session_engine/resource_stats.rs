//! Opt-in, dependency-free sampling of this process's RSS and CPU.
//!
//! `UH_RESOURCE_STATS=1` prints one line at each run boundary:
//! `UH_RESOURCE agent label=turn_start rss_kib=... cpu_ticks=...`.
//! The helper is a no-op unless the variable is set, and a no-op off Linux.

use std::sync::OnceLock;

static ENABLED: OnceLock<bool> = OnceLock::new();

fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        std::env::var_os("UH_RESOURCE_STATS").is_some_and(|value| value == "1")
    })
}

#[cfg(target_os = "linux")]
fn sample_proc() -> Option<(u64, u64)> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let resident_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    let rss_kib = resident_pages.saturating_mul(page_size as u64) / 1024;

    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // After `comm`: state, ppid, pgrp, session, tty_nr, tpgid, flags,
    // minflt, cminflt, majflt, cmajflt, utime, stime.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((rss_kib, utime.saturating_add(stime)))
}

/// Relay a kernel-provided counter block (the `resource` field of a `done`
/// frame) to stderr, if enabled. The host otherwise ignores that field.
pub fn report_kernel(label: &str, detail: &str) {
    if !enabled() {
        return;
    }
    eprintln!("UH_RESOURCE kernel label={label} detail={detail}");
}

/// Print the agent process's current RSS and cumulative CPU ticks, if enabled.
pub fn sample(label: &str) {
    if !enabled() {
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some((rss_kib, cpu_ticks)) = sample_proc() {
        eprintln!("UH_RESOURCE agent label={label} rss_kib={rss_kib} cpu_ticks={cpu_ticks}");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = label;
}
