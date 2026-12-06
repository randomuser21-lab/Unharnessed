//! queued-response tests for the faux provider.

use super::support::*;
use std::sync::Arc;

#[tokio::test]
async fn consumes_queued_responses_in_order_and_errors_when_exhausted() {
    let registration = register();
    registration.set_responses(vec![text_msg("first"), text_msg("second")]);

    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    let first = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let second = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let exhausted = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();

    assert_eq!(first.content, vec![faux_text("first")]);
    assert_eq!(second.content, vec![faux_text("second")]);
    assert_eq!(exhausted.stop_reason, StopReason::Error);
    assert_eq!(
        exhausted.error_message.as_deref(),
        Some("No more faux responses queued")
    );
    assert_eq!(registration.get_pending_response_count(), 0);
    assert_eq!(registration.call_count(), 3);
    registration.unregister();
}

#[tokio::test]
async fn repeat_last_response_replays_the_last_step_once_the_queue_runs_dry() {
    let registration = register();
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![text_msg("first"), text_msg("last")]);

    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    let first = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let last = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let dry_one = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let dry_two = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();

    assert_eq!(first.content, vec![faux_text("first")]);
    assert_eq!(last.content, vec![faux_text("last")]);
    assert_eq!(dry_one.content, vec![faux_text("last")]);
    assert_eq!(dry_one.stop_reason, StopReason::Stop);
    assert_eq!(dry_two.content, vec![faux_text("last")]);
    assert_eq!(registration.get_pending_response_count(), 0);
    assert_eq!(registration.call_count(), 4);
    registration.unregister();
}

#[tokio::test]
async fn parses_the_repeat_last_response_script_key_into_the_registration() {
    let parsed = script::parse_faux_script(&serde_json::json!({
        "responses": ["only"],
        "repeatLastResponse": true,
    }))
    .expect("script parses");
    assert!(parsed.repeat_last_response);
    let registration = script::register_faux_provider_from_script(&parsed);

    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    let queued = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let repeated = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    assert_eq!(queued.content, vec![faux_text("only")]);
    assert_eq!(repeated.content, vec![faux_text("only")]);
    assert_eq!(registration.get_pending_response_count(), 0);
    assert_eq!(registration.call_count(), 2);
    registration.unregister();

    // The knob stays off unless the script opts in: the finite queue and
    // its exhaustion error are the response-budget contract.
    let parsed = script::parse_faux_script(&serde_json::json!({ "responses": ["only"] }))
        .expect("script parses");
    assert!(!parsed.repeat_last_response);
}

#[tokio::test]
async fn repeat_last_response_switched_on_after_serving_replays_the_last_step() {
    let registration = register();
    registration.set_responses(vec![text_msg("first"), text_msg("last")]);

    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    let first = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let last = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    // The queue is dry and the mode was off while it drained; switching
    // repeat-last on now still has the last served step recorded.
    registration.set_repeat_last_response(true);
    let replay = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();

    assert_eq!(first.content, vec![faux_text("first")]);
    assert_eq!(last.content, vec![faux_text("last")]);
    assert_eq!(replay.content, vec![faux_text("last")]);
    registration.unregister();
}

#[tokio::test]
async fn overlapping_streams_in_repeat_last_mode_never_hit_the_exhaustion_error() {
    let registration = register();
    registration.set_repeat_last_response(true);
    registration.set_responses(vec![text_msg("only")]);

    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    let calls: Vec<_> = (0..8)
        .map(|_| {
            let model = registration.get_model();
            let context = context.clone();
            tokio::spawn(async move { complete(&model, &context, None).await })
        })
        .collect();
    for call in calls {
        let response = call.await.unwrap().expect("the call completes");
        assert_eq!(response.content, vec![faux_text("only")]);
        assert_ne!(response.stop_reason, StopReason::Error);
    }
    assert_eq!(registration.get_pending_response_count(), 0);
    registration.unregister();
}

#[tokio::test]
async fn can_replace_and_append_queued_responses() {
    let registration = register();
    registration.set_responses(vec![text_msg("first")]);

    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    assert_eq!(
        complete(&registration.get_model(), &context, None)
            .await
            .unwrap()
            .content,
        vec![faux_text("first")]
    );
    assert_eq!(registration.get_pending_response_count(), 0);

    registration.set_responses(vec![text_msg("second")]);
    assert_eq!(registration.get_pending_response_count(), 1);
    assert_eq!(
        complete(&registration.get_model(), &context, None)
            .await
            .unwrap()
            .content,
        vec![faux_text("second")]
    );

    registration.append_responses(vec![text_msg("third"), text_msg("fourth")]);
    assert_eq!(registration.get_pending_response_count(), 2);
    assert_eq!(
        complete(&registration.get_model(), &context, None)
            .await
            .unwrap()
            .content,
        vec![faux_text("third")]
    );
    assert_eq!(
        complete(&registration.get_model(), &context, None)
            .await
            .unwrap()
            .content,
        vec![faux_text("fourth")]
    );
    assert_eq!(registration.get_pending_response_count(), 0);
    registration.unregister();
}

#[tokio::test]
async fn supports_async_response_factories() {
    let registration = register();
    registration.set_responses(vec![FauxResponseStep::Factory(Arc::new(
        |context, _options, call_count, _model| {
            Ok(faux_assistant_message(
                vec![faux_text(&format!(
                    "{}:{}",
                    context.messages.len(),
                    call_count
                ))],
                FauxAssistantMessageOptions::default(),
            ))
        },
    ))]);

    let response = complete(
        &registration.get_model(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        None,
    )
    .await
    .unwrap();

    assert_eq!(response.content, vec![faux_text("1:1")]);
    registration.unregister();
}

#[tokio::test]
async fn emits_an_error_when_a_response_factory_throws() {
    let registration = register();
    registration.set_responses(vec![FauxResponseStep::Factory(Arc::new(
        |_context, _options, _count, _model| Err("boom".to_string()),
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

    assert_eq!(events.len(), 1);
    match &events[0] {
        AssistantMessageEvent::Error {
            reason: ErrorStopReason::Error,
            error,
        } => {
            assert_eq!(error.stop_reason, StopReason::Error);
            assert_eq!(error.error_message.as_deref(), Some("boom"));
        }
        other => panic!("expected error event, got {}", other.event_type()),
    }
    registration.unregister();
}
