//! SIGKILL during a session write, then the resume that must find a coherent
//! session: binary level, no hand-written damage.
//!
//! Failure list (the hole this pins):
//! (1) no test ever killed the writer inside the batched-durability window —
//!     the row appended, the turn's single fsync (`window_cache::sync_pending`)
//!     not yet reached. Every crash fixture in the tree is damage rewritten by
//!     hand afterwards, so a resume that silently dropped the appended row (and
//!     restarted the served context at the tail) would have looked green;
//! (2) a kill mid-append leaves a torn tail. Appending blind merges the next
//!     row into the torn bytes; the open-time repair then drops the merged line
//!     whole and the VALID row just written disappears (`window_cache.rs`, the
//!     `(a)` arm — written before that fix, never killed into place);
//! (3) a SIGKILL leaves the runtime lease behind. A resume that reads the dead
//!     pid's lease as a live holder refuses the session, and the row the kill
//!     did not take becomes unreachable;
//! (4) the repair itself must keep every row it can still read (the header, the
//!     `seq_watermark` reservation) and must never serve the torn fragment as a
//!     phantom row.
//!
//! Both kills are delivered to the shipped binary: the first with
//! `Child::kill` (SIGKILL) inside the batched-durability window, the second
//! from a `LD_PRELOAD` shim that hands half of the row to the real `write(2)`
//! and then SIGKILLs the process inside that call — the tear a power cut or an
//! OOM kill leaves, with no clean stop anywhere in between.
#![cfg(unix)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

fn sandbox() -> tempfile::TempDir {
    let sandbox = tempfile::TempDir::new().expect("sandbox");
    for dir in ["home", "cwd", "agent", "sessions"] {
        std::fs::create_dir_all(sandbox.path().join(dir)).expect("create sandbox directory");
    }
    sandbox
}

fn sessions(sandbox: &Path) -> PathBuf {
    sandbox.join("sessions")
}

/// The binary invocation in the sandbox: fixture agent dir, no ambient
/// installation, no network, its own session folder.
fn command(binary: &Path, sandbox: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(binary);
    command
        .args(args)
        .arg("--session-dir")
        .arg(sessions(sandbox))
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("home"))
        .env("UNHARNESSED_OFFLINE", "1")
        .current_dir(sandbox.join("cwd"));
    command
}

fn script(text: &str) -> String {
    format!("{{\"responses\":[\"{text}\"]}}")
}

/// A writer left running: piped stdio so the harness owns both ends, stdin
/// closed so a mode that waits for a prompt never hangs the test.
fn spawn(
    binary: &Path,
    sandbox: &Path,
    args: &[&str],
    faux: &str,
    extra_env: &[(&str, &std::ffi::OsStr)],
) -> Child {
    let mut command = command(binary, sandbox, args);
    command
        .env("UNHARNESSED_FAUX_SCRIPT", faux)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command
        .spawn()
        .expect("failed to spawn the binary under test")
}

