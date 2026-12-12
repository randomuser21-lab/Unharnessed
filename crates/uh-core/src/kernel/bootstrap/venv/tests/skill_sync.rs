//! See the parent `tests` module for the shared fixtures.
use super::*;

#[test]
fn extra_recorded_skills_do_not_force_reinstall() {
    // A session's set ([edit]) must be served by a venv that also carries
    // records from other sessions ([websearch]): the file is a cache.
    let recorded = Some(vec![
        skill("edit", "/skills/edit", "h1"),
        skill("websearch", "/skills/websearch", "h2"),
    ]);
    let current = [skill("edit", "/skills/edit", "h1")];
    assert!(recorded_skills_cover(recorded.as_deref(), &current));
    // A missing record (new session skill) does force a sync.
    assert!(!recorded_skills_cover(
        recorded.as_deref(),
        &[
            skill("edit", "/skills/edit", "h1"),
            skill("deploy", "/skills/deploy", "h3")
        ],
    ));
    // A changed pyproject hash does force a sync.
    assert!(!recorded_skills_cover(
        recorded.as_deref(),
        &[skill("edit", "/skills/edit", "changed")],
    ));
    // No records at all: nothing is covered.
    assert!(!recorded_skills_cover(None, &current));
    assert!(recorded_skills_cover(None, &[]));
}

#[cfg(unix)]
#[tokio::test]
async fn skill_sync_batches_missing_installs_into_one_uv_call() {
    // A fake uv records its args: every missing skill must land in ONE
    // invocation, and already-installed skills must stay out of it.
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    std::fs::create_dir_all(dir.path().join("skills/edit")).unwrap();
    std::fs::create_dir_all(dir.path().join("skills/deploy")).unwrap();
    write_bootstrap_version(
        &venv,
        "sha256:rt",
        &[skill(
            "edit",
            dir.path().join("skills/edit").to_str().unwrap(),
            "h1",
        )],
    )
    .unwrap();
    let skills = vec![
        skill(
            "edit",
            dir.path().join("skills/edit").to_str().unwrap(),
            "h1",
        ),
        skill(
            "deploy",
            dir.path().join("skills/deploy").to_str().unwrap(),
            "h2",
        ),
    ];
    sync_python_skills(
        uv.to_str().unwrap(),
        &venv,
        dir.path().join("python").as_path(),
        "sha256:rt",
        &skills,
        &EnsureKernelPythonOptions::default(),
    )
    .await
    .unwrap();
    let calls = uv_invocations(dir.path());
    assert_eq!(calls.len(), 1, "one batched uv invocation: {calls:?}");
    assert!(
        calls[0].contains("deploy"),
        "the missing skill installs: {calls:?}"
    );
    assert!(
        !calls[0].contains("skills/edit"),
        "the installed skill is not reinstalled: {calls:?}"
    );
    assert_eq!(calls[0].matches("--editable").count(), 1);
    let version = read_bootstrap_version(&venv).expect("version written");
    assert_eq!(
        version.python_skills.as_ref().map(Vec::len),
        Some(2),
        "both skills recorded"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn skill_sync_falls_back_to_per_skill_installs_on_batch_failure() {
    // A batch covering several skills fails; the fallback retries each
    // missing skill alone, so one broken skill still costs only its own
    // warning and the healthy skills still install.
    let dir = tempfile::tempdir().unwrap();
    let uv = fake_uv(
        dir.path(),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\ncase \"$*\" in *broken*) exit 1;; esac\nexit 0\n",
            dir.path().join("uv.log").display()
        ),
    );
    let venv = dir.path().join("venv");
    std::fs::create_dir_all(&venv).unwrap();
    let skills = vec![
        skill("edit", "/skills/edit", "h1"),
        skill("broken", "/skills/broken", "h2"),
    ];
    let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut options = EnsureKernelPythonOptions::default();
    let sink = warnings.clone();
    options.on_progress = Some(std::sync::Arc::new(move |message: &str| {
        sink.lock().unwrap().push(message.to_string());
    }));
    sync_python_skills(
        uv.to_str().unwrap(),
        &venv,
        dir.path().join("python").as_path(),
        "sha256:rt",
        &skills,
        &options,
    )
    .await
    .unwrap();
    let calls = uv_invocations(dir.path());
    assert_eq!(
        calls.len(),
        3,
        "one failed batch then one call per skill: {calls:?}"
    );
    assert!(
        calls[0].contains("edit") && calls[0].contains("broken"),
        "the batch covers both skills: {calls:?}"
    );
    let warnings = warnings.lock().unwrap();
    assert!(
        warnings.len() == 1 && warnings[0].contains("broken"),
        "one warning naming the broken skill: {warnings:?}"
    );
    let version = read_bootstrap_version(&venv).expect("version written");
    let recorded = version
        .python_skills
        .as_ref()
        .expect("skills recorded")
        .iter()
        .map(|s| s.import_name.clone())
        .collect::<Vec<_>>();
    assert_eq!(recorded, vec!["edit"], "only the healthy skill is recorded");
}
