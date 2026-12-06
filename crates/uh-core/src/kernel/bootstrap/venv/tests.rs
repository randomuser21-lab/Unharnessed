//! The venv module's unit battery (moved with its concern): the Windows
//! executable candidates, the skill-manifest parsing, the version-file round
//! trip, the two-layer probe memo oracles, the live-probe closure, and the
//! skill-sync batching. The shared fixtures live here; each concern has its
//! own submodule.

use super::*;

fn skill(import_name: &str, path: &str, hash: &str) -> BootstrapPythonSkill {
    BootstrapPythonSkill {
        import_name: import_name.to_string(),
        package_path: path.to_string(),
        pyproject_path: format!("{path}/pyproject.toml"),
        pyproject_hash: hash.to_string(),
    }
}

/// The probe-memo state (in-process map + the shared disk files) is
/// process-global: every test that touches it serializes on this lock
/// so a concurrent test's invalidation cannot clear another test's
/// verdicts mid-run.
static MEMO_STATE_LOCK: Mutex<()> = Mutex::new(());

/// Collect every `.runtime-probe-memo.json` under `root` (the override
/// boundary pin: the override path must create none). Unix only: its
/// callers are the unix override-path tests.
#[cfg(unix)]
fn collect_memo_files(root: &Path, found: &mut Vec<std::path::PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_memo_files(&path, found);
            } else if path
                .file_name()
                .is_some_and(|n| n == crate::kernel::bootstrap::disk_memo::DISK_MEMO_FILE)
            {
                found.push(path);
            }
        }
    }
}

/// Env-mutating tests serialize on this lock: the process env is
/// global (same pattern as the request-timing env lock). Unix only:
/// its takers are the unix env-override tests.
#[cfg(unix)]
static UNHARNESSED_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(unix)]
fn fake_uv(dir: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let uv = dir.join("uv");
    std::fs::write(&uv, script).unwrap();
    std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o755)).unwrap();
    uv
}

#[cfg(unix)]
fn uv_invocations(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("uv.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

mod basics;
mod candidates;
mod env_and_layout;
mod live;
mod probe_memo;
mod skill_sync;
