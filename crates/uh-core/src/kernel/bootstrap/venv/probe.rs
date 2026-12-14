//! The runtime-ready probe concern (moved with its concern): the quiet
//! interpreter checks, the runtime/extra/skill import labels, and the
//! two-layer memo (in-process map + the cross-process on-disk verdict)
//! that skips re-probing a venv nobody damaged.

use std::fmt::Write as _;

use super::{
    collect_runtime_files, runtime_source::pinned_dill_version, wait_child_bounded,
    ChildCancelHandle, ChildCancelWatch, Digest, HashMap, KernelPythonSkill, Mutex, Path, PathBuf,
    Stdio, DEFAULT_RLM_EXTRA_PACKAGES,
};
/// Bound for one probe interpreter: cold `import scipy`-class imports
/// take seconds; a wedged interpreter (stalled fs, hung import) must
/// fail the probe, not hang bootstrap forever behind it.
const PROBE_CHILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// One interpreter start for the caller-owned `UNHARNESSED_KERNEL_PYTHON`
/// path, shared by the runtime-ready check and every caller-facing import:
/// the interpreter start dominates the cost (a cold `import scipy` alone was
/// ~1 s), so three sequential `python -c` probes (runtime, extras, skills)
/// cost seconds where one process costs a single start.
///
/// The child prints only sentinels — one for a failed runtime check, plus
/// one and the import's index for each failed import — never a label: labels
/// are caller-facing text (skill names in particular are user supplied) and
/// must survive verbatim, whatever their quoting or newlines, without ever
/// being embedded in generated Python or parsed back. A spawn failure or a
/// non-zero exit (the interpreter itself died) reports "not ready" and every
/// label: the caller's verdict is then the same "not ready" the separate
/// probes produced. No memo is read or written here — a caller-owned Python
/// is outside the managed venv's two-layer cache (the d14 ruling).
const MISSING_IMPORT_MARKER: &str = "__UH_MISSING_IMPORT__";
const RUNTIME_NOT_READY_MARKER: &str = "__UH_RUNTIME_NOT_READY__";
const RUNTIME_ERROR_MARKER: &str = "__UH_RUNTIME_ERROR__";

/// One missing import as the caller will report it. `label` is preserved
/// verbatim; `is_skill` is decided in Rust and never sent to the
/// interpreter, so a missing default extra stays a hard error while a
/// missing Python skill stays a warning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OverrideMissingImport {
    pub label: String,
    pub is_skill: bool,
}

/// The `(ready, missing_labels)` result of the batched override probe, plus
/// the first line of the failing assertion's message when the runtime check
/// itself rejected the interpreter (so the override error names the real
/// cause instead of a generic "missing a runtime" verdict).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OverrideProbeResult {
    pub ready: bool,
    pub missing: Vec<OverrideMissingImport>,
    pub runtime_error: Option<String>,
}

/// Every label, used only when the interpreter could not be started or died:
/// the caller's any-missing verdict then matches the separate probes.
fn every_label_missing(imports: &[(String, String, bool)]) -> Vec<OverrideMissingImport> {
    imports
        .iter()
        .map(|(_, label, is_skill)| OverrideMissingImport {
            label: label.clone(),
            is_skill: *is_skill,
        })
        .collect()
}

/// The batched probe: the runtime-ready assertions plus every default-extra
/// and Python-skill import in ONE interpreter. Returns the ready verdict,
/// the missing labels in input order (default extras first, then skills),
/// and the failing assertion message when the runtime check rejected it.
fn override_probe_imports(python_skills: &[KernelPythonSkill]) -> Vec<(String, String, bool)> {
    DEFAULT_RLM_EXTRA_PACKAGES
        .iter()
        .map(|(_, import, label)| ((*import).to_string(), (*label).to_string(), false))
        .chain(python_skills.iter().map(|skill| {
            (
                skill.import_name.clone(),
                format!("{} ({})", skill.name, skill.import_name),
                true,
            )
        }))
        .collect()
}

