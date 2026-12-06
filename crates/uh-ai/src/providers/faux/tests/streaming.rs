//! event streaming tests for the faux provider.

use super::support::*;

#[tokio::test]
async fn streams_thinking_text_and_partial_tool_call_deltas() {
    let registration = register();
    registration.set_responses(vec![FauxResponseStep::Message(faux_assistant_message(
        vec![
            faux_thinking("thinking text"),
            faux_text("answer text"),
            faux_tool_call(
                "echo",
                &serde_json::json!({"text": "hi", "count": 12}),
                Some("tool-1"),
            ),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    ))]);

    let events = stream(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        None,
    )
    .unwrap()
    .collect()
    .await;

    let mut tool_call_deltas: Vec<String> = Vec::new();
    let mut kinds: Vec<&str> = Vec::new();
    for event in &events {
        kinds.push(event.event_type());
        if let AssistantMessageEvent::ToolcallDelta { delta, .. } = event {
            tool_call_deltas.push(delta.clone());
        }
    }
    for expected in [
        "thinking_start",
        "thinking_delta",
        "text_start",
        "text_delta",
        "toolcall_start",
        "toolcall_delta",
        "toolcall_end",
    ] {
        assert!(
            kinds.contains(&expected),
            "missing event {expected} in {kinds:?}"
        );
    }
    assert!(tool_call_deltas.len() > 1);
    let joined = tool_call_deltas.join("");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&joined).unwrap(),
        serde_json::json!({"text": "hi", "count": 12})
    );
    registration.unregister();
}

#[tokio::test]
async fn streams_an_exact_event_order_for_fixed_size_chunks() {
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        token_size_min: Some(1),
        token_size_max: Some(1),
        ..Default::default()
    });
    registration.set_responses(vec![FauxResponseStep::Message(faux_assistant_message(
        vec![
            faux_thinking("go"),
            faux_text("ok"),
            faux_tool_call("echo", &serde_json::json!({}), Some("tool-1")),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    ))]);

    let types = event_types(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
    )
    .await;

    assert_eq!(
        types,
        vec![
            "start",
            "thinking_start",
            "thinking_delta",
            "thinking_end",
            "text_start",
            "text_delta",
            "text_end",
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
            "done",
        ]
    );
    registration.unregister();
}

#[tokio::test]
async fn streams_multiple_tool_calls_in_one_message() {
    let registration = register();
    registration.set_responses(vec![FauxResponseStep::Message(faux_assistant_message(
        vec![
            faux_tool_call("echo", &serde_json::json!({"text": "one"}), Some("tool-1")),
            faux_tool_call("echo", &serde_json::json!({"text": "two"}), Some("tool-2")),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
        },
    ))]);

    let events = stream(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        None,
    )
    .unwrap()
    .collect()
    .await;

    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type() == "toolcall_start")
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type() == "toolcall_end")
            .count(),
        2
    );
    registration.unregister();
}
