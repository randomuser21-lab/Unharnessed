//! A session file with two content rows on one entry ref, binary level.
//!
//! The failure this pins, written before the fix: `validate_entry_refs` checked
//! that every row HAS a `seq`, never that two rows do not share one. A ref
//! resolves through `seq` (`compact_session::acp` keeps the last match in
//! branch order), so a duplicated ordinal silently answers `decompress` with
//! the wrong row — a session loaded without a word, and served as correct.
//!
//! The sequence: a real `-p` run writes one session, the test appends a second
//! copy of its first content row (same id, same `seq`: the state a hand edit, a
//! concatenation or two lease tables produce), and `-c` must refuse to open it,
//! naming the ref and the file — never repair it, never truncate it.
//!
//! A `custom/seq_watermark` row is exempt (a reservation retried after a failed
//! `fsync` can leave it twice on disk, and it is not addressable): the second
//! test appends a copy of THAT row and the session must still open.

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

fn command(binary: &Path, sandbox: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("timeout");
    command
        .arg("60")
        .arg(binary)
        .args(args)
        .arg("--session-dir")
        .arg(sandbox.join("sessions"))
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("home"))
        .env("UNHARNESSED_OFFLINE", "1")
        .env("UNHARNESSED_FAUX_SCRIPT", "{\"responses\":[\"first\"]}")
        .current_dir(sandbox.join("cwd"));
    command
}

fn run(binary: &Path, sandbox: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let output = command(binary, sandbox, args)
        .output()
        .expect("failed to spawn binary under test");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn only_session(sandbox: &Path) -> PathBuf {
    let mut files: Vec<PathBuf> = std::fs::read_dir(sandbox.join("sessions"))
        .expect("read the session folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 1, "exactly one session file: {files:?}");
    files.remove(0)
}

/// The first line of `kind` (the matcher sees the whole line), and its `seq`.
fn first_line_with(file: &Path, matches: impl Fn(&str) -> bool) -> (String, u64) {
    let content = std::fs::read_to_string(file).expect("read the session");
    for line in content.lines() {
        if !matches(line) {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line).expect("a session row");
        let seq = value
            .get("seq")
            .and_then(serde_json::Value::as_u64)
            .expect("the row carries a seq");
        return (line.to_string(), seq);
    }
    panic!("no row matched in {}", file.display());
}

fn append_copy(file: &Path, line: &str) {
    let mut content = std::fs::read_to_string(file).expect("read the session");
    content.push_str(line);
    content.push('\n');
    std::fs::write(file, content).expect("append the duplicate row");
}

// (a) two CONTENT rows on one ref: refused, named, nothing rewritten.
#[test]
fn a_duplicated_entry_ref_is_refused_at_load_and_the_file_is_not_rewritten() {
    let sandbox = sandbox();
    let binary = Path::new(env!("CARGO_BIN_EXE_unharnessed"));

    let (code, _, stderr) = run(binary, sandbox.path(), &["-p", "first"]);
    assert_eq!(code, Some(0), "the first run must save a session: {stderr}");
    let file = only_session(sandbox.path());

    let (line, seq) = first_line_with(&file, |line| line.contains("\"type\":\"message\""));
    append_copy(&file, &line);
    let damaged = std::fs::read_to_string(&file).expect("read back");

    let (code, _, stderr) = run(binary, sandbox.path(), &["-c", "-p", "second"]);

    assert_eq!(
        code,
        Some(1),
        "a session with two rows on one ref must not load: {stderr}"
    );
    let refusal = format!("m{seq:05}");
    assert!(
        stderr.contains(&refusal),
        "the refusal must name the ambiguous ref ({refusal}); got: {stderr}"
    );
    assert!(
        stderr.contains(file.to_string_lossy().as_ref()),
        "the refusal must name the file; got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("the file is still there"),
        damaged,
        "a refused load must not repair, truncate or rewrite the session"
    );
}

// (b) the reservation row is exempt: the retried-reservation state still opens.
#[test]
fn a_repeated_seq_watermark_row_still_opens() {
    let sandbox = sandbox();
    let binary = Path::new(env!("CARGO_BIN_EXE_unharnessed"));

    let (code, _, stderr) = run(binary, sandbox.path(), &["-p", "first"]);
    assert_eq!(code, Some(0), "the first run must save a session: {stderr}");
    let file = only_session(sandbox.path());

    let (line, _) = first_line_with(&file, |line| line.contains("\"seq_watermark\""));
    append_copy(&file, &line);

    let (code, _, stderr) = run(binary, sandbox.path(), &["-c", "-p", "second"]);

    assert_eq!(
        code,
        Some(0),
        "a repeated seq_watermark row is bookkeeping, not a collision: {stderr}"
    );
}
