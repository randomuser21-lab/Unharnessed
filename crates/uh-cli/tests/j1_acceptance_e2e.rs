//! J1 acceptance — the six criteria of the dynamic compaction contract, on the
//! real binary with the scripted faux provider.
//!
//! These tests do not pin today's implementation: they pin the contract the
//! objective locks (V0 decisions 2, 3, 5, 6, 9) and `tools/acp.rs` publishes.
//! A criterion that cannot hold as stated is said so in its test, with the
//! tolerance it gets instead.
//!
//! (a) a fold journals the `compression_block` row with its summary AND the
//!     covered entries' bodies byte for byte (equality on the bodies, not a
//!     prefix), and the served context carries the fold as ONE `user:` line;
//! (b) unfolding a block renders the pre-fold context again, byte for byte on
//!     every row the control session also carries (the tolerated suffix is the
//!     tested session's own later turns, which the control does not have);
//! (c) three successive processes keep the same `mNNNNN` on the same rows: the
//!     third starts from the SECOND state (so a restart that re-mints a `seq`
//!     is visible), and a fourth, replayed from the first state, renders the
//!     same context byte for byte as the second (whole echoes compared, not a
//!     prefix);
//! (d) a rewind after a fold keeps the refs and no block masks by mistake:
//!     rewound inside the block's branch the coverage stays masked and the block
//!     expands there; rewound to the intermediate position (after the block row,
//!     before its transition) it expands again, so the decision is the BRANCH's;
//!     rewound before the block it masks nothing and the receipt says why;
//! (e) two processes starting from ONE session file render exactly the same
//!     context (whole echoes compared, two independent `HOME`s);
//! (f) three invalid `compress` calls write NO journal row and leave every
//!     pre-existing row rendered byte for byte as it was. A reversed range is
//!     NOT one of them: the objective locks "reversed => swapped + note", so
//!     the normalized fold is pinned in the same test as the contract's
//!     definition of "invalid".
//!
//! The token counts a fold reports must agree with `acp_status` and with
//! `_meta.unharnessed.context` at the same instant: (d) checks the three.
//!
//! The touchstone rule for every assertion below: a receipt copied into the
//! echoed context can satisfy a loose `contains`, so a fold is only "served"
//! when a line STARTS with `user:<context-fold`.

#![allow(clippy::cast_possible_truncation, clippy::too_many_lines)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

mod common;

use common::AcpChild;

const TIMEOUT: Duration = Duration::from_mins(1);

// ---------------------------------------------------------------------------
// The print-mode harness (shared shape with `context_fold_e2e` and
// `acp_tools_e2e`: one fresh HOME per process, the scripted provider).
// ---------------------------------------------------------------------------

fn run_in_home(home: &Path, args: &[&str], script: &Value) -> (String, String, i32) {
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

/// Agent-driven compaction on, with the small resident tail the fold fixtures
/// need (the production default keeps 20 000 recent tokens).
fn write_agent_driven_settings(home: &Path) {
    let agent_dir = home.join(".unharnessed");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "compaction": {
                "agentDriven": true,
                "keepRecentTokens": 3_000,
                "reserveTokens": 4_096,
            }
        })
        .to_string(),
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
    walk(home, &mut found);
    found.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    });
    found.pop().expect("a session file was written")
}

fn events(stdout: &str) -> Vec<Value> {
    stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .expect("json events")
}

/// The model-visible context of one run: the assistant `message_end` holding
/// the faux `echoContext` dump, one `role:text` line per served message.
fn echoed_context(events: &[Value]) -> String {
    events
        .iter()
        .filter(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("<acp tokens="))
        })
        .find_map(|event| event["message"]["content"][0]["text"].as_str())
        .unwrap_or_else(|| {
            let seen: Vec<String> = events
                .iter()
                .filter(|event| event["type"] == "message_end")
                .map(|event| {
                    format!(
                        "{}:{}",
                        event["message"]["role"],
                        event["message"]["content"].as_array().map_or(0, Vec::len)
                    )
                })
                .collect();
            panic!("an echoContext turn carrying the tagged context; saw {seen:?}")
        })
        .to_string()
}

/// Every tool result text of the run.
fn tool_results(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event["type"] == "message_end" && event["message"]["role"] == "toolResult")
        .filter_map(|event| event["message"]["content"][0]["text"].as_str())
        .map(str::to_string)
        .collect()
}

/// A prompt/text blob of about `chars` characters with a distinctive head and
/// a filler unique to THIS row.
fn blob(label: &str, filler: &str, chars: usize) -> String {
    let mut text = label.to_string();
    while text.chars().count() < chars {
        text.push_str(" lorem ipsum ");
        text.push_str(filler);
    }
    text
}

/// The `custom` rows of `kind` in the session file, as JSON.
fn custom_rows(file: &Path, kind: &str) -> Vec<Value> {
    rows(file)
        .into_iter()
        .filter(|row| row["customType"] == kind)
        .collect()
}

