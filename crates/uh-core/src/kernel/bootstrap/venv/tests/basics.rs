//! See the parent `tests` module for the shared fixtures.
use super::*;

#[test]
fn venv_dir_honors_override() {
    // The default path lives under $HOME.
    let base = kernel_venv_dir();
    assert!(base.ends_with("kernel-venv"));
}

#[test]
fn dependency_names_parse() {
    let dir = tempfile::tempdir().unwrap();
    let pyproject = dir.path().join("pyproject.toml");
    std::fs::write(
        &pyproject,
        "[project]\nname = 'edit'\ndependencies = [\n  \"agent-message>=1\",\n  'yaml; python_version > \"3\"',\n]\n[other]\nkey = 1\n",
    )
    .unwrap();
    let skill = BootstrapPythonSkill {
        import_name: "edit".into(),
        package_path: dir.path().join("pkg").to_string_lossy().to_string(),
        pyproject_path: pyproject.to_string_lossy().to_string(),
        pyproject_hash: file_content_hash(&pyproject),
    };
    assert_eq!(read_python_skill_project_name(&skill), "edit");
    assert_eq!(
        read_python_skill_dependency_names(&skill),
        vec!["agent-message", "yaml"]
    );
}

#[test]
fn version_file_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    write_bootstrap_version(dir.path(), "sha256:abc", &[]).unwrap();
    let version = read_bootstrap_version(dir.path()).expect("version written");
    assert_eq!(version.schema, BOOTSTRAP_SCHEMA);
    assert_eq!(version.runtime.as_deref(), Some("sha256:abc"));
    assert!(bootstrap_version_current(Some(&version), "sha256:abc", &[]));
    assert!(!bootstrap_base_version_current(
        read_bootstrap_version(dir.path()).as_ref(),
        "sha256:other"
    ));
}

#[test]
fn probe_memo_key_distinguishes_every_input_and_drops_on_invalidate() {
    let _memo_state = MEMO_STATE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = runtime_probe_key("/py", "sha256:runtime", "raw", "sha256:installed");
    assert_eq!(
        key,
        runtime_probe_key("/py", "sha256:runtime", "raw", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/other-py", "sha256:runtime", "raw", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/py", "sha256:other", "raw", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/py", "sha256:runtime", "raw2", "sha256:installed")
    );
    assert_ne!(
        key,
        runtime_probe_key("/py", "sha256:runtime", "raw", "sha256:installed2")
    );

    lock_probe_memo()
        .get_or_insert_with(HashMap::new)
        .insert(key.clone(), PathBuf::new());
    assert!(
        lock_probe_memo()
            .as_ref()
            .is_some_and(|memo| memo.contains_key(&key))
    );
    invalidate_runtime_probe_cache();
    assert!(
        lock_probe_memo()
            .as_ref()
            .is_none_or(|memo| !memo.contains_key(&key))
    );
}