fn run(binary: &Path, sandbox: &Path, args: &[&str], faux: &str) -> (Option<i32>, String, String) {
    let output = command(binary, sandbox, args)
        .env("UNHARNESSED_FAUX_SCRIPT", faux)
        .stdin(Stdio::null())
        .output()
        .expect("failed to spawn the binary under test");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn session_files(sandbox: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(sessions(sandbox))
        .expect("read the session folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    files
}

/// Wait until the writer's journal carries `rows` user prompts and the writer
/// is still inside the turn: the row is appended, the turn's single fsync is
/// what the kill interrupts.
fn wait_for_user_rows(sandbox: &Path, rows: usize, timeout: Duration) -> PathBuf {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(file) = session_files(sandbox).into_iter().next() {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if text.matches("\"role\":\"user\"").count() >= rows {
                return file;
            }
        }
        assert!(
            Instant::now() < deadline,
            "the writer never appended {} turn row(s) under {}",
            rows,
            sessions(sandbox).display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Parse a session journal and assert the shape every reader rests on: one
/// complete JSON row per terminated line, no zero fill, a header first, unique
/// ids, and every `parentId` naming a row that came before it. A dangling
/// parent is exactly the phantom row a botched repair leaves behind, and it
/// restarts the served context at the tail.
fn journal(bytes: &[u8], context: &str) -> Vec<Value> {
    assert!(!bytes.is_empty(), "{context}: the journal is empty");
    assert!(
        !bytes.contains(&0),
        "{context}: the journal carries zero fill, a torn append"
    );
    assert_eq!(
        bytes.last(),
        Some(&b'\n'),
        "{context}: the journal does not end on a row boundary ({} bytes)",
        bytes.len()
    );
    let text = std::str::from_utf8(bytes).expect("session rows are utf8");
    let rows: Vec<Value> = text
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("{context}: torn row {line:?} does not parse: {error}")
            })
        })
        .collect();
    assert_eq!(
        rows[0]["type"], "session",
        "{context}: the first row must be the session header"
    );
    let mut seen: HashSet<String> = HashSet::new();
    let mut seqs: HashSet<u64> = HashSet::new();
    for (index, row) in rows.iter().enumerate() {
        let id = row["id"]
            .as_str()
            .unwrap_or_else(|| panic!("{context}: row {index} carries no id: {row}"));
        assert!(
            seen.insert(id.to_string()),
            "{context}: row id {id} appears twice"
        );
        if index == 0 {
            continue;
        }
        match row.get("parentId") {
            Some(Value::Null) => {}
            Some(Value::String(parent)) => assert!(
                seen.contains(parent.as_str()),
                "{context}: row {index} ({id}) names parent {parent}, which is not on disk (phantom row)"
            ),
            other => panic!("{context}: row {index} has no usable parentId: {other:?}"),
        }
        let seq = row["seq"]
            .as_u64()
            .unwrap_or_else(|| panic!("{context}: row {index} ({id}) carries no seq ordinal"));
        assert!(
            seqs.insert(seq),
            "{context}: seq {seq} is handed out twice (a repair lost the ordinal reservation)"
        );
    }
    rows
}

/// The user prompts a journal serves, in order: the transcript the next turn
/// reads back.
fn user_prompts(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .filter(|row| row["type"] == "message" && row["message"]["role"] == "user")
        .map(|row| match row["message"]["content"].as_array() {
            Some(blocks) => blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join(""),
            None => String::new(),
        })
        .collect()
}

fn assistant_count(rows: &[Value]) -> usize {
    rows.iter()
        .filter(|row| row["type"] == "message" && row["message"]["role"] == "assistant")
        .count()
}

// The shim: hand half of the row to the real `write(2)`, then SIGKILL the
// process inside that call. Only appends under the session folder are
// targeted (`UH_E2E_KILL_PREFIX`): the atomic-rewrite temp
// (`<file>.<pid>-<n>.tmp`) and the agent's own `logs/harness.jsonl` are left
// alone, so the tear lands in the session journal itself.
const KILL_MID_APPEND_SHIM: &str = r#"
#define _GNU_SOURCE
#include <dlfcn.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static ssize_t (*real_write)(int, const void *, size_t);

ssize_t write(int fd, const void *buf, size_t count) {
    if (real_write == NULL) {
        real_write = dlsym(RTLD_NEXT, "write");
    }
    const char *prefix = getenv("UH_E2E_KILL_PREFIX");
    if (prefix != NULL && count > 1) {
        char link[32];
        char path[4096];
        snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
        ssize_t len = readlink(link, path, sizeof path - 1);
        if (len > 0) {
            path[len] = '\0';
            if (strncmp(path, prefix, strlen(prefix)) == 0
                && strstr(path, ".jsonl") != NULL) {
                size_t half = count / 2;
                if (half > 0) {
                    real_write(fd, buf, half);
                }
                kill(getpid(), SIGKILL);
            }
        }
    }
    return real_write(fd, buf, count);
}
"#;