/// Every JSON row of a session file.
fn rows(file: &Path) -> Vec<Value> {
    std::fs::read_to_string(file)
        .unwrap_or_else(|error| panic!("{}: {error}", file.display()))
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// The model-visible text of one stored message row.
fn row_text(row: &Value) -> String {
    match &row["message"]["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A tool-call turn for the faux provider.
fn call(name: &str, arguments: &Value) -> Value {
    serde_json::json!({ "content": [ { "type": "toolCall", "name": name, "arguments": arguments } ] })
}

/// The `id -> seq` map of every row that has both (the refs the file mints).
fn seqs_by_id(file: &Path) -> BTreeMap<String, u64> {
    rows(file)
        .into_iter()
        .filter_map(|row| Some((row["id"].as_str()?.to_string(), row["seq"].as_u64()?)))
        .collect()
}

/// The `(role, seq)` sequence of the rows a session file gained after `before`.
fn appended_rows(before: &Path, after: &Path) -> Vec<(String, u64)> {
    let known = seqs_by_id(before);
    rows(after)
        .into_iter()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            if known.contains_key(id) {
                return None;
            }
            Some((
                row["message"]["role"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                row["seq"].as_u64()?,
            ))
        })
        .collect()
}

/// The `mNNNNN` ref of one `<acp …>mNNNNN</acp>` tag and the text it decorates.
fn tagged_line(line: &str) -> Option<(&str, &str)> {
    let start = line.find("<acp ")?;
    let open = start + line[start..].find('>')? + 1;
    let rest = &line[open..];
    let close = rest.find("</acp>")?;
    Some((&rest[..close], &rest[close + "</acp>".len()..]))
}

/// Copy the newest session file of `from` into `to`, so a second HOME resumes
/// the very same history (the control of a before/after comparison).
fn copy_session(from: &Path, to: &Path) {
    let source = session_file(from);
    let dir = to.join(".unharnessed").join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let name = source.file_name().expect("a file name");
    let body = std::fs::read_to_string(&source).expect("read the session");
    let mut lines = body.lines();
    // `--continue` resolves the session for the CURRENT cwd, which the header
    // records: a plain copy would be invisible to the control HOME.
    let mut header: Value =
        serde_json::from_str(lines.next().expect("a header")).expect("a session header");
    header["cwd"] = serde_json::json!(to.display().to_string());
    let mut rest = String::new();
    for line in lines {
        rest.push_str(line);
        rest.push('\n');
    }
    std::fs::write(
        dir.join(name),
        format!(
            "{}\n{rest}",
            serde_json::to_string(&header).expect("header")
        ),
    )
    .expect("copy the session");
}

/// Restore a saved session file in place (a restart from the very same state),
/// dropping the window cache the aborted run left beside it.
fn restore_session(saved: &Path, target: &Path) {
    std::fs::copy(saved, target).unwrap_or_else(|error| panic!("restore: {error}"));
    if let Some(dir) = target.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.contains("window-cache") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// Copy a session file verbatim into another HOME (the header's `cwd` points
/// at `to`, which `--continue` resolves on).
fn copy_session_verbatim(from: &Path, to: &Path) {
    let dir = to.join(".unharnessed").join("sessions");
    std::fs::create_dir_all(&dir).unwrap();
    let name = from.file_name().expect("a file name");
    let body = std::fs::read_to_string(from).expect("read the session");
    let mut lines = body.lines();
    let mut header: Value =
        serde_json::from_str(lines.next().expect("a header")).expect("a session header");
    header["cwd"] = serde_json::json!(to.display().to_string());
    let mut rest = String::new();
    for line in lines {
        rest.push_str(line);
        rest.push('\n');
    }
    std::fs::write(
        dir.join(name),
        format!(
            "{}\n{rest}",
            serde_json::to_string(&header).expect("header")
        ),
    )
    .expect("copy the session");
}

/// The first foldable range `acp_status` reports (`m00004–m00007`) and the
/// number of messages it covers: the file's own refs, already trimmed at the
/// protected tail.
fn foldable_range(home: &Path, prompt: &str) -> (String, usize) {
    let script = serde_json::json!({
        "responses": [ call("acp_status", &json!({})), { "text": "checked" } ]
    });
    let (stdout, stderr, code) = run_in_home(
        home,
        &["--continue", "--mode", "json", "-p", prompt],
        &script,
    );
    assert_eq!(code, 0, "status stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let status = results
        .iter()
        .find(|text| text.contains("foldable: "))
        .unwrap_or_else(|| panic!("an acp_status readout with a foldable range: {results:?}"));
    let line = status
        .split("foldable: ")
        .nth(1)
        .expect("the foldable line")
        .lines()
        .next()
        .expect("one line");
    let range = line
        .split_whitespace()
        .next()
        .expect("the range")
        .to_string();
    let msgs = line
        .split('(')
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse::<usize>().ok())
        .expect("the message count");
    (range, msgs)
}

/// The count that follows `needle` in a receipt (`Compressed 4 message(s)`).
fn receipt_count(receipt: &str, needle: &str) -> usize {
    receipt
        .split(needle)
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("{needle:?} in the receipt: {receipt}"))
}

/// The number of message lines a whole echo renders.
fn message_lines(echo: &str) -> Vec<&str> {
    echo.lines()
        .filter(|line| {
            ["user:", "assistant:", "toolResult:", "unknown:"]
                .iter()
                .any(|role| line.starts_with(role))
        })
        .collect()
}

/// A fold line SERVED as its own message: the `user:<context-fold bN …>` line
/// and the summary that follows it, up to the next message line.
///
/// A fold line quoted inside an earlier echo's answer (an `assistant:` row
/// whose body is a whole dump) is NOT one: only a line that starts the
/// message counts, which is what the receipt copied into a tool result can
/// never be.
fn served_fold(echo: &str, block: &str) -> Option<String> {
    let lines: Vec<&str> = echo.lines().collect();
    let header = format!("user:<context-fold {block} ");
    let start = lines.iter().position(|line| line.starts_with(&header))?;
    let mut text = String::new();
    for line in &lines[start..] {
        if !text.is_empty()
            && ["user:", "assistant:", "toolResult:", "unknown:"]
                .iter()
                .any(|role| line.starts_with(role))
        {
            break;
        }
        text.push_str(line);
        text.push('\n');
    }
    Some(text)
}

// ---------------------------------------------------------------------------
// (a) a fold journals the summary and the covered bodies byte for byte.
// ---------------------------------------------------------------------------

#[test]
fn a_fold_journals_the_summary_and_the_covered_bodies_byte_for_byte() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // Three ~4 100-token exchanges: the protected tail keeps the newest rows
    // visible, so the opening rows fold.
    let first = blob("FIRST PROMPT", "folded-row-1", 16_450);
    let first_answer = blob("FIRST ANSWER", "folded-row-2", 16_450);
    let second = blob("SECOND PROMPT", "folded-row-3", 16_450);
    let second_answer = blob("SECOND ANSWER", "visible-answer", 16_450);
    let third = blob("THIRD PROMPT", "visible-prompt", 16_450);
    let third_answer = blob("THIRD ANSWER", "later-answer", 16_450);
    let sent = [
        &first,
        &first_answer,
        &second,
        &second_answer,
        &third,
        &third_answer,
    ];
    let script = serde_json::json!({
        "responses": [ { "text": first_answer }, { "text": second_answer }, { "text": third_answer } ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, &third],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");

    let (range, _foldable) = foldable_range(home.path(), "how is the context?");
    let summary = "## Summary\nThe user opened with FIRST PROMPT, the assistant answered FIRST \
                   ANSWER, and the second prompt was acknowledged; the FRENCH-OMELETTE is \
                   mentioned nowhere else.";
    let content = format!("{range} the opening\n{summary}");
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [ call("compress", &json!({ "content": content })), { "text": "folded" } ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "fold stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let receipt = results
        .iter()
        .find(|text| text.contains("into b1"))
        .unwrap_or_else(|| panic!("a compress receipt: {results:?}"));
    let covered = receipt_count(receipt, "Compressed ");
    assert!(covered >= 1, "a real fold: {receipt}");

    // The journal row: one block, its summary, its coverage.
    let file = session_file(home.path());
    let blocks = custom_rows(&file, "compression_block");
    assert_eq!(blocks.len(), 1, "one journaled block: {blocks:?}");
    let block = &blocks[0]["data"];
    assert_eq!(block["blockId"], "b1");
    assert_eq!(
        block["coverage"].as_array().map(Vec::len),
        Some(covered),
        "the coverage the receipt announced: {block}"
    );

    // The summary, byte for byte as the model wrote it.
    let stored = block["summary"].as_str().expect("a stored summary");
    assert!(
        stored.contains(summary),
        "the summary is journaled as written:\n--- stored ---\n{stored}\n--- written ---\n{summary}"
    );

    // The covered bodies, byte for byte (equality, never a prefix): each
    // covered row must BE one of the strings this test sent.
    let by_id: BTreeMap<String, Value> = rows(&file)
        .into_iter()
        .filter_map(|row| Some((row["id"].as_str()?.to_string(), row)))
        .collect();
    let mut matched = 0;
    for covered_id in block["coverage"].as_array().expect("the coverage") {
        let id = covered_id.as_str().expect("an entry id");
        let row = by_id
            .get(id)
            .unwrap_or_else(|| panic!("covered entry {id} has no journal row"));
        let text = row_text(row);
        assert!(
            sent.iter().any(|body| **body == text),
            "a covered body is not byte-identical to what was sent (len {} vs the sent ones \
             {:?}):\n{}",
            text.chars().count(),
            sent.iter()
                .map(|body| body.chars().count())
                .collect::<Vec<_>>(),
            text.chars().take(120).collect::<String>()
        );
        matched += 1;
    }
    assert_eq!(matched, covered, "every covered row was checked");

    // And the served context carries the fold as ONE line of its own (the
    // receipt quoted into an echo must never be able to satisfy this).
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fifth prompt"],
        &script,
    );
    assert_eq!(code, 0, "echo stderr: {stderr}");
    let echoed = echoed_context(&events(&stdout));
    let fold = served_fold(&echoed, "b1")
        .unwrap_or_else(|| panic!("the fold is served as its own user line:\n{echoed}"));
    assert!(
        fold.contains(summary),
        "the served fold line carries the summary: {fold}"
    );
}

// ---------------------------------------------------------------------------
// (b) unfolding renders the control session's context again, row for row.
// ---------------------------------------------------------------------------

#[test]
#[allow(clippy::too_many_lines)]
fn b_decompress_restores_the_control_context_on_the_shared_rows() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());
    // A CONTROL copy of the same session, taken before the fold and never
    // folded: its echo is the pre-fold rendering the restored one must match.
    let control = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(control.path());

    let first = blob("FIRST PROMPT", "folded-row-1", 16_450);
    let first_answer = blob("FIRST ANSWER", "folded-row-2", 16_450);
    let second = blob("SECOND PROMPT", "folded-row-3", 16_450);
    let second_answer = blob("SECOND ANSWER", "visible-answer", 16_450);
    let third = blob("THIRD PROMPT", "visible-prompt", 16_450);
    let third_answer = blob("THIRD ANSWER", "later-answer", 16_450);
    let sent = [
        first.clone(),
        first_answer.clone(),
        second.clone(),
        second_answer,
        third,
        third_answer,
    ];
    let script = serde_json::json!({
        "responses": [
            { "text": first_answer },
            { "text": sent[3].clone() },
            { "text": sent[5].clone() },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, &sent[4]],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let (range, _foldable) = foldable_range(home.path(), "how is the context?");
    copy_session(home.path(), control.path());

    let summary = "## Summary\nThe user opened with FIRST PROMPT and the assistant answered \
                   FIRST ANSWER; the second prompt was acknowledged.";
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [
            call("compress", &json!({ "content": format!("{range} the opening\n{summary}") })),
            { "text": "folded" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "fold stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let receipt = results
        .iter()
        .find(|text| text.contains("into b1"))
        .unwrap_or_else(|| panic!("a compress receipt: {results:?}"));
    let covered = receipt_count(receipt, "Compressed ");
    assert!(
        (1..sent.len()).contains(&covered),
        "the fold covers opening rows only: {receipt}"
    );

    // The folded rendering: one fold line, none of the covered bodies.
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "the same next prompt"],
        &script,
    );
    assert_eq!(code, 0, "folded echo stderr: {stderr}");
    let folded = echoed_context(&events(&stdout));
    assert!(
        folded.contains("user:<context-fold b1 "),
        "the block is served as ONE line:\n{folded}"
    );

    // The control rendering: the SAME history, folded never, echoing the turn
    // the tested session turned into a fold — so the tested session's history
    // through that turn is exactly the control's whole echo.
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        control.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "control stderr: {stderr}");
    let before = echoed_context(&events(&stdout));
    assert!(!before.contains("<context-fold"), "the control never folds");

    // (b) `decompress b1` journals the expansion, in place.
    let script = serde_json::json!({
        "responses": [
            call("decompress", &json!({ "blockIds": ["b1"] })),
            { "text": "unfolded" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fifth prompt"],
        &script,
    );
    assert_eq!(code, 0, "decompress stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let expansion = results
        .iter()
        .find(|text| text.contains("b1 expanded"))
        .unwrap_or_else(|| panic!("a decompress receipt: {results:?}"));
    assert!(
        expansion.contains(&format!("{covered} covered entries")),
        "{expansion}"
    );

    // The restored rendering, from a fresh process (the transition is on disk).
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "the same next prompt"],
        &script,
    );
    assert_eq!(code, 0, "restored stderr: {stderr}");
    let restored = echoed_context(&events(&stdout));

    // The relevant part: every row the control also carries renders byte for
    // byte identically. The tolerated suffix (the tested session's own later
    // turns, which the control does not have) is the only difference allowed.
    let before_lines = message_lines(&before);
    let restored_lines = message_lines(&restored);
    assert!(
        restored_lines.len() > before_lines.len(),
        "the restored context carries the control's rows plus the tested session's own:\n\
         --- before ---\n{before}\n--- restored ---\n{restored}"
    );
    assert_eq!(
        &restored_lines[..before_lines.len()],
        &before_lines[..],
        "the shared rows are restored byte for byte:\n--- before ---\n{before}\n--- after ---\n{restored}"
    );

    // Every covered body is back, byte for byte (equality on the body).
    for body in &sent[..covered] {
        assert!(
            restored.contains(body),
            "a covered body is not back verbatim: {}",
            body.chars().take(60).collect::<String>()
        );
    }
    // "No fold line is served any more" is proved by the equality above, not
    // by scanning for one: the FOLDED echo's own answer (m00019's reply) is
    // now part of the history and QUOTES the fold line verbatim, so a raw
    // `starts_with("user:<context-fold")` scan still finds it inside that
    // assistant row and could never tell a served fold from a quoted one.
    // The control's rendering of the covered rows as full message lines is
    // what shows they are served again.
}

// ---------------------------------------------------------------------------
// (c) three successive processes: the same rows keep the same refs, and the
// last two render the same context byte for byte.
// ---------------------------------------------------------------------------

#[test]
fn c_three_restarts_keep_the_refs_and_render_the_same_context_byte_for_byte() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // A first process writes the session; the next ones are restarts of it, and
    // the last one is a restart of a RESTART — never of the first state.
    let first = blob("FIRST PROMPT", "row-1", 2_000);
    let first_answer = blob("FIRST ANSWER", "row-2", 2_000);
    let second = blob("SECOND PROMPT", "row-3", 2_000);
    let second_answer = blob("SECOND ANSWER", "row-4", 2_000);
    let script = serde_json::json!({
        "responses": [ { "text": first_answer }, { "text": second_answer } ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let file = session_file(home.path());
    // The state the last two restarts must both start from.
    let saved = home.path().join("j1-first-process.jsonl");
    std::fs::copy(&file, &saved).expect("save the first state");

    // A restart that appends its own turn: the refs it serves for the rows
    // already on disk must be the file's own `seq`, and the rows it adds must
    // mint the same `seq` when the very same file state is replayed.
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "probe two"],
        &script,
    );
    assert_eq!(code, 0, "second process stderr: {stderr}");
    let second_echo = echoed_context(&events(&stdout));
    let second_file = home.path().join("j1-second-process.jsonl");
    std::fs::copy(&file, &second_file).expect("save the second state");

    // The third process: a restart from the SECOND state, with no restoration.
    // This is the criterion's real shape — three successive states — and it is
    // the one that catches a restart re-minting a `seq` the second process
    // already minted (a queue repair or a watermark that re-arms). Restoring
    // the first state here made the whole file comparable instead, and a
    // re-minted `seq` on restart could never show up: the third process never
    // saw the second one's rows.
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "probe three"],
        &script,
    );
    assert_eq!(code, 0, "third process stderr: {stderr}");
    let third_echo = echoed_context(&events(&stdout));
    // The third process really started from the SECOND state: its context
    // carries the rows that state already held, on top of everything the
    // second one rendered.
    assert!(
        message_lines(&third_echo).len() > message_lines(&second_echo).len(),
        "the third process resumed the second state instead of replaying the first:\n\
         --- second ---\n{second_echo}\n--- third ---\n{third_echo}"
    );
    let third_file = home.path().join("j1-third-process.jsonl");
    std::fs::copy(&file, &third_file).expect("save the third state");

    // No row of the second state was renumbered, and no row of the third state
    // reuses a `seq` the second state already minted: a restart that re-arms
    // the allocator shows up here as a duplicate or as a moved `seq`.
    let second_seqs = seqs_by_id(&second_file);
    let third_seqs = seqs_by_id(&third_file);
    for (id, seq) in &second_seqs {
        assert_eq!(
            third_seqs.get(id),
            Some(seq),
            "the third process renumbered row {id} (it was {seq})"
        );
    }
    let reused: Vec<(String, u64)> = appended_rows(&second_file, &third_file)
        .into_iter()
        .filter(|(_, seq)| second_seqs.values().any(|minted| minted == seq))
        .collect();
    assert!(
        reused.is_empty(),
        "the third process re-minted seqs the second one already used: {reused:?}"
    );
    let mut final_seqs: Vec<u64> = rows(&third_file)
        .into_iter()
        .filter_map(|row| row["seq"].as_u64())
        .collect();
    let minted = final_seqs.len();
    final_seqs.sort_unstable();
    final_seqs.dedup();
    assert_eq!(
        final_seqs.len(),
        minted,
        "two rows of the final state share a `seq`"
    );

    // The replay criterion, still byte for byte: a fourth process starts from
    // the FIRST state (the very same file) and runs the very same command as
    // the second one, so the two echoes are the whole context, not a prefix.
    restore_session(&saved, &file);
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "probe two"],
        &script,
    );
    assert_eq!(code, 0, "fourth process stderr: {stderr}");
    let replay_echo = echoed_context(&events(&stdout));
    let replay_file = home.path().join("j1-fourth-process.jsonl");
    std::fs::copy(&file, &replay_file).expect("save the replayed state");
    assert_eq!(
        second_echo, replay_echo,
        "the two processes started from the same state render the same context byte for byte"
    );

    // The same rows carry the same refs: every `id -> seq` pair the first
    // process wrote survives every restart untouched.
    let first_seqs = seqs_by_id(&saved);
    assert!(!first_seqs.is_empty(), "the first state has rows");
    for (label, state) in [
        ("second", &second_file),
        ("third", &third_file),
        ("replay", &replay_file),
    ] {
        let seqs = seqs_by_id(state);
        for (id, seq) in &first_seqs {
            assert_eq!(
                seqs.get(id),
                Some(seq),
                "the {label} process renumbered row {id}"
            );
        }
    }
    // ... and the new rows mint the same refs in both replays of the same state.
    assert_eq!(
        appended_rows(&saved, &second_file),
        appended_rows(&saved, &replay_file),
        "the two restarts of the same state mint the same refs for the same new rows"
    );

    // Every tag the model reads names the row the file gave that `seq`.
    let by_seq: BTreeMap<u64, String> = rows(&second_file)
        .into_iter()
        .filter_map(|row| Some((row["seq"].as_u64()?, row_text(&row))))
        .collect();
    let mut tagged = 0;
    for line in second_echo.lines() {
        let Some((reference, body)) = tagged_line(line) else {
            continue;
        };
        let seq: u64 = reference[1..].parse().expect("a numeric ref");
        let text = by_seq
            .get(&seq)
            .unwrap_or_else(|| panic!("{reference} names no row:\n{second_echo}"));
        let head: String = body.chars().take(40).collect();
        assert!(
            text.starts_with(&head),
            "{reference} is tagged on text that is not its row:\n--- tag ---\n{head}\n--- row ---\n{}",
            text.chars().take(80).collect::<String>()
        );
        tagged += 1;
    }
    assert!(tagged > 0, "the echo carried no tag:\n{second_echo}");
}

