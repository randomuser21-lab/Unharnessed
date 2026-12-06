//! E2E: agent-driven dynamic compaction (billion-context style) over the real
//! binary and the scripted faux provider. The session enables
//! `compaction.agentDriven`; the model calls `compress` on a range, then
//! `acp_status`; a second prompt's `echoContext` step returns the model-visible
//! messages so the test asserts the `<acp>` history tags appear and the range
//! collapsed to the summary (the loop rebuilds its context per run, so the
//! collapse is observed on the next run).

#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]

use std::process::Command;

fn run_in_home(
    home: &std::path::Path,
    args: &[&str],
    script: &serde_json::Value,
) -> (String, String, i32) {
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

fn write_agent_driven_settings(home: &std::path::Path) {
    // The default agent dir is `HOME/.unharnessed` (no `UNHARNESSED_CODING_AGENT_DIR`).
    let agent_dir = home.join(".unharnessed");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "compaction": { "agentDriven": true } }).to_string(),
    )
    .unwrap();
}

#[test]
fn agent_driven_compaction_tags_and_collapses_a_range() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());
    // Run 1 (prompt "hello there"): compress the seed user message (m00001)
    // into a summary (keeping the in-flight assistant tool call so its result
    // is not orphaned), then acp_status, then a closing text turn. Run 2
    // (prompt "second prompt"): echo the model-visible messages (post-
    // compaction) as text, then a closing text turn.
    let script = serde_json::json!({
        "responses": [
            { "content": [ { "type": "toolCall", "name": "compress", "arguments": {
                "content": "m00001-m00001 consumed exchange\nThe user greeted and the assistant acknowledged."
            } } ] },
            { "content": [ { "type": "toolCall", "name": "acp_status", "arguments": {} } ] },
            { "text": "done turning one" },
            { "echoContext": true },
            { "text": "done" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", "hello there", "second prompt"],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();

    // The model-visible messages carry the `<acp>` tags (m00001.. in order).
    let echoed = events
        .iter()
        .find(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("<acp tokens="))
        })
        .expect("an echoContext turn with <acp> tags");
    let echoed_text = echoed["message"]["content"][0]["text"].as_str().unwrap();
    assert!(echoed_text.contains("m00001"), "first tag: {echoed_text}");
    assert!(
        echoed_text.contains("m00007"),
        "tags in order: {echoed_text}"
    );

    // The compressed summary is present in the post-compaction context ...
    assert!(
        echoed_text.contains("The user greeted and the assistant acknowledged."),
        "summary collapsed in: {echoed_text}"
    );
    // ... and the original consumed range text is gone.
    assert!(
        !echoed_text.contains("hello there"),
        "original range collapsed away: {echoed_text}"
    );

    // acp_status ran and reported the context/window/threshold line.
    let status = events
        .iter()
        .find(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "toolResult"
                && event["message"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("context:"))
        })
        .expect("the acp_status tool result");
    let status_text = status["message"]["content"][0]["text"].as_str().unwrap();
    assert!(status_text.contains("window"), "{status_text}");
}

#[test]
fn agent_driven_search_and_decompress_round_trip() {
    let home = tempfile::TempDir::new().unwrap();
    write_agent_driven_settings(home.path());
    // Run 1 (prompt "hello there"): compress the seed user message (m00001)
    // into a summary, keeping the in-flight assistant tool call so its result
    // is not orphaned, then a closing text turn. Run 2 (prompt "second
    // prompt"): search_context for the original text (finds block b1), then
    // decompress b1 (restores the original bytes), then a closing text turn.
    let script = serde_json::json!({
        "responses": [
            { "content": [ { "type": "toolCall", "name": "compress", "arguments": {
                "content": "m00001-m00001 consumed exchange\nThe user greeted and the assistant acknowledged."
            } } ] },
            { "text": "done turning one" },
            { "content": [ { "type": "toolCall", "name": "search_context", "arguments": {
                "query": "hello"
            } } ] },
            { "content": [ { "type": "toolCall", "name": "decompress", "arguments": {
                "blockId": "b1"
            } } ] },
            { "text": "done" },
        ]
    });
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", "hello there", "second prompt"],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();

    // search_context found the compressed block b1 by the original keyword.
    let search = events
        .iter()
        .find(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "toolResult"
                && event["message"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("search_context:"))
        })
        .expect("the search_context tool result");
    let search_text = search["message"]["content"][0]["text"].as_str().unwrap();
    assert!(
        search_text.contains("b1"),
        "search found block b1: {search_text}"
    );

    // decompress restored the original message bytes (the consumed range).
    let decompress = events
        .iter()
        .find(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "toolResult"
                && event["message"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("hello there"))
        })
        .expect("the decompress tool result restoring the original");
    let decompress_text = decompress["message"]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(
        decompress_text.contains("hello there"),
        "decompress restored the original: {decompress_text}"
    );
}
