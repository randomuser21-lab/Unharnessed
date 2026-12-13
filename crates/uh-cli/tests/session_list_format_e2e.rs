//! `session/list` says which format each saved conversation is in.
//!
//! Failure list, measured on a local folder of 208 sessions (150 of them
//! written by an older build: a v3 header over rows with no entry `seq`):
//! (1) `session/list` answered `{ sessionId, cwd, title, updatedAt, _meta:
//!     { path, current } }` and nothing else, so a file this build refuses to
//!     load was listed exactly like one it opens — the picker showed 208
//!     resumable conversations where 58 were;
//! (2) the operator only learned the difference by picking one and reading the
//!     refusal.
//!
//! Each row now carries `_meta.unharnessed.format { version, loadable }`, and
//! `loadable` is the same answer the `--continue` selection makes (pinned end
//! to end by `session_continue_e2e.rs`).

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

mod common;

use common::AcpChild;

const TIMEOUT: Duration = Duration::from_mins(1);

fn script(text: &str) -> String {
    format!("{{\"responses\":[\"{text}\"]}}")
}

/// One real session, written by this build into `sessions`.
fn save_one_session(binary: &Path, home: &Path, sessions: &Path) -> PathBuf {
    let output = Command::new("timeout")
        .arg("30")
        .arg(binary)
        .args(["-p", "first prompt", "--session-dir"])
        .arg(sessions)
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("UNHARNESSED_OFFLINE", "1")
        .env("UNHARNESSED_FAUX_SCRIPT", script("first answer"))
        .current_dir(home)
        .output()
        .expect("failed to spawn the fixture run");
    assert!(
        output.status.success(),
        "the fixture session must be saved: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut files: Vec<PathBuf> = std::fs::read_dir(sessions)
        .expect("read the session folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 1, "the fixture folder holds one session");
    files.remove(0)
}

/// The session an older build wrote: the same rows, none of them carrying the
/// entry `seq` the current reader requires.
fn write_without_entry_refs(source: &Path, target: &Path) {
    let body = std::fs::read_to_string(source).expect("read the fixture session");
    let mut older = String::new();
    for line in body.lines().filter(|line| !line.trim().is_empty()) {
        let mut row: Value = serde_json::from_str(line).expect("a session row");
        row.as_object_mut().expect("a row object").remove("seq");
        older.push_str(&row.to_string());
        older.push('\n');
    }
    std::fs::write(target, older).expect("write the older session");
}

/// The `_meta.unharnessed.format` of the listed row whose file is `file_name`.
fn format_of(sessions: &Value, file_name: &str) -> Value {
    let rows = sessions.as_array().expect("the answer lists sessions");
    let row = rows
        .iter()
        .find(|row| {
            row["_meta"]["unharnessed"]["path"]
                .as_str()
                .is_some_and(|path| path.ends_with(file_name))
        })
        .unwrap_or_else(|| panic!("a listed row for {file_name}: {sessions}"));
    row["_meta"]["unharnessed"]["format"].clone()
}

#[test]
fn a_listed_session_says_which_format_it_is_and_whether_this_build_loads_it() {
    let home = tempfile::TempDir::new().expect("sandbox");
    let sessions = home.path().join("sessions");
    std::fs::create_dir_all(&sessions).expect("create the session folder");

    let loadable = save_one_session(
        Path::new(env!("CARGO_BIN_EXE_unharnessed")),
        home.path(),
        &sessions,
    );
    let older_name = "00000000-0000-7000-8000-000000000001.jsonl";
    write_without_entry_refs(&loadable, &sessions.join(older_name));

    let child = Command::new(env!("CARGO_BIN_EXE_unharnessed"))
        .args(["--mode", "acp", "--session-dir"])
        .arg(&sessions)
        .env("HOME", home.path())
        .env("TMPDIR", home.path())
        .env("UNHARNESSED_OFFLINE", "1")
        .env("UNHARNESSED_FAUX_SCRIPT", script("unused"))
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary present");
    let mut client = AcpChild::wrap(child, home);

    let init = client.request(
        "initialize",
        &json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": { "name": "session-list-e2e", "title": "E2E", "version": "0.0.1" },
        }),
    );
    let (frame, _) = client.wait_response(init, TIMEOUT);
    assert!(
        frame.get("result").is_some(),
        "initialize must answer: {frame}"
    );

    let list = client.request("session/list", &json!({}));
    let (frame, _) = client.wait_response(list, TIMEOUT);
    let sessions_json = frame["result"]["sessions"].clone();
    let rows = sessions_json.as_array().expect("the answer lists sessions");
    assert_eq!(rows.len(), 2, "both files are listed: {sessions_json}");

    let loadable_name = loadable.file_name().unwrap().to_string_lossy().into_owned();
    assert_eq!(
        format_of(&sessions_json, &loadable_name),
        json!({ "version": 3, "loadable": true }),
        "the session this build wrote is loadable"
    );
    assert_eq!(
        format_of(&sessions_json, older_name),
        json!({ "version": 3, "loadable": false }),
        "the session an older build wrote is listed and marked as one no resume opens"
    );
}
