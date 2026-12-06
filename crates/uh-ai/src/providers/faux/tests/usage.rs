//! token/cache usage tests for the faux provider.

use super::support::*;
use serde_json::Map;

#[tokio::test]
async fn estimates_prompt_and_output_tokens_from_serialized_context() {
    let registration = register();
    registration.set_responses(vec![text_msg("done")]);

    let tool = Tool {
        name: "echo".into(),
        description: "Echo back text".into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
            "additionalProperties": false
        }),
    };
    let context = Context {
        system_prompt: Some("sys".into()),
        messages: vec![
            Message::User(UserMessage {
                content: UserMessageContent::Blocks(vec![
                    UserOrToolContent::Text(TextContent {
                        text: "hello".into(),
                        text_signature: None,
                        rest: Map::default(),
                    }),
                    UserOrToolContent::Image(ImageContent {
                        mime_type: "image/png".into(),
                        data: "abcd".into(),
                        rest: Map::default(),
                    }),
                ]),
                timestamp: 1,
                rest: Map::default(),
            }),
            Message::Assistant(faux_assistant_message(
                vec![faux_text("prior")],
                FauxAssistantMessageOptions::default(),
            )),
            Message::ToolResult(ToolResultMessage {
                tool_call_id: "tool-1".into(),
                tool_name: "echo".into(),
                content: vec![UserOrToolContent::Text(TextContent {
                    text: "tool out".into(),
                    text_signature: None,
                    rest: Map::default(),
                })],
                details: None,
                is_error: false,
                timestamp: 2,
                rest: Map::default(),
            }),
        ],
        tools: Some(vec![tool]),
    };

    let response = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    let prompt_text = [
        "system:sys".to_string(),
        "user:hello\n[image:image/png:4]".to_string(),
        "assistant:prior".to_string(),
        "toolResult:echo\ntool out".to_string(),
        format!(
            "tools:{}",
            serde_json::to_string(&[Tool {
                name: "echo".into(),
                description: "Echo back text".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false
                }),
            }])
            .unwrap()
        ),
    ]
    .join("\n\n");
    let expected_prompt_tokens = estimate_tokens(&prompt_text);
    let expected_output_tokens = estimate_tokens("done");

    assert_eq!(response.usage.input, expected_prompt_tokens);
    assert_eq!(response.usage.output, expected_output_tokens);
    assert_eq!(response.usage.cache_read, 0);
    assert_eq!(response.usage.cache_write, 0);
    assert_eq!(
        response.usage.total_tokens,
        expected_prompt_tokens + expected_output_tokens
    );
    registration.unregister();
}

#[tokio::test]
async fn does_not_share_cache_across_sessions_or_requests_without_session_id() {
    let registration = register();
    registration.set_responses(vec![
        text_msg("first"),
        text_msg("second"),
        text_msg("third"),
    ]);

    let mut context = Context {
        system_prompt: None,
        messages: vec![user_text("hello")],
        tools: None,
    };

    let first = complete(
        &registration.get_model(),
        &context,
        Some(StreamOptions {
            session_id: Some("session-1".into()),
            cache_retention: Some(crate::types::CacheRetention::Short),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert!(first.usage.cache_write > 0);
    context.messages.push(Message::Assistant(first));
    context.messages.push(user_text("follow up"));

    let second = complete(
        &registration.get_model(),
        &context,
        Some(StreamOptions {
            session_id: Some("session-2".into()),
            cache_retention: Some(crate::types::CacheRetention::Short),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(second.usage.cache_read, 0);
    assert!(second.usage.cache_write > 0);

    let third = complete(&registration.get_model(), &context, None)
        .await
        .unwrap();
    assert_eq!(third.usage.cache_read, 0);
    assert_eq!(third.usage.cache_write, 0);
    registration.unregister();
}

#[tokio::test]
async fn simulates_prompt_caching_per_session_id() {
    let registration = register();
    registration.set_responses(vec![text_msg("first"), text_msg("second")]);

    let mut context = Context {
        system_prompt: Some("Be concise.".into()),
        messages: vec![user_text("hello")],
        tools: None,
    };

    let first = complete(
        &registration.get_model(),
        &context,
        Some(StreamOptions {
            session_id: Some("session-1".into()),
            cache_retention: Some(crate::types::CacheRetention::Short),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(first.usage.cache_read, 0);
    assert!(first.usage.cache_write > 0);

    context.messages.push(Message::Assistant(first));
    context.messages.push(user_text("follow up"));

    let second = complete(
        &registration.get_model(),
        &context,
        Some(StreamOptions {
            session_id: Some("session-1".into()),
            cache_retention: Some(crate::types::CacheRetention::Short),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert!(second.usage.cache_read > 0);
    assert!(second.usage.input + second.usage.cache_read > second.usage.input);
    registration.unregister();
}

#[tokio::test]
async fn does_not_simulate_caching_when_cache_retention_is_none() {
    let registration = register();
    registration.set_responses(vec![text_msg("first"), text_msg("second")]);

    let mut context = Context {
        system_prompt: None,
        messages: vec![user_text("hello")],
        tools: None,
    };

    let first = complete(
        &registration.get_model(),
        &context,
        Some(StreamOptions {
            session_id: Some("session-1".into()),
            cache_retention: Some(crate::types::CacheRetention::None),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    context.messages.push(Message::Assistant(first));
    context.messages.push(user_text("follow up"));
    let second = complete(
        &registration.get_model(),
        &context,
        Some(StreamOptions {
            session_id: Some("session-1".into()),
            cache_retention: Some(crate::types::CacheRetention::None),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(second.usage.cache_read, 0);
    assert_eq!(second.usage.cache_write, 0);
    registration.unregister();
}
