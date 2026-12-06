//! See the parent `tests` module for the shared fixtures.
use super::*;

/// Live (ignored by default; run with `--ignored` on a machine with a
/// kernel venv under `HOME`): the memo behavior against a REAL
/// interpreter and a REAL `rlm` import — the probe result on the
/// counting-wrapper venv must come from the memo while the installed
/// tree is unchanged, and must re-run (and fail) when the installed
/// `rlm` tree is removed out of band.
#[cfg(unix)]
#[test]
#[ignore = "live: needs a real kernel venv under HOME (bench VMs)"]
fn live_probe_memo_reprobes_when_installed_rlm_is_removed() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let real_venv = kernel_venv_dir();
    let real_python = kernel_venv_python(&real_venv);
    if !real_python.is_file() {
        eprintln!("kernel python {real_python:?} not found; skipping live probe test");
        return;
    }
    let Some(real_rlm) = installed_rlm_dir(&real_venv) else {
        eprintln!("installed rlm not found; skipping live probe test");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("venv");
    let site = fake.join("lib/python3.11/site-packages");
    let rlm = site.join("rlm");
    let dill = site.join("dill");
    let real_dill = installed_package_dir(&real_venv, "dill")
        .expect("installed dill is required for the live runtime probe");
    for (source, target_dir) in [(&real_rlm, &rlm), (&real_dill, &dill)] {
        std::fs::create_dir_all(target_dir).unwrap();
        let mut files = Vec::new();
        collect_runtime_files(source, &mut files).unwrap();
        for file in &files {
            let target = target_dir.join(file.strip_prefix(source).unwrap());
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(file, &target).unwrap();
        }
    }

    let counter = dir.path().join("count");
    let python = fake.join("bin/python");
    std::fs::create_dir_all(python.parent().unwrap()).unwrap();
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> \"{}\"\nPYTHONPATH={:?} exec \"{}\" -S \"$@\"\n",
            counter.display(),
            site,
            real_python.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let identity = resolve_runtime_identity();
    write_bootstrap_version(&fake, &identity, &[]).unwrap();

    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        1,
        "cold call probes runtime and dill in one interpreter"
    );

    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(probe_count(), 1, "unchanged venv hits the memo");

    std::fs::remove_dir_all(&rlm).unwrap();
    assert!(
        !kernel_ready(&python.to_string_lossy(), &fake, &identity, &[]),
        "an uninstalled rlm must be detected, not masked"
    );
    assert_eq!(
        probe_count(),
        2,
        "the out-of-band rlm uninstall re-probed once (the dill check is combined)"
    );

    let mut files = Vec::new();
    collect_runtime_files(&real_rlm, &mut files).unwrap();
    for file in &files {
        let target = rlm.join(file.strip_prefix(&real_rlm).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(file, &target).unwrap();
    }
    invalidate_runtime_probe_cache();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        3,
        "the restored runtime re-probed once after invalidation"
    );

    std::fs::remove_dir_all(&dill).unwrap();
    assert!(
        !kernel_ready(&python.to_string_lossy(), &fake, &identity, &[]),
        "a removed dill import must not be hidden by the memo"
    );
    assert_eq!(probe_count(), 4, "the removed dill re-probed once");

    // EXTENDED SEQUENCE (the cross-process layer): restore dill,
    // re-probe through a real verdict, then simulate a fresh process
    // and pin that the disk hit runs ZERO real interpreter probes.
    // The counts above stay the pre-extension sequence the #2857
    // record carries; the extension below is labeled as such.
    let mut files = Vec::new();
    collect_runtime_files(&real_dill, &mut files).unwrap();
    for file in &files {
        let target = dill.join(file.strip_prefix(&real_dill).unwrap());
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::copy(file, &target).unwrap();
    }
    invalidate_runtime_probe_cache();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        5,
        "the restored dill re-probes once after invalidation"
    );
    // The fresh-process leg: the in-process map is empty, the verdict
    // lives on disk under the real content-walk key.
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(
        &python.to_string_lossy(),
        &fake,
        &identity,
        &[]
    ));
    assert_eq!(
        probe_count(),
        5,
        "a fresh process hits the disk memo with ZERO real interpreter invocations"
    );
}

