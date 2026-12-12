//! E2E: the `compress` tool end to end, on the real binary and the scripted
//! faux provider.
//!
//! The session enables `compaction.agentDriven`; the model calls `compress`
//! with real `mNNNNN` refs over content big enough to pass the coverage floor
//! (1 250 tokens) and to leave the recent tail (3 messages / 5 000 tokens)
//! outside the fold. The battery pins the whole slice:
//!
//! (a) the next turn contains ONE `<context-fold b1 …>` line and no longer the
//!     covered bodies (masking, not truncation);
//! (b) the JSONL holds the `compression_block` row, with `coverage` naming
//!     ENTRY ids and `compressedTokens` the covered size;
//! (c) a restart renders the same context BYTE FOR BYTE and the block id is
//!     unchanged (the prefix-stability invariant);
//! (d) a second `compress` on already-covered refs is the documented success
//!     no-op — not a second block, and not a refusal.
//!
//! Since D2a a fold is only legitimate inside the window a context nudge opens
//! (20 model turns, refreshed by every fold), so every script here pins a raw
//! window small enough for the context to cross the eager band, a reserve at
//! its floor and a small output budget: the nudge then fires at the run-end
//! seam of the third turn and the fold rides the fourth turn's window.
//!
//! It replaced the two tests this file used to carry: both encoded the removed
//! positional contract (a sequence index as the `mNNNNN` ref, a tiny session
//! where `m00007` was the newest tag, and a `decompress`/`search_context`
//! round trip through the side store `compress` used to write). The fold round
//! trip of the OTHER three tools — `decompress` by block id and by ref,
//! `search_context` over the folded originals, and the journaled expansion
//! across restarts — lives in `acp_tools_e2e.rs`.

#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]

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

fn write_agent_driven_settings(home: &Path) {
    let agent_dir = home.join(".unharnessed");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "compaction": { "agentDriven": true, "reserveTokens": 4_096 } })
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

/// The `message_end` of the assistant echo the faux provider produces.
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

/// Every tool result text of the run.
fn tool_results(events: &[serde_json::Value]) -> Vec<String> {
    events
        .iter()
        .filter(|event| event["type"] == "message_end" && event["message"]["role"] == "toolResult")
        .filter_map(|event| event["message"]["content"][0]["text"].as_str())
        .map(str::to_string)
        .collect()
}

/// A prompt of about `chars` characters with a distinctive head and a filler
/// token unique to THIS row, so a mask assertion can name the row's body
/// without matching its label inside the served summary.
fn blob(label: &str, filler: &str, chars: usize) -> String {
    let mut text = label.to_string();
    while text.chars().count() < chars {
        text.push_str(" lorem ipsum ");
        text.push_str(filler);
    }
    text
}

/// The `compression_block` rows of the session file, as JSON.
fn block_rows(file: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["customType"] == "compression_block")
        .collect()
}

