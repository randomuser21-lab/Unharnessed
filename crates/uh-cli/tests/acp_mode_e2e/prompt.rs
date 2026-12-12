use super::*;

#[test]
fn acp_prompt_stream_completion_envelope_and_stop_reason_match_ts() {
    let script = json!({ "responses": ["ACP-OK"] });
    let mut client = AcpChild::spawn(&["--mode", "acp", "--no-session"], &script);
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let prompt = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "Reply with exactly: ACP-OK" }] }),
    );
    let (prompt_response, updates) = client.wait_response(prompt, TIMEOUT);

    // Frame shape sequence from ts-happy_path.jsonl: the chunk stream, the
    // response boundary, the completion event, the terminal envelope, and
    // then the response. The faux provider emits its text in one chunk.
    let mut shapes = Vec::new();
    for update in &updates {
        let body = &update["params"]["update"];
        let meta = &body["_meta"]["unharnessed"];
        shapes.push((
            body["sessionUpdate"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            meta["phase"].as_str().unwrap_or_default().to_string(),
            meta["outcome"].as_str().map(str::to_string),
            meta["terminalQuiescenceExpected"].as_bool(),
        ));
    }
    let boundary = (
        "session_info_update".to_string(),
        "responseBoundary".to_string(),
        Some("result".to_string()),
        Some(true),
    );
    let completion: (String, String, Option<String>, Option<bool>) = (
        "session_info_update".to_string(),
        "event".to_string(),
        None,
        None,
    );
    let terminal = (
        "session_info_update".to_string(),
        "terminalQuiescence".to_string(),
        Some("result".to_string()),
        None,
    );
    let tags: Vec<&str> = shapes.iter().map(|(tag, _, _, _)| tag.as_str()).collect();
    // The session's banner: the command list and what it has used. Both
    // are published by `session/new`'s own tail, but their positions are
    // not fixed: a connection-scoped frame (the startup catalog refresh)
    // may interleave between any two publications, so each is found by its
    // payload.
    assert!(
        tags.contains(&"available_commands_update"),
        "the session publishes its command list: {tags:?}"
    );
    assert!(
        updates.iter().any(|update| {
            update["params"]["update"]["_meta"]["unharnessed"]["usage"].is_object()
        }),
        "the session publishes what it has used: {tags:?}"
    );
    // The turn's origin, and where the conversation stood before the
    // prompt (an entry id, to go back to it). Found by its payload, not by
    // its index: a connection-scoped update -- the startup model-catalog
    // refresh's `config_option_update`, a picker change made mid-turn -- is
    // legal at any point, including between the admission frames and the
    // turn start.
    let turn_start_at = updates
        .iter()
        .position(|update| {
            update["params"]["update"]["_meta"]["unharnessed"]["turnStart"].is_object()
        })
        .expect("the turn publishes its origin");
    let turn_meta = &updates[turn_start_at]["params"]["update"]["_meta"]["unharnessed"];
    let turn_start = &turn_meta["turnStart"];
    assert_eq!(turn_start["origin"], "prompt");
    assert!(
        turn_start["rewindTo"].is_string(),
        "turnStart: {turn_start}"
    );
    assert_eq!(turn_meta["promptTurnId"], 1);
    // Every frame the turn itself publishes comes after its origin: the
    // producer stamps delivery order, and the turn start is the turn's
    // first frame. A connection-scoped (origin turn 0) frame may still
    // interleave anywhere, which is what the index-free lookups above
    // allow.
    for (at, update) in updates.iter().enumerate() {
        let meta = &update["params"]["update"]["_meta"]["unharnessed"];
        if meta["promptTurnId"] == 1 {
            assert!(
                at >= turn_start_at,
                "a turn-scoped frame precedes the turn start: {at} before {turn_start_at} in {tags:?}"
            );
        }
    }
    // The turn's own order is contractual (connection-scoped frames may
    // sit between them): the answer's chunk, then the response boundary,
    // then the completion event, then terminal quiescence as the last
    // frame before the response.
    let chunk_at = shapes
        .iter()
        .position(|(tag, _, _, _)| tag == "agent_message_chunk")
        .unwrap_or_else(|| panic!("missing the answer chunk: {tags:?}"));
    let boundary_at = shapes
        .iter()
        .position(|shape| shape == &boundary)
        .unwrap_or_else(|| panic!("missing {boundary:?}: {shapes:?}"));
    let terminal_at = shapes
        .iter()
        .position(|shape| shape == &terminal)
        .unwrap_or_else(|| panic!("missing {terminal:?}: {shapes:?}"));
    // The completion event carries nothing but the turn's correlation (the
    // banner's own `event`-phase frames belong to turn 0 or carry a
    // payload), so the first turn-scoped event frame after the boundary is
    // the completion.
    let completion_at = shapes
        .iter()
        .enumerate()
        .filter(|(at, shape)| {
            *at > boundary_at
                && *at < terminal_at
                && shape.0 == "session_info_update"
                && shape.1 == "event"
                && shape.2.is_none()
                && shape.3.is_none()
                && updates[*at]["params"]["update"]["_meta"]["unharnessed"]["promptTurnId"] == 1
        })
        .map(|(at, _)| at)
        .next()
        .unwrap_or_else(|| panic!("missing {completion:?}: {shapes:?}"));
    assert!(
        chunk_at < boundary_at && boundary_at < completion_at && completion_at < terminal_at,
        "the envelope follows the answer: chunk {chunk_at}, boundary {boundary_at}, \
         completion {completion_at}, terminal {terminal_at} in {shapes:?}"
    );
    assert_eq!(shapes.last(), Some(&terminal));

    assert_eq!(
        prompt_response["result"],
        json!({ "stopReason": "end_turn" })
    );

    // Sequences are strictly increasing across the whole turn.
    let mut sequences: Vec<u64> = Vec::new();
    for update in &updates {
        sequences.push(
            update["params"]["update"]["_meta"]["unharnessed"]["eventSequence"]
                .as_u64()
                .unwrap(),
        );
    }
    let mut sorted = sequences.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sequences, sorted, "eventSequence strictly increases");

    let close = client.request("session/close", &json!({ "sessionId": session_id }));
    let (close_response, _) = client.wait_response(close, TIMEOUT);
    assert_eq!(close_response["result"], json!({}));
}

