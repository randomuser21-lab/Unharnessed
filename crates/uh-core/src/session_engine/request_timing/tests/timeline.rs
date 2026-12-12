use super::*;
use uh_agent::types::TextContent;

#[tokio::test]
async fn emits_the_full_timeline_first_byte_from_the_response_hook() {
    emits_the_full_timeline(true).await;
}

#[tokio::test]
async fn emits_the_full_timeline_first_byte_from_the_start_event() {
    emits_the_full_timeline(false).await;
}

/// TS `it.each(["first-byte from onResponse", "first-byte from the
/// start event when onResponse is omitted"])`: the five phases in order,
/// one request sequence, and the summary's accounting. The TS fake
/// timers pin exact deltas; the Rust port pins the timeline shape (the
/// entries, their order, and their fields — every measured delta is
/// present and non-negative).
async fn emits_the_full_timeline(with_response_hook: bool) {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let wiring = timing_on(&log_path);
    let (response_tx, response_rx) = gate();
    let (first_token_tx, first_token_rx) = gate();
    let (done_tx, done_rx) = gate();
    let stream = run_timed_request(
        Arc::clone(&wiring),
        scripted_provider(
            test_model(),
            response_rx,
            first_token_rx,
            done_rx,
            with_response_hook,
        ),
    )
    .await
    .unwrap();
    response_tx.send(()).unwrap();
    first_token_tx.send(()).unwrap();
    done_tx.send(()).unwrap();
    drain(stream).await;

    let entries = timing_entries(&log_path);
    assert_eq!(
        phases_of(&entries).join(","),
        "prompt-built,request-sent,first-byte,first-token,stream-done",
        "entries: {entries:?}"
    );
    let seqs: Vec<&Value> = entries
        .iter()
        .filter_map(|entry| entry.get("requestSeq"))
        .collect();
    assert!(!seqs.is_empty(), "every entry carries requestSeq");
    assert!(
        seqs.iter().all(|seq| *seq == seqs[0]),
        "one request sequence: {seqs:?}"
    );
    let summary = entries.last().unwrap();
    let get = |key: &str| summary.get(key).cloned().unwrap_or(Value::Null);
    assert_eq!(get("outcome"), json!("done"));
    assert_eq!(get("contextEntries"), json!(1));
    assert_eq!(
        get("requestBytes"),
        json!(serde_json::to_vec(&payload()).unwrap().len() as u64)
    );
    assert_eq!(
        get("usage"),
        json!({"input": 800_000, "output": 12, "cacheRead": 790_000, "cacheWrite": 0}),
    );
    assert_eq!(get("stopReason"), json!("stop"));
    assert_eq!(get("model"), json!("bench/bench-model"));
    assert_eq!(get("provider"), json!("bench"));
    assert_eq!(get("api"), json!("openai-completions"));
    assert_eq!(get("sessionId"), json!("sess-timing"));
    let phases = get("phases");
    for key in [
        "dispatchToPromptBuiltMs",
        "promptBuiltToRequestSentMs",
        "requestSentToFirstByteMs",
        "firstByteToFirstTokenMs",
        "firstTokenToStreamDoneMs",
    ] {
        let phase_ms = phases
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or_else(|| panic!("phase {key} present: {phases}"));
        assert!(phase_ms >= 0.0, "phase {key} = {phase_ms}");
    }
    assert!(get("totalMs").as_f64().unwrap() >= 0.0);
}

/// A cloned stream seam without the paired convert (the side-question
/// runs) must not consume the parent request's correlation: the TS
/// `WeakMap` lookup on its never-marked array returns nothing, so the
/// port's identity-matched slot leaves the parent's entry in place and
/// the side question correlates on a fresh sequence.
#[tokio::test]
async fn a_cloned_stream_seam_never_steals_the_parent_correlation() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let wiring = timing_on(&log_path);
    let provider: StreamFn = Arc::new(|_model, _context, _options| {
        Box::pin(async move {
            let (handle, consumer) = event_stream();
            handle.end(None);
            Ok(Box::new(consumer) as Box<dyn ModelStream>)
        })
    });

    // The parent turn: convert stores the prompt-build entry keyed by
    // the identity of the messages it built.
    let convert = instrument_convert_to_llm(
        Arc::clone(&wiring),
        Arc::new(|_messages: Vec<AgentMessage>| {
            Box::pin(async move { Ok(vec![ai_user("hello")]) })
        }),
    );
    let parent_messages = convert(vec![AgentMessage::user("hello")])
        .await
        .unwrap();

    // The side question: its own (never-marked) context through the
    // same wrapped stream seam.
    let side_context = LlmContext {
        system_prompt: None,
        messages: vec![ai_user("meanwhile")],
        tools: Vec::new(),
    };
    drain(
        instrument_stream_fn(Arc::clone(&wiring), Arc::clone(&provider))(
            test_model(),
            side_context,
            StreamRequestOptions::default(),
        )
        .await
        .unwrap(),
    )
    .await;

    let entries = timing_entries(&log_path);
    let summary = entries.last().expect("the side question's summary");
    assert_eq!(summary.get("outcome"), Some(&json!("aborted")));
    assert_ne!(
        summary.get("requestSeq"),
        Some(&json!(1)),
        "the side question gets a fresh sequence, not the parent's"
    );
    assert!(
        summary.get("contextEntries").is_none(),
        "nothing correlates to the side question's context: {summary}"
    );

    // The parent's own stream call still finds its entry (the same
    // array, moved by value into the request).
    drain(
        instrument_stream_fn(Arc::clone(&wiring), Arc::clone(&provider))(
            test_model(),
            LlmContext {
                system_prompt: None,
                messages: parent_messages,
                tools: Vec::new(),
            },
            StreamRequestOptions::default(),
        )
        .await
        .unwrap(),
    )
    .await;
    let entries = timing_entries(&log_path);
    let summary = entries.last().expect("the parent's summary");
    assert_eq!(
        summary.get("requestSeq"),
        Some(&json!(1)),
        "the parent's correlation survived the side question: {summary}"
    );
    assert_eq!(summary.get("contextEntries"), Some(&json!(1)));
    assert!(
        summary
            .get("phases")
            .and_then(|phases| phases.get("dispatchToPromptBuiltMs"))
            .is_some(),
        "the parent's prompt-build phases ride along: {summary}"
    );
}