fn batched_override_probe_inner(
    python: &str,
    python_skills: &[KernelPythonSkill],
    cancel: Option<&ChildCancelHandle>,
) -> (bool, Vec<OverrideMissingImport>, Option<String>) {
    let imports = override_probe_imports(python_skills);

    // The imports only run when the runtime check passed — the separate
    // probes short-circuited the same way. The flag decided in the child
    // keeps that ordering inside one interpreter. Every assertion gets its
    // own (indented) line: the single `-c` then executes byte-for-byte the
    // same statements as running them one at a time, and a failing one
    // reports its own message instead of a whole semicolon chain.
    let mut code = String::from("import sys\nimport importlib\n_uh_ready = True\ntry:\n");
    for line in RUNTIME_READY_CHECK.lines() {
        let _ = writeln!(code, "    {line}");
    }
    let _ = write!(
        code,
        "except BaseException as _uh_error:\n    _uh_ready = False\n    print(\"{RUNTIME_NOT_READY_MARKER}\")\n    print(\"{RUNTIME_ERROR_MARKER}\" + str(_uh_error)[:200].replace(\"\\n\", \" \").replace(\"\\r\", \" \"))\nif _uh_ready:\n    pass\n"
    );
    for (index, (module_name, _, _)) in imports.iter().enumerate() {
        // `{:?}` on a &str is a quoted Rust literal, which is also a
        // valid Python one for the module names we generate here; using
        // it as data (rather than syntax) keeps a name with odd bytes
        // from becoming Python code.
        let module = format!("{module_name:?}");
        let _ = write!(
            code,
            "    if {module} not in sys.modules:\n        try:\n            importlib.import_module({module})\n        except BaseException:\n            print(\"{MISSING_IMPORT_MARKER}{index}\")\n"
        );
    }

    let mut command = std::process::Command::new(python);
    command
        .arg("-c")
        .arg(&code)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return (false, every_label_missing(&imports), None),
    };
    if let Some(handle) = cancel {
        handle.register(child.id() as i32);
    }
    // Drain stdout on a thread while the wait is polled bounded: a
    // wedged interpreter is killed at the deadline (or on cancellation)
    // instead of hanging `output()` forever, and a chatty one cannot
    // deadlock on a full pipe.
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            let _ = tx.send(buf);
        });
    }
    let status = match wait_child_bounded(&mut child, PROBE_CHILD_TIMEOUT, cancel) {
        Ok(status) => status,
        Err(_) => return (false, every_label_missing(&imports), None),
    };
    if !status.success() {
        return (false, every_label_missing(&imports), None);
    }
    let output = rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .unwrap_or_default();
    let stdout = String::from_utf8_lossy(&output);
    let ready = !stdout
        .lines()
        .any(|line| line.trim() == RUNTIME_NOT_READY_MARKER);
    // Only the static assertion messages travel back through this sentinel:
    // caller-facing labels never enter generated Python and are never parsed
    // from it, so a quote or newline in a skill name cannot leak in here.
    let runtime_error = stdout.lines().find_map(|line| {
        line.trim()
            .strip_prefix(RUNTIME_ERROR_MARKER)
            .map(str::trim)
            .filter(|message| !message.is_empty())
            .map(str::to_string)
    });
    let mut missing = vec![false; imports.len()];
    for line in stdout.lines() {
        if let Some(index) = line.trim().strip_prefix(MISSING_IMPORT_MARKER) {
            if let Ok(index) = index.parse::<usize>() {
                if let Some(flag) = missing.get_mut(index) {
                    *flag = true;
                }
            }
        }
    }
    let missing_labels = imports
        .into_iter()
        .zip(missing)
        .filter(|(_, is_missing)| *is_missing)
        .map(|((_, label, is_skill), _)| OverrideMissingImport { label, is_skill })
        .collect();
    (ready, missing_labels, runtime_error)
}

