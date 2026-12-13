//! An older session format is refused by the shipped binary, not migrated.
//!
//! Failure list:
//! (1) a v2 file (the `hookMessage` role) is opened, gets its header rewritten
//!     to v3, and every `hookMessage` row disappears from the transcript: the
//!     upgrade silently loses the user's history instead of refusing;
//! (2) a v1 file (no `version` field) is loaded as if it were current;
//! (3) the refusal does not say which format was found, so the operator can
//!     not tell an old file from a corrupt one.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn sandbox() -> tempfile::TempDir {
    let sandbox = tempfile::TempDir::new().expect("sandbox");
    for dir in ["home", "cwd", "agent", "sessions"] {
        std::fs::create_dir_all(sandbox.path().join(dir)).expect("create sandbox directory");
    }
    sandbox
}

fn run(binary: &Path, sandbox: &Path, args: &[&str], faux: &str) -> (Option<i32>, String, String) {
    let output = Command::new("timeout")
        .arg("30")
        .arg(binary)
        .args(args)
        .arg("--session-dir")
        .arg(sandbox.join("sessions"))
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("home"))
        .env("UNHARNESSED_OFFLINE", "1")
        .env("UNHARNESSED_FAUX_SCRIPT", faux)
        .current_dir(sandbox.join("cwd"))
        .output()
        .expect("failed to spawn binary under test");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn session_files(sandbox: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(sandbox.join("sessions"))
        .expect("read the session folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    files
}

fn script(text: &str) -> String {
    format!("{{\"responses\":[\"{text}\"]}}")
}

#[test]
fn a_session_written_by_an_older_format_is_refused_by_version() {
    let sandbox = sandbox();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));

    // One real session, written by this build.
    let (code, _, stderr) = run(&binary, sandbox.path(), &["-p", "first"], &script("first"));
    assert_eq!(code, Some(0), "the run must save a session: {stderr}");
    let files = session_files(sandbox.path());
    assert_eq!(files.len(), 1, "one session file");

    // Turn it into what the previous format wrote: header version 2 and a row
    // whose role is the old `hookMessage`.
    let original = std::fs::read_to_string(&files[0]).expect("read the session");
    let older = original
        .replacen("\"version\":3", "\"version\":2", 1)
        .replacen("\"role\":\"user\"", "\"role\":\"hookMessage\"", 1);
    assert_ne!(older, original, "the fixture must change the file");
    std::fs::write(&files[0], &older).expect("write the older session");

    // The binary refuses it and says which format it found.
    let (code, _, stderr) = run(
        &binary,
        sandbox.path(),
        &["-c", "-p", "second"],
        &script("second"),
    );
    assert_ne!(code, Some(0), "an older session must not open: {stderr}");
    assert!(
        stderr.contains("format v2"),
        "the refusal names the format it found; got: {stderr}"
    );
    assert!(
        stderr.contains("start a new session"),
        "the refusal says what to do; got: {stderr}"
    );

    // And the file on disk is byte-identical: refusing never rewrites.
    assert_eq!(
        std::fs::read_to_string(&files[0]).expect("the session is still readable"),
        older,
        "a refused session must not be rewritten"
    );
}
