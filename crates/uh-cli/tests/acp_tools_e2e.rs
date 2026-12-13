//! E2E: the THREE readout tools of the dynamic compaction, on the real binary
//! and the scripted faux provider — `decompress`, `search_context` and
//! `acp_status` after `compress` moved onto the session journal.
//!
//! Four proofs, one per test:
//! (a) `compress` then `decompress {"blockIds": ["b1"]}` serves the coverage
//!     again, and the history before the fold is byte-for-byte what it was
//!     (`restored.starts_with(&before_fold)`);
//! (b) `decompress {"refs": ["mNNNNN"]}` on a source-truncated tool result
//!     returns its bytes WITH the `[... N chars omitted ...]` note — the
//!     session never held more, and the tool says so instead of pretending;
//! (c) `search_context` finds a motif that exists ONLY inside a folded entry,
//!     names the block that hides it, and reports a summary-only motif as a
//!     block hit;
//! (d) an expansion is journaled, so a RESTART still serves the expanded
//!     context (the transition is on disk, not in memory).
//!
//! A note on (a): the fold is a rendering, so the assertion is on the served
//! context, not on the file — the JSONL keeps every original either way.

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
        // The resident tail is pinned small so a six-row session already has a
        // foldable head (the production default keeps 20 000 tokens), and the
        // bodies stay small enough that the whole file runs in seconds: this
        // battery spawns real processes and must not starve the suite it
        // shares a machine with.
        // D2a: a fold is only legitimate inside the window a nudge opens, so
        // the runs that fold also pin a raw window their context crosses (see
        // the scripts) and keep the combined input+output ceiling at its floor.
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

/// The `message_end` of one assistant echo (the faux `echoContext`), which
/// carries the model-visible context as `role:text` lines.
fn echoed_context(events: &[serde_json::Value]) -> String {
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
            let roles: Vec<String> = events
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
            panic!("an echoContext turn carrying the tagged context; saw {roles:?}")
        })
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
/// token unique to THIS row.
fn blob(label: &str, filler: &str, chars: usize) -> String {
    let mut text = label.to_string();
    while text.chars().count() < chars {
        text.push_str(" lorem ipsum ");
        text.push_str(filler);
    }
    text
}

/// The `custom` rows of `kind` (`compression_block`, `compression_block_state`)
/// in the session file, as JSON.
fn custom_rows(file: &Path, kind: &str) -> Vec<serde_json::Value> {
    std::fs::read_to_string(file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["customType"] == kind)
        .collect()
}

/// A tool-call turn for the faux provider.
fn call(name: &str, arguments: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "content": [ { "type": "toolCall", "name": name, "arguments": arguments } ] })
}

