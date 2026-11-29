//! The runtime source concern (moved with its concern): the packaged
//! sidecar layout, the source-checkout fallback, and the content identity
//! that invalidates an existing venv on any runtime change.

use super::{expand_home, Digest, Path, PathBuf, RUNTIME_REQUIREMENT};

/// The exact dill version pinned by the compiled snapshot requirement
/// (`dill==X.Y.Z`), derived from the same requirement the bootstrap installs.
/// It is never read from `.bootstrap-version`: that record is written from
/// this very constant, so it cannot detect an out-of-band dill upgrade.
/// `None` only when the requirement is not an exact `==` pin; in that case
/// the probe keeps its import-only check instead of looping on a version it
/// cannot parse.
pub(super) fn pinned_dill_version() -> Option<&'static str> {
    super::STATE_SNAPSHOT_REQUIREMENT
        .split_once("==")
        .map(|(_, version)| version)
}

/// Directory of the installed `unharnessed-runtime` sources. The Rust binary
/// ships the same sidecar layout the compiled TS executable uses; an explicit
/// `UNHARNESSED_PACKAGE_DIR` override wins (matching the TS `getPackageDir`).
pub(in crate::kernel::bootstrap) fn package_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("UNHARNESSED_PACKAGE_DIR") {
        if !env_dir.is_empty() {
            return expand_home(&env_dir);
        }
    }
    uh_types::platform::executable_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// The packaged sidecar directory (the exe-adjacent layout): the TS
/// `runtimeCandidateDirs` bun-binary candidates, `UNHARNESSED_PACKAGE_DIR` included
/// through [`package_dir`].
pub(in crate::kernel::bootstrap) fn packaged_runtime_dir() -> Option<PathBuf> {
    let package = package_dir();
    [
        package.join("unharnessed-runtime"),
        package.join("dist").join("unharnessed-runtime"),
    ]
    .into_iter()
    .find(|candidate| candidate.join("pyproject.toml").exists())
}

fn runtime_candidate_dirs() -> Vec<PathBuf> {
    let mut candidates = packaged_runtime_dir().into_iter().collect::<Vec<_>>();
    // Source checkouts keep the sidecar at the workspace root (TS resolves
    // module-relative monorepo candidates the same way).
    if let Some(root) = crate::resource_paths::source_checkout_root() {
        candidates.push(root.join("unharnessed-runtime"));
    }
    candidates
}

pub(super) fn resolve_runtime_source_dir() -> Option<PathBuf> {
    runtime_candidate_dirs()
        .into_iter()
        .find(|candidate| candidate.join("pyproject.toml").exists())
}

/// Content identity of the runtime: a hash of every behavior-affecting file
/// under `src/rlm` (packaged data such as `repl.md` included), `pyproject.toml`,
/// and the compiled dill pin, so any runtime change — including a new binary
/// that requires a different dill — invalidates an existing venv. Falls back
/// to the bare package name when the runtime resolves to a registry install
/// (no local source).
///
/// A source-hashing IO error is *not* fatal: it returns a sentinel that cannot
/// equal any recorded identity, so the version gate fails and the venv is
/// rebuilt — surfacing the real install error through
/// `format_bootstrap_failure` — instead of unwinding past it.
#[must_use]
pub fn resolve_runtime_identity() -> String {
    let Some(source_dir) = resolve_runtime_source_dir() else {
        return RUNTIME_REQUIREMENT.to_string();
    };
    match hash_runtime_source(&source_dir) {
        Ok(identity) => identity,
        Err(error) => format!("hash-error:{}:{error}", source_dir.display()),
    }
}

fn hash_runtime_source(source_dir: &Path) -> anyhow::Result<String> {
    let rlm_dir = source_dir.join("src").join("rlm");
    let mut files = vec![source_dir.join("pyproject.toml")];
    collect_runtime_files(&rlm_dir, &mut files)?;
    files.sort();
    let mut hasher = sha2::Sha256::new();
    // The pin is compiled into the binary; when it changes, the source
    // identity changes and no old memo/version record can match.
    hasher.update(
        format!(
            "dill-pin:{}\u{0}",
            pinned_dill_version().unwrap_or(super::STATE_SNAPSHOT_REQUIREMENT)
        )
        .as_bytes(),
    );
    for file in &files {
        let relative = file.strip_prefix(source_dir)?;
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(&std::fs::read(file)?);
        hasher.update([0]);
    }
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

/// Collect every behavior-affecting file under `dir`: Python bytecode caches
/// are derived artifacts whose mtimes move on import, so they are skipped;
/// every other packaged file (`.py`, `repl.md`, templates, catalogs, …) is an
/// identity input because it can change runtime behavior.
pub(super) fn collect_runtime_files(dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            if entry.file_name().to_string_lossy() == "__pycache__" {
                continue;
            }
            collect_runtime_files(&path, files)?;
        } else if path.extension().and_then(|e| e.to_str()) != Some("pyc") {
            files.push(path);
        }
    }
    Ok(())
}

/// Historical name kept for the tree-copying test helper; now collects all
/// behavior-affecting files through [`collect_runtime_files`].
pub(super) fn collect_python_files(dir: &Path, files: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    collect_runtime_files(dir, files)
}
