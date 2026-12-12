//! E2E (D2a): the dynamic compaction's ACP observability and the `compress`
//! window credit, on the real binary in `--mode acp` over stdio with the
//! scripted faux provider.
//!
//! Four proofs:
//! (a) the three `context_*` events arrive, with the fields they promise and
//!     exactly once per crossing / per journaled block;
//! (b) `_meta.unharnessed.context` rides the assistant message and its numbers
//!     are the ones `acp_status` reports at the same instant;
//! (c) a `compress` outside the window a nudge opens is refused and writes
//!     nothing at all (no block row, no fold event). This is also the restart
//!     decision: the credit is ENGINE state and is never persisted, so a fresh
//!     process starts with it closed and only a fresh nudge re-arms it;
//! (d) a `compress` inside the window folds, and a second fold right after it
//!     folds too (a landed fold refreshes the credit instead of spending it).
//!
//! The order of the seams matters and is what makes the sizes below exact: a
//! nose boundary arms a nudge only when the anchored estimate has crossed a
//! band of the RAW window, and it is the run-end seam (not the host's settled
//! turn) that sees the crossing first, so the nudge goes out with the request
//! of the NEXT prompt.

#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

mod common;

use common::AcpChild;

const TIMEOUT: Duration = Duration::from_mins(1);

/// Spawn the ACP binary with the dynamic compaction on (the settings file the
/// session resolves at assembly).
fn spawn(script: &Value, keep_recent_tokens: u64) -> AcpChild {
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "compaction": {
                "agentDriven": true,
                "keepRecentTokens": keep_recent_tokens,
                // The combined input+output ceiling keeps the reserve as its
                // headroom; the floor keeps it out of the way of a small
                // window (this battery measures the nudge, not the backstop).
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

fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": { "name": "acp-context-e2e", "title": "ACP context E2E", "version": "0.0.1" },
    })
}

/// Admit one session and return its id.
fn open_session(client: &mut AcpChild) -> String {
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (response, _) = client.wait_response(new, TIMEOUT);
    response["result"]["sessionId"]
        .as_str()
        .expect("a session id")
        .to_string()
}

/// Send one prompt and return every update the turn published.
fn prompt(client: &mut AcpChild, session_id: &str, text: &str) -> Vec<Value> {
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
fn metas(updates: &[Value], key: &str) -> Vec<Value> {
    updates
        .iter()
        .filter_map(|update| {
            let meta = &update["params"]["update"]["_meta"]["unharnessed"];
            Some(meta[key].clone()).filter(|value| !value.is_null())
        })
        .collect()
}

/// Every `promptTurnId` a turn's updates carry, in order (the producer stamps
/// one on every frame of the turn; the set is what a mis-stamped event shows
/// up in).
fn prompt_turn_ids(updates: &[Value]) -> Vec<u64> {
    updates
        .iter()
        .filter_map(|update| {
            update["params"]["update"]["_meta"]["unharnessed"]["promptTurnId"].as_u64()
        })
        .collect()
}

/// The `_meta.unharnessed.context` payload of the assistant message that
/// carried this turn's tool call: the LAST context meta published before the
/// tool's own result, which is the context the tool reads. (Every assistant
/// message carries one; the ones after a tool result see a larger context.)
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

/// The last `_meta.unharnessed.context` payload of a turn (what the client
/// keeps as the session's state once the turn settled).
fn last_context_meta(updates: &[Value]) -> Value {
    metas(updates, "context")
        .pop()
        .unwrap_or_else(|| panic!("a context meta on the assistant message: {updates:?}"))
}

/// Every tool result text of a turn (the `tool_call_update` content).
fn tool_results(updates: &[Value]) -> Vec<String> {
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

/// A prompt/text blob of about `chars` characters with a distinctive head and
/// a filler unique to the row.
fn blob(label: &str, filler: &str, chars: usize) -> String {
    let mut text = label.to_string();
    while text.chars().count() < chars {
        text.push_str(" lorem ipsum ");
        text.push_str(filler);
    }
    text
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
    // The agent dir is under HOME (either `HOME/.unharnessed` or the
    // `UNHARNESSED_CODING_AGENT_DIR` the spawn points at), and the session
    // files live in its `sessions/`.
    walk(home, &mut found);
    found.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    });
    found.pop().expect("a session file was written")
}