#[test]
#[allow(clippy::too_many_lines)]
fn compress_folds_in_place_and_survives_restarts() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // Three prompts, three long answers (~3 000 tokens per row), then a fourth
    // prompt whose turn carries the fold: the third turn's boundary crosses the
    // eager band of the 28 000-token window while staying under the effective
    // threshold (window minus the 4 096 reserve), which arms the nudge and opens
    // the window the fourth turn folds in. The same turn asks
    // for the SAME range twice, so the second call is the documented no-op.
    //
    // The fold starts at m00005, not at the session's opening row m00004: the
    // first user message is the task statement and the planner never folds it
    // (fidelity C7), so FIRST PROMPT stays served and the block covers the
    // answer and the second prompt.
    let first = blob("FIRST PROMPT", "folded-row-1", 12_000);
    let second = blob("SECOND PROMPT", "folded-row-2", 12_000);
    let third = blob("THIRD PROMPT", "visible-prompt", 12_000);
    let fourth = "fold the opening now";
    let first_answer = blob("FIRST ANSWER", "folded-row-3", 12_000);
    let second_answer = blob("SECOND ANSWER", "visible-answer", 12_000);
    let third_answer = blob("THIRD ANSWER", "visible-answer-3", 12_000);
    let fold_call = serde_json::json!({ "type": "toolCall", "name": "compress", "arguments": {
        "content": "m00005–m00006 the opening\n## Summary\nThe user opened with FIRST PROMPT and the assistant answered FIRST ANSWER; the second prompt was acknowledged."
    } });
    let script = serde_json::json!({
        "contextWindow": 28_000,
        "maxTokens": 512,
        "responses": [
            { "text": first_answer },
            { "text": second_answer },
            { "text": third_answer },
            { "content": [ fold_call.clone(), fold_call ] },
            { "text": "done compressing" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, &third, fourth],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");

    // The receipt reaches the model: the block id, the fold line, the gain.
    let receipts = tool_results(&events(&stdout));
    let receipt = receipts
        .iter()
        .find(|text| text.contains("into b1"))
        .unwrap_or_else(|| panic!("a compress receipt: {receipts:?}"));
    assert!(
        receipt.starts_with("Compressed 2 message(s) into b1"),
        "{receipt}"
    );
    assert!(
        receipt.contains("<context-fold b1 m00005\u{2013}m00006>"),
        "{receipt}"
    );
    // (d) The same turn's second call on the SAME refs is the documented
    // success no-op: it annonces no fold and journals no second block.
    let no_op = receipts
        .iter()
        .find(|text| text.contains("Compression no-op"))
        .unwrap_or_else(|| panic!("a no-op receipt: {receipts:?}"));
    assert!(
        no_op.contains("do not resend these ranges"),
        "the no-op receipt says why: {no_op}"
    );

    // (b) the journal carries the block, with entry ids in its coverage.
    let file = session_file(home.path());
    let rows = block_rows(&file);
    assert_eq!(rows.len(), 1, "exactly one block row: {rows:?}");
    let data = &rows[0]["data"];
    assert_eq!(data["blockId"], "b1");
    assert_eq!(data["tier"], 0);
    let coverage = data["coverage"].as_array().expect("coverage");
    assert_eq!(coverage.len(), 2, "{coverage:?}");
    assert!(
        coverage
            .iter()
            .all(|id| id.as_str().is_some_and(|id| !id.starts_with('m'))),
        "coverage names entry ids, not refs: {coverage:?}"
    );
    assert!(
        data["compressedTokens"].as_u64().unwrap_or_default() >= 6_000,
        "{data:?}"
    );

    // Run 2 (restart): the next turn sees one fold line and no covered body.
    let script = serde_json::json!({
        "responses": [ { "echoContext": true }, { "text": "done" } ]
    });
    let (stdout_c, stderr_c, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "run C stderr: {stderr_c}");
    let echoed_c = echoed_context(&events(&stdout_c));
    // ONE fold line, serving its summary in place of the coverage (the
    // receipt row keeps its own historical mention, hence the exact shape).
    assert!(
        echoed_c.contains(
            "<context-fold b1 m00005\u{2013}m00006>\n\n<context-fold-summary>\nm00005\u{2013}m00006 the opening\n## Summary"
        ),
        "one fold line with its summary, inside the fold bracket:\n{echoed_c}"
    );
    // security C1: the summary is served INSIDE the fold bracket, never as a
    // bare user turn.
    assert!(
        echoed_c.contains("<context-fold-summary>"),
        "the summary is bracketed:\n{echoed_c}"
    );
    assert!(
        echoed_c.contains("The user opened with FIRST PROMPT"),
        "the summary is served:\n{echoed_c}"
    );
    // The task statement is the one row the kernel never folds (fidelity C7):
    // its body is still served verbatim after the restart.
    assert!(
        echoed_c.contains("folded-row-1"),
        "the task statement is never masked:\n{echoed_c}"
    );
    for covered in ["folded-row-2", "folded-row-3"] {
        assert!(
            !echoed_c.contains(covered),
            "{covered} is masked:\n{echoed_c}"
        );
    }
    // The rows after the block are still visible, with their own refs.
    assert!(echoed_c.contains("visible-answer"), "{echoed_c}");
    assert!(echoed_c.contains("visible-prompt"), "{echoed_c}");

    // (c) a SECOND restart renders the same state byte for byte, and the
    // block id did not change.
    let (stdout_d, stderr_d, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fifth prompt"],
        &script,
    );
    assert_eq!(code, 0, "run D stderr: {stderr_d}");
    let echoed_d = echoed_context(&events(&stdout_d));
    assert!(
        echoed_d.starts_with(&echoed_c),
        "the second restart renders the same state byte for byte:\n--- C ---\n{echoed_c}\n--- D ---\n{echoed_d}"
    );
    assert_eq!(block_rows(&session_file(home.path())).len(), 1);
    // The originals never left the file: masking is a rendering.
    let body = std::fs::read_to_string(session_file(home.path())).expect("session file");
    assert!(body.contains("folded-row-1"), "the original row is kept");

    // Run 3: the readout still reports the block the fold journaled.
    let script = serde_json::json!({
        "responses": [
            { "content": [ { "type": "toolCall", "name": "acp_status", "arguments": {} } ] },
            { "text": "done" },
        ]
    });
    let (stdout_e, stderr_e, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "sixth prompt"],
        &script,
    );
    assert_eq!(code, 0, "run E stderr: {stderr_e}");
    let results = tool_results(&events(&stdout_e));
    let status = results
        .iter()
        .find(|text| text.contains("context:"))
        .unwrap_or_else(|| panic!("an acp_status readout: {results:?}"));
    assert!(status.contains("window"), "{status}");
    assert!(
        status.contains("1 active block(s)"),
        "the fold is still active: {status}"
    );
    assert_eq!(
        block_rows(&session_file(home.path())).len(),
        1,
        "a resubmission creates no second block"
    );
}

#[test]
fn a_range_inside_the_recent_tail_is_refused_and_writes_nothing() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // Two ten-thousand-token prompts with short answers: the boundary that
    // admits the third turn crosses the eager band, which opens the window;
    // the third turn then asks to fold a single short answer far below the
    // coverage floor, so the fold refuses on SIZE (not on the window) and
    // journals nothing.
    //
    // The window is a DECLARED fixture number, re-anchored when the ACP prose
    // moved its writing rules into the nudge: measured on the real binary, the
    // anchored estimate at that boundary is 29 721 tokens, not the 30 517 it
    // was with 3 184 more system-prompt chars (~796 tokens). At 40 000 the
    // eager floor (30 000) had moved above the context and the nudge never
    // fired; 38 500 puts the floor at 28 875 and the threshold (window minus
    // 8 192) at 30 308, i.e. 846 above the context and 587 below it.
    let first = blob("FIRST PROMPT", "big-row-1", 50_400);
    let second = blob("SECOND PROMPT", "big-row-2", 50_400);
    let script = serde_json::json!({
        "contextWindow": 38_500,
        "maxTokens": 512,
        "responses": [
            { "text": "the first answer" },
            { "text": "the second answer" },
            { "content": [ { "type": "toolCall", "name": "compress", "arguments": {
                "content": "m00005 the short answer\nA summary nobody needs here."
            } } ] },
            { "text": "done" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, "third prompt"],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let refusal = results
        .iter()
        .find(|text| text.starts_with("[Compression refused"))
        .unwrap_or_else(|| panic!("a refusal receipt: {results:?}"));
    assert!(refusal.contains("too small"), "{refusal}");
    assert!(
        block_rows(&session_file(home.path())).is_empty(),
        "a refusal journals no block"
    );
}
