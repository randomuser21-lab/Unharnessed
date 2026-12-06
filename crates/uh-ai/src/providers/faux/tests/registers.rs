//! registration tests for the faux provider.

use super::support::*;
use std::sync::Arc;

#[tokio::test]
async fn token_size_max_zero_still_streams() {
    // `token_size_max: 0` used to panic in the min-token clamp.
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        token_size_max: Some(0),
        ..Default::default()
    });
    registration.set_responses(vec![text_msg("hello")]);
    let context = Context {
        system_prompt: None,
        messages: vec![user_text("hi")],
        tools: None,
    };
    let response = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    assert_eq!(response.content, vec![faux_text("hello")]);
    registration.unregister();
}

#[test]
#[should_panic(expected = "at least one model")]
fn get_model_panics_on_an_empty_model_list() {
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(Vec::new()),
        ..Default::default()
    });
    let _ = registration.get_model();
}

#[tokio::test]
async fn registers_a_custom_provider_and_estimates_usage() {
    let registration = register();
    registration.set_responses(vec![text_msg("hello world")]);

    let context = Context {
        system_prompt: Some("Be concise.".into()),
        messages: vec![user_text("hi there")],
        tools: None,
    };

    let response = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    assert_eq!(response.content, vec![faux_text("hello world")]);
    assert!(response.usage.input > 0);
    assert!(response.usage.output > 0);
    assert_eq!(
        response.usage.total_tokens,
        response.usage.input + response.usage.output
    );
    assert_eq!(registration.call_count(), 1);
    registration.unregister();
}

#[tokio::test]
async fn supports_helper_blocks_for_text_thinking_and_tool_calls() {
    let registration = register();
    registration.set_responses(vec![FauxResponseStep::Message(faux_assistant_message(
        vec![
            faux_thinking("think"),
            faux_tool_call("echo", &serde_json::json!({"text": "hi"}), None),
            faux_text("done"),
        ],
        FauxAssistantMessageOptions {
            stop_reason: Some(StopReason::ToolUse),
            ..Default::default()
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

    assert_eq!(response.content[0], faux_thinking("think"));
    match &response.content[1] {
        AssistantContent::ToolCall(tool_call) => {
            assert_eq!(tool_call.name, "echo");
            assert_eq!(
                tool_call.arguments,
                serde_json::json!({"text": "hi"})
                    .as_object()
                    .cloned()
                    .unwrap()
            );
            assert!(!tool_call.id.is_empty());
        }
        other => panic!("expected tool call, got {other:?}"),
    }
    assert_eq!(response.content[2], faux_text("done"));
    assert_eq!(response.stop_reason, StopReason::ToolUse);
    registration.unregister();
}

#[tokio::test]
async fn supports_multiple_models_with_per_model_reasoning_and_model_aware_factories() {
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        models: Some(vec![
            FauxModelDefinition {
                id: "faux-fast".into(),
                name: Some("Faux Fast".into()),
                reasoning: Some(false),
                ..Default::default()
            },
            FauxModelDefinition {
                id: "faux-thinker".into(),
                name: Some("Faux Thinker".into()),
                reasoning: Some(true),
                ..Default::default()
            },
        ]),
        ..Default::default()
    });
    let make_factory = || {
        FauxResponseStep::Factory(Arc::new(|_context, _options, _count, model| {
            Ok(faux_assistant_message(
                vec![faux_text(&format!("{}:{}", model.id, model.reasoning))],
                FauxAssistantMessageOptions::default(),
            ))
        }))
    };
    registration.set_responses(vec![make_factory(), make_factory()]);

    assert_eq!(
        registration
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["faux-fast", "faux-thinker"]
    );
    assert!(!registration.get_model().reasoning);
    assert!(!registration.get_model_by_id("faux-fast").unwrap().reasoning);
    assert!(
        registration
            .get_model_by_id("faux-thinker")
            .unwrap()
            .reasoning
    );

    let fast = complete(
        &registration.get_model_by_id("faux-fast").unwrap(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        None,
    )
    .await
    .unwrap();
    let thinker = complete(
        &registration.get_model_by_id("faux-thinker").unwrap(),
        &Context {
            system_prompt: None,
            messages: vec![user_text("hi")],
            tools: None,
        },
        None,
    )
    .await
    .unwrap();

    assert_eq!(fast.content, vec![faux_text("faux-fast:false")]);
    assert_eq!(thinker.content, vec![faux_text("faux-thinker:true")]);
    registration.unregister();
}

#[tokio::test]
async fn rewrites_api_provider_and_model_on_returned_messages() {
    let registration = register_faux_provider(RegisterFauxProviderOptions {
        api: Some("faux:test".into()),
        provider: Some("faux-provider".into()),
        models: Some(vec![FauxModelDefinition {
            id: "faux-model".into(),
            ..Default::default()
        }]),
        ..Default::default()
    });
    registration.set_responses(vec![text_msg("hello")]);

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

    assert_eq!(response.api, "faux:test");
    assert_eq!(response.provider, "faux-provider");
    assert_eq!(response.model, "faux-model");
    registration.unregister();
}
