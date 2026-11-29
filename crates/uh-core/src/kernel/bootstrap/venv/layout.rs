//! The venv dir-layout concern (moved with its concern): the override-aware
//! kernel venv dir, the writable-dir fallback, and the interpreter path.

use std::sync::atomic::{AtomicU64, Ordering};

use super::{anyhow, Path, PathBuf};

pub(crate) fn expand_home(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir();
    }
    // A Windows user writes `~\venvs\k`, a Unix user `~/venvs/k`. Accept
    // both separators so neither becomes a literal relative dir named `~`.
    if let Some(rest) = path
        .strip_prefix("~/")
        .or_else(|| path.strip_prefix("~\\"))
    {
        return home_dir().join(rest);
    }
    PathBuf::from(path)
}

pub(super) fn home_dir() -> PathBuf {
    uh_types::platform::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// Directory of the kernel venv, honoring `UNHARNESSED_KERNEL_VENV`.
#[must_use]
pub fn kernel_venv_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("UNHARNESSED_KERNEL_VENV") {
        if !override_dir.is_empty() {
            return expand_home(&override_dir);
        }
    }
    home_dir().join(".unharnessed").join("kernel-venv")
}

fn xdg_kernel_venv_dir() -> PathBuf {
    let data_home = match std::env::var("XDG_DATA_HOME") {
        Ok(value) if !value.is_empty() => expand_home(&value),
        _ => home_dir().join(".local").join("share"),
    };
    data_home.join("unharnessed").join("kernel-venv")
}

static WRITE_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Prove a directory accepts both a create and an unlink. `create_dir_all`
/// succeeding only proves the path exists: a read-only mount or a root-owned
/// directory still passes, and the later `uv venv` fails there. The unique
/// name avoids colliding with anything a concurrent bootstrap is creating.
fn write_unlink_probe(dir: &Path) -> bool {
    let name = format!(
        ".unharnessed-write-probe-{}-{}",
        std::process::id(),
        WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let path = dir.join(name);
    let Ok(file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    else {
        return false;
    };
    drop(file);
    std::fs::remove_file(&path).is_ok()
}

/// Whether a venv can actually be created AND used at `venv`: its parent
/// must exist and accept a create/unlink, an existing venv dir must itself
/// accept a create/unlink, and an existing regular file at the venv path must
/// not be allowed through to the later `uv venv`/`remove_dir_all`.
fn writable_venv_location(venv: &Path) -> bool {
    let Some(parent) = venv.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    if venv.exists() && !venv.is_dir() {
        return false;
    }
    if !write_unlink_probe(parent) {
        return false;
    }
    if venv.is_dir() && !write_unlink_probe(venv) {
        return false;
    }
    true
}

pub(crate) fn resolve_writable_kernel_venv_dir() -> anyhow::Result<PathBuf> {
    let primary = kernel_venv_dir();
    if writable_venv_location(&primary) {
        return Ok(primary.clone());
    }
    if std::env::var("UNHARNESSED_KERNEL_VENV").is_ok_and(|v| !v.is_empty()) {
        return Err(anyhow!(
            "couldn't create a writable kernel venv directory at {}",
            primary.display()
        ));
    }
    let fallback = xdg_kernel_venv_dir();
    if !writable_venv_location(&fallback) {
        return Err(anyhow!(
            "couldn't create a writable kernel venv directory at {} or {}; set UNHARNESSED_KERNEL_PYTHON to a python with a current unharnessed-runtime and default Python packages installed",
            primary.display(),
            fallback.display()
        ));
    }
    Ok(fallback)
}

/// Path of the venv's python interpreter.
#[must_use]
pub fn kernel_venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}