/// Live-gated closure freeze (run with `--ignored` on a machine with a
/// real kernel venv): the runtime-ready probe's import closure must
/// stay stdlib-or-rlm-relative at MODULE level, because the memo
/// fingerprints exactly the interpreter + `rlm` + `dill` trees — a
/// module-level third-party import inside the closure would widen the
/// probe's observable surface beyond what the key covers. The test
/// AST-parses the INSTALLED runtime sources with the real python, so
/// it pins the shipped artifact, not the repo checkout.
#[test]
#[ignore = "live: needs a real kernel venv under HOME (bench VMs)"]
fn live_probe_closure_is_stdlib_or_rlm_relative() {
    #[derive(Debug, serde::Deserialize)]
    struct ClosureReport {
        closure: Vec<String>,
        violations: Vec<String>,
    }

    let real_venv = kernel_venv_dir();
    let real_python = kernel_venv_python(&real_venv);
    if !real_python.is_file() {
        eprintln!("kernel python {real_python:?} not found; skipping live closure test");
        return;
    }
    let Some(real_rlm) = installed_rlm_dir(&real_venv) else {
        eprintln!("installed rlm not found; skipping live closure test");
        return;
    };
    let script = r#"import ast, json, sys

stdlib = {
    "inspect", "__future__", "typing", "dataclasses", "enum", "functools",
    "collections", "contextlib", "copy", "datetime", "itertools", "json",
    "os", "pathlib", "re", "shutil", "subprocess", "sys", "time", "uuid",
    "hashlib", "base64", "signal", "threading", "abc", "io", "textwrap",
    "warnings", "asyncio", "types", "stat", "unicodedata", "atexit",
    "secrets", "selectors", "socket", "struct", "fcntl", "termios", "ast",
    "codecs", "contextvars", "ctypes", "linecache", "platform",
    "tempfile", "traceback",
}

def collect(nodes, found):
    for node in nodes:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            continue
        if isinstance(node, ast.Import):
            for alias in node.names:
                found.append((node.lineno, alias.name))
        elif isinstance(node, ast.ImportFrom):
            if not (node.level and node.level > 0):
                found.append((node.lineno, node.module or ""))
        body = getattr(node, "body", None)
        if body:
            collect(body, found)

def path_of(module, root):
    if module in ("rlm",):
        return root + "/__init__.py"
    if module.startswith("rlm."):
        return root + "/" + module.split(".", 1)[1].replace(".", "/") + ".py"
    return None

root = sys.argv[1]
seed = ["rlm", "rlm.mcp", "rlm.bash", "rlm.repl"]
closure = []
pending = list(seed)
violations = []
while pending:
    module = pending.pop(0)
    if module in closure:
        continue
    closure.append(module)
    path = path_of(module, root)
    if path is None:
        continue
    try:
        tree = ast.parse(open(path, encoding="utf-8").read(), filename=path)
    except FileNotFoundError:
        violations.append(module + ": closure file missing")
        continue
    found = []
    collect(tree.body, found)
    for lineno, target in found:
        head = target.split(".")[0]
        if head == "rlm":
            pending.append(target)
        elif head not in stdlib:
            violations.append(module + ":" + str(lineno) + ": " + target)

print(json.dumps({"closure": sorted(closure), "violations": violations}))
"#;
    let output = std::process::Command::new(&real_python)
        .arg("-c")
        .arg(script)
        .arg(&real_rlm)
        .output()
        .expect("the real python must run the closure parse");
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    assert!(output.status.success(), "closure parse failed: {stderr}");
    let report: ClosureReport = serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("unparseable closure report {stdout:?}: {error}"));
    // The seed set mirrors the RUNTIME_READY_CHECK's imports; if either
    // changes, this test is the tripwire.
    assert!(
        report.closure.contains(&"rlm.mcp".to_string())
            && report.closure.contains(&"rlm.bash".to_string())
            && report.closure.contains(&"rlm.repl".to_string()),
        "the frozen closure seed is wrong: {report:?}"
    );
    assert!(
        report.violations.is_empty(),
        "the probe import closure grew beyond rlm+stdlib (closure {:?}): {:?}",
        report.closure,
        report.violations
    );
}