/// Build the shim, or report why it could not be built (the caller skips: a
/// missing C compiler is the sandbox's gap, not the session code's).
fn build_shim(dir: &Path) -> Option<PathBuf> {
    let source = dir.join("kill_mid_append.c");
    let library = dir.join("libkill_mid_append.so");
    std::fs::write(&source, KILL_MID_APPEND_SHIM).expect("write the shim source");
    let built = Command::new("cc")
        .args(["-shared", "-fPIC", "-O1", "-o"])
        .arg(&library)
        .arg(&source)
        .arg("-ldl")
        .output();
    match built {
        Ok(output) if output.status.success() => Some(library),
        Ok(output) => {
            eprintln!(
                "cc refused the kill shim; skipping the torn-tail e2e: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            None
        }
        Err(error) => {
            eprintln!("no C compiler for the kill shim; skipping the torn-tail e2e: {error}");
            None
        }
    }
}

#[test]
fn a_sigkill_between_the_append_and_the_turn_fsync_serves_the_row_it_left() {
    let sandbox = sandbox();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));

    // Turn 1 writes the journal and its header rows.
    let (code, stdout, stderr) = run(&binary, sandbox.path(), &["-p", "first"], &script("first"));
    assert_eq!(
        code,
        Some(0),
        "the first turn must save a session: {stderr}"
    );
    assert_eq!(stdout.trim(), "first");

    // Turn 2 resumes, so its user row is appended straight to the journal
    // (a windowed manager appends; the bootstrap rewrite is behind it). The
    // model call is paced far past the kill, so the turn's single fsync —
    // the one `sync_pending` folds every appended row into — has not run.
    let mut writer = spawn(
        &binary,
        sandbox.path(),
        &["-c", "-p", "second"],
        "{\"responses\":[{\"delayMs\":15000,\"text\":\"second\"}]}",
        &[],
    );
    let file = wait_for_user_rows(sandbox.path(), 2, Duration::from_secs(30));

    // SIGKILL, not a clean stop: no unwinding, no flush, no lease release.
    writer.kill().expect("SIGKILL the writer");
    let status = writer.wait().expect("reap the killed writer");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9),
        "the writer must die of SIGKILL, not exit cleanly: {status:?}"
    );

    let killed = std::fs::read(&file).expect("read the journal the killed writer left");
    let killed_rows = journal(&killed, "after the kill");
    assert_eq!(
        user_prompts(&killed_rows),
        vec!["first".to_string(), "second".to_string()],
        "the append the kill interrupted is the resumed turn's user row, on disk"
    );
    assert_eq!(
        assistant_count(&killed_rows),
        1,
        "the killed turn never reached its answer, so only turn 1's answer exists"
    );

    // Resume. The dead writer's lease is stale, its appended row is durable:
    // the new turn must serve that row (the faux `echoContext` answer dumps
    // every model-visible message) and append its own behind it.
    let (code, stdout, stderr) = run(
        &binary,
        sandbox.path(),
        &["-c", "-p", "third"],
        "{\"responses\":[{\"echoContext\":true}]}",
    );
    assert_eq!(
        code,
        Some(0),
        "the resume must open the killed session and take over its lease: {stderr}"
    );
    for served in ["user:first", "assistant:first", "user:second", "user:third"] {
        assert!(
            stdout.contains(served),
            "the resumed turn must be served {served:?}: a context restarted at the tail \
             drops the row the kill left\nserved context:\n{stdout}"
        );
    }

    let resumed = std::fs::read(&file).expect("read the resumed journal");
    assert!(
        resumed.starts_with(&killed),
        "no silent truncation: the resume must keep every byte the killed writer had on disk\n\
         killed {} bytes, resumed {} bytes",
        killed.len(),
        resumed.len()
    );
    let resumed_rows = journal(&resumed, "after the resume");
    assert_eq!(
        user_prompts(&resumed_rows),
        vec![
            "first".to_string(),
            "second".to_string(),
            "third".to_string()
        ],
        "both turns are served, in order: nothing dropped, nothing invented"
    );
    assert_eq!(
        assistant_count(&resumed_rows),
        2,
        "turn 1's answer plus the resumed turn's answer, and nothing for the killed turn"
    );
}

