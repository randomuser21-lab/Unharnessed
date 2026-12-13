//! `--continue` on a session folder that holds files this build cannot load.
//!
//! Failure list, measured on a local folder of 208 sessions (150 of them —
//! 1,24 MB, 4 days of history — written by an older build: a v3 header over
//! rows that carry no entry `seq`):
//! (1) `--continue` took the newest file by mtime and died on it, so a folder
//!     that held loadable sessions had none of them reachable without deleting
//!     the old files first;
//! (2) the selection never asked whether the file it picked loads: it asked
//!     only which file was touched last.
//!
//! The fix walks the candidates newest first and passes over a format refusal,
//! so the session the operator actually can resume is the one that opens. A
//! folder where NOTHING loads still refuses loudly: that is pinned by
//! `session_format_refusal_e2e.rs` (a single old session, no loadable one).
//!
//! The second test pins the seam the shallow selection leaves open: a file
//! whose FIRST row carries its `seq` but whose tail does not passes the two-line
//! check, and only the exact load may pass the selection on to the next file.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

fn sandbox() -> tempfile::TempDir {
    let sandbox = tempfile::TempDir::new().expect("sandbox");
    for dir in ["home", "cwd", "agent", "sessions"] {
        std::fs::create_dir_all(sandbox.path().join(dir)).expect("create sandbox directory");
    }
    sandbox
}

fn script(text: &str) -> String {
    format!("{{\"responses\":[\"{text}\"]}}")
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

/// One saved session, written by this build: the only session in the folder.
fn save_one_session(binary: &Path, sandbox: &Path) -> PathBuf {
    let (code, stdout, stderr) = run(
        binary,
        sandbox,
        &["-p", "first prompt"],
        &script("first answer"),
    );
    assert_eq!(code, Some(0), "the fixture session must be saved: {stderr}");
    assert_eq!(stdout.trim(), "first answer");
    let files = session_files(sandbox);
    assert_eq!(files.len(), 1, "the fixture folder holds one session");
    files[0].clone()
}

/// The session an older build wrote: the same rows, none of them carrying the
/// entry `seq` the current reader requires (the measured shape of 150 local
/// files).
fn write_without_entry_refs(source: &Path, target: &Path) {
    let rows = rows_of(source);
    let mut body = String::new();
    for row in rows {
        let mut row = row;
        row.as_object_mut().expect("a row object").remove("seq");
        body.push_str(&row.to_string());
        body.push('\n');
    }
    std::fs::write(target, body).expect("write the older session");
}

/// A session whose first row carries its `seq` and whose tail does not: the
/// two-line selection check passes it, the exact load refuses it.
fn write_with_an_unrefd_tail(source: &Path, target: &Path) {
    let mut body = std::fs::read_to_string(source).expect("read the fixture session");
    body.push_str(
        "{\"type\":\"message\",\"id\":\"noref\",\"parentId\":null,\
         \"timestamp\":\"2026-01-01T00:00:00.000Z\",\
         \"message\":{\"role\":\"user\",\"content\":\"a row from before the ref format\",\"timestamp\":0}}\n",
    );
    std::fs::write(target, body).expect("write the half-old session");
}

/// A session file's rows, ready to be rewritten.
fn rows_of(source: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(source)
        .expect("read the fixture session")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("a session row"))
        .collect()
}

/// Make `path` the newest file in the folder, which is what `--continue` used
/// to order by and nothing else.
fn make_newest(path: &Path) {
    let future = std::time::SystemTime::now() + Duration::from_mins(1);
    std::fs::File::options()
        .append(true)
        .open(path)
        .expect("open the copy")
        .set_modified(future)
        .expect("set the modification time");
}

#[test]
fn continue_passes_over_the_newer_session_this_build_refuses() {
    let sandbox = sandbox();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let loadable = save_one_session(&binary, sandbox.path());

    let refused = sandbox
        .path()
        .join("sessions")
        .join("00000000-0000-7000-8000-000000000001.jsonl");
    write_without_entry_refs(&loadable, &refused);
    make_newest(&refused);
    let refused_before = std::fs::read(&refused).expect("read the refused session");

    let (code, stdout, stderr) = run(
        &binary,
        sandbox.path(),
        &["-c", "-p", "second prompt"],
        &script("second answer"),
    );

    assert_eq!(
        code,
        Some(0),
        "the run must continue the loadable session instead of dying on the \
         newer one; stderr: {stderr}"
    );
    assert_eq!(stdout.trim(), "second answer");
    assert!(
        !stderr.contains("has no seq"),
        "the refused file must not be the one the run reports; got: {stderr}"
    );
    assert_eq!(
        std::fs::read(&refused).expect("the refused session is still readable"),
        refused_before,
        "a session the run passes over must not be rewritten"
    );
    let continued = std::fs::read_to_string(&loadable).expect("read the continued session");
    assert!(
        continued.contains("second prompt"),
        "the prompt must land in the loadable session:\n{continued}"
    );
}

#[test]
fn a_tail_the_shallow_selection_missed_also_passes_to_the_next_session() {
    let sandbox = sandbox();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let loadable = save_one_session(&binary, sandbox.path());

    let refused = sandbox
        .path()
        .join("sessions")
        .join("00000000-0000-7000-8000-000000000002.jsonl");
    write_with_an_unrefd_tail(&loadable, &refused);
    make_newest(&refused);
    let refused_before = std::fs::read(&refused).expect("read the refused session");

    let (code, stdout, stderr) = run(
        &binary,
        sandbox.path(),
        &["-c", "-p", "second prompt"],
        &script("second answer"),
    );

    assert_eq!(
        code,
        Some(0),
        "a file the first-row check admitted but the load refuses must not end \
         the run; stderr: {stderr}"
    );
    assert_eq!(stdout.trim(), "second answer");
    assert_eq!(
        std::fs::read(&refused).expect("the refused session is still readable"),
        refused_before,
        "a session the run passes over must not be rewritten"
    );
    let continued = std::fs::read_to_string(&loadable).expect("read the continued session");
    assert!(
        continued.contains("second prompt"),
        "the prompt must land in the loadable session:\n{continued}"
    );
}