fn run_quiet(command: &str, args: &[&str]) -> bool {
    let mut child = std::process::Command::new(command);
    child
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut child) = child.spawn() else {
        return false;
    };
    matches!(
        wait_child_bounded(&mut child, PROBE_CHILD_TIMEOUT, None),
        Ok(status) if status.success()
    )
}

/// The runtime-ready assertion from the TS product: a current
/// unharnessed-runtime with the callable RLM surface, bash handles, and
/// protocol version 3.
///
/// `BashHandle.output` is a `@property` in the shipped runtime (unlike
/// `tail`/`poll`/`kill`, which are methods), so the class-level member check
/// must accept a property descriptor there. The member is still required to
/// exist, and the three methods are still required to be callable: a runtime
/// missing or mangling any part of the handle surface still fails the probe.
/// One statement per line, so the batched override probe executes exactly the
/// same statements as separate `python -c` calls and a failure names its own
/// assertion. Both this path and the memoized managed-venv path share it.
const RUNTIME_READY_CHECK: &str = r"import rlm
assert callable(rlm.host_request)
assert not hasattr(rlm, 'background')
from rlm.bash import BashHandle, BashResult
assert callable(rlm.bash)
assert all(hasattr(BashHandle, _m) for _m in ('tail', 'output', 'poll', 'kill'))
assert all(callable(getattr(BashHandle, _m)) for _m in ('tail', 'poll', 'kill'))
assert callable(getattr(BashHandle, 'output', None)) or isinstance(getattr(BashHandle, 'output', None), property)
assert {'exit_code', 'output', 'duration'} <= set(BashResult.__dataclass_fields__)
import rlm.repl as _repl
assert callable(_repl.main)
assert callable(_repl.emit)
assert callable(_repl.host_request)
assert callable(_repl.is_active)
assert _repl.PROTOCOL_VERSION == 3
assert callable(rlm.emit)
assert not hasattr(rlm, 'HOST_COMM_TARGET')";

/// The caller-owned override entry point: one interpreter for the runtime
/// verdict and every import. Its result is unpacked by the caller-facing
/// accessors below; no memo file is read or written (d14).
#[cfg(test)]
pub(crate) fn has_unharnessed_runtime(
    python: &str,
    python_skills: &[KernelPythonSkill],
) -> OverrideProbeResult {
    has_unharnessed_runtime_inner(python, python_skills, None)
}

fn has_unharnessed_runtime_inner(
    python: &str,
    python_skills: &[KernelPythonSkill],
    cancel: Option<&ChildCancelHandle>,
) -> OverrideProbeResult {
    let (ready, missing, runtime_error) =
        batched_override_probe_inner(python, python_skills, cancel);
    OverrideProbeResult {
        ready,
        missing,
        runtime_error,
    }
}

/// [`has_unharnessed_runtime`] off the async executor: the probe spawns a
/// cold interpreter (`Command::output`), so running it directly in an
/// `async fn` stalls every other task for the spawn's duration (R18). A
/// failed blocking task (panic or shutdown) fails closed exactly like a
/// probe that could not start the interpreter: not ready, every label
/// missing.
pub(crate) async fn has_unharnessed_runtime_async(
    python: &str,
    python_skills: &[KernelPythonSkill],
) -> OverrideProbeResult {
    let failure_missing = every_label_missing(&override_probe_imports(python_skills));
    let python = python.to_string();
    let python_skills = python_skills.to_vec();
    let watch = ChildCancelWatch::new();
    let handle = watch.handle();
    let task = tokio::task::spawn_blocking(move || {
        has_unharnessed_runtime_inner(&python, &python_skills, Some(&handle))
    });
    task.await.unwrap_or_else(|error| {
        tracing::warn!(
            target: "kernel::bootstrap",
            "override runtime probe task failed, treating python as not ready: {error}"
        );
        OverrideProbeResult {
            ready: false,
            missing: failure_missing,
            runtime_error: None,
        }
    })
}