// ---------------------------------------------------------------------------
// (e) one session file, two processes, the same complete context.
// ---------------------------------------------------------------------------

#[test]
fn e_two_processes_from_one_session_file_render_the_same_context_byte_for_byte() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());
    let first = blob("FIRST PROMPT", "row-1", 2_000);
    let first_answer = blob("FIRST ANSWER", "row-2", 2_000);
    let second = blob("SECOND PROMPT", "row-3", 2_000);
    let second_answer = blob("SECOND ANSWER", "row-4", 2_000);
    let script = serde_json::json!({
        "responses": [ { "text": first_answer }, { "text": second_answer } ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let file = session_file(home.path());

    // An independent copy: a second HOME, the same session file, the same
    // request. Nothing machine-local may leak into the served context.
    let other = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(other.path());
    copy_session_verbatim(&file, other.path());

    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "probe two"],
        &script,
    );
    assert_eq!(code, 0, "first home stderr: {stderr}");
    let here = echoed_context(&events(&stdout));
    let (stdout, stderr, code) = run_in_home(
        other.path(),
        &["--continue", "--mode", "json", "-p", "probe two"],
        &script,
    );
    assert_eq!(code, 0, "second home stderr: {stderr}");
    let there = echoed_context(&events(&stdout));

    // COMPLETE echoes, not prefixes: the two processes agree on every byte.
    assert_eq!(
        here, there,
        "two processes from one session file render the same context:\n--- home A ---\n{here}\n--- home B ---\n{there}"
    );
    assert!(
        here.contains("FIRST PROMPT") && here.contains("SECOND ANSWER"),
        "the compared context is the whole history:\n{here}"
    );
}

