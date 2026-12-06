//! abort/paced-stream tests for the faux provider.

use super::support::*;
use serde_json::Map;

fn error_step(message: &str, stop_reason: StopReason) -> FauxResponseStep {
    let mut m = faux_assistant_message(
        vec![faux_text("partial")],
        FauxAssistantMessageOptions::default(),
    );
    m.stop_reason = stop_reason;
    m.error_message = Some(message.to_string());
    FauxResponseStep::Message(m)
}

#[tokio::test]
async fn streams_an_explicit_assistant_error_message_as_a_terminal_error() {
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        token_size_min: Some(2),
        token_size_max: Some(2),
        ..Default::default()
    });
    registration.set_responses(vec![error_step("upstream failed", StopReason::Error)]);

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

    let types: Vec<&str> = events
        .iter()
        .map(crate::event_stream::AssistantMessageEventExt::event_type)
        .collect();
    assert_eq!(
        types,
        vec!["start", "text_start", "text_delta", "text_end", "error"]
    );
    match events.last().unwrap() {
        AssistantMessageEvent::Error { reason, error } => {
            assert_eq!(*reason, ErrorStopReason::Error);
            assert_eq!(error.stop_reason, StopReason::Error);
            assert_eq!(error.error_message.as_deref(), Some("upstream failed"));
        }
        other => panic!("expected error event, got {}", other.event_type()),
    }
    registration.unregister();
}

#[tokio::test]
async fn streams_an_explicit_assistant_aborted_message_as_a_terminal_error() {
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        token_size_min: Some(2),
        token_size_max: Some(2),
        ..Default::default()
    });
    registration.set_responses(vec![error_step("Request was aborted", StopReason::Aborted)]);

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

    let types: Vec<&str> = events
        .iter()
        .map(crate::event_stream::AssistantMessageEventExt::event_type)
        .collect();
    assert_eq!(
        types,
        vec!["start", "text_start", "text_delta", "text_end", "error"]
    );
    match events.last().unwrap() {
        AssistantMessageEvent::Error { reason, error } => {
            assert_eq!(*reason, ErrorStopReason::Aborted);
            assert_eq!(error.stop_reason, StopReason::Aborted);
            assert_eq!(error.error_message.as_deref(), Some("Request was aborted"));
        }
        other => panic!("expected error event, got {}", other.event_type()),
    }
    registration.unregister();
}

fn paced_registration(tokens_per_second: f64, size: usize) -> FauxProviderRegistration {
    register_faux_provider(RegisterFauxProviderOptions {
        tokens_per_second: Some(tokens_per_second),
        token_size_min: Some(size),
        token_size_max: Some(size),
        ..Default::default()
    })
}

#[tokio::test]
async fn supports_aborting_before_the_first_chunk() {
    let registration = paced_registration(50.0, 3);
    registration.set_responses(vec![text_msg("abcdefghijklmnopqrstuvwxyz")]);

    let signal = tokio_util::sync::CancellationToken::new();
    signal.cancel();
    let events = stream(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        Some(StreamOptions {
            signal: Some(signal),
            ..Default::default()
        }),
    )
    .unwrap()
    .collect()
    .await;

    assert_eq!(events.len(), 1);
    match &events[0] {
        AssistantMessageEvent::Error {
            reason: ErrorStopReason::Aborted,
            error,
        } => {
            assert_eq!(error.stop_reason, StopReason::Aborted);
        }
        other => panic!("expected aborted error, got {}", other.event_type()),
    }
    registration.unregister();
}

