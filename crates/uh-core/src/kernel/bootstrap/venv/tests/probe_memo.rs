//! See the parent `tests` module for the shared fixtures.
use super::*;

/// The out-of-band-detection trio, on a fake venv whose interpreter is
/// a shell script that counts its own invocations: the memo must hit on
/// an unchanged venv (the perf point), miss when the installed `rlm`
/// tree is mutated or the interpreter is replaced (the parity point:
/// the probe re-runs and detects the damage), and miss after
/// invalidation.
#[cfg(unix)]
#[test]
fn probe_memo_misses_on_out_of_band_venv_mutation() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();

    // The fake interpreter: records each invocation, then runs the probe
    // verdict the control file asks for (empty = success).
    let control = dir.path().join("verdict");
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> {}\nif [ -s {} ]; then exit 1; fi\nexit 0\n",
            counter.display(),
            control.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        1,
        "cold call probes runtime and dill in one interpreter"
    );

    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 1, "unchanged venv hits the memo");

    // Out-of-band mutation of the installed rlm: the memo must miss and
    // the probe must re-run (the detection the parity review demands).
    std::fs::write(rlm.join("core.py"), "y = 2\n").unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "installed-rlm mutation re-probes once instead of masking"
    );

    // Out-of-band interpreter replacement: same detection.
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> {}\nif [ -s {} ]; then exit 1; fi\nexit 0\n# replaced\n",
            counter.display(),
            control.display()
        ),
    )
    .unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 3, "interpreter replacement re-probes once");

    // Fingerprint-invisible damage (the fake's verdict file, standing in
    // for interpreter-internal breakage the witnesses cannot see): the
    // memo still hits — the masked class, whose detection happens at
    // kernel-START failure time (the manager invalidates the memo and
    // the provisioner retry re-probes).
    std::fs::write(&control, "broken\n").unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 3, "invisible damage alone does not re-probe");

    // After a failed start (the invalidation it performs), the next
    // readiness check re-probes and DETECTS the damage.
    invalidate_runtime_probe_cache();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 4, "a failing probe is never memoized");

    // Healing plus another invalidation restores readiness through a
    // real probe, never a stale memo.
    std::fs::remove_file(&control).unwrap();
    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 5, "invalidation re-probes once");

    // An uninstalled runtime (the out-of-band uninstall class) must
    // re-probe rather than mask: the installed-rlm witness disappears,
    // so the real probe runs again (this fake one still passes).
    std::fs::remove_dir_all(&rlm).unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 6, "an uninstalled rlm re-probes once");

    // A deleted interpreter must miss the memo without a probe
    // invocation (the interpreter stat witness fails): readiness flips
    // false because the probe cannot even run.
    std::fs::remove_file(&python).unwrap();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        6,
        "a deleted interpreter misses on stat without running"
    );
}

/// The cross-process layer, pinned: a fresh process (empty in-process
/// map — every cold open's worker and every spawned child boots as
/// one) hits the on-disk memo under the same identity key and runs
/// ZERO interpreter probes. The key recomputation (the content walk)
/// is the damage detector; only the probes are skipped.
#[cfg(unix)]
#[test]
fn disk_memo_hits_across_a_fresh_process_with_zero_probes() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!("#!/bin/sh\necho x >> {}\nexit 0\n", counter.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        1,
        "the cold call probes runtime and dill in one interpreter and publishes the disk memo"
    );
    // A fresh process: the in-process map is empty, the verdict lives
    // on disk under the same key.
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        1,
        "a fresh process hits the disk memo with zero interpreter invocations"
    );
    // Invalidation drops both layers.
    invalidate_runtime_probe_cache();
    assert!(
        !crate::kernel::bootstrap::disk_memo::disk_memo_path(&venv).exists(),
        "invalidation dropped the on-disk layer too"
    );
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "the next start after invalidation re-probes"
    );
}

/// Damage across processes: process A memoizes, the venv is damaged
/// out of band, and a FRESH process must miss both layers through the
/// freshly recomputed key and re-probe — never a stale cross-process
/// verdict.
#[cfg(unix)]
#[test]
fn disk_memo_damage_across_processes_misses_and_reprobes() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!("#!/bin/sh\necho x >> {}\nexit 0\n", counter.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 1);

    // An out-of-band rlm mutation: process B misses and re-probes.
    clear_in_process_probe_memo_for_tests();
    std::fs::write(rlm.join("core.py"), "y = 2\n").unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "process B re-probes after the out-of-band rlm mutation"
    );

    // The out-of-band uninstall class: same detection in the fresh
    // process (this fake probe still passes; the real one fails and
    // the provisioner rebuilds).
    clear_in_process_probe_memo_for_tests();
    std::fs::remove_dir_all(&rlm).unwrap();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        3,
        "process B re-probes after the rlm uninstall"
    );

    // A repair to the EXACT already-verified content: the restored
    // state matches the verdict the cold call published, so a fresh
    // process HITS the disk memo with zero probes — restoring to a
    // known-good verified state is the memo working as designed.
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        3,
        "a repair to the already-published content hits the disk memo without re-probing"
    );

    // A rewritten version file (a newer concurrent daemon rebuilt the
    // venv) fails the cheap version check before any probe or memo
    // lookup: the rebuild path, not a stale-verdict path.
    clear_in_process_probe_memo_for_tests();
    write_bootstrap_version(&venv, "sha256:other-runtime", &[]).unwrap();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        3,
        "a version-file rewrite fails the cheap check before any probe"
    );

    // A deleted interpreter misses on the stat witness without a probe
    // invocation, in the fresh process too.
    std::fs::remove_file(&python).unwrap();
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        3,
        "a deleted interpreter misses without running"
    );
}