// ---------------------------------------------------------------------------
// (f) an invalid `compress` writes nothing and renders the same rows.
// ---------------------------------------------------------------------------

#[test]
#[allow(clippy::too_many_lines)]
fn f_an_invalid_compress_writes_nothing_and_renders_the_same_rows() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // A tiny opening exchange (600 chars each) followed by three ~4 100-token
    // ones: the tiny rows sit outside the protected tail, so "coverage under
    // the plan's floor" is a range the plan can evaluate instead of a
    // protected-range refusal. The total is big enough for the nudge window
    // (the only window a `compress` is legitimate in) to be open.
    let small_prompt = blob("SMALL PROMPT", "tiny-row-1", 600);
    let small_answer = blob("SMALL ANSWER", "tiny-row-2", 600);
    let prompt_two = blob("PROMPT TWO", "big-row-3", 16_450);
    let answer_two = blob("ANSWER TWO", "big-row-4", 16_450);
    let prompt_three = blob("PROMPT THREE", "big-row-5", 16_450);
    let answer_three = blob("ANSWER THREE", "big-row-6", 16_450);
    let prompt_four = blob("PROMPT FOUR", "big-row-7", 16_450);
    let answer_four = blob("ANSWER FOUR", "big-row-8", 16_450);
    let script = serde_json::json!({
        "responses": [
            { "text": small_answer },
            { "text": answer_two },
            { "text": answer_three },
            { "text": answer_four },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &[
            "--mode",
            "json",
            "-p",
            &small_prompt,
            &prompt_two,
            &prompt_three,
            &prompt_four,
        ],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let file = session_file(home.path());
    let saved = home.path().join("j1-pre-attempt.jsonl");
    std::fs::copy(&file, &saved).expect("save the pre-attempt state");
    let pre_lines: Vec<String> = std::fs::read_to_string(&saved)
        .expect("the saved state")
        .lines()
        .map(str::to_string)
        .collect();
    let pre_seqs = seqs_by_id(&saved);

    // The control: the same state, the same probe prompt, never compressed.
    let control = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(control.path());
    copy_session_verbatim(&saved, control.path());
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        control.path(),
        &["--continue", "--mode", "json", "-p", "the same report"],
        &script,
    );
    assert_eq!(code, 0, "control stderr: {stderr}");
    let before = echoed_context(&events(&stdout));
    assert!(
        !before.contains("<context-fold"),
        "the control never folds:\n{before}"
    );

    let summary = "## Summary\nThe opening exchange, summarized at a length that clears the \
                   summary floor without reaching the coverage floor.";
    let invalid = [
        (
            format!("m09999\u{2013}m09999 ghost\n{summary}"),
            "not on the served branch",
        ),
        // A ghost range as a SECOND block header, announced by the blank
        // line. Without that blank line the line is body text, not a header
        // (`tools::compress::content` c16: a header opens the content or
        // follows a blank line), so the call would fold the first range and
        // this case would stop testing a refusal at all.
        (
            format!(
                "m00005\u{2013}m00006 good\n{summary}\n\nm09999\u{2013}m09999 ghost\n{summary}"
            ),
            "not on the served branch",
        ),
        (format!("m00004\u{2013}m00004 tiny\n{summary}"), "too small"),
    ];

    for (content, expected) in &invalid {
        restore_session(&saved, &file);
        let script = serde_json::json!({
            "contextWindow": 44_000,
            "maxTokens": 512,
            "responses": [
                call("compress", &json!({ "content": content })),
                { "text": "refused" },
            ]
        });
        // The attempt carries the control's probe prompt, so the control's
        // whole echo is exactly the shared part of this one's.
        let (stdout, stderr, code) = run_in_home(
            home.path(),
            &["--continue", "--mode", "json", "-p", "the same report"],
            &script,
        );
        assert_eq!(code, 0, "attempt stderr: {stderr}");
        let results = tool_results(&events(&stdout));
        let refusal = results
            .iter()
            .find(|text| text.starts_with("[Compression refused"))
            .unwrap_or_else(|| panic!("a refusal receipt for {content:?}: {results:?}"));
        assert!(
            refusal.contains(expected),
            "the refusal names the real reason ({expected}): {refusal}"
        );

        // No journal row of ANY kind: the attempt folded nothing.
        let after = session_file(home.path());
        assert!(
            custom_rows(&after, "compression_block").is_empty(),
            "a refusal journals no block"
        );
        assert!(
            custom_rows(&after, "compression_block_state").is_empty(),
            "a refusal journals no transition"
        );
        // The journal is append-only: every pre-existing line is untouched.
        let now_lines: Vec<String> = std::fs::read_to_string(&after)
            .expect("the attempt state")
            .lines()
            .map(str::to_string)
            .collect();
        assert!(
            now_lines.len() > pre_lines.len(),
            "the attempt's own turn is the only growth"
        );
        assert_eq!(
            &now_lines[..pre_lines.len()],
            &pre_lines[..],
            "the pre-attempt rows are not rewritten"
        );
        // No ref moved.
        let now_seqs = seqs_by_id(&after);
        for (id, seq) in &pre_seqs {
            assert_eq!(
                now_seqs.get(id),
                Some(seq),
                "the refusal renumbered row {id}"
            );
        }

        // The served context: every pre-existing row renders byte for byte as
        // it did before, and the tolerated suffix is exactly the refused
        // exchange this turn appended (a tool call cannot leave the context
        // literally untouched: its own messages are part of it).
        let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
        let (stdout, stderr, code) = run_in_home(
            home.path(),
            &["--continue", "--mode", "json", "-p", "the same report"],
            &script,
        );
        assert_eq!(code, 0, "echo stderr: {stderr}");
        let after_echo = echoed_context(&events(&stdout));
        let before_lines = message_lines(&before);
        let after_lines = message_lines(&after_echo);
        assert!(
            after_lines.len() > before_lines.len(),
            "the refused exchange is the only addition:\n{after_echo}"
        );
        assert_eq!(
            &after_lines[..before_lines.len()],
            &before_lines[..],
            "an invalid compress renders the same rows byte for byte:\n\
             --- before ---\n{before}\n--- after ---\n{after_echo}"
        );
        assert!(
            served_fold(&after_echo, "b1").is_none(),
            "a refusal introduces no fold line:\n{after_echo}"
        );
    }

    // The contract's definition of "invalid" has one entry the task text gets
    // wrong: a REVERSED range is not a refusal — the objective locks
    // "reversed => swapped + note in the receipt". Pin that, so the criterion
    // cannot be read as asking for a refusal the design forbids.
    restore_session(&saved, &file);
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [
            call("compress", &json!({ "content": format!("m00006\u{2013}m00004 reversed\n{summary}") })),
            { "text": "folded" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &[
            "--continue",
            "--mode",
            "json",
            "-p",
            "attempt the reversed range",
        ],
        &script,
    );
    assert_eq!(code, 0, "reversed stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let receipt = results
        .iter()
        .find(|text| text.contains("into b1"))
        .unwrap_or_else(|| panic!("a fold receipt for the normalized range: {results:?}"));
    assert!(
        receipt.contains("normalized to m00004\u{2013}m00006"),
        "the receipt announces the swap: {receipt}"
    );
    let after = session_file(home.path());
    assert_eq!(
        custom_rows(&after, "compression_block").len(),
        1,
        "a normalized range folds"
    );
}

// ---------------------------------------------------------------------------
// (d) a rewind after a fold: the refs hold, and no block masks by mistake.
// The ACP surface is the only one that exposes a rewind, and it is also the
// only one that publishes the same token savings three ways at once.
// ---------------------------------------------------------------------------

/// Spawn the ACP binary with agent-driven compaction on (the settings file the
/// in-process session resolves at assembly).
///
/// The ESCALATION (`compaction.forceTurn`) is off here: a forced turn is an
/// extra model call the engine admits on its own, so it spends a scripted
/// response and lands wherever the band crossings fall — the escalation has its
/// own unit tests (`compact_session::nudge`), and criterion (d) is about the
/// nudge window and the rewinds, not about it. The passive nudge still arms.
fn spawn_acp(script: &Value) -> AcpChild {
    use std::process::Stdio;
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "compaction": {
                "agentDriven": true,
                "forceTurn": false,
                "keepRecentTokens": 3_000,
                "reserveTokens": 4_096,
            }
        })
        .to_string(),
    )
    .expect("write settings.json");
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let child = Command::new(bin)
        .args(["--mode", "acp"])
        .env("HOME", home.path())
        .env("UNHARNESSED_CODING_AGENT_DIR", &agent_dir)
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary present");
    AcpChild::wrap(child, home)
}