/// The memoized path's probe: the runtime-ready assertions and the pinned
/// `dill` check in ONE interpreter start (they used to be two, and the start
/// is the cost). A non-zero exit is a failure of whichever check raised —
/// the same verdict the two separate probes produced, since the dill check
/// only ever runs when the ready check has passed.
///
/// The version is asserted against the *installed distribution*, not against
/// `.bootstrap-version`: the bootstrap writes that record from the same pin,
/// so it cannot detect an out-of-band `uv pip install -U dill`. A wrong
/// version fails the probe, which misses both memo layers and forces a
/// rebuild with the pinned dill — the frozen-globals/deadlocked-lock class
/// the pin exists to prevent never gets a ready verdict.
fn runtime_and_dill_ready(python: &str) -> bool {
    let dill_check = match pinned_dill_version() {
        Some(version) => format!(
            "import dill, importlib.metadata as _uh_md\nassert _uh_md.version('dill') == {version:?}, 'unharnessed: dill version mismatch'"
        ),
        None => "import dill".to_string(),
    };
    run_quiet(
        python,
        &["-c", &format!("{RUNTIME_READY_CHECK}\n{dill_check}")],
    )
}

/// Missing default extras from an already-run batched probe, in input order.
pub(crate) fn missing_rlm_extra_import_labels(probe: &OverrideProbeResult) -> Vec<&str> {
    probe
        .missing
        .iter()
        .filter(|item| !item.is_skill)
        .map(|item| item.label.as_str())
        .collect()
}

/// Missing Python skills from an already-run batched probe, in input order.
/// The labels are returned exactly as the batched probe built them in Rust.
pub(crate) fn missing_python_skill_import_labels(probe: &OverrideProbeResult) -> Vec<&str> {
    probe
        .missing
        .iter()
        .filter(|item| item.is_skill)
        .map(|item| item.label.as_str())
        .collect()
}

/// Process-global memo of a successful runtime-ready probe, tiered above
/// the cross-process on-disk memo ([`super::super::disk_memo`]): the probe is a
/// full interpreter start (the `import rlm` chain), and re-running it
/// before every kernel start re-pays a cost the kernel spawn itself is
/// about to pay. Memoized on success only: the key carries every input the
/// probe observes (interpreter identity, runtime identity, the venv's
/// recorded bootstrap state, and the installed runtime's content), so a
/// venv rebuilt by anyone — a newer concurrent daemon rewrites
/// `.bootstrap-version` — or damaged out of band — an uninstalled or
/// overwritten `rlm`, a replaced interpreter — misses both layers and
/// revalidates. A failed kernel start drops both layers
/// ([`invalidate_runtime_probe_cache`]), so the startup retry re-probes
/// and rebuilds exactly like the uncached flow. The in-process map dies
/// with the process; the disk layer carries the verdict to the next fresh
/// worker (every cold open and spawned child boots one) under the same
/// key, so only the interpreter probes are skipped on a hit — the key
/// recomputation above (the content walk) is the damage detector, and it
/// runs on every check.
static RUNTIME_PROBE_MEMO: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);