/// The `custom` rows of `kind` in the session file, as JSON.
fn custom_rows(file: &Path, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(file)
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row["customType"] == kind)
        .collect()
}

/// The `toolCallId`s a turn's updates carry, in order (the `tool_call` start
/// and its `tool_call_update` both name it).
fn tool_call_ids(updates: &[Value]) -> Vec<String> {
    updates
        .iter()
        .filter_map(|update| {
            update["params"]["update"]["toolCallId"]
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

/// A tool-call turn for the faux provider.
fn call(name: &str, arguments: &Value) -> Value {
    json!({ "content": [ { "type": "toolCall", "name": name, "arguments": arguments } ] })
}

/// The `context: ~N tokens / window W` numbers of one `acp_status` readout.
fn status_numbers(status: &str) -> (u64, u64) {
    let tokens = status
        .split("context: ~")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("the estimate in the readout: {status}"));
    let window = status
        .split("/ window ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("the window in the readout: {status}"));
    (tokens, window)
}

#[test]
#[allow(clippy::too_many_lines)]
fn the_three_events_and_the_context_meta_are_published_once() {
    // Three fourteen-thousand-token prompts: the estimate carries ~5 800 tokens
    // of system prompt and tool schemas on top, so the third turn lands at
    // ~77 % of the raw window — the eager band, under the 95 % backstop and
    // under the combined input+output ceiling.
    //
    // The window was 44 000 with 40 000-character blobs, and the `/compact`
    // row now carries the fold contract (the writing rules, the ranges and the
    // block map, ~1 170 tokens) instead of the bare request. That fixture was
    // 700 tokens from the trigger with the small row and crossed it with the
    // real one, so the engine compacted a turn earlier and the script ran dry
    // ("No more faux responses queued"). The band is what this test is about,
    // so the fixture is what moved: 77 % either way, with 2 500 tokens of room
    // under the combined ceiling at the last turn.
    let window = 60_000;
    let task_one = blob("FIRST TASK", "first-task-body", 56_000);
    let task_two = blob("SECOND TASK", "second-task-body", 56_000);
    let task_three = blob("THIRD TASK", "third-task-body", 56_000);
    let script = json!({
        "contextWindow": window,
        "maxTokens": 512,
        "responses": [
            { "text": "noted one" },
            { "text": "noted two" },
            { "text": "noted three" },
            call("acp_status", &json!({})),
            { "text": "checked the context" },
            { "text": "the ranges are already lean" },
            call("compress", &json!({ "content": "" })),
            { "text": "folded nothing" },
            { "text": "done" },
        ]
    });
    let mut client = spawn(&script, 3_000);
    let session_id = open_session(&mut client);

    // Turns one to three: the third crosses the eager band, and the run-end
    // seam arms the nudge for the NEXT request.
    let mut nudges = Vec::new();
    for task in [&task_one, &task_two, &task_three] {
        let updates = prompt(&mut client, &session_id, task);
        nudges.extend(metas(&updates, "context_nudge"));
    }
    assert_eq!(nudges.len(), 1, "one nudge per crossing: {nudges:?}");
    let nudge = &nudges[0];
    assert_eq!(nudge["band"], 75, "the eager band: {nudge}");
    let text = nudge["text"].as_str().expect("the nudge text");
    assert!(text.contains("efficiency nudge"), "{text}");
    // The consumed percentage of the context never appears: the band is a
    // threshold, not a fill level.
    assert!(!text.contains('%'), "the nudge leaks a percentage: {text}");

    // Turn four: `acp_status` measures the very context the assistant message
    // above reported, so the two readouts must agree exactly.
    let updates = prompt(&mut client, &session_id, "how is the context?");
    let results = tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("context: ~"))
        .unwrap_or_else(|| panic!("an acp_status readout: {results:?}"));
    let (status_tokens, status_window) = status_numbers(status);
    let meta = context_meta_at_tool_call(&updates);
    assert_eq!(
        meta["estimateTokens"].as_u64(),
        Some(status_tokens),
        "the meta and acp_status disagree:\n{status}\n{meta}"
    );
    assert_eq!(meta["window"].as_u64(), Some(status_window));
    assert_eq!(meta["band"], 75, "{meta}");
    assert_eq!(meta["blocks"], json!([]), "no fold yet: {meta}");
    assert_eq!(meta["savedTokens"], 0, "{meta}");
    assert!(status.contains("compressed: 0 active block(s)"), "{status}");

    // Turn five: a `/compact` command admits the forced folding turn. It is
    // the user's command, never the engine's escalation.
    let updates = prompt(&mut client, &session_id, "/compact");
    let requests = metas(&updates, "context_compaction_request");
    assert_eq!(requests.len(), 1, "one request event: {updates:?}");
    assert_eq!(requests[0]["escalation"], false, "{}", requests[0]);
    assert_eq!(requests[0]["band"], 75, "{}", requests[0]);

    // The row this command journaled is the ONLY thing the model keeps: the
    // passive nudge is ephemeral. At HEAD its whole body was the bare
    // `FORCED_TURN_REQUEST` (362 chars, none of the writing rules), so the one
    // summary written under pressure was written blind. Read it back from the
    // real session file.
    let journaled = custom_rows(
        &session_file(client.home().path()),
        "context_compaction_request",
    );
    assert_eq!(journaled.len(), 1, "one journaled request: {journaled:?}");
    let body = journaled[0]["content"]
        .as_str()
        .or_else(|| journaled[0]["content"]["text"].as_str())
        .unwrap_or_else(|| panic!("the request row carries text: {}", journaled[0]));
    for clause in [
        "Context compaction request",
        "FOLD REQUEST (engine-issued, not a new task",
        "Compression Philosophy",
        "INTEGRITY — record facts and state only",
        "KEEP VERBATIM — never paraphrase or abbreviate",
        "PRIORITY when compacting: 1.",
        "Format: dense scannable bullets",
        "Compressible ranges",
        "Context window: ",
    ] {
        assert!(
            body.contains(clause),
            "the forced turn asks for a summary without {clause:?}:\n{body}"
        );
    }
    assert!(
        !body.contains('%'),
        "the forced turn leaks a percentage:\n{body}"
    );

    // The next turn calls `compress` with an empty body, so the call is
    // REFUSED — and a refusal is never announced as a fold. The absence of a
    // fold event alone was satisfied by a `[Compression no-op: …]` (or by a
    // "Compressed 0 message(s)" receipt): the file's own header promises "a
    // refusal is never announced as a fold", which says nothing about a refusal
    // being a SUCCESS. The receipt is what the model reads, so it is asserted.
    let updates = prompt(&mut client, &session_id, "continue");
    assert!(
        metas(&updates, "context_fold").is_empty(),
        "a refusal is not a fold event: {updates:?}"
    );
    let refusal = tool_results(&updates)
        .into_iter()
        .find(|text| text.starts_with("[Compression"))
        .unwrap_or_else(|| panic!("a compression receipt: {updates:?}"));
    assert!(
        refusal.starts_with("[Compression refused"),
        "a refused call answers as a refusal, not as a no-op or a fold: {refusal}"
    );
    assert!(
        refusal.contains("nothing was folded"),
        "the refusal carries its reason: {refusal}"
    );

    // One crossing, one forced turn: nothing replays later.
    let updates = prompt(&mut client, &session_id, "and now?");
    assert!(metas(&updates, "context_nudge").is_empty(), "{updates:?}");
    assert!(
        metas(&updates, "context_compaction_request").is_empty(),
        "{updates:?}"
    );
    let last = last_context_meta(&updates);
    assert_eq!(last["blocks"], json!([]), "{last}");
    let file = session_file(client.home().path());
    assert_eq!(
        custom_rows(&file, "compression_block").len(),
        0,
        "nothing was folded"
    );
    // No second request row appeared: the forced turn does not replay, and the
    // one it did admit still carries the contract (nothing rewrote it).
    let journaled = custom_rows(&file, "context_compaction_request");
    assert_eq!(
        journaled.len(),
        1,
        "one request for one crossing: {journaled:?}"
    );
}

#[test]
fn a_compress_outside_the_window_is_refused_and_writes_nothing() {
    // A window far larger than anything this session reaches: no boundary ever
    // crosses a band, so no nudge opens a window.
    let script = json!({
        "contextWindow": 128_000,
        "responses": [
            call("compress", &json!({ "content": "m00001–m00002 the opening\n## Summary\nA summary nobody was asked for." })),
            { "text": "could not fold" },
        ]
    });
    let mut client = spawn(&script, 3_000);
    let session_id = open_session(&mut client);
    let updates = prompt(&mut client, &session_id, "start folding right away");
    // No nudge ever fired.
    assert!(metas(&updates, "context_nudge").is_empty(), "{updates:?}");
    let results = tool_results(&updates);
    let refusal = results
        .iter()
        .find(|text| text.starts_with("[Compression refused"))
        .unwrap_or_else(|| panic!("a refusal receipt: {results:?}"));
    assert!(
        refusal.contains("nudge"),
        "it says what opens the window: {refusal}"
    );
    // This used to assert `contains("acp_status")` — i.e. it pinned the loop:
    // `compressible_spans` never reads the runtime, so the readout lists the
    // same ranges with the window open or closed, and a model that obeyed the
    // refusal resent the range and was refused again. What reopens the window
    // is the next nudge, and that is what the refusal must say.
    assert!(
        refusal.contains("only a new nudge opens the window"),
        "the refusal names no way out of the loop: {refusal}"
    );
    assert!(
        !refusal.contains("acp_status"),
        "the refusal sends the model to a readout that cannot answer: {refusal}"
    );
    // No percentage of the context leaks into the refusal.
    assert!(!refusal.contains('%'), "{refusal}");
    // Nothing was written, and nothing was announced.
    let file = session_file(client.home().path());
    assert!(
        custom_rows(&file, "compression_block").is_empty(),
        "a refusal journals no block"
    );
    assert!(
        metas(&updates, "context_fold").is_empty(),
        "a refusal is not a fold event: {updates:?}"
    );
}

/// errors C2: a fold journaled in a turn the user CANCELLED has an event in
/// that turn, never in the next one.
///
/// Failure list (before the code, each one a way this can go wrong):
///  1. the fold is journaled and the cancel lands before the settled seam, so
///     no seam drains the queue in the owning turn — today the event is
///     published in the NEXT turn's pre-admission drain, stamped with that
///     turn's `promptTurnId`;
///  2. the same, but the session closes instead: the event is never published
///     while `_meta.unharnessed.context` already announced the block;
///  3. the exit drain runs twice and the turn publishes its fold twice (a
///     queue that is not a take);
///  4. a settled turn publishes its fold twice;
///  5. the cancel beats the tool call, so the fixture proves nothing — the
///     block row on disk is asserted first, and its absence fails this test
///     loudly instead of passing it vacuously.
#[test]
fn a_fold_journaled_in_a_cancelled_turn_never_reaches_the_next_one() {
    // The same pressure fixture as the fold test below (window 42 000, the
    // eager band crossed on the third turn), plus a PACED stream after the
    // fold: the cancel has seconds of room to land inside the turn that
    // journaled the block, which is the window this constat is about.
    let window = 42_000;
    let summary = "## Summary\nThe opening: the user asked for the first two tasks and the \
                   assistant acknowledged both. Nothing else matters here.";
    let task_one = blob("FIRST TASK", "task-row-1", 40_000);
    let task_two = blob("SECOND TASK", "task-row-2", 40_000);
    let task_three = blob("THIRD TASK", "task-row-3", 8_000);
    let mut responses = vec![
        json!({ "text": blob("ANSWER ONE", "answer-row-1", 8_000) }),
        json!({ "text": blob("ANSWER TWO", "answer-row-2", 8_000) }),
        json!({ "text": blob("ANSWER THREE", "answer-row-3", 8_000) }),
        call("acp_status", &json!({})),
        json!({ "text": "checked the context" }),
        call(
            "compress",
            &json!({ "content": format!("m00004\u{2013}m00006 the opening\n{summary}") }),
        ),
        // 40 000 characters at 2 000 tokens/s: ~5 s of stream after the fold.
        json!({ "text": blob("AFTER THE FOLD", "paced-row", 40_000) }),
    ];
    // Padding for the turns after the cancel: it carries no tool call, so it
    // cannot satisfy an assertion above.
    responses.extend((0..4).map(|index| json!({ "text": format!("pad-{index}") })));
    let script = json!({
        "contextWindow": window,
        "maxTokens": 512,
        "tokensPerSecond": 2_000,
        "responses": responses,
    });
    let mut client = spawn(&script, 3_000);
    let session_id = open_session(&mut client);
    // Turns one to three arm the nudge that opens the fold window.
    let mut nudges: Vec<Value> = Vec::new();
    for task in [&task_one, &task_two, &task_three] {
        let updates = prompt(&mut client, &session_id, task);
        nudges.extend(metas(&updates, "context_nudge"));
    }
    assert_eq!(nudges.len(), 1, "one crossing, one nudge: {nudges:?}");
    // The window the nudge opened: this turn only reads it out, as the fold
    // test above does.
    prompt(&mut client, &session_id, "how is the context?");

    // The folding turn, cancelled while its stream is still running.
    let id = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "fold the opening now" }] }),
    );
    std::thread::sleep(Duration::from_secs(2));
    client.notify("session/cancel", &json!({ "sessionId": session_id }));
    let (response, cancelled) = client.wait_response(id, TIMEOUT);
    assert!(
        response.get("error").is_none(),
        "the cancelled prompt still answers: {response}"
    );
    assert_eq!(
        response["result"]["stopReason"], "cancelled",
        "the turn was cancelled: {response}"
    );

    // 5: the cancel landed after the tool call, so the block the event must
    // describe exists on disk. Without this the test could pass vacuously.
    let file = session_file(client.home().path());
    let blocks = custom_rows(&file, "compression_block");
    assert_eq!(
        blocks.len(),
        1,
        "the fold landed before the cancel: {blocks:?}"
    );
    let block_id = blocks[0]["data"]["blockId"]
        .as_str()
        .unwrap_or_else(|| panic!("a block id: {}", blocks[0]))
        .to_string();

    // 1, 2 and 3: the event is in THIS turn, exactly once, stamped with this
    // turn's `promptTurnId` — not the next turn's, and not dropped.
    let folds = metas(&cancelled, "context_fold");
    assert_eq!(folds.len(), 1, "one block, one event: {cancelled:?}");
    assert_eq!(folds[0]["blockId"], block_id.as_str(), "{}", folds[0]);
    // `0` is the connection-scoped frames (the usage reporter is not a turn's):
    // everything else the cancelled turn published is the cancelled turn's.
    let turns = prompt_turn_ids(&cancelled);
    let owning = turns
        .iter()
        .copied()
        .find(|turn| *turn != 0)
        .unwrap_or_else(|| panic!("a promptTurnId on the cancelled turn: {cancelled:?}"));
    assert_eq!(
        turns
            .iter()
            .filter(|turn| **turn != 0 && **turn != owning)
            .count(),
        0,
        "no frame of the cancelled turn is stamped with another turn: {turns:?}"
    );

    // The next turn never re-publishes it (the bug): the queue did not survive
    // the turn that produced it.
    let next = prompt(&mut client, &session_id, "what was folded?");
    assert!(
        metas(&next, "context_fold").is_empty(),
        "a later turn re-announces the fold: {next:?}"
    );
    assert!(
        prompt_turn_ids(&next).iter().all(|turn| *turn != owning),
        "the next turn reuses the cancelled turn's id"
    );
    // The block row is still the only one the journal holds: the event the
    // cancelled turn published describes real, durable state (a cancel never
    // un-journals a fold).
    let blocks = custom_rows(&file, "compression_block");
    assert_eq!(blocks.len(), 1, "one block, no replays: {blocks:?}");
}

