//! E2E (D2b): the user-facing dynamic-compaction surface on the real binary.
//!
//! A session is created by two `--continue` runs, a `compression_block` row is
//! journaled into its JSONL (the shape `compress` writes), and the print
//! driver then runs the two session commands:
//!
//! (a) `/context` names the active block with the refs it folds and what it
//!     saved, and lists what is left foldable;
//! (b) `/decompress b1` unfolds it: the journal gets one `expanded` transition
//!     and `/context` afterwards reports no active block;
//! (c) a second `/decompress b1` is a no-op success, not an error and not a
//!     second transition;
//! (d) `/decompress b9` fails cleanly: exit 1, the raw error on stderr, and not
//!     one byte written to the journal;
//! (e) a result row is a `session_slash_command_result`, the custom type the
//!     model's context never serves.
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

fn events(stdout: &str) -> Vec<serde_json::Value> {
    stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .expect("json events")
}

/// The text of every `session_slash_command_result` row the stream carried.
fn command_results(events: &[serde_json::Value]) -> Vec<String> {
    events
        .iter()
        .filter(|event| {
            event["type"] == "message_end"
                && event["message"]["customType"] == "session_slash_command_result"
        })
        .filter_map(|event| {
            let content = &event["message"]["content"];
            content
                .as_str()
                .or_else(|| content[0]["text"].as_str())
                .map(str::to_string)
        })
        .collect()
}

fn custom_rows(file: &Path, custom_type: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["customType"] == custom_type)
        .collect()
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

fn journal_block(home: &Path, block_id: &str) {
    let file = session_file(home);
    let (first_id, _) = row_ref(&file, "first question");
    let (first_answer_id, _) = row_ref(&file, "the first answer");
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
            "blockId": block_id,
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
    let mut body = std::fs::read_to_string(&file).expect("session file");
    body.push('\n');
    body.push_str(&block.to_string());
    body.push('\n');
    std::fs::write(&file, body).expect("session file rewritten");
}

fn setup() -> tempfile::TempDir {
    let home = tempfile::TempDir::new().unwrap();
    write_settings(home.path());
    let script = serde_json::json!({ "responses": ["the first answer"] });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", "first question"],
        &script,
    );
    assert_eq!(code, 0, "run A stderr: {stderr}");
    let script = serde_json::json!({ "responses": ["the second answer"] });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "second question"],
        &script,
    );
    assert_eq!(code, 0, "run B stderr: {stderr}");
    journal_block(home.path(), "b1");
    home
}

/// One `/command` run as `(results, stderr, exit code)`.
fn run_command(home: &Path, command: &str) -> (Vec<String>, String, i32) {
    let script = serde_json::json!({ "responses": ["unused"] });
    let (stdout, stderr, code) = run_in_home(
        home,
        &["--continue", "--mode", "json", "-p", command],
        &script,
    );
    (command_results(&events(&stdout)), stderr, code)
}