/// The masked class, pinned against the DISK layer: fingerprint-
/// invisible damage is masked by a cross-process hit until the first
/// failed kernel start drops BOTH layers and the retry re-probes and
/// detects. This is the widened window the disclosure describes —
/// in #2857 the in-process memo died with the process; here the
/// window runs until the first failed start, with the same
/// single-failure-then-heal end state.
#[cfg(unix)]
#[test]
fn disk_memo_masked_class_hits_across_processes_until_invalidation() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let control = dir.path().join("verdict");
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!(
            "#!/bin/sh\necho x >> {}\nif [ -s {} ]; then exit 1; fi\nexit 0\n",
            counter.display(),
            control.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 1);

    // Fingerprint-invisible damage: the verdict file stands in for
    // interpreter-internal breakage the witnesses cannot see.
    std::fs::write(&control, "broken\n").unwrap();
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        1,
        "the disk hit masks the invisible damage — the widened window"
    );

    // The failed kernel start invalidates BOTH layers; the retry
    // re-probes and DETECTS.
    invalidate_runtime_probe_cache();
    assert!(
        !crate::kernel::bootstrap::disk_memo::disk_memo_path(&venv).exists(),
        "the disk layer dropped with the in-process one"
    );
    assert!(!kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        2,
        "the retry re-probes in one combined interpreter and detects"
    );

    // Healing republishes through a real probe, never a stale memo.
    std::fs::remove_file(&control).unwrap();
    clear_in_process_probe_memo_for_tests();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 3);
}

/// The write-vs-invalidate race: a late atomic write landing after an
/// invalidation resurrects a key-valid entry. That is BENIGN — the
/// entry's key matches the current environment, so the verdict was
/// honestly earned — and the next failed start re-invalidates. No
/// locking: the race's cost equals base's own behavior under the
/// same breakage.
#[cfg(unix)]
#[test]
fn disk_memo_late_write_after_invalidate_is_benign() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::tempdir().unwrap();
    let venv = dir.path().join("venv");
    let rlm = venv.join("lib/python3.11/site-packages/rlm");
    std::fs::create_dir_all(&rlm).unwrap();
    std::fs::write(rlm.join("__init__.py"), "x = 1\n").unwrap();
    let counter = dir.path().join("count");
    let python = dir.path().join("python");
    std::fs::write(
        &python,
        format!("#!/bin/sh\necho x >> {}\nexit 0\n", counter.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&python, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_bootstrap_version(&venv, "sha256:runtime", &[]).unwrap();
    let python_str = python.to_string_lossy().to_string();
    let probe_count = || {
        std::fs::read_to_string(&counter).map_or(0, |text| {
            text.lines().filter(|l| !l.trim().is_empty()).count()
        })
    };

    invalidate_runtime_probe_cache();
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(probe_count(), 1);

    // The failed start invalidates both layers...
    invalidate_runtime_probe_cache();
    assert!(!crate::kernel::bootstrap::disk_memo::disk_memo_path(&venv).exists());
    // ...while a concurrent process whose probe just passed publishes
    // its verdict between the clear and the retry.
    let (_, raw) = read_bootstrap_version_raw(&venv);
    let key = runtime_probe_key(
        &python_str,
        "sha256:runtime",
        &raw,
        &installed_runtime_identity(Path::new(&python_str), &venv),
    );
    crate::kernel::bootstrap::disk_memo::disk_memo_write(
        &crate::kernel::bootstrap::disk_memo::disk_memo_path(&venv),
        &key,
    );

    // The retry hits the late entry: benign, honestly earned.
    assert!(kernel_ready(&python_str, &venv, "sha256:runtime", &[]));
    assert_eq!(
        probe_count(),
        1,
        "the late write's key-valid entry serves the retry without a probe"
    );
    // The next failed start re-invalidates.
    invalidate_runtime_probe_cache();
    assert!(!crate::kernel::bootstrap::disk_memo::disk_memo_path(&venv).exists());
}