#[test]
#[allow(clippy::too_many_lines)]
fn a_fold_inside_the_window_passes_and_refreshes_the_credit() {
    // Two ten-thousand-token prompts and one small one, each answered: the
    // estimate lands at ~77 % of a 44 000-token window on the third turn (the
    // eager band, under the effective threshold), and the opening rows sit
    // well outside the plan's protected tail (3 messages + 5 000 tokens).
    //
    // The fold starts at m00005, not at the opening row m00004: the session's
    // first user message is its task statement and the planner never folds it
    // (fidelity C7), so m00004 stays served and the block covers the answer and
    // the second task.
    //
    // F1 raised this window from 41 000 (a declared fixture change): under
    // the old CRITICAL-band-only gate the base arm never fired here, but F1
    // gates it on the EFFECTIVE threshold at any band, and on the old window
    // the threshold (32 808 = 41 000 - output reserve - headroom) sat BELOW
    // the fixture's own context (measured: est 33 869) — the arm compacted at
    // the fold turn's admission and the summarizer consumed the scripted
    // compress call.
    //
    // The prose slice that moved the fold's writing rules into the nudge is
    // the second declared fixture change: it removed 3 184 chars (~796 tokens)
    // from the system prompt, so the anchored estimate at the crossing is
    // 32 561, not 33 357 (both measured on the real binary). At 44 000 the
    // eager floor (33 000) had moved ABOVE the new context and no nudge fired;
    // 42 000 puts the floor at 31 500 and the threshold (window minus 8 192) at
    // 33 808, i.e. 1 061 below and 1 247 above the context.
    let window = 42_000;
    let summary_one = "## Summary\nThe opening: the user asked for the first two tasks and \
                       the assistant acknowledged both. Nothing else matters here.";
    let summary_two = "## Summary\nThe assistant's acknowledgement of the second task; the \
                       reference stays here for a later reader.";
    let task_one = blob("FIRST TASK", "task-row-1", 40_000);
    let task_two = blob("SECOND TASK", "task-row-2", 40_000);
    let task_three = blob("THIRD TASK", "task-row-3", 8_000);
    let script = json!({
        "contextWindow": window,
        "maxTokens": 512,
        "responses": [
            { "text": blob("ANSWER ONE", "answer-row-1", 8_000) },
            { "text": blob("ANSWER TWO", "answer-row-2", 8_000) },
            { "text": blob("ANSWER THREE", "answer-row-3", 8_000) },
            call("acp_status", &json!({})),
            { "text": "checked" },
            call("compress", &json!({ "content": format!("m00005\u{2013}m00006 the opening\n{summary_one}") })),
            { "text": "folded once" },
            { "text": blob("ANSWER FOUR", "answer-row-4", 8_000) },
            call("compress", &json!({ "content": format!("m00007\u{2013}m00007 the answer\n{summary_two}") })),
            { "text": "folded twice" },
        ]
    });
    let mut client = spawn(&script, 3_000);
    let session_id = open_session(&mut client);

    // Turns one to three: the third crosses into the eager band and arms the
    // nudge, which opens the window the folds below run in.
    let mut nudges = Vec::new();
    for task in [&task_one, &task_two, &task_three] {
        let updates = prompt(&mut client, &session_id, task);
        nudges.extend(metas(&updates, "context_nudge"));
    }
    assert_eq!(nudges.len(), 1, "one crossing, one nudge: {nudges:?}");
    assert_eq!(nudges[0]["band"], 75, "{}", nudges[0]);

    // Turn four reads the context out: the rows the folds name are on the
    // served branch and foldable.
    let updates = prompt(&mut client, &session_id, "how is the context?");
    let results = tool_results(&updates);
    let status = results
        .iter()
        .find(|text| text.contains("foldable: "))
        .unwrap_or_else(|| panic!("a foldable range: {results:?}"));
    assert!(
        status.contains("foldable: m00005\u{2013}m00006"),
        "the status offers the rows below the task statement: {status}"
    );
    assert!(
        !status.contains("foldable: m00004\u{2013}"),
        "the status never offers the task statement: {status}"
    );

    // (d) Turn five: the fold, inside the window the nudge opened.
    let updates = prompt(&mut client, &session_id, "fold the opening now");
    let results = tool_results(&updates);
    let receipt = results
        .iter()
        .find(|text| text.contains("Compressed"))
        .unwrap_or_else(|| panic!("a fold receipt: {results:?}"));
    assert!(receipt.contains("into b1"), "{receipt}");
    assert!(receipt.contains("m00005\u{2013}m00006"), "{receipt}");
    let folds = metas(&updates, "context_fold");
    assert_eq!(folds.len(), 1, "one block, one event: {updates:?}");
    assert_eq!(folds[0]["blockId"], "b1", "{}", folds[0]);
    assert_eq!(
        folds[0]["refs"],
        json!(["m00005", "m00006"]),
        "the covered refs, in branch order: {}",
        folds[0]
    );
    let gain = folds[0]["gain"].as_u64().expect("a gain");
    let before = folds[0]["tokensBefore"].as_u64().expect("the before count");
    let after = folds[0]["tokensAfter"].as_u64().expect("the after count");
    assert_eq!(before.saturating_sub(after), gain, "{}", folds[0]);
    // errors C5: the event names the tool call that produced it, so an
    // auditor can tie the gain to one call (and to one journal row) without
    // parsing the receipt text.
    let run_id = folds[0]["runId"]
        .as_str()
        .unwrap_or_else(|| panic!("the fold names its call: {}", folds[0]));
    let calls = tool_call_ids(&updates);
    assert!(
        calls.iter().any(|call| call == run_id),
        "the fold's runId is the id of a call this turn ran: {run_id} not in {calls:?}"
    );
    let meta = last_context_meta(&updates);
    assert_eq!(meta["blocks"], json!(["b1"]), "{meta}");
    // Two walks measure the same saving (the status re-estimates every masked
    // row, the planner summed the rows' own counts), so they agree to within
    // the estimate's rounding.
    let saved = meta["savedTokens"].as_u64().expect("a saving");
    assert!(
        saved.abs_diff(gain) <= gain / 100 + 20,
        "the meta and the fold event agree on what the block saves: {meta} vs {}",
        folds[0]
    );

    // One more task, so the rows after the block are outside the protected
    // tail again (3 messages + 5 000 tokens).
    let updates = prompt(
        &mut client,
        &session_id,
        &blob("FOURTH TASK", "task-row-4", 8_000),
    );
    assert!(metas(&updates, "context_fold").is_empty(), "{updates:?}");

    // The second fold right after it: the credit was refreshed, not spent.
    let updates = prompt(&mut client, &session_id, "now fold that answer too");
    let results = tool_results(&updates);
    let receipt = results
        .iter()
        .find(|text| text.contains("Compressed"))
        .unwrap_or_else(|| panic!("a second fold receipt: {results:?}"));
    assert!(receipt.contains("into b2"), "{receipt}");
    let folds = metas(&updates, "context_fold");
    assert_eq!(folds.len(), 1, "one event per block: {updates:?}");
    assert_eq!(folds[0]["blockId"], "b2", "{}", folds[0]);
    // The second fold's id is the SECOND call's: two folds in one session are
    // two different calls, never one reused id.
    let second_run = folds[0]["runId"]
        .as_str()
        .unwrap_or_else(|| panic!("the second fold names its call: {}", folds[0]))
        .to_string();
    assert_ne!(second_run, run_id, "two folds, two run ids");
    // And the journal rows carry the same ids the events named.
    let file = session_file(client.home().path());
    let journaled: Vec<String> = custom_rows(&file, "compression_block")
        .iter()
        .filter_map(|row| row["data"]["runId"].as_str().map(str::to_string))
        .collect();
    assert_eq!(
        journaled,
        vec![run_id.to_string(), second_run],
        "the events and the block rows agree on which call made which block"
    );
    assert_eq!(
        custom_rows(&file, "compression_block").len(),
        2,
        "two blocks on disk"
    );
}
