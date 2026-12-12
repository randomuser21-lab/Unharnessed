use super::*;

/// The threshold arm on the ACP turn path: a settled turn whose usage
/// crosses the reserve headroom compacts at the boundary and publishes
/// the `compaction` meta with the summarizer's text (TS `_checkCompaction`
/// threshold arm, binary level).
///
/// Two turns over a 500-token combined ceiling (the f14 battery shape:
/// the window minus the faux harness model's `4_096` per-request output
/// budget and the reserve): the single-turn compaction skips (nothing
/// before the turn to summarize — the skip publishes `outcome: skipped`,
/// proving the arm ran), then the second turn's boundary compaction
/// summarizes turn one and publishes its result under `outcome: ran`.
#[test]
fn acp_threshold_auto_compaction_publishes_the_compaction_meta() {
    let script = json!({
        "contextWindow": 128_000,
        "responses": [
            { "text": "turn one reply" },
            { "text": "turn two reply" },
            { "text": "the auto summary" },
        ]
    });
    let mut client = spawn_with_compaction_settings(
        &["--mode", "acp", "--no-session"],
        &script,
        128_000 - 4_096 - 500,
        10,
    );
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    // Turn one crosses the headroom: the boundary arm ran and the
    // single-turn skip published the empty payload.
    let prompt = client.request(
        "session/prompt",
        &json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": format!("turn one {}", "x".repeat(8_000)) }],
        }),
    );
    let (prompt_response, updates) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
    let metas = compaction_metas(&updates);
    assert!(!metas.is_empty(), "the threshold arm ran: {updates:?}");
    // A skip used to publish an empty payload; it now names its outcome, so
    // the frame cannot be mistaken for a failure (errors C3).
    assert!(
        metas.iter().all(|meta| meta["outcome"] == "skipped"),
        "the single-turn compaction skipped: {metas:?}"
    );

    // Turn two's boundary: the compaction summarizes turn one and
    // publishes its result.
    let prompt = client.request(
        "session/prompt",
        &json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "turn two" }],
        }),
    );
    let (prompt_response, updates) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
    let metas = compaction_metas(&updates);
    let ran = metas
        .iter()
        .find(|meta| {
            meta["summary"]
                .as_str()
                .is_some_and(|summary| summary.contains("the auto summary"))
        })
        .unwrap_or_else(|| panic!("the compaction ran and published: {metas:?}"));
    assert!(ran["tokensBefore"].as_u64().unwrap() > 0);
    assert_eq!(ran["outcome"], "ran", "{ran}");
}

/// The overflow arm on the ACP turn path: a provider context-overflow
/// error runs one compact-and-retry at the boundary and the retried turn
/// settles the prompt with `end_turn` instead of the error (TS
/// `_checkCompaction` Case 1, binary level).
#[test]
fn acp_overflow_recovery_compacts_and_retries_the_turn() {
    let script = json!({
        "contextWindow": 128_000,
        "responses": [
            { "text": "seed reply" },
            {
                "text": "",
                "stopReason": "error",
                "errorMessage": "prompt is too long: 213462 tokens > 200000 maximum",
            },
            { "text": "the summary" },
            { "text": "recovered reply" },
        ]
    });
    let mut client =
        spawn_with_compaction_settings(&["--mode", "acp", "--no-session"], &script, 1, 10);
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    // The seed turn: nothing fires (context far below the headroom).
    let prompt = client.request(
        "session/prompt",
        &json!({
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": format!("seed turn {}", "x".repeat(48_000)) }],
        }),
    );
    let (prompt_response, updates) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
    assert!(
        compaction_metas(&updates).is_empty(),
        "nothing fires below the headroom"
    );

    // The overflow probe: the arm compacts once (the summarizer consumed
    // the third scripted response) and the retried turn recovers. The
    // seed turn's drain can outlive its response on a loaded runner (the
    // overflow retry then bounces off the still-running prompt guard) —
    // the probe is re-issued until the session settles (the recovered
    // turn's assertion itself is unchanged and strict).
    let mut probe_attempts = 0;
    let (prompt_response, updates) = loop {
        probe_attempts += 1;
        let prompt = client.request(
            "session/prompt",
            &json!({
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": format!("overflow probe {}", "x".repeat(2_000)) }],
            }),
        );
        let (response, prompt_updates) = client.wait_response(prompt, TIMEOUT);
        // ACP `internal_error` carries the refusal text in `data.details`
        // (`Internal error` is the generic message) — match both fields.
        let refusal_text = response["error"]["data"]["details"]
            .as_str()
            .or_else(|| response["error"]["message"].as_str())
            .unwrap_or_default();
        let refused = response["error"].is_object() && refusal_text.contains("already running");
        if !refused {
            break (response, prompt_updates);
        }
        assert!(
            probe_attempts < 40,
            "the session never settled after the seed turn: {response}"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    };
    assert_eq!(
        prompt_response["result"],
        json!({ "stopReason": "end_turn" }),
        "the retry recovered the turn: {prompt_response}"
    );
    let metas = compaction_metas(&updates);
    assert_eq!(metas.len(), 1, "one compaction meta: {metas:?}");
    assert_eq!(metas[0]["summary"], "the summary");
    assert!(metas[0]["tokensBefore"].as_u64().unwrap() > 0);
}