#[test]
fn context_names_the_block_and_decompress_unfolds_it_exactly_once() {
    let home = setup();
    let file = session_file(home.path());
    let first_seq = row_ref(&file, "first question").1;
    let first_answer_seq = row_ref(&file, "the first answer").1;

    // (a) `/context`: the active block, the refs it folds, what it saved, and
    // what is left foldable. The refs are the rows' persisted seqs, and the
    // header is the one the model is served.
    let (results, stderr, code) = run_command(home.path(), "/context");
    assert_eq!(code, 0, "/context stderr: {stderr}");
    let context = results
        .iter()
        .find(|text| text.contains("<context-fold b1"))
        .unwrap_or_else(|| panic!("/context names the block: {results:?}"));
    let header = format!("<context-fold b1 m{first_seq:05}\u{2013}m{first_answer_seq:05}>");
    assert!(context.contains(&header), "the block's header:\n{context}");
    assert!(
        context.contains("tokens saved"),
        "what it saved:\n{context}"
    );
    assert!(context.contains("foldable:"), "what is left:\n{context}");
    // The block's own words: its topic, and the summary the rebuild serves in
    // its place (the originals stay in the session).
    assert!(
        context.contains("the first exchange:"),
        "the block's topic:\n{context}"
    );
    assert!(
        context.contains("The user opened with a greeting"),
        "the block's summary:\n{context}"
    );

    // A result row is the slash-command type, never served to the model.
    let result_rows = custom_rows(&file, "session_slash_command_result");
    assert!(
        !result_rows.is_empty(),
        "the result row is durable: {}",
        file.display()
    );

    // (b) `/decompress b1` unfolds it: one `expanded` transition, and the
    // originals are served again.
    let before_states = custom_rows(&file, "compression_block_state").len();
    let (results, stderr, code) = run_command(home.path(), "/decompress b1");
    assert_eq!(code, 0, "/decompress stderr: {stderr}");
    assert!(
        results.iter().any(|text| text.contains("b1 expanded")),
        "the unfold is reported: {results:?}"
    );
    let states = custom_rows(&file, "compression_block_state");
    assert_eq!(states.len(), before_states + 1, "one transition written");
    assert_eq!(states.last().unwrap()["data"]["blockId"], "b1");
    assert_eq!(states.last().unwrap()["data"]["expanded"], true);

    let (results, stderr, code) = run_command(home.path(), "/context");
    assert_eq!(code, 0, "second /context stderr: {stderr}");
    let context = results.join("\n");
    assert!(
        context.contains("active blocks: (none)"),
        "nothing masks after the unfold:\n{context}"
    );
    assert!(
        !context.contains("<context-fold b1"),
        "the unfolded block is no longer named:\n{context}"
    );

    // (c) a second unfold is a success no-op: no error, no second transition.
    let (results, stderr, code) = run_command(home.path(), "/decompress b1");
    assert_eq!(code, 0, "second /decompress stderr: {stderr}");
    assert!(
        results.iter().any(|text| text.contains("already expanded")),
        "the no-op is said: {results:?}"
    );
    assert_eq!(
        custom_rows(&file, "compression_block_state").len(),
        before_states + 1,
        "no second transition"
    );

    // (d) an unknown id fails cleanly and writes nothing.
    let (_, stderr, code) = run_command(home.path(), "/decompress b9");
    assert_eq!(code, 1, "an unknown block fails the command");
    assert!(
        stderr.contains("no block b9"),
        "the error names the id: {stderr}"
    );
    assert_eq!(
        custom_rows(&file, "compression_block_state").len(),
        before_states + 1,
        "the failed call wrote nothing"
    );
    assert!(
        custom_rows(&file, "compression_block")
            .iter()
            .all(|row| row["data"]["blockId"] != "b9"),
        "no b9 block appeared"
    );
}

#[test]
fn a_slash_command_with_no_argument_is_a_named_error() {
    let home = setup();
    let file = session_file(home.path());
    let before = std::fs::read_to_string(&file).unwrap();
    let (_, stderr, code) = run_command(home.path(), "/decompress");
    assert_eq!(code, 1);
    // One branch, not a disjunction: `stderr.contains("needs a block id") ||
    // stderr.contains("needs a block id (`b3`)")` was equivalent to its left
    // term (the right one CONTAINS it), so it could never change the outcome and
    // the usage example the command ships — the part a user actually needs —
    // was never asserted. Trimming the error to "needs a block id" went green.
    assert!(
        stderr.contains("needs a block id (`b3`) or an entry ref (`m00123`)"),
        "the usage is said, example included: {stderr}"
    );
    let after = std::fs::read_to_string(&file).unwrap();
    let states = |body: &str| {
        body.lines()
            .filter(|line| line.contains("compression_block_state"))
            .count()
    };
    assert_eq!(
        states(&after),
        states(&before),
        "no argument writes nothing"
    );
}
