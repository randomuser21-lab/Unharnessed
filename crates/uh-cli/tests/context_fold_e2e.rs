//! E2E (C3 + C6): the served context is rebuilt by masking, on the real
//! binary, across real restarts.
//!
//! The session is created by two separate `--continue` runs, so every process
//! below is a fresh rebuild from the JSONL. A `compression_block` row is then
//! journaled into the file (the shape the `compress` tool will write; that
//! tool is out of this change's scope), and the next runs ask the faux provider
//! to echo the model-visible context. The battery pins:
//!
//! (a) one active block serves exactly ONE `<context-fold b3 …>` line, at the
//!     block's position, with its summary and without the covered bodies;
//! (b) the surviving rows keep the refs the FILE gave them (`<acp>mNNNNN</acp>`
//!     matches the row's persisted `seq`, not its position);
//! (c) two restarts render the same state byte for byte (the second echo
//!     starts with the first one's whole output);
//! (d) the covered originals are still in the JSONL: masking is a rendering.
use std::path::{Path, PathBuf};
use std::process::Command;

fn run_in_home(home: &Path, args: &[&str], script: &serde_json::Value) -> (String, String, i32) {
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let output = Command::new(bin)
        .args(args)
        .env("HOME", home)
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        .env_remove("UNHARNESSED_CODING_AGENT_DIR")
        .env_remove("UNHARNESSED_SESSION_DIR")
        .env_remove("UNHARNESSED_CODING_AGENT_SESSION_DIR")
        .env_remove("RLM_DEPTH")
        .current_dir(home)
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

fn write_settings(home: &Path) {
    let agent_dir = home.join(".unharnessed");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "compaction": { "agentDriven": true } }).to_string(),
    )
    .unwrap();
}

/// The session JSONL the runs wrote (the newest one under `HOME`).
fn session_file(home: &Path) -> PathBuf {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                // Session rows only: the run also writes `logs/*.jsonl`.
                let is_session = std::fs::read_to_string(&path)
                    .is_ok_and(|body| body.starts_with("{\"type\":\"session\""));
                if is_session {
                    found.push(path);
                }
            }
        }
    }
    let mut found = Vec::new();
    walk(&home.join(".unharnessed"), &mut found);
    found.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    });
    found.pop().expect("a session file was written")
}

/// The echoed model-visible context of one run: the assistant `message_end`
/// whose text is the per-message dump the faux provider produces.
fn echoed_context(events: &[serde_json::Value]) -> String {
    events
        .iter()
        .find(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("<acp tokens="))
        })
        .and_then(|event| event["message"]["content"][0]["text"].as_str())
        .expect("an echoContext turn carrying the tagged context")
        .to_string()
}

fn events(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .expect("json events")
}

/// `(id, seq)` of the first row carrying `needle`.
fn row_ref(file: &Path, needle: &str) -> (String, u64) {
    let body = std::fs::read_to_string(file).expect("session file");
    for line in body.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if !line.contains(needle) {
            continue;
        }
        let id = entry["id"].as_str().expect("row id").to_string();
        let seq = entry["seq"].as_u64().expect("row seq");
        return (id, seq);
    }
    panic!("no row carrying {needle:?} in {}", file.display());
}

#[test]
#[allow(clippy::too_many_lines)] // Four numbered phases against the journal.
fn a_journaled_block_masks_its_coverage_and_refs_survive_restarts() {
    let home = tempfile::TempDir::new().unwrap();
    write_settings(home.path());

    // Run A: the session is created (one user turn, one answer).
    let script = serde_json::json!({ "responses": ["the first answer"] });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", "first question"],
        &script,
    );
    assert_eq!(code, 0, "run A stderr: {stderr}");

    // Run B: a real restart, continuing the same session.
    let script = serde_json::json!({ "responses": ["the second answer"] });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "second question"],
        &script,
    );
    assert_eq!(code, 0, "run B stderr: {stderr}");

    // Journal one compression block over the first exchange, exactly as the
    // `compress` tool writes it: a `custom` row on the branch's tip.
    let file = session_file(home.path());
    let (first_id, first_seq) = row_ref(&file, "first question");
    let (first_answer_id, first_answer_seq) = row_ref(&file, "the first answer");
    let last = std::fs::read_to_string(&file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .next_back()
        .expect("rows");
    let parent = last["id"].as_str().expect("tip id").to_string();
    let seq = last["seq"].as_u64().expect("tip seq") + 1;
    let block = serde_json::json!({
        "type": "custom",
        "customType": "compression_block",
        "data": {
            "blockId": "b1",
            "runId": "e2e",
            "tier": 0,
            "topic": "the first exchange",
            "summary": "The user opened with a greeting; the assistant answered it.",
            "coverage": [first_id, first_answer_id],
            "compressedTokens": 6000,
            "createdAt": "2026-01-01T00:00:00.000Z",
        },
        "id": "block-row-1",
        "parentId": parent,
        "timestamp": "2026-01-01T00:00:01.000Z",
        "seq": seq,
    });
    {
        let mut body = std::fs::read_to_string(&file).expect("session file");
        body.push('\n');
        body.push_str(&block.to_string());
        body.push('\n');
        std::fs::write(&file, body).expect("session file rewritten");
    }
    let second_seq = row_ref(&file, "second question").1;

    // Run C (restart): the covered exchange is folded into one line.
    let script = serde_json::json!({
        "responses": [{ "echoContext": true }, { "text": "the third answer" }]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "third question"],
        &script,
    );
    assert_eq!(code, 0, "run C stderr: {stderr}");
    let echoed = echoed_context(&events(&stdout));

    // (a) exactly one fold line, naming the covered span and carrying the
    // summary, at the block's position (after the second exchange).
    let folds = echoed.matches("<context-fold b1 ").count();
    assert_eq!(folds, 1, "exactly one fold line:\n{echoed}");
    assert!(
        echoed.contains(&format!(
            "<context-fold b1 m{first_seq:05}\u{2013}m{first_answer_seq:05}>"
        )),
        "the header names the covered span:\n{echoed}"
    );
    assert!(
        echoed.contains("The user opened with a greeting;"),
        "the summary is served:\n{echoed}"
    );
    // The covered bodies are gone from the model's view ...
    assert!(!echoed.contains("first question"), "masked:\n{echoed}");
    assert!(!echoed.contains("the first answer"), "masked:\n{echoed}");
    // ... and the rows after the block keep their own persisted refs (b).
    assert!(
        echoed.contains(&format!(">m{second_seq:05}</acp>")),
        "the second question keeps its file ref m{second_seq:05}:\n{echoed}"
    );

    // (d) the originals never left the file: masking is a rendering.
    let body = std::fs::read_to_string(&file).expect("session file");
    assert!(body.contains("first question"), "the original row is kept");
    assert!(
        body.contains("the first answer"),
        "the original row is kept"
    );

    // Run D (restart again): the same state renders the same bytes.
    let script = serde_json::json!({
        "responses": [{ "echoContext": true }, { "text": "the fourth answer" }]
    });
    let (stdout_d, stderr_d, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fourth question"],
        &script,
    );
    assert_eq!(code, 0, "run D stderr: {stderr_d}");
    let echoed_d = echoed_context(&events(&stdout_d));
    assert!(
        echoed_d.starts_with(&echoed),
        "the second restart renders the same state byte for byte:\n--- run C ---\n{echoed}\n--- run D ---\n{echoed_d}"
    );
}