fn open_acp_session(client: &mut AcpChild) -> String {
    let init = client.request(
        "initialize",
        &json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": { "name": "j1-acceptance", "title": "J1", "version": "0" },
        }),
    );
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (response, _) = client.wait_response(new, TIMEOUT);
    response["result"]["sessionId"]
        .as_str()
        .expect("a session id")
        .to_string()
}

fn acp_prompt(client: &mut AcpChild, session_id: &str, text: &str) -> Vec<Value> {
    let id = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": text }] }),
    );
    let (response, updates) = client.wait_response(id, TIMEOUT);
    assert!(
        response.get("error").is_none(),
        "the prompt failed: {response}"
    );
    updates
}

/// The `_meta.unharnessed.<key>` payloads of a turn's updates, in order.
fn acp_metas(updates: &[Value], key: &str) -> Vec<Value> {
    updates
        .iter()
        .filter_map(|update| {
            let meta = &update["params"]["update"]["_meta"]["unharnessed"];
            Some(meta[key].clone()).filter(|value| !value.is_null())
        })
        .collect()
}

/// The `_meta.unharnessed.context` payload of the assistant message that
/// carried this turn's tool call: the context the tool itself reads.
fn context_meta_at_tool_call(updates: &[Value]) -> Value {
    let mut last = None;
    for update in updates {
        let body = &update["params"]["update"];
        if body["sessionUpdate"] == "tool_call_update" {
            break;
        }
        let meta = &body["_meta"]["unharnessed"]["context"];
        if !meta.is_null() {
            last = Some(meta.clone());
        }
    }
    last.unwrap_or_else(|| panic!("a context meta before the tool result: {updates:?}"))
}

