// The Tier-C/D ruling (fleet-uniform, 2026-09-28) - this target's own
// crate root: the same bounded-boundary disposition as src/lib.rs
// (large_futures/too_many_lines/the cast family; details there).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! Lock-artifact compatibility through the production call sites: the
//! settings backend must leave exactly the lock artifacts the TS
//! product's `proper-lockfile` convention defines - an empty DIRECTORY at
//! `{file}.lock` that a holder removes on release, a crashed holder leaves
//! stale, and a contender judges for staleness before reclaiming. A regular
//! FILE at the lock path is a pre-compat Rust artifact; this side heals it
//! instead of dying on it (`ENOTDIR`, the TS failure mode).
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use uh_core::settings::{FileSettingsStorage, SettingsScope, SettingsStorage};

/// Every staleness threshold in play is far below this.
const STALE: Duration = Duration::from_secs(10);

fn lock_path(file: &Path) -> std::path::PathBuf {
    uh_core::platform::LockDir::path_for(file)
}

/// Set a path's mtime far in the past, the way a crashed holder's artifact
/// looks after a while.
fn age(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path to cstring");
    let ancient = libc::timespec {
        tv_sec: 1_000_000_000,
        tv_nsec: 0,
    };
    let times = [ancient, ancient];
    let result = unsafe { libc::utimensat(-1, c_path.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(result, 0, "aging {}", path.display());
}

#[test]
fn settings_write_leaves_no_lock_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let storage = FileSettingsStorage::new(dir.path().join("cwd"), dir.path().join("agent"));
    storage
        .with_lock(SettingsScope::Global, &mut |current| {
            assert_eq!(current, None);
            Some(r#"{ "defaultProvider": "openai" }"#.to_string())
        })
        .unwrap();
    let settings = dir.path().join("agent").join("settings.json");
    assert!(settings.is_file());
    assert!(
        !lock_path(&settings).exists(),
        "a released write leaves no lock artifact"
    );
}

#[test]
fn settings_write_reclaims_a_crashed_holders_lock_directory() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("agent").join("settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let lock = lock_path(&settings);
    std::fs::create_dir(&lock).unwrap();
    age(&lock);
    let storage = FileSettingsStorage::new(dir.path().join("cwd"), dir.path().join("agent"));
    storage
        .with_lock(SettingsScope::Global, &mut |current| {
            assert_eq!(current, None);
            Some("{}".to_string())
        })
        .unwrap();
    assert!(settings.is_file(), "the stale lock did not block the write");
    assert!(!lock.exists(), "the write released its own lock");
}

#[test]
fn settings_write_reports_contention_on_a_live_lock_directory() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("agent").join("settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let guard = uh_core::platform::LockDir::acquire(&settings, STALE).unwrap();
    let storage = FileSettingsStorage::new(dir.path().join("cwd"), dir.path().join("agent"));
    let error = storage
        .with_lock(SettingsScope::Global, &mut |_| Some("{}".to_string()))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Failed to acquire settings lock"),
        "contention surfaces as a lock error: {error}"
    );
    // The failed write left no artifact and no changes, and the contender
    // left the live lock alone.
    assert!(!settings.exists());
    assert!(lock_path(&settings).exists(), "the live lock is intact");
    drop(guard);
}
