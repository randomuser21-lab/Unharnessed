use super::*;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

#[tokio::test]
async fn measures_the_payload_once_and_never_when_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");

    // The inner (loop-config stand-in) hook: counts its calls and hands
    // the provider the probe payload (TS `probe.toJSON`).
    let inner_calls = Arc::new(AtomicUsize::new(0));
    let inner_calls_for_hook = Arc::clone(&inner_calls);
    let marked_hook: OnPayloadHook = Arc::new(move |_payload, _model| {
        inner_calls_for_hook.fetch_add(1, AtomicOrdering::SeqCst);
        Some(payload())
    });
    let seen_hooks: Arc<Mutex<Vec<Option<OnPayloadHook>>>> = Arc::new(Mutex::new(Vec::new()));
    let base_stream_fn: StreamFn = {
        let seen_hooks = Arc::clone(&seen_hooks);
        Arc::new(move |_model, _context, options| {
            let seen_hooks = Arc::clone(&seen_hooks);
            let on_payload = options.on_payload.clone();
            let model = test_model();
            Box::pin(async move {
                seen_hooks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(on_payload);
                let (handle, consumer) = event_stream();
                let message = empty_partial(&model);
                handle.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message,
                });
                if let Some(on_payload) = &options.on_payload {
                    let _ = on_payload(json!({"sentinel": "input-payload"}), &model);
                }
                Ok(Box::new(consumer) as Box<dyn ModelStream>)
            })
        })
    };

    // Disabled: the options pass through untouched (the hook the inner
    // stream sees is the same `Arc`), and no entry is written.
    let wiring_off = Arc::new(RequestTimingWiring::new(
        Arc::new(|| false),
        RequestTimingLog::at(&log_path),
    ));
    let options = StreamRequestOptions {
        session_id: Some("sess-off".to_string()),
        on_payload: Some(Arc::clone(&marked_hook)),
        ..Default::default()
    };
    let stream = (instrument_stream_fn(wiring_off, Arc::clone(&base_stream_fn)))(
        test_model(),
        LlmContext::default(),
        options,
    )
    .await
    .unwrap();
    drain(stream).await;
    assert!(timing_entries(&log_path).is_empty(), "flag-off silence");
    {
        let seen = seen_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(seen.len(), 1, "only the disabled run so far");
        let seen_hook = seen[0].as_ref().expect("hook reaches the provider");
        assert!(
            Arc::ptr_eq(seen_hook, &marked_hook),
            "disabled passes the hook through unchanged"
        );
    }

    // Enabled: the composed hook measures the payload the inner hook
    // returned exactly once (one request-sent entry), the size lands on
    // the later entries, not request-sent.
    let wiring = timing_on(&log_path);
    let on_options = StreamRequestOptions {
        on_payload: Some(Arc::clone(&marked_hook)),
        ..Default::default()
    };
    let stream = (instrument_stream_fn(wiring, Arc::clone(&base_stream_fn)))(
        test_model(),
        LlmContext::default(),
        on_options,
    )
    .await
    .unwrap();
    drain(stream).await;
    let enabled = timing_entries(&log_path);
    let request_sent: Vec<&Value> = enabled
        .iter()
        .filter(|entry| entry.get("phase") == Some(&json!("request-sent")))
        .collect();
    assert_eq!(request_sent.len(), 1, "one measurement per request");
    assert!(
        request_sent[0].get("requestBytes").is_none(),
        "request-sent carries no bytes yet: {request_sent:?}"
    );
    assert_eq!(
        inner_calls.load(AtomicOrdering::SeqCst),
        2,
        "the inner hook ran once per request (disabled + enabled runs)"
    );
    {
        let seen = seen_hooks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let seen_hook = seen[1]
            .as_ref()
            .expect("the composed hook reaches the provider");
        assert!(
            !Arc::ptr_eq(seen_hook, &marked_hook),
            "enabled composes the timing hook around the inner hook"
        );
    }
    let summary = enabled.last().expect("summary entry");
    assert_eq!(
        summary.get("requestBytes"),
        Some(&json!(serde_json::to_vec(&payload()).unwrap().len() as u64)),
        "the inner hook's returned payload is what gets measured: {summary}"
    );
}

/// A cloned stream seam without the paired convert (the side-question
/// runs) must not consume the parent request's correlation: the TS
/// `WeakMap` lookup on its never-marked array returns nothing, so the
/// port's identity-matched slot leaves the parent's entry in place and
/// the side question correlates on a fresh sequence.
#[tokio::test]
async fn the_payload_capture_writes_the_exact_outbound_body() {
    let _writer_lock = super::super::payload::WRITER_TEST_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let capture_dir = dir.path().join("request-payloads");
    let wiring = Arc::new(
        RequestTimingWiring::new(Arc::new(|| true), RequestTimingLog::at(&log_path))
            .with_payload_capture(RequestPayloadCapture::at(&capture_dir, 64)),
    );
    let stream = run_timed_request(
        Arc::clone(&wiring),
        scripted_provider(test_model(), gate().1, gate().1, gate().1, false),
    )
    .await
    .unwrap();
    drain(stream).await;

    super::super::payload::tests::wait_for_payload_files(&capture_dir, 1);
    let names = super::super::payload::tests::payload_files(&capture_dir);
    let envelope = super::super::payload::tests::payload_envelope(&capture_dir, &names[0]);
    assert_eq!(
        envelope.get("payload"),
        Some(&payload()),
        "the file carries the exact outbound body: {envelope}"
    );
    assert_eq!(
        envelope.get("model").and_then(Value::as_str),
        Some("bench/bench-model")
    );
    assert_eq!(
        envelope.get("provider").and_then(Value::as_str),
        Some("bench")
    );
    assert_eq!(envelope.get("sessionId"), Some(&json!("sess-timing")));
    assert_eq!(envelope.get("requestSeq"), Some(&json!(1)));
    assert_eq!(
        envelope.get("requestBytes"),
        Some(&json!(serde_json::to_vec(&payload()).unwrap().len() as u64)),
        "UTF-8 bytes, not a code-unit count: {envelope}"
    );
    // The timeline still emits: the capture rides the same flag.
    assert!(
        timing_entries(&log_path)
            .iter()
            .any(|entry| { entry.get("phase").and_then(Value::as_str) == Some("request-sent") }),
        "the phase timeline is unchanged"
    );
}

/// The capture rides the request-timing flag: disabled, the same request
/// hands off no body (and writes no timeline entry).
#[cfg(unix)]
#[tokio::test]
async fn the_payload_capture_writes_nothing_when_the_flag_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let capture_dir = dir.path().join("request-payloads");
    let wiring = Arc::new(
        RequestTimingWiring::new(Arc::new(|| false), RequestTimingLog::at(&log_path))
            .with_payload_capture(RequestPayloadCapture::at(&capture_dir, 64)),
    );
    let stream = run_timed_request(
        Arc::clone(&wiring),
        scripted_provider(test_model(), gate().1, gate().1, gate().1, false),
    )
    .await
    .unwrap();
    drain(stream).await;
    assert!(
        super::super::payload::tests::payload_files(&capture_dir).is_empty(),
        "flag off captures no bodies"
    );
    assert!(
        timing_entries(&log_path).is_empty(),
        "flag off writes no entries"
    );
}