pub(super) fn lock_probe_memo() -> std::sync::MutexGuard<'static, Option<HashMap<String, PathBuf>>>
{
    RUNTIME_PROBE_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Identity of the runtime as installed in the venv — the state the probe
/// observes beyond its key inputs: the compiled dill pin, the interpreter
/// binary's stat, and a content hash of the installed `rlm` and `dill`
/// trees (all behavior-affecting files, not just `.py`) under the venv's
/// site-packages. Out-of-band damage (a package uninstall or overwrite, a
/// replaced or deleted interpreter, a dill upgrade) changes this identity,
/// so a memoized probe result can never mask a mutated install: the next
/// [`kernel_ready`] re-probes and rebuilds like the uncached flow.
///
/// The content walk is the damage detector, but re-reading and hashing
/// every file of both trees on every [`kernel_ready`] cost ~2 ms
/// median / ~7 ms loaded. The result is memoized per stat signature
/// ([`installed_runtime_stat_key`]: the interpreter's stat plus every
/// file's `(relative path, mtime, size)`), so the steady state pays only
/// the stat walk (~1 ms) and skips the content read. Any mutation that a
/// normal tool makes — an edit, an add, a delete, a reinstall — moves a
/// file's mtime or size and so misses the memo and re-hashes; only an
/// in-place overwrite that preserves both mtime and size (which no
/// ordinary file operation produces) could reuse a stale identity.
static RUNTIME_IDENTITY_MEMO: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

pub(super) fn installed_runtime_identity(python: &Path, venv: &Path) -> String {
    let key = installed_runtime_stat_key(python, venv);
    if let Some(hit) = RUNTIME_IDENTITY_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .and_then(|memo| memo.get(&key))
    {
        return hit.clone();
    }
    let identity = compute_installed_runtime_identity(python, venv);
    let mut memo = RUNTIME_IDENTITY_MEMO
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let entries = memo.get_or_insert_with(HashMap::new);
    if entries.len() >= 16 {
        entries.clear();
    }
    entries.insert(key, identity.clone());
    identity
}

/// The content-hash identity, byte-for-byte the uncached computation the
/// stat-keyed memo in [`installed_runtime_identity`] wraps.
fn compute_installed_runtime_identity(python: &Path, venv: &Path) -> String {
    let mut hasher = sha2::Sha256::new();
    // A new binary that pins a different dill must miss every memo written
    // under the old pin even if the installed tree is byte-identical.
    hasher.update(
        format!(
            "dill-pin:{}\u{0}",
            pinned_dill_version().unwrap_or(super::STATE_SNAPSHOT_REQUIREMENT)
        )
        .as_bytes(),
    );
    match std::fs::metadata(python) {
        Ok(meta) => {
            let modified = meta
                .modified()
                .map_or_else(|_| "no-mtime".to_string(), |time| format!("{time:?}"));
            hasher.update(format!("py:{}:{}:{modified}", python.display(), meta.len()).as_bytes());
        }
        Err(error) => hasher.update(format!("py-error:{}:{error}", python.display()).as_bytes()),
    }
    for package in ["rlm", "dill"] {
        match installed_package_dir(venv, package) {
            Some(dir) => match hash_installed_tree(&dir) {
                Ok(hash) => hasher.update(format!("{package}:{hash}").as_bytes()),
                Err(error) => hasher.update(format!("{package}-error:{error}").as_bytes()),
            },
            None => hasher.update(format!("{package}-missing").as_bytes()),
        }
    }
    format!("sha256:{:x}", hasher.finalize())
}

/// The stat signature the identity memo keys on: the compiled dill pin, the
/// interpreter's stat, plus, for each runtime package, a hash over every
/// behavior-affecting file's `(relative path, mtime, size)` in sorted order.
/// It changes whenever a normal mutation does (an edit moves mtime, an
/// add/remove changes the file set, a reinstall moves mtimes), so a memo hit
/// implies the content hash would be unchanged.
fn installed_runtime_stat_key(python: &Path, venv: &Path) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(
        format!(
            "dill-pin:{}\u{0}",
            pinned_dill_version().unwrap_or(super::STATE_SNAPSHOT_REQUIREMENT)
        )
        .as_bytes(),
    );
    match std::fs::metadata(python) {
        Ok(meta) => {
            let modified = meta
                .modified()
                .map_or_else(|_| "no-mtime".to_string(), |time| format!("{time:?}"));
            hasher.update(format!("py:{}:{}:{modified}", python.display(), meta.len()).as_bytes());
        }
        Err(error) => hasher.update(format!("py-error:{}:{error}", python.display()).as_bytes()),
    }
    for package in ["rlm", "dill"] {
        match installed_package_dir(venv, package) {
            Some(dir) => match python_tree_stat_signature(&dir) {
                Ok(signature) => hasher.update(format!("{package}:{signature}").as_bytes()),
                Err(error) => hasher.update(format!("{package}-error:{error}").as_bytes()),
            },
            None => hasher.update(format!("{package}-missing").as_bytes()),
        }
    }
    format!("stat:{:x}", hasher.finalize())
}