#[tokio::test]
async fn supports_aborting_mid_text_stream_when_paced() {
    let registration = paced_registration(100.0, 3);
    registration.set_responses(vec![text_msg("abcdefghijklmnopqrstuvwxyz")]);

    let signal = tokio_util::sync::CancellationToken::new();
    let mut types: Vec<&'static str> = Vec::new();
    let mut text_delta_count = 0usize;
    let mut s = stream(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        Some(StreamOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        }),
    )
    .unwrap();
    while let Some(event) = s.next_event().await {
        types.push(event.event_type());
        if event.event_type() == "text_delta" {
            text_delta_count += 1;
            signal.cancel();
        }
    }

    assert_eq!(text_delta_count, 1);
    assert!(types.contains(&"text_start"));
    assert!(types.contains(&"text_delta"));
    assert!(types.contains(&"error"));
    assert!(!types.contains(&"text_end"));
    registration.unregister();
}

#[tokio::test]
async fn supports_aborting_mid_thinking_stream_when_paced() {
    let registration = paced_registration(100.0, 3);
    let mut message = faux_assistant_message(
        vec![faux_text("ignored")],
        FauxAssistantMessageOptions::default(),
    );
    message.content = vec![faux_thinking("abcdefghijklmnopqrstuvwxyz")];
    registration.set_responses(vec![FauxResponseStep::Message(message)]);

    let signal = tokio_util::sync::CancellationToken::new();
    let mut types: Vec<&'static str> = Vec::new();
    let mut thinking_delta_count = 0usize;
    let mut s = stream(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        Some(StreamOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        }),
    )
    .unwrap();
    while let Some(event) = s.next_event().await {
        types.push(event.event_type());
        if event.event_type() == "thinking_delta" {
            thinking_delta_count += 1;
            signal.cancel();
        }
    }

    assert_eq!(thinking_delta_count, 1);
    assert!(types.contains(&"thinking_start"));
    assert!(types.contains(&"thinking_delta"));
    assert!(types.contains(&"error"));
    assert!(!types.contains(&"thinking_end"));
    registration.unregister();
}

#[tokio::test]
async fn supports_aborting_mid_toolcall_stream_when_paced() {
    let registration = paced_registration(100.0, 3);
    let mut message = faux_assistant_message(
        vec![faux_text("done")],
        FauxAssistantMessageOptions::default(),
    );
    message.content = vec![AssistantContent::ToolCall(ToolCall {
        id: "tool-1".into(),
        name: "echo".into(),
        arguments: serde_json::json!({"text": "abcdefghijklmnopqrstuvwxyz", "count": 123_456_789})
            .as_object()
            .cloned()
            .unwrap(),
        thought_signature: None,
        rest: Map::default(),
    })];
    message.stop_reason = StopReason::ToolUse;
    registration.set_responses(vec![FauxResponseStep::Message(message)]);

    let signal = tokio_util::sync::CancellationToken::new();
    let mut types: Vec<&'static str> = Vec::new();
    let mut toolcall_delta_count = 0usize;
    let mut s = stream(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        Some(StreamOptions {
            signal: Some(signal.clone()),
            ..Default::default()
        }),
    )
    .unwrap();
    while let Some(event) = s.next_event().await {
        types.push(event.event_type());
        if event.event_type() == "toolcall_delta" {
            toolcall_delta_count += 1;
            signal.cancel();
        }
    }

    assert_eq!(toolcall_delta_count, 1);
    assert!(types.contains(&"toolcall_start"));
    assert!(types.contains(&"toolcall_delta"));
    assert!(types.contains(&"error"));
    assert!(!types.contains(&"toolcall_end"));
    registration.unregister();
}

#[tokio::test]
async fn unregisters_the_provider() {
    // No registry reset here: clearing the process-wide registry races with
    // the other faux tests' registrations. The registration's api id is
    // unique (`random_id`) and `unregister` removes by source id, so the
    // lookup below is deterministic without nuking parallel tests.
    let registration = register();
    registration.set_responses(vec![text_msg("hello")]);
    let api = registration.api.clone();
    registration.unregister();

    assert!(get_api_provider(&api).is_none());
    let result = complete(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        None,
    )
    .await;
    assert!(
        result.is_err(),
        "expected no API provider registered for api: {api}"
    );
}