/// Every tool result text of an ACP turn.
fn acp_tool_results(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .filter_map(|update| {
            let body = &update["params"]["update"];
            (body["sessionUpdate"] == "tool_call_update").then_some(())?;
            let content = body["content"].as_array()?;
            Some(
                content
                    .iter()
                    .filter_map(|block| block["content"]["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        })
        .filter(|text| !text.is_empty())
        .collect()
}

/// The turn's origin: where the conversation stood before the prompt.
fn turn_start_at(updates: &[Value]) -> Value {
    acp_metas(updates, "turnStart")
        .pop()
        .unwrap_or_else(|| panic!("a turnStart meta: {updates:?}"))
}

/// The numbers of one `acp_status` readout: `(estimate, window, masked
/// entries, masked tokens, summary tokens)`.
fn status_numbers(status: &str) -> (u64, u64, usize, u64, u64) {
    let number = |after: &str| -> u64 {
        status
            .split(after)
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse().ok())
            .unwrap_or_else(|| panic!("{after:?} in the readout: {status}"))
    };
    let entries = status
        .split(" mask ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("the masked entries in the readout: {status}"));
    (
        number("context: ~"),
        number("/ window "),
        entries,
        number("(~"),
        number("behind ~"),
    )
}

/// A window no band and no trigger can reach: the probe reads the raw estimate
/// of the scenario's conversation state, nothing else. A sentinel, not a
/// fixture — no band arithmetic is done against it.
const UNBOUNDED_WINDOW: u64 = 1 << 31;

/// The band the fold turn must run inside: `NudgeBand::EAGER_RATIO`, the
/// fraction of the RAW window at which the nudge arms and the fold window
/// opens. The RATIO is the contract; every token window below is derived from
/// it, and the band's own threshold is `75` in the `_meta` readout.
const EAGER_BAND_RATIO: f64 = 0.75;
/// The same band as the integer threshold the `_meta.unharnessed.context`
/// payload prints (`45`, `75`, `95`).
const EAGER_BAND_THRESHOLD: u64 = 75;

/// What one probe run measured on the real binary: the readout turn's own
/// numbers, under the window the probe ran with.
#[derive(Debug, Clone, Copy)]
struct Geometry {
    /// The estimate `acp_status` reports at the readout turn (the band anchor).
    estimate: u64,
    /// The largest usage the engine reported in that turn: what the compaction
    /// trigger compares against its threshold.
    peak_usage: u64,
    /// The window the probe ran under.
    window: u64,
    /// The threshold that window printed (the effective compaction ceiling).
    threshold: u64,
}

impl Geometry {
    /// Whether the engine's trigger stays quiet for this turn's usage.
    fn under_threshold(&self) -> bool {
        self.peak_usage <= self.threshold
    }
}

/// The `(threshold N)` of one `acp_status` readout.
fn status_threshold(status: &str) -> u64 {
    status
        .split("(threshold ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("the threshold in the readout: {status}"))
}

/// The largest `usage.tokens` a turn reported: the number the engine's
/// threshold arm compares against the effective threshold.
fn peak_usage(updates: &[Value]) -> u64 {
    updates
        .iter()
        .filter_map(|update| {
            update["params"]["update"]["_meta"]["unharnessed"]["usage"]["tokens"].as_u64()
        })
        .max()
        .unwrap_or_else(|| panic!("a usage readout in the turn: {updates:?}"))
}

/// Probe THIS scenario's geometry on the real binary: one throwaway session
/// runs the same exchanges (same byte counts, same script) through the readout
/// turn and the turn after it, under the window it is given.
///
/// This is the measurement the fixture's window is derived from. That window
/// used to be typed in (28 000, then 38 500, then 44 000, then 42 000) and
/// re-anchored by hand every time the ACP prose changed the length of the
/// system prompt. The last drift left the readout 38 tokens under the threshold:
/// the engine auto-compacted at the next turn boundary, spent a scripted
/// response on its summary, and every later tool call shifted by one turn.
fn probe_geometry(tasks: [&str; 3], answers: &[Value], window: u64) -> Geometry {
    let mut responses = vec![
        answers[0].clone(),
        answers[1].clone(),
        answers[2].clone(),
        call("acp_status", &json!({})),
        json!({ "text": "checked" }),
        // The turn AFTER the readout: the boundary the nudge is armed at rides
        // its request, so this is where the scenario's real peak usage is.
        json!({ "text": "probed" }),
    ];
    // Padding only absorbs a turn the engine adds on its own; it carries no tool
    // call, so it cannot satisfy any readout below.
    responses.extend((0..4).map(|index| json!({ "text": format!("pad-{index}") })));
    let script = json!({ "contextWindow": window, "maxTokens": 512, "responses": responses });
    let mut client = spawn_acp(&script);
    let session_id = open_acp_session(&mut client);
    for task in tasks {
        acp_prompt(&mut client, &session_id, task);
    }
    let updates = acp_prompt(&mut client, &session_id, "how is the context?");
    let results = acp_tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("context: ~"))
        .unwrap_or_else(|| panic!("a probe acp_status readout: {results:?}"))
        .clone();
    let after = acp_prompt(&mut client, &session_id, "and now?");
    let geometry = Geometry {
        estimate: status_numbers(&status).0,
        // The readout turn plus the nudge-carrying turn after it: the engine
        // compacts on either, and only the larger number matters.
        peak_usage: peak_usage(&updates).max(peak_usage(&after)),
        window: status_numbers(&status).1,
        threshold: status_threshold(&status),
    };
    let _ = client.request("session/close", &json!({ "sessionId": session_id }));
    assert!(
        geometry.estimate > 0,
        "the probe measured an estimate: {status:?}"
    );
    geometry
}

/// The smallest window the measured estimate already reaches the eager band
/// (`NudgeBand::EAGER_RATIO` of the raw window) under: the candidate the second
/// probe measures the nudge-carrying turns with.
fn eager_floor_window(unbounded: &Geometry) -> u64 {
    // ceil(estimate / 0.75), in integers: no float cast to lose a sign over.
    unbounded.estimate.div_ceil(3) * 4
}

/// The window the scenario needs, from two measured bounds: the compaction
/// threshold must stay above the nudge-carrying peak usage (an engine
/// compaction spends a scripted response) while the readout turn must still
/// reach the eager band (the fold turn runs inside the window the nudge opened).
///
/// A scenario whose own numbers leave no such window fails HERE, loudly, with
/// what to change — it never re-points the arithmetic.
fn derived_window(measured: &Geometry) -> u64 {
    let reserve = measured.window.saturating_sub(measured.threshold);
    let lowest = measured.peak_usage + reserve + 1;
    let highest = eager_floor_window(measured);
    assert!(
        highest > lowest,
        "the scenario leaves no window: its nudge-carrying peak usage is {} tokens, so the \
         trigger needs a window above {lowest}, while the eager band ({} of the window) needs \
         one below {highest}. Lengthen the scripted exchanges (they buy room at {} per 4 \
         characters) or shorten the nudge; do not re-point this arithmetic.",
        measured.peak_usage,
        EAGER_BAND_RATIO,
        highest - lowest
    );
    lowest + (highest - lowest) / 2
}

/// A turn whose scripted responses the scenario still needs must not
/// auto-compact: the engine would spend the next response on its summary and
/// every later tool call would shift by one turn.
fn assert_no_auto_compaction(turn: &str, updates: &[Value], threshold: u64) {
    let compacted = acp_metas(updates, "compaction");
    assert!(
        compacted.is_empty(),
        "the engine auto-compacted at the {turn:?} turn, spending a scripted response: \
         {compacted:?}"
    );
    let peak = peak_usage(updates);
    assert!(
        peak <= threshold,
        "the {turn:?} turn reached {peak} tokens, above the threshold {threshold}: the next \
         boundary compacts and shifts the script"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn d_a_rewind_after_a_fold_keeps_the_refs_and_no_block_masks_by_mistake() {
    // Three ten-thousand-token prompts: the third crosses the eager band, so
    // the nudge arms and the fold turn after it runs inside that window. The
    // window itself is DERIVED from a probe of this same scenario (see
    // `probe_geometry`), never typed in: it has to sit above the peak usage (so
    // no automatic compaction spends a scripted response) and below
    // `peak / 0.75` (so the eager band is already crossed when the fold turn
    // starts).
    let task_one = blob("FIRST TASK", "task-row-1", 55_000);
    let task_two = blob("SECOND TASK", "task-row-2", 55_000);
    let task_three = blob("THIRD TASK", "task-row-3", 8_000);
    let answers = [
        json!({ "text": blob("ANSWER ONE", "answer-row-1", 8_000) }),
        json!({ "text": blob("ANSWER TWO", "answer-row-2", 8_000) }),
        json!({ "text": blob("ANSWER THREE", "answer-row-3", 8_000) }),
    ];
    // The measurement: a first probe under a window no band or trigger can
    // reach reads the scenario's own estimate (the sentinel carries no band
    // arithmetic); the smallest window that puts that estimate in the eager band
    // is then derived from it, and a second probe measures the turn again under
    // exactly that window — with the nudge it arms. The fold fixture's window is
    // therefore measured, not typed.
    let unbounded = probe_geometry(
        [&task_one, &task_two, &task_three],
        &answers,
        UNBOUNDED_WINDOW,
    );
    let candidate = eager_floor_window(&unbounded);
    let measured = probe_geometry([&task_one, &task_two, &task_three], &answers, candidate);
    let window = derived_window(&measured);
    // The run itself, under the derived window: its own readout is the last
    // measurement, and it has to print exactly the geometry the probe predicted.
    let geometry = probe_geometry([&task_one, &task_two, &task_three], &answers, window);
    assert_eq!(
        geometry.window, window,
        "the probe ran under the derived window"
    );
    assert!(
        geometry.under_threshold(),
        "the fold turn's own usage {} is above the threshold {} the derived window {window} \
         prints: the engine would auto-compact and spend a scripted response. Shorten the \
         scripted exchanges; do not re-point this arithmetic.",
        geometry.peak_usage,
        geometry.threshold
    );
    let summary = "## Summary\nThe opening: the user asked for the first two tasks and the \
                   assistant acknowledged both. Nothing else matters here.";
    let mut responses = vec![
        answers[0].clone(),
        answers[1].clone(),
        answers[2].clone(),
        call("acp_status", &json!({})),
        json!({ "text": "checked" }),
        // The fold starts at m00005: m00004 is the session's first user
        // message, the task statement, which the planner never folds
        // (fidelity C7).
        call(
            "compress",
            &json!({ "content": format!("m00005\u{2013}m00006 the opening\n{summary}") }),
        ),
        json!({ "text": "folded once" }),
        call("acp_status", &json!({})),
        json!({ "text": "checked again" }),
        // The first rewind lands inside the block's branch, BEFORE its
        // transition: the coverage is still masked and the block must expand on
        // THIS branch (the branch holds the block row, not the transition).
        call("acp_status", &json!({})),
        call("decompress", &json!({ "blockIds": ["b1"] })),
        call("acp_status", &json!({})),
        json!({ "text": "after the rewind" }),
        // The second rewind lands on the very position the first one started
        // from — after the block row, before the transition the previous turn
        // journaled, on a branch that is now abandoned: the block must expand
        // AGAIN, never answer "already expanded" off the file-level journal.
        call("acp_status", &json!({})),
        call("decompress", &json!({ "blockIds": ["b1"] })),
        json!({ "text": "expanded again" }),
        // The third rewind lands before the block was journaled: nothing masks,
        // and the receipt must say why instead of pretending the block is
        // active here.
        call("acp_status", &json!({})),
        call("decompress", &json!({ "blockIds": ["b1"] })),
        call("decompress", &json!({ "refs": ["m00004"] })),
        json!({ "text": "before the fold" }),
    ];
    // Padding only absorbs a scripted turn the engine adds on its own (the last
    // turn's decompression of a 40 000-char body pushes the context past the
    // threshold, so the engine compacts once on its way out); it carries no
    // tool call, so it cannot satisfy any assertion above.
    responses.extend((0..6).map(|index| json!({ "text": format!("pad-{index}") })));
    let script = json!({ "contextWindow": window, "maxTokens": 512, "responses": responses });
    let mut client = spawn_acp(&script);
    let session_id = open_acp_session(&mut client);

    for task in [&task_one, &task_two, &task_three] {
        acp_prompt(&mut client, &session_id, task);
    }

    // The foldable range, from the tool the contract points the model at.
    let updates = acp_prompt(&mut client, &session_id, "how is the context?");
    let results = acp_tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("context: ~"))
        .unwrap_or_else(|| panic!("an acp_status readout: {results:?}"));
    assert!(
        status.contains("foldable: m00005\u{2013}m0000"),
        "the status offers the rows below the task statement: {status}"
    );
    assert!(
        !status.contains("foldable: m00004\u{2013}"),
        "the status never offers the task statement: {status}"
    );
    // The fixture's arithmetic, checked on the run that carries it: this is
    // what fails loudly when the scenario drifts, instead of a shifted turn
    // three prompts later.
    let (estimate, printed_window, ..) = status_numbers(status);
    let threshold = status_threshold(status);
    assert_eq!(
        printed_window, window,
        "the run carries the window the probe derived: {status}"
    );
    assert_eq!(
        threshold, geometry.threshold,
        "the run prints the threshold the probe measured: {status}"
    );
    assert!(
        estimate.abs_diff(geometry.estimate) <= 64,
        "the run reaches the estimate the probe measured ({} vs {}): {status}",
        estimate,
        geometry.estimate
    );
    assert!(
        geometry.peak_usage <= threshold,
        "the probe's peak usage {} is above the threshold {threshold}: the scenario would \
         auto-compact and spend a scripted response",
        geometry.peak_usage
    );
    // The observable form of "the fold turn runs inside the eager band": the
    // `_meta.unharnessed.context` payload of the assistant message that carries
    // the fold names the band the session sits in (`75` = the nudge band the
    // fold window opens with).
    let readout_band = context_meta_at_tool_call(&updates)["band"].as_u64();
    // The nudge the fold turn rides must be armed by now; the readout is the
    // turn it is armed for.
    assert_no_auto_compaction("how is the context?", &updates, threshold);
    let before_fold = context_meta_at_tool_call(&updates);
    assert_eq!(before_fold["savedTokens"], 0, "{before_fold}");

    // The fold, inside the window the nudge opened.
    let updates = acp_prompt(&mut client, &session_id, "fold the opening now");
    assert_no_auto_compaction("fold the opening now", &updates, threshold);
    let fold_meta = context_meta_at_tool_call(&updates);
    let fold_band = fold_meta["band"]
        .as_u64()
        .unwrap_or_else(|| panic!("the fold turn names the band it starts in: {fold_meta}"));
    assert!(
        fold_band >= EAGER_BAND_THRESHOLD,
        "the fold turn must start inside the eager band (band {fold_band} of the {window}-token \
         window, readout at {estimate}; the previous turn ended in {readout_band:?}): \
         the nudge never armed, so the fold window never opened"
    );
    let results = acp_tool_results(&updates);
    let receipt = results
        .iter()
        .find(|text| text.contains("Compressed"))
        .unwrap_or_else(|| panic!("a fold receipt: {results:?}"));
    assert!(receipt.contains("into b1"), "{receipt}");
    let folded = acp_metas(&updates, "context_fold")
        .pop()
        .unwrap_or_else(|| panic!("one fold event: {updates:?}"));
    assert_eq!(folded["blockId"], "b1", "{folded}");
    let gain = folded["gain"].as_u64().expect("a gain");
    let tokens_before = folded["tokensBefore"].as_u64().expect("the before count");
    let tokens_after = folded["tokensAfter"].as_u64().expect("the after count");
    assert_eq!(tokens_before.saturating_sub(tokens_after), gain, "{folded}");
    // Where the conversation stood before this prompt: the rewind target that
    // takes us back before the fold — saved for the third rewind.
    let rewind_before_fold = turn_start_at(&updates)["rewindTo"]
        .as_str()
        .expect("a rewind target")
        .to_string();

    // (the three readouts of the same saving) `acp_status` and the meta must
    // agree exactly; the receipt sums the covered rows' own counts, so it can
    // differ by the estimate's rounding — documented here, bounded at 20
    // tokens on a saving of this size.
    let updates = acp_prompt(&mut client, &session_id, "status again");
    assert_no_auto_compaction("status again", &updates, threshold);
    let results = acp_tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("mask "))
        .unwrap_or_else(|| panic!("a post-fold acp_status readout: {results:?}"));
    let (_estimate, _window, masked_entries, masked_tokens, summary_tokens) =
        status_numbers(status);
    assert_eq!(masked_entries, 2, "the fold masks two rows: {status}");
    let meta = context_meta_at_tool_call(&updates);
    let saved = meta["savedTokens"].as_u64().expect("a saving");
    assert_eq!(
        Some(saved),
        masked_tokens.checked_sub(summary_tokens),
        "acp_status and _meta.unharnessed.context report the same saving:\n{status}\n{meta}"
    );
    assert_eq!(meta["blocks"], json!(["b1"]), "{meta}");
    assert!(
        saved.abs_diff(gain) <= 20,
        "the receipt and the meta agree on what the block saves: {receipt} vs {meta}"
    );
    let rewind_inside = turn_start_at(&updates)["rewindTo"]
        .as_str()
        .expect("a rewind target")
        .to_string();

    // (1) A rewind INSIDE the block's branch, before its transition: the
    // coverage stays masked, the refs still name their rows, and the block
    // expands on this branch — the receipt must not answer "already expanded"
    // off the file-level journal (the state W3 fixed).
    let rewind = client.request(
        "_unharnessed/session/rewind",
        &json!({ "sessionId": session_id, "to": rewind_inside }),
    );
    let (response, _) = client.wait_response(rewind, TIMEOUT);
    assert_eq!(response["result"], json!({}), "the rewind: {response}");
    let updates = acp_prompt(&mut client, &session_id, "check after the rewind");
    assert_no_auto_compaction("check after the rewind", &updates, threshold);
    let results = acp_tool_results(&updates);
    let statuses: Vec<&String> = results
        .iter()
        .filter(|text| text.contains("mask "))
        .collect();
    assert!(
        statuses.len() >= 2,
        "two acp_status readouts around the expansion: {results:?}"
    );
    let (masked_status, served_status) = (statuses[0], statuses[1]);
    let (after_estimate, _window, after_entries, after_masked, after_summary) =
        status_numbers(masked_status);
    assert_eq!(
        (after_entries, after_masked, after_summary),
        (masked_entries, masked_tokens, summary_tokens),
        "the coverage is not served after the rewind: {masked_status}"
    );
    // The bound is relative, not a fixture constant: masking the block's rows
    // must leave the served estimate BELOW the pre-fold readout `estimate`, and
    // the masked rows still weigh what the status said they weigh.
    assert!(
        after_estimate < estimate,
        "the folded rendering is still the served one (pre-fold {estimate}): {masked_status}"
    );
    let meta = context_meta_at_tool_call(&updates);
    assert_eq!(
        meta["savedTokens"].as_u64(),
        Some(saved),
        "the saving is unmoved by the rewind: {meta}"
    );
    assert_eq!(meta["blocks"], json!(["b1"]), "{meta}");
    // The branch holds the block row and not its transition, so the block
    // expands here: a receipt that says otherwise is the invariants-C1 lie.
    let expansion = results
        .iter()
        .find(|text| text.contains("b1 expanded"))
        .unwrap_or_else(|| panic!("the block expands on this branch: {results:?}"));
    assert!(
        expansion.contains(&format!("{masked_entries} covered entries")),
        "{expansion}"
    );
    // ... and the expansion is served at once.
    let (served_estimate, _window, served_entries, served_masked, _served_summary) =
        status_numbers(served_status);
    assert_eq!(
        (served_entries, served_masked),
        (0, 0),
        "the coverage comes back after the expansion: {served_status}"
    );
    assert!(
        served_estimate > 30_000,
        "the covered rows are served again after the expansion: {served_status}"
    );
    // This turn's own origin: after the block row, before the transition it
    // just journaled. That is the intermediate rewind position.
    let rewind_intermediate = turn_start_at(&updates)["rewindTo"]
        .as_str()
        .expect("a rewind target")
        .to_string();

    // (2) A rewind to that intermediate position: the block row is on the
    // branch, the transition is not (it was journaled by a turn this branch no
    // longer holds). The block must expand AGAIN — the receipt reads the
    // BRANCH, never the file journal that now carries a transition for `b1`.
    let rewind = client.request(
        "_unharnessed/session/rewind",
        &json!({ "sessionId": session_id, "to": rewind_intermediate }),
    );
    let (response, _) = client.wait_response(rewind, TIMEOUT);
    assert_eq!(response["result"], json!({}), "the rewind: {response}");
    let updates = acp_prompt(&mut client, &session_id, "the same position again");
    assert_no_auto_compaction("the same position again", &updates, threshold);
    let results = acp_tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("mask "))
        .unwrap_or_else(|| panic!("a status at the intermediate rewind: {results:?}"));
    let (intermediate_estimate, _window, intermediate_entries, intermediate_masked, _) =
        status_numbers(status);
    assert_eq!(
        (intermediate_entries, intermediate_masked),
        (masked_entries, masked_tokens),
        "the transition of an abandoned branch masks nothing here: {status}"
    );
    assert!(
        intermediate_estimate < estimate,
        "the folded rendering is served at this position too (pre-fold {estimate}): {status}"
    );
    let expansion = results
        .iter()
        .find(|text| text.contains("b1 expanded"))
        .unwrap_or_else(|| panic!("the block expands again on this branch: {results:?}"));
    assert!(
        !expansion.contains("already expanded"),
        "the receipt must not read the file-level journal: {expansion}"
    );

    // (3) A rewind BEFORE the block: nothing masks, the coverage is served
    // again, the refs still name their rows, and the receipt says why the block
    // brings nothing back instead of pretending it is active here.
    let rewind = client.request(
        "_unharnessed/session/rewind",
        &json!({ "sessionId": session_id, "to": rewind_before_fold }),
    );
    let (response, _) = client.wait_response(rewind, TIMEOUT);
    assert_eq!(response["result"], json!({}), "the rewind: {response}");
    let updates = acp_prompt(&mut client, &session_id, "before the fold");
    let results = acp_tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("mask "))
        .unwrap_or_else(|| panic!("a status after the second rewind: {results:?}"));
    let (estimate, _window, entries, masked, summaries) = status_numbers(status);
    assert_eq!(
        (entries, masked, summaries),
        (0, 0, 0),
        "a block of an abandoned branch masks nothing: {status}"
    );
    assert!(
        estimate > 30_000,
        "the covered rows are served again: {status}"
    );
    assert!(
        status.contains("foldable: m00005\u{2013}m00006"),
        "the coverage is offered again, below the task statement: {status}"
    );
    // The block is journaled but folds nothing on this branch: the status must
    // not count it active (it used to say "1 active block(s) mask 0 entries").
    assert!(
        status.contains("compressed: 0 active block(s)"),
        "the abandoned block is not an active one: {status}"
    );
    let empty = results
        .iter()
        .find(|text| text.contains("nothing to bring back"))
        .unwrap_or_else(|| panic!("the block says it holds nothing here: {results:?}"));
    assert!(
        empty.contains("b1") && empty.contains("no longer holds"),
        "{empty}"
    );
    let recalled = results
        .iter()
        .filter(|text| text.contains("decompress: m00004"))
        .find(|text| text.contains(&task_one))
        .unwrap_or_else(|| panic!("m00004 still names its row: {results:?}"));
    assert!(recalled.contains(&task_one), "{recalled}");
    let meta = acp_metas(&updates, "context")
        .pop()
        .unwrap_or_else(|| panic!("a context meta: {updates:?}"));
    assert_eq!(
        meta["savedTokens"], 0,
        "the abandoned block saves nothing: {meta}"
    );
    // The same instant, the other surface: `_meta.unharnessed.context` reads one
    // `ContextStatus` with `acp_status`, so its block list cannot disagree.
    assert_eq!(
        meta["blocks"],
        json!([]),
        "the abandoned block is not active in `_meta` either: {meta}"
    );

    let _ = client.request("session/close", &json!({ "sessionId": session_id }));
}