#[test]
fn a_sigkill_inside_the_append_leaves_a_torn_tail_the_resume_repairs() {
    let sandbox = sandbox();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let shim_dir = tempfile::TempDir::new().expect("shim directory");
    let Some(shim) = build_shim(shim_dir.path()) else {
        return;
    };

    // Turn 1 writes the journal and its header rows.
    let (code, _, stderr) = run(&binary, sandbox.path(), &["-p", "first"], &script("first"));
    assert_eq!(
        code,
        Some(0),
        "the first turn must save a session: {stderr}"
    );

    // Turn 2 appends its user row, and the kill lands inside that append:
    // half of the row reaches the file, then the process dies inside
    // `write(2)` — the tear a power cut leaves, with no clean stop.
    let session_prefix = format!("{}/", sessions(sandbox.path()).display());
    let mut writer = spawn(
        &binary,
        sandbox.path(),
        &["-c", "-p", "second"],
        &script("second"),
        &[
            ("LD_PRELOAD", shim.as_os_str()),
            ("UH_E2E_KILL_PREFIX", std::ffi::OsStr::new(&session_prefix)),
        ],
    );
    let status = writer.wait().expect("reap the killed writer");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9),
        "the shim must kill the writer inside the append: {status:?}"
    );

    let files = session_files(sandbox.path());
    assert_eq!(files.len(), 1, "the killed writer left one session file");
    let torn = std::fs::read(&files[0]).expect("read the torn journal");
    assert!(
        !torn.ends_with(b"\n"),
        "the fixture must be a genuine tear: the append stopped mid-row ({} bytes)",
        torn.len()
    );
    let fragment = torn
        .rsplit(|byte| *byte == b'\n')
        .next()
        .expect("a fragment after the last newline");
    assert!(
        serde_json::from_slice::<Value>(fragment).is_err(),
        "the torn fragment must not parse as a row: {fragment:?}"
    );
    assert!(
        fragment.windows(4).any(|window| window == b"user"),
        "the tear must land inside the user row the killed turn appended: {fragment:?}"
    );

    // Resume: the open-time repair re-terminates or drops the fragment, keeps
    // every row it can still read, and the new turn's row is appended as its
    // own line — never merged into the tear (window_cache's `(a)` arm).
    let (code, stdout, stderr) = run(
        &binary,
        sandbox.path(),
        &["-c", "-p", "third"],
        "{\"responses\":[{\"echoContext\":true}]}",
    );
    assert_eq!(
        code,
        Some(0),
        "a torn tail must not make the session unusable: {stderr}"
    );
    for served in ["user:first", "assistant:first", "user:third"] {
        assert!(
            stdout.contains(served),
            "the resumed turn must be served {served:?}\
             \nserved context:\n{stdout}"
        );
    }
    assert!(
        !stdout.contains("user:second"),
        "the torn row must never reach the model as a phantom prompt:\n{stdout}"
    );

    let repaired = std::fs::read(&files[0]).expect("read the repaired journal");
    let rows = journal(&repaired, "after the repair");
    assert_eq!(
        rows[0]["id"],
        torn_id(&torn),
        "the repair keeps the header it can still read"
    );
    assert!(
        rows.iter().any(|row| row["customType"] == "seq_watermark"),
        "the repair must keep the seq watermark row it can still read, or the next \
         ordinal is handed out twice"
    );
    assert_eq!(
        user_prompts(&rows),
        vec!["first".to_string(), "third".to_string()],
        "the torn row is dropped, never served as a phantom, and the resumed turn's \
         own row parses on its own line"
    );
    assert_eq!(
        assistant_count(&rows),
        2,
        "turn 1's answer plus the resumed turn's answer"
    );
}

/// The header row id of a journal, read without requiring the file to be
/// well-formed (the torn fixture is not).
fn torn_id(bytes: &[u8]) -> String {
    let first = bytes
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let row: Value = serde_json::from_slice(first).expect("the header row is complete");
    row["id"]
        .as_str()
        .expect("the header carries an id")
        .to_string()
}