/// Stat-only fingerprint of an installed tree: every behavior-affecting
/// file's relative path, mtime, and size, in sorted order (the same file set
/// and order as [`hash_installed_tree`], minus the content read). Bytecode
/// caches are excluded so imports don't move the signature.
fn python_tree_stat_signature(dir: &Path) -> anyhow::Result<String> {
    let mut files = Vec::new();
    collect_runtime_files(dir, &mut files)?;
    files.sort();
    let mut hasher = sha2::Sha256::new();
    for file in &files {
        let relative = file.strip_prefix(dir)?;
        let meta = std::fs::metadata(file)?;
        let modified = meta
            .modified()
            .map_or_else(|_| "no-mtime".to_string(), |time| format!("{time:?}"));
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(format!("{modified}:{}", meta.len()).as_bytes());
        hasher.update([0]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The installed `rlm` package under the venv's site-packages
/// (`<venv>/lib/python*/site-packages/rlm`).
#[cfg(test)]
pub(super) fn installed_rlm_dir(venv: &Path) -> Option<PathBuf> {
    installed_package_dir(venv, "rlm")
}

pub(super) fn installed_package_dir(venv: &Path, package: &str) -> Option<PathBuf> {
    let lib = venv.join("lib");
    let entries = std::fs::read_dir(&lib).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if !entry.file_name().to_string_lossy().starts_with("python") {
            continue;
        }
        let installed = entry.path().join("site-packages").join(package);
        if installed.is_dir() {
            return Some(installed);
        }
    }
    None
}

/// Content hash of an installed tree: every behavior-affecting file's
/// relative path and bytes, in sorted order (same witness shape as
/// `hash_runtime_source`) — packaged data files included, caches excluded.
fn hash_installed_tree(dir: &Path) -> anyhow::Result<String> {
    let mut files = Vec::new();
    collect_runtime_files(dir, &mut files)?;
    files.sort();
    let mut hasher = sha2::Sha256::new();
    for file in &files {
        let relative = file.strip_prefix(dir)?;
        hasher.update(relative.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(&std::fs::read(file)?);
        hasher.update([0]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// The memo key: every input the runtime-ready probe observes. The compiled
/// dill pin rides inside `runtime_identity` (and the installed identity), so
/// a binary requiring a different dill never reuses an older verdict.
pub(super) fn runtime_probe_key(
    python: &str,
    runtime_identity: &str,
    version_raw: &str,
    installed_identity: &str,
) -> String {
    format!(
        "{python}\u{0}{runtime_identity}\u{0}{installed_identity}\u{0}sha256:{:x}",
        sha2::Sha256::digest(version_raw.as_bytes())
    )
}

/// The runtime-ready check, memoized on success across two layers: the
/// process-global map first, then the on-disk cross-process memo (a fresh
/// process — every cold open's worker, every spawned child — starts with
/// an empty map, so the disk layer is what carries the verdict across
/// process boundaries). `version_raw` is the raw `.bootstrap-version` text
/// the caller already read; `installed_identity` is the installed-runtime
/// identity from [`installed_runtime_identity`]. The key is recomputed
/// fresh on every call — the content walk inside the identity is the
/// damage detector — so a hit skips only the two interpreter probes.
/// Managed-venv path only: a caller-owned `UNHARNESSED_KERNEL_PYTHON`
/// override never reaches this (it uses the direct probe, the d14
/// ruling), and no memo file is read or written for it.
pub(super) fn has_unharnessed_runtime_memoized(
    python: &str,
    runtime_identity: &str,
    version_raw: &str,
    installed_identity: &str,
    venv: &Path,
) -> bool {
    let key = runtime_probe_key(python, runtime_identity, version_raw, installed_identity);
    let memo_path = super::super::disk_memo::disk_memo_path(venv);
    if lock_probe_memo()
        .as_ref()
        .is_some_and(|memo| memo.contains_key(&key))
    {
        return true;
    }
    if super::super::disk_memo::disk_memo_hit(&memo_path, &key) {
        let mut memo = lock_probe_memo();
        let entries = memo.get_or_insert_with(HashMap::new);
        if entries.len() >= 16 {
            entries.clear();
        }
        entries.insert(key, memo_path);
        return true;
    }
    // One interpreter for both verdicts: the runtime-ready assertions and
    // the `dill` import share a process instead of paying two starts.
    if !runtime_and_dill_ready(python) {
        return false;
    }
    let mut memo = lock_probe_memo();
    let entries = memo.get_or_insert_with(HashMap::new);
    if entries.len() >= 16 {
        entries.clear();
    }
    super::super::disk_memo::disk_memo_write(&memo_path, &key);
    entries.insert(key, memo_path);
    true
}

/// Drop every memoized runtime-ready result, both layers: the in-process
/// map dies with this call, and every disk memo this process touched is
/// dropped (deleted, or atomically overwritten with the empty map when
/// the delete fails). The next kernel start re-runs the probe (and
/// rebuilds the venv when the probe finds it broken).
pub fn invalidate_runtime_probe_cache() {
    let tracked: Vec<PathBuf> = lock_probe_memo()
        .take()
        .map_or_default(|memo| memo.values().cloned().collect());
    for path in tracked {
        super::super::disk_memo::disk_memo_invalidate(&path);
    }
}

/// Drop only the in-process memo layer, leaving the on-disk layer intact:
/// the fresh-process simulation the disk-memo oracles use (a real fresh
/// process starts with an empty map and the disk file on disk). Unix
/// only: its callers are the unix socket-harness tests.
#[cfg(all(test, unix))]
pub(crate) fn clear_in_process_probe_memo_for_tests() {
    *lock_probe_memo() = None;
}

/// The failure modes this pins: three separate interpreter starts coming
/// back; a user-supplied skill label (quotes, newline) leaking into the
/// generated `-c` code or getting mangled on the way back; and extras vs
/// skills losing their distinct labels. A fake interpreter that records its
/// invocations and the code it was handed makes all three observable.
#[cfg(unix)]
#[test]
fn override_probe_uses_one_interpreter_and_keeps_labels_verbatim() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let count_path = dir.path().join("count");
    let code_path = dir.path().join("code");
    let python = dir.path().join("python");
    let skill_index = DEFAULT_RLM_EXTRA_PACKAGES.len();
    let script = format!(
        "#!/bin/sh\nprintf 'x\\n' >> '{}'\nprintf '%s\\n' \"$2\" >> '{}'\nprintf '__UH_MISSING_IMPORT__0\\n'\nprintf '__UH_MISSING_IMPORT__{}\\n'\n",
        count_path.display(),
        code_path.display(),
        skill_index
    );
    std::fs::write(&python, script).unwrap();
    std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();

    let skill = KernelPythonSkill {
        name: "odd \"quoted\"\nname".to_string(),
        import_name: "odd_skill".to_string(),
        package_path: dir.path().join("pkg"),
        pyproject_path: dir.path().join("pkg/pyproject.toml"),
    };
    let result = has_unharnessed_runtime(&python.to_string_lossy(), std::slice::from_ref(&skill));

    assert!(result.ready, "the fake emitted no not-ready marker");
    assert_eq!(
        std::fs::read_to_string(&count_path)
            .unwrap()
            .lines()
            .count(),
        1,
        "one interpreter start for runtime + extras + skills"
    );
    assert_eq!(
        missing_rlm_extra_import_labels(&result),
        [DEFAULT_RLM_EXTRA_PACKAGES[0].2]
    );
    let expected_skill = format!("{} ({})", skill.name, skill.import_name);
    assert_eq!(
        missing_python_skill_import_labels(&result),
        [expected_skill.as_str()]
    );
    let generated = std::fs::read_to_string(&code_path).unwrap();
    assert!(
        !generated.contains("quoted"),
        "caller-facing labels never enter generated Python: {generated}"
    );
    assert!(generated.contains(&format!("__UH_MISSING_IMPORT__{skill_index}")));
}