/// The first foldable range `acp_status` reports (`m00004–m00008`) and the
/// number of messages it covers. The refs are the file's own (`seq`), so the
/// scripts below never guess one.
fn foldable_range(home: &Path, prompt: &str) -> (String, usize) {
    let script = serde_json::json!({
        "responses": [ call("acp_status", &serde_json::json!({})), { "text": "checked" } ]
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

#[test]
#[allow(clippy::too_many_lines)]
fn decompress_restores_the_context_byte_for_byte_and_survives_a_restart() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());
    // A CONTROL copy of the same session, taken before the fold and never
    // folded: its echo is the pre-fold rendering the restored one must match
    // octet for octet.
    let control = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(control.path());

    // Three ~4 100-token exchanges: the protected tail (last 3 messages / 5 000
    // tokens) keeps the newest rows visible, so the opening ones fold.
    //
    // F1 resized this fixture (declared): the blobs went 10 000 -> 16 450
    // chars and the window 26 500 -> 44 000, because the effective threshold
    // (window - output reserve - headroom) must sit ABOVE the context at the
    // fold turn while the context itself sits IN the eager band (the only band
    // whose nudge opens the fold window without a growth gate). On the old
    // numbers the context (measured: est 20 847) was ABOVE the threshold
    // (18 308), so F1's arm compacted at the fold turn's admission and the
    // summarizer consumed the scripted compress call. On the new ones the
    // threshold (35 808) sits above the context (~34 300) and the eager floor
    // (33 000) below it.
    let first = blob("FIRST PROMPT", "folded-row-1", 16_450);
    let first_answer = blob("FIRST ANSWER", "folded-row-2", 16_450);
    let second = blob("SECOND PROMPT", "folded-row-3", 16_450);
    let second_answer = blob("SECOND ANSWER", "visible-answer", 16_450);
    let third = blob("THIRD PROMPT", "visible-prompt", 16_450);
    let third_answer = blob("THIRD ANSWER", "later-answer", 16_450);
    let bodies = [
        ("folded-row-1", &first),
        ("folded-row-2", &first_answer),
        ("folded-row-3", &second),
        ("visible-answer", &second_answer),
        ("visible-prompt", &third),
        ("later-answer", &third_answer),
    ];
    // No `contextWindow` here ON PURPOSE: the base run must stay windowless
    // (band decisions all see `None`), so no nudge and no forced turn fire
    // inside it — the fold run below pins the window and opens the fold there.
    let script = serde_json::json!({
        "responses": [
            { "text": first_answer },
            { "text": second_answer },
            { "text": third_answer },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, &third],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");

    let (range, _foldable) = foldable_range(home.path(), "how is the context?");
    // The control session: the same rows, no fold, no ACP call.
    copy_session(home.path(), control.path());

    // The fold.
    let summary = "## Summary\nThe user opened with FIRST PROMPT, the assistant answered \
        FIRST ANSWER, and the second prompt was acknowledged; the FRENCH-OMELETTE is mentioned \
        nowhere else.";
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [
            call("compress", &serde_json::json!({ "content": format!("{range} the opening\n{summary}") })),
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
    // What the fold actually covered: the status range is trimmed at the
    // protected tail, and the receipt reports the final count.
    let covered: usize = receipt
        .split("Compressed ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("the covered count: {receipt}"));
    assert!(
        (1..bodies.len()).contains(&covered),
        "the fold covers opening rows only: {covered}"
    );

    // The folded rendering: ONE line where the block sits, and none of the
    // covered bodies (no earlier echo row exists in this session).
    let prompt = "the same next prompt";
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", prompt],
        &script,
    );
    assert_eq!(code, 0, "folded echo stderr: {stderr}");
    let folded = echoed_context(&events(&stdout));
    assert!(
        folded.contains("user:<context-fold b1 "),
        "the block is served as ONE line:\n{folded}"
    );
    // `bodies[0]` is the session's opening task statement: the planner never
    // folds it (fidelity C7), so the covered rows are the prefix of `bodies[1..]`
    // and the statement itself is still served verbatim.
    assert!(
        folded.contains(bodies[0].0),
        "the task statement is never masked:\n{folded}"
    );
    for (filler, _) in &bodies[1..=covered] {
        assert!(!folded.contains(filler), "{filler} is masked:\n{folded}");
    }
    for (filler, _) in &bodies[covered + 1..] {
        assert!(folded.contains(filler), "{filler} stays visible:\n{folded}");
    }

    // The control's rendering: the SAME history, folded never. It echoes the
    // "fourth prompt" turn — the one the tested session turned into a fold —
    // so its whole output is exactly the context the fold replaced.
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        control.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "control stderr: {stderr}");
    let before = echoed_context(&events(&stdout));
    assert!(before.contains("folded-row-1"), "{before}");
    assert!(!before.contains("<context-fold"), "{before}");

    // (a) `decompress b1` journals the expansion, in place.
    let script = serde_json::json!({
        "responses": [
            call("decompress", &serde_json::json!({ "blockIds": ["b1"] })),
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
    let expanded_receipt = results
        .iter()
        .find(|text| text.contains("b1 expanded"))
        .unwrap_or_else(|| panic!("a decompress receipt: {results:?}"));
    assert!(
        expanded_receipt.contains(&format!("{covered} covered entries")),
        "{expanded_receipt}"
    );

    // The restored rendering, from a fresh process (the transition is on disk).
    let script = serde_json::json!({ "responses": [ { "echoContext": true } ] });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", prompt],
        &script,
    );
    assert_eq!(code, 0, "restored echo stderr: {stderr}");
    let restored = echoed_context(&events(&stdout));
    for (filler, body) in &bodies[1..=covered] {
        assert!(restored.contains(*body), "{filler} is back, byte for byte");
    }
    // BYTE FOR BYTE: the whole pre-fold rendering — the "fourth prompt" turn
    // included — is a PREFIX of the restored one, unchanged. (A fold line may
    // still be quoted inside the history of an earlier echo row: what matters
    // is that the served context itself carries none, which is what the prefix
    // equality proves.)
    assert!(
        restored.starts_with(&before),
        "the pre-fold context is restored byte for byte:\n--- before ---\n{before}\n--- after ---\n{restored}"
    );

    // (d) the expansion is not in memory: the echo above is a SEPARATE process
    // from the one that journaled it, and the transition is one row on disk.
    let file = session_file(home.path());
    let states = custom_rows(&file, "compression_block_state");
    assert_eq!(states.len(), 1, "one journaled transition: {states:?}");
    assert_eq!(states[0]["data"]["blockId"], "b1");
    assert_eq!(states[0]["data"]["expanded"], true);
    assert_eq!(custom_rows(&file, "compression_block").len(), 1);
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
    let mut header: serde_json::Value =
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

#[test]
fn decompress_refs_renders_a_truncated_tool_result_with_its_note() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());
    // A plain run, only to get a session on disk.
    let script = serde_json::json!({ "responses": [ { "text": "a first answer" } ] });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", "hello there"],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");

    // A tool result truncated AT THE SOURCE, exactly as the ipython tool writes
    // one when the output is cut: the row holds the head, the note and the
    // tail, and nothing else. Written as the next row of the session so the
    // refs stay the ones the file minted.
    let file = session_file(home.path());
    let rows: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .collect();
    let last = rows
        .iter()
        .rfind(|row| row["type"] == "message")
        .expect("a message row");
    let parent = last["id"].as_str().expect("row id").to_string();
    let seq = rows
        .iter()
        .filter_map(|row| row["seq"].as_u64())
        .max()
        .unwrap_or(0)
        + 1;
    let body = "printed 20000 bytes; first line: elided-marker-head\n\n[... 9000 chars omitted \
                (total 20000 bytes) ...]\n\nlast line: elided-marker-tail";
    let row = serde_json::json!({
        "type": "message",
        "id": "e2e-elided-row",
        "parentId": parent,
        "timestamp": "2026-01-01T00:00:00.000Z",
        "seq": seq,
        "message": {
            "role": "toolResult",
            "toolCallId": "call-elided",
            "toolName": "ipython",
            "content": [ { "type": "text", "text": body } ],
            "isError": false,
            "timestamp": 0,
        }
    });
    let mut text = std::fs::read_to_string(&file).expect("session file");
    text.push_str(&row.to_string());
    text.push('\n');
    std::fs::write(&file, text).expect("append the row");

    let reference = format!("m{seq:05}");
    let script = serde_json::json!({
        "responses": [
            call("decompress", &serde_json::json!({ "refs": [reference] })),
            { "text": "recalled" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "recall that output"],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let recalled = results
        .iter()
        .find(|text| text.contains("elided-marker-head"))
        .unwrap_or_else(|| panic!("the ref's content: {results:?}"));
    assert!(
        recalled.contains(&format!("decompress: {reference}")),
        "{recalled}"
    );
    assert!(recalled.contains("elided-marker-tail"), "{recalled}");
    // The note travels with it: the session never held the omitted bytes, and
    // the tool does not pretend it did.
    assert!(
        recalled.contains("[... 9000 chars omitted (total 20000 bytes) ...]"),
        "the truncation note is kept verbatim: {recalled}"
    );
    // A ref never unmasks anything: no block was touched.
    let file = session_file(home.path());
    assert_eq!(custom_rows(&file, "compression_block_state").len(), 0);
}

#[test]
fn search_context_finds_a_motif_that_only_exists_in_a_folded_entry() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // F1 resized this fixture exactly like `decompress_restores` above
    // (declared): blobs 10 000 -> 16 450 chars, window 26 500 -> 44 000 — the
    // effective threshold (35 808) must sit above the context (~31 000) at the
    // fold turn, or F1's arm compacts at its admission and the summarizer
    // consumes the scripted compress call.
    // The needle sits in the SECOND prompt: the opening FIRST PROMPT is the
    // session's task statement and never folds (fidelity C7), so a motif in it
    // would never be searchable through the journal.
    let first = blob("FIRST PROMPT", "statement-row", 16_450);
    let answer = blob("FIRST ANSWER", "folded-row-2", 16_450);
    let second = blob("SECOND PROMPT", "needle-in-the-original", 16_450);
    let second_answer = blob("SECOND ANSWER", "visible-answer", 16_450);
    let third = blob("THIRD PROMPT", "visible-prompt", 16_450);
    let third_answer = blob("THIRD ANSWER", "later-answer", 16_450);
    let script = serde_json::json!({
        "responses": [
            { "text": answer },
            { "text": second_answer },
            { "text": third_answer },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, &third],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let (range, _covered) = foldable_range(home.path(), "how is the context?");
    // The fold, whose summary mentions a motif the ORIGINALS do not carry.
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [
            call("compress", &serde_json::json!({ "content": format!(
                "{range} the opening\n## Summary\nThe user opened with FIRST PROMPT and the \
                 assistant answered; the summary mentions summary-only-xylophone, a word no \
                 original row carries.") })),
            { "text": "folded" },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "fold stderr: {stderr}");

    // (c) A motif that lives ONLY in the folded original.
    let script = serde_json::json!({
        "responses": [
            call("search_context", &serde_json::json!({ "query": "needle-in-the-original" })),
            { "text": "found" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "find the original"],
        &script,
    );
    assert_eq!(code, 0, "search stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let hit = results
        .iter()
        .find(|text| text.contains("needle-in-the-original"))
        .unwrap_or_else(|| panic!("a search hit: {results:?}"));
    assert!(hit.contains("search_context: 1 match"), "{hit}");
    assert!(
        hit.contains("folded into b1"),
        "it says what hides it: {hit}"
    );
    let (range_start, range_end) = range
        .split_once('\u{2013}')
        .unwrap_or((range.as_str(), range.as_str()));
    let value = |reference: &str| reference.trim_start_matches('m').parse::<u32>().ok();
    let hit_ref = hit
        .lines()
        .find_map(|line| line.strip_prefix("- "))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("the hit names its ref");
    assert!(
        matches!(
            (value(range_start), value(range_end), value(hit_ref)),
            (Some(low), Some(high), Some(at)) if at >= low && at <= high
        ),
        "the hit names a ref inside the folded range ({range}): {hit}"
    );
    assert!(!hit.contains("visible-answer"), "{hit}");

    // A motif that lives ONLY in the summary is a block hit, not a miss.
    let script = serde_json::json!({
        "responses": [
            call("search_context", &serde_json::json!({ "query": "summary-only-xylophone" })),
            { "text": "found" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "find the summary"],
        &script,
    );
    assert_eq!(code, 0, "search stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let hit = results
        .iter()
        .find(|text| text.contains("summary-only-xylophone"))
        .unwrap_or_else(|| panic!("a summary hit: {results:?}"));
    assert!(hit.contains("block b1 (active"), "{hit}");
}

/// `search_context` matches PER TERM, not one literal phrase.
///
/// The bug this pins: the tool scored a doc only when it held the WHOLE query
/// string, so `"needle-in-the-original summary-only-xylophone"` — two words
/// that live in two different places — answered "no folded block or summary
/// matches", and the model concluded the detail was never discussed. The
/// reference's `substring` algorithm ORs the query's terms
/// (`kernel/src/search/algorithms/substring.ts:17`).
///
/// One session, one fold: the first term lives only in a folded original, the
/// second only in the block summary. The call must return BOTH, and rank the
/// original (whose body holds the rarer term once) ahead of nothing — the
/// assertions are on the set, not on the order, because the scores are close.
#[test]
fn search_context_matches_each_query_term_not_the_whole_phrase() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // The same fixture shape as the test above (declared there): the needles
    // sit in the SECOND prompt, because the first is the task statement and
    // never folds.
    let first = blob("FIRST PROMPT", "statement-row", 16_450);
    let answer = blob("FIRST ANSWER", "folded-row-2", 16_450);
    let second = blob("SECOND PROMPT", "needle-in-the-original", 16_450);
    let second_answer = blob("SECOND ANSWER", "visible-answer", 16_450);
    let third = blob("THIRD PROMPT", "visible-prompt", 16_450);
    let third_answer = blob("THIRD ANSWER", "later-answer", 16_450);
    let script = serde_json::json!({
        "responses": [
            { "text": answer },
            { "text": second_answer },
            { "text": third_answer },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second, &third],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let (range, _covered) = foldable_range(home.path(), "how is the context?");
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [
            call("compress", &serde_json::json!({ "content": format!(
                "{range} the opening\n## Summary\nThe user opened with FIRST PROMPT; the \
                 summary mentions summary-only-xylophone.") })),
            { "text": "folded" },
        ]
    });
    let (_, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "fourth prompt"],
        &script,
    );
    assert_eq!(code, 0, "fold stderr: {stderr}");

    // Neither term is adjacent to the other anywhere in the session.
    let script = serde_json::json!({
        "responses": [
            call("search_context", &serde_json::json!({
                "query": "needle-in-the-original summary-only-xylophone"
            })),
            { "text": "found" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--continue", "--mode", "json", "-p", "find both"],
        &script,
    );
    assert_eq!(code, 0, "search stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let hit = results
        .iter()
        .find(|text| text.contains("search_context:"))
        .unwrap_or_else(|| panic!("a search answer: {results:?}"));
    assert!(
        hit.contains("search_context: 2 match") ,
        "both terms are hits, not a phrase miss: {hit}"
    );
    assert!(
        hit.contains("folded into b1"),
        "the folded original is one of them: {hit}"
    );
    assert!(
        hit.contains("block b1 (active"),
        "the summary is the other: {hit}"
    );
}

/// The refs the model READS name the rows the model actually sees, even after
/// an in-run fold moves the served rows under the live loop.
///
/// The bug this pins: the boundary paired the i-th loop message with the i-th
/// served row. After `compress` folds the head of the context, the loop still
/// carries the covered messages while the served rows start later, so every
/// tag named a row four entries away — user against user, so the role check
/// did not catch it, and a `compress` built on those refs would fold the wrong
/// bodies. The proof is content-based: for every `<acp …>mNNNNN</acp>` the
/// provider received, the session row with that `seq` must start with the very
/// text the tag is attached to.
#[test]
#[allow(clippy::too_many_lines)]
fn an_in_run_fold_never_tags_a_row_with_another_rows_ref() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());

    // Five exchanges, one distinctive filler per row.
    //
    // F1 resized this fixture (declared): the blobs went 8 000 -> 10 500 chars
    // and the fold run's window 33 000 -> 44 000. On the old numbers the
    // fold turn's admission sat ABOVE the effective threshold (measured:
    // est 26 071 vs 24 808), so F1's arm compacted there and the summarizer
    // consumed the scripted compress call; on the new ones the threshold
    // (35 808) sits above the context (~34 200). The base run stays
    // windowless on purpose (see `decompress_restores`).
    let prompts: Vec<String> = (1..=5)
        .map(|index| {
            blob(
                &format!("PROMPT{index} WORD{index}"),
                &format!("user-row-{index}"),
                10_500,
            )
        })
        .collect();
    let answers: Vec<String> = (1..=5)
        .map(|index| {
            blob(
                &format!("ANSWER{index} WORD{index}"),
                &format!("answer-row-{index}"),
                10_500,
            )
        })
        .collect();
    let script = serde_json::json!({
        "responses": answers.iter().map(|answer| serde_json::json!({ "text": answer })).collect::<Vec<_>>()
    });
    let mut argv: Vec<&str> = vec!["--mode", "json", "-p"];
    argv.extend(prompts.iter().map(String::as_str));
    let (_, stderr, code) = run_in_home(home.path(), &argv, &script);
    assert_eq!(code, 0, "stderr: {stderr}");

    // One independent readout: the range `acp_status` reports is the file's own
    // refs, already trimmed at the protected tail.
    let (range, foldable) = foldable_range(home.path(), "how is the context?");
    assert!(foldable >= 2, "a multi-row fold, got {range} ({foldable})");

    // The fold and the echo in ONE run: the loop keeps the pre-fold messages
    // while the served rows move, which is the shape that corrupted the refs.
    let summary = "## Summary\nThe conversation opened with PROMPT1 through PROMPT5 and their \
        answers; no other motif matters here.";
    let script = serde_json::json!({
        "contextWindow": 44_000,
        "maxTokens": 512,
        "responses": [
            call("compress", &serde_json::json!({ "content": format!("{range} the opening\n{summary}") })),
            { "echoContext": true },
            { "text": "done" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &[
            "--continue",
            "--mode",
            "json",
            "-p",
            "the sixth probe prompt",
        ],
        &script,
    );
    assert_eq!(code, 0, "fold stderr: {stderr}");
    let results = tool_results(&events(&stdout));
    let receipt = results
        .iter()
        .find(|text| text.contains("into b1"))
        .unwrap_or_else(|| panic!("a compress receipt: {results:?}"));
    let covered: usize = receipt
        .split("Compressed ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("the covered count: {receipt}"));
    assert!(covered >= 1, "{receipt}");

    // The file's own `seq -> body` map: the ground truth the tags must agree
    // with. A tag that names a row whose text is not the tagged text is the
    // silent corruption (decompress would return another entry).
    let file = session_file(home.path());
    let bodies = session_bodies(&file);
    let echoed = echoed_context(&events(&stdout));
    // R4: `echoed.contains("<context-fold b1 ")` was satisfied by the compress
    // RECEIPT copied into the echo ("… into b1 (<context-fold b1 …>)"), so the
    // one test that claims to pin the in-run fold could not fail. The fold is
    // SERVED only as a session line of its own: a `user:` line that STARTS
    // with the header.
    let fold_line = echoed
        .lines()
        .find(|line| line.starts_with("user:<context-fold b1 "))
        .unwrap_or_else(|| {
            panic!(
                "the fold is served in-run as its own user line (not just quoted by the \
                 receipt):\n{echoed}"
            )
        });
    assert!(
        fold_line.contains('\u{2013}'),
        "the served header names a ref span: {fold_line}"
    );
    let mut tagged = 0;
    for line in echoed.lines() {
        let Some((reference, body)) = tagged_line(line) else {
            continue;
        };
        let seq: u64 = reference[1..].parse().expect("a numeric ref");
        let row = bodies
            .get(&seq)
            .unwrap_or_else(|| panic!("{reference} names no session row:\n{echoed}"));
        let head: String = body.chars().take(40).collect();
        assert!(
            row.starts_with(&head),
            "{reference} is tagged on text that is not its row:\n--- tag ---\n{head}\n--- row ---\n{}",
            row.chars().take(80).collect::<String>()
        );
        tagged += 1;
    }
    assert!(tagged > 0, "the echo carried no tag:\n{echoed}");

    // No covered row carries a ref: a folded-away message has no served row,
    // so it is left untagged instead of inheriting a neighbour's ref.
    let block = custom_rows(&file, "compression_block");
    assert_eq!(block.len(), 1);
    let seqs_by_entry = session_seqs_by_id(&file);
    let covered_seqs: Vec<u64> = block[0]["data"]["coverage"]
        .as_array()
        .expect("the block coverage")
        .iter()
        .filter_map(|id| seqs_by_entry.get(id.as_str()?).copied())
        .collect();
    assert_eq!(
        covered_seqs.len(),
        covered,
        "the receipt and the journal agree"
    );
    // The covered bodies are GONE from the served context, not merely untagged.
    for seq in &covered_seqs {
        let body = bodies
            .get(seq)
            .unwrap_or_else(|| panic!("covered seq {seq} has no session row"));
        let head: String = body.chars().take(40).collect();
        assert!(
            !echoed.contains(&head),
            "a covered body is still served after the fold: {head:?}\n{echoed}"
        );
    }
    for line in echoed.lines() {
        let Some((reference, _)) = tagged_line(line) else {
            continue;
        };
        let seq: u64 = reference[1..].parse().expect("a numeric ref");
        assert!(
            !covered_seqs.contains(&seq),
            "a folded-away row was tagged:\n{}",
            line.chars().take(120).collect::<String>()
        );
    }
}

/// The `mNNNNN` ref of one `<acp …>…</acp>` tag and the text it decorates.
fn tagged_line(line: &str) -> Option<(&str, &str)> {
    let start = line.find("<acp ")?;
    let open = start + line[start..].find('>')? + 1;
    let rest = &line[open..];
    let close = rest.find("</acp>")?;
    Some((&rest[..close], &rest[close + "</acp>".len()..]))
}

/// Every session message row's `seq`, keyed by its entry id (what a block's
/// coverage names).
fn session_seqs_by_id(file: &Path) -> std::collections::HashMap<String, u64> {
    let mut seqs = std::collections::HashMap::new();
    for row in std::fs::read_to_string(file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
    {
        let (Some(id), Some(seq)) = (row["id"].as_str(), row["seq"].as_u64()) else {
            continue;
        };
        seqs.insert(id.to_string(), seq);
    }
    seqs
}

/// Every session message row's `seq` and its model-visible text.
fn session_bodies(file: &Path) -> std::collections::HashMap<u64, String> {
    let mut bodies = std::collections::HashMap::new();
    for row in std::fs::read_to_string(file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
    {
        let (Some(seq), Some(message)) = (row["seq"].as_u64(), row.get("message")) else {
            continue;
        };
        let text = match &message["content"] {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Array(blocks) => blocks
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        bodies.insert(seq, text);
    }
    bodies
}