#[test]
fn acp_prompt_chunk_carries_the_assistant_message_id() {
    let script = json!({ "responses": ["ACP-OK"] });
    let mut client = AcpChild::spawn(&["--mode", "acp", "--no-session"], &script);
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let prompt = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "hello" }] }),
    );
    let (_, updates) = client.wait_response(prompt, TIMEOUT);
    let chunk = updates
        .iter()
        .find(|update| update["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .expect("a message chunk");
    assert_eq!(
        chunk["params"]["update"]["messageId"],
        "unharnessed-assistant-1"
    );
    assert_eq!(
        chunk["params"]["update"]["content"],
        json!({ "type": "text", "text": "ACP-OK" })
    );
    // The chunk carries its turn and its phase. The *absolute* sequence
    // number is not a contract: a connection-scoped update (the startup
    // model-catalog refresh's `config_option_update`) may be delivered
    // anywhere, so the pinned `4` was a bet on that background task's
    // timing. What the producer guarantees is delivery order, so the
    // chunk's stamp is asserted against the turn start's stamp.
    let meta = &chunk["params"]["update"]["_meta"]["unharnessed"];
    assert_eq!(meta["promptTurnId"], 1);
    assert_eq!(meta["phase"], "event");
    let sequence = meta["eventSequence"]
        .as_u64()
        .unwrap_or_else(|| panic!("the chunk carries its delivered sequence: {meta}"));
    let turn_start_sequence = updates
        .iter()
        .find_map(|update| {
            let meta = &update["params"]["update"]["_meta"]["unharnessed"];
            meta["turnStart"]
                .is_object()
                .then(|| meta["eventSequence"].as_u64())
                .flatten()
        })
        .expect("the turn publishes its origin with a sequence");
    assert!(
        turn_start_sequence < sequence,
        "the chunk is delivered after its turn start: {sequence} vs {turn_start_sequence}"
    );
}

#[test]
fn acp_cwd_mismatch_is_reported_not_adopted() {
    let script = json!({ "responses": ["unused"] });
    let mut client = AcpChild::spawn(&["--mode", "acp", "--no-session"], &script);
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "cwd": "/tmp", "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let meta = &new_response["result"]["_meta"]["unharnessed"]["cwd"];
    assert_eq!(meta["requested"], "/tmp");
    // The actual cwd is the temp dir the client runs in; only the mismatch
    // shape is asserted here (the value is tempdir-random).
    assert!(meta["actual"]
        .as_str()
        .is_some_and(|actual| actual.starts_with(std::path::MAIN_SEPARATOR)));
}

#[test]
fn acp_prompt_reports_end_turn() {
    // A settled prompt answers with end_turn: the transport stop reason is
    // not a completion signal of its own, but the plain turn still reports
    // it.
    let script = json!({ "responses": ["an answer"] });
    let mut client = AcpChild::spawn(&["--mode", "acp", "--no-session"], &script);
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let session_id = new_response["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let prompt = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "hi" }] }),
    );
    let (prompt_response, _updates) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(
        prompt_response["result"],
        json!({ "stopReason": "end_turn" })
    );
}