/// TS "reports provider failures as failed instead of losing the
/// timeline": the fn-level failure (auth rejects before the request is
/// sent) maps to the Rust `StreamFn` error — the closest seam, since
/// the Rust stream protocol encodes failures as terminal events and
/// cannot throw mid-iteration.
#[tokio::test]
async fn reports_stream_fn_failures_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let wiring = timing_on(&log_path);
    let failing: StreamFn = Arc::new(|_model, _context, _options| {
        Box::pin(async move { Err(anyhow::anyhow!("socket hang up")) })
    });
    // `Box<dyn ModelStream>` is not `Debug`, so the error side is
    // let-else'd out instead of `unwrap_err`.
    let Err(error) = instrument_stream_fn(wiring, failing)(
        test_model(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    )
    .await
    else {
        panic!("the failing stream fn must propagate its error");
    };
    assert_eq!(error.to_string(), "socket hang up", "the error propagates");
    let entries = timing_entries(&log_path);
    let summary = entries.last().expect("failed summary");
    assert_eq!(summary.get("phase"), Some(&json!("stream-done")));
    assert_eq!(summary.get("outcome"), Some(&json!("failed")));
    assert!(
        summary.get("stopReason").is_none() && summary.get("errorMessage").is_none(),
        "the fn-level failure carries no stream outcome fields: {summary}"
    );
}

/// Terminal provider error events report as failed (or aborted), with
/// the stop reason, error message, and usage from the error message.
#[tokio::test]
async fn reports_terminal_error_events() {
    for (stop_reason, outcome, reason_text) in [
        (StopReason::Error, "failed", "error"),
        (StopReason::Aborted, "aborted", "aborted"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("agent.jsonl");
        let wiring = timing_on(&log_path);
        let model = test_model();
        let error_stream: StreamFn = Arc::new(move |_model, _context, _options| {
            let model = model.clone();
            Box::pin(async move {
                let (handle, consumer) = event_stream();
                let mut error = empty_partial(&model);
                error.content = vec![AssistantContent::Text(TextContent {
                    text: String::new(),
                    text_signature: None,
                    rest: uh_types::JsonMap::new(),
                })];
                error.stop_reason = stop_reason;
                error.error_message = Some("provider exploded".to_string());
                error.usage = final_message(&model).usage;
                handle.push(AssistantMessageEvent::Start {
                    partial: empty_partial(&model),
                });
                handle.push(AssistantMessageEvent::Error {
                    reason: stop_reason,
                    error,
                });
                Ok(Box::new(consumer) as Box<dyn ModelStream>)
            })
        });
        let stream = instrument_stream_fn(wiring, error_stream)(
            test_model(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await
        .unwrap();
        drain(stream).await;
        let entries = timing_entries(&log_path);
        let summary = entries.last().expect("summary entry");
        assert_eq!(
            phases_of(&entries).join(","),
            "first-byte,stream-done",
            "the start event still marks first-byte: {entries:?}"
        );
        assert_eq!(summary.get("outcome"), Some(&json!(outcome)));
        assert_eq!(summary.get("stopReason"), Some(&json!(reason_text)));
        assert_eq!(
            summary.get("errorMessage"),
            Some(&json!("provider exploded"))
        );
        assert_eq!(
            summary.get("usage"),
            Some(&json!({"input": 800_000, "output": 12, "cacheRead": 790_000, "cacheWrite": 0})),
        );
    }
}

/// A stream that ends without a terminal event (abort, hung stream)
/// still reports what was measured — outcome aborted (the TS iterator
/// `finally`).
#[tokio::test]
async fn reports_early_termination_as_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let wiring = timing_on(&log_path);
    let ending: StreamFn = Arc::new(|_model, _context, _options| {
        Box::pin(async move {
            let (handle, consumer) = event_stream();
            handle.end(None);
            Ok(Box::new(consumer) as Box<dyn ModelStream>)
        })
    });
    let stream = instrument_stream_fn(wiring, ending)(
        test_model(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    )
    .await
    .unwrap();
    drain(stream).await;
    let entries = timing_entries(&log_path);
    let summary = entries.last().expect("summary entry");
    assert_eq!(summary.get("outcome"), Some(&json!("aborted")));
}
