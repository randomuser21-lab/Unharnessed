//! See the parent `tests` module for the shared fixtures.
use super::*;

/// The d14 boundary pinned at the observable-facts level: a
/// caller-owned `UNHARNESSED_KERNEL_PYTHON` override resolves through
/// the DIRECT probe and never reads or writes any memo file.
#[cfg(unix)]
#[tokio::test]
async fn custom_override_never_touches_the_disk_memo() {
    let _guard = UNHARNESSED_ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let python = dir.path().join("python");
    std::fs::write(&python, "#!/bin/sh\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let previous_home = std::env::var("HOME").ok();
    let previous_override = std::env::var("UNHARNESSED_KERNEL_PYTHON").ok();
    let previous_venv = std::env::var("UNHARNESSED_KERNEL_VENV").ok();
    std::env::set_var("HOME", &home);
    std::env::set_var("UNHARNESSED_KERNEL_PYTHON", &python);
    std::env::remove_var("UNHARNESSED_KERNEL_VENV");
    let resolved = crate::kernel::bootstrap::ensure_kernel_python(
        crate::kernel::bootstrap::EnsureKernelPythonOptions::default(),
    )
    .await;
    match previous_venv {
        Some(value) => std::env::set_var("UNHARNESSED_KERNEL_VENV", value),
        None => std::env::remove_var("UNHARNESSED_KERNEL_VENV"),
    }
    match previous_override {
        Some(value) => std::env::set_var("UNHARNESSED_KERNEL_PYTHON", value),
        None => std::env::remove_var("UNHARNESSED_KERNEL_PYTHON"),
    }
    match previous_home {
        Some(value) => std::env::set_var("HOME", value),
        None => std::env::remove_var("HOME"),
    }
    assert!(resolved.is_ok(), "the override resolves: {resolved:?}");
    assert_eq!(
        resolved.unwrap(),
        python,
        "the override python is returned as-is"
    );
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    collect_memo_files(dir.path(), &mut found);
    assert!(
        found.is_empty(),
        "the override path created no memo file: {found:?}"
    );
}
