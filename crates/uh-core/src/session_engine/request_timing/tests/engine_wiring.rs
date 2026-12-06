use super::*;

/// TS "pins the sdk wiring: faux sessions emit the timeline only when
/// the flag is on". The faux provider never invokes the payload hook,
/// so request-sent is absent and its deltas are omitted (the TS
/// omission shape); the engine wires the instrumented seams from the
/// `requestTiming` settings key.
#[tokio::test]
async fn engine_sessions_emit_the_timeline_only_when_the_flag_is_on() {
    use crate::session_engine::engine::{create_session, SessionEngineConfig};
    use crate::session_engine::provider_adapter::real_stream_fn;

    // The engine reads the env half of the flag at session build, so the
    // ambient/parallel-test env is pinned for the duration (TS deletes
    // `UNHARNESSED_REQUEST_TIMING` in `beforeEach` for the same isolation).
    let _env = REQUEST_TIMING_ENV_LOCK.lock().await;
    let previous_env = std::env::var(REQUEST_TIMING_ENV).ok();
    std::env::remove_var(REQUEST_TIMING_ENV);

    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // Settings-sourced flag: the global settings.json the engine reads.
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"requestTiming": true}"#,
    )
    .unwrap();

    let registration =
        uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
            api: Some("request-timing-faux".to_string()),
            provider: Some("faux-bench".to_string()),
            models: Some(vec![uh_ai::faux::FauxModelDefinition {
                id: "faux-1".to_string(),
                name: Some("Faux".to_string()),
                reasoning: Some(false),
                input: Some(vec![uh_types::ai::ModelInput::Text]),
                cost: None,
                context_window: Some(100_000),
                max_tokens: Some(4_096),
            }]),
            ..Default::default()
        });
    registration.set_responses(vec![uh_ai::faux::FauxResponseStep::Message(
        uh_ai::faux::faux_assistant_text_message(
            "ok",
            uh_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let model = registration.get_model();
    let agent_model = uh_agent::types::Model::from(model.clone());
    let stream_fn = real_stream_fn(None, model.clone());
    let engine = create_session(SessionEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: agent_dir.clone(),
        model: Some(agent_model),
        stream_fn: Some(stream_fn),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    engine
        .session
        .prompt("hello", crate::session_engine::PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;

    let entries = timing_entries(&agent_dir.join("logs").join("agent.jsonl"));
    assert_eq!(
        phases_of(&entries).join(","),
        "prompt-built,first-byte,first-token,stream-done",
        "faux never calls the payload hook, so request-sent is omitted: {entries:?}"
    );
    let summary = entries.last().expect("summary entry");
    assert_eq!(summary.get("outcome"), Some(&json!("done")));
    assert_eq!(
        summary.get("model").and_then(Value::as_str),
        Some("faux-1"),
        "the entry carries the loop model id: {summary}"
    );
    assert_eq!(
        summary.get("provider").and_then(Value::as_str),
        Some("faux-bench")
    );
    assert!(
        summary.get("requestBytes").is_none(),
        "no payload hook ran, so no bytes were measured: {summary}"
    );
    let phases = summary.get("phases").expect("phases object");
    assert!(
        phases.get("requestSentToFirstByteMs").is_none()
            && phases.get("promptBuiltToRequestSentMs").is_none(),
        "unmeasured deltas are omitted: {phases}"
    );
    assert!(
        phases.get("dispatchToPromptBuiltMs").is_some(),
        "the dispatch seam ran: {phases}"
    );

    // Flag off: no entries at all (the registration stays live for the
    // second session's request; it unregisters below).
    registration.set_responses(vec![uh_ai::faux::FauxResponseStep::Message(
        uh_ai::faux::faux_assistant_text_message(
            "ok",
            uh_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let off_dir = tempfile::tempdir().unwrap();
    let engine = create_session(SessionEngineConfig {
        cwd: off_dir.path().to_path_buf(),
        agent_dir: off_dir.path().to_path_buf(),
        model: Some(uh_agent::types::Model::from(model.clone())),
        stream_fn: Some(real_stream_fn(None, model.clone())),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    engine
        .session
        .prompt("hello", crate::session_engine::PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;
    registration.unregister();
    assert!(
        timing_entries(&off_dir.path().join("logs").join("agent.jsonl")).is_empty(),
        "flag off writes no entries"
    );
    match previous_env {
        Some(value) => std::env::set_var(REQUEST_TIMING_ENV, value),
        None => std::env::remove_var(REQUEST_TIMING_ENV),
    }
}

/// A provider seam that invokes the payload hook once with the TS
/// `PAYLOAD` fixture, then settles with a zero-usage message (the pin is
/// the capture, not the turn).
fn payload_calling_provider() -> StreamFn {
    Arc::new(move |model, _context, options| {
        Box::pin(async move {
            if let Some(on_payload) = options.on_payload.as_ref() {
                let _ = on_payload(payload(), &model);
            }
            let (handle, consumer) = event_stream();
            let final_msg = empty_partial(&model);
            tokio::spawn(async move {
                handle.push(AssistantMessageEvent::Start {
                    partial: final_msg.clone(),
                });
                handle.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: final_msg,
                });
            });
            Ok(Box::new(consumer) as Box<dyn ModelStream>)
        })
    })
}

/// The capture integration: while the flag is on, the instrumented
/// payload hook hands the request's final outbound body — after every
/// transform, exactly what the provider sees — to the capture's writer,
/// with the identity fields the timeline entries correlate by.
#[cfg(unix)]
#[tokio::test]
async fn engine_sessions_capture_the_outbound_payload_when_the_flag_is_on() {
    use crate::session_engine::engine::{create_session, SessionEngineConfig};

    // Both shared-process locks: the env pin and the writer queue.
    let _writer_lock = super::super::payload::WRITER_TEST_LOCK.lock().await;
    let _env = REQUEST_TIMING_ENV_LOCK.lock().await;
    let previous_env = std::env::var(REQUEST_TIMING_ENV).ok();
    std::env::remove_var(REQUEST_TIMING_ENV);

    let dir = tempfile::tempdir().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        r#"{"requestTiming": true}"#,
    )
    .unwrap();

    let engine = create_session(SessionEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: agent_dir.clone(),
        model: Some(test_model()),
        stream_fn: Some(payload_calling_provider()),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    engine
        .session
        .prompt("hello", crate::session_engine::PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;

    let capture_dir = agent_dir.join("logs").join("request-payloads");
    super::super::payload::tests::wait_for_payload_files(&capture_dir, 1);
    let names = super::super::payload::tests::payload_files(&capture_dir);
    let envelope = super::super::payload::tests::payload_envelope(&capture_dir, &names[0]);
    assert_eq!(
        envelope.get("payload"),
        Some(&payload()),
        "the engine's capture carries the exact outbound body: {envelope}"
    );
    assert_eq!(
        envelope.get("model").and_then(Value::as_str),
        Some("bench/bench-model")
    );

    // Flag off: no capture directory at all (the wrapper passes
    // straight through with no serialization and no writes).
    let off_dir = tempfile::tempdir().unwrap();
    let engine = create_session(SessionEngineConfig {
        cwd: off_dir.path().to_path_buf(),
        agent_dir: off_dir.path().to_path_buf(),
        model: Some(test_model()),
        stream_fn: Some(payload_calling_provider()),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    engine
        .session
        .prompt("hello", crate::session_engine::PromptOptions::default())
        .await
        .unwrap();
    engine.session.agent().wait_for_idle().await;
    let off_capture = off_dir.path().join("logs").join("request-payloads");
    assert!(
        super::super::payload::tests::payload_files(&off_capture).is_empty()
            && !off_capture.exists(),
        "flag off leaves no capture"
    );
    match previous_env {
        Some(value) => std::env::set_var(REQUEST_TIMING_ENV, value),
        None => std::env::remove_var(REQUEST_TIMING_ENV),
    }
}
