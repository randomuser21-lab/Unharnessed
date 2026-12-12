use super::*;
use crate::types::Usage;

#[test]
fn pending_message_queue_all_mode_flattens() {
    let mut queue = PendingMessageQueue::new(QueueMode::All);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")));
    queue.enqueue(AgentMessageBatch::Batch(vec![
        AgentMessage::user("b"),
        AgentMessage::user("c"),
    ]));
    let drained = queue.drain();
    assert_eq!(drained.len(), 3);
    assert!(!queue.has_items());
}

#[test]
fn pending_message_queue_one_at_a_time_keeps_batches() {
    let mut queue = PendingMessageQueue::new(QueueMode::OneAtATime);
    queue.enqueue(AgentMessageBatch::Single(AgentMessage::user("a")));
    queue.enqueue(AgentMessageBatch::Batch(vec![
        AgentMessage::user("b"),
        AgentMessage::user("c"),
    ]));
    let drained = queue.drain();
    assert_eq!(drained.len(), 1);
    assert!(queue.has_items());
    assert_eq!(queue.drain().len(), 2);
}

// The per-run model override (TS `Agent.modelOverride`): the stream's
// requested model + reasoning follow the override while the state keeps
// the session model (TS: `state.model` identifies the session, the
// override serves the run).
#[tokio::test]
async fn model_override_serves_the_run_and_keeps_the_session_model() {
    use std::sync::Mutex as StdMutex;

    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
        }
    }

    let stream_requested = std::sync::Arc::new(StdMutex::new(Vec::<(
        String,
        crate::types::ThinkingLevel,
    )>::new()));
    let stream_fn: crate::stream::StreamFn = {
        let stream_requested = std::sync::Arc::clone(&stream_requested);
        std::sync::Arc::new(
            move |requested: Model,
                  _context: crate::stream::LlmContext,
                  options: crate::stream::StreamRequestOptions| {
                stream_requested
                    .lock()
                    .unwrap()
                    .push((requested.id.clone(), options.reasoning));
                let message = crate::types::AssistantMessage {
                    content: vec![crate::types::AssistantContent::Text(
                        crate::types::TextContent {
                            text: "ok".to_string(),
                            text_signature: None,
                            rest: uh_types::JsonMap::new(),
                        },
                    )],
                    api: requested.api,
                    provider: requested.provider,
                    model: requested.id,
                    response_model: None,
                    response_id: None,
                    diagnostics: None,
                    usage: Usage::zero(),
                    stop_reason: crate::types::StopReason::Stop,
                    error_message: None,
                    stop_reason_raw: None,
                    timestamp: 0,
                    rest: uh_types::JsonMap::new(),
                };
                Box::pin(async move {
                    let (handle, consumer) = crate::stream::event_stream();
                    handle.push(crate::stream::AssistantMessageEvent::Done {
                        reason: crate::types::StopReason::Stop,
                        message: message.clone(),
                    });
                    handle.end(Some(message));
                    Ok(Box::new(consumer) as Box<dyn crate::stream::ModelStream>)
                })
            },
        )
    };

    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });

    agent.set_model_override(Some(AgentModelOverride {
        model: model("image-model"),
        thinking_level: crate::types::ThinkingLevel::High,
    }));
    agent
        .prompt(AgentPromptInput::text("hi"))
        .await
        .expect("run");
    agent.wait_for_idle().await;

    let calls = stream_requested.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![("image-model".to_string(), crate::types::ThinkingLevel::High)]
    );
    let state = agent.state().await;
    assert_eq!(state.model.id, "session-model");

    // Clearing the override returns the next run to the session model
    // with the state's thinking level (TS: the next dispatch
    // re-evaluates the override).
    agent.set_model_override(None);
    agent
        .prompt(AgentPromptInput::text("again"))
        .await
        .expect("run");
    agent.wait_for_idle().await;
    let calls = stream_requested.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].0, "session-model");
    assert_eq!(calls[1].1, crate::types::ThinkingLevel::Off);
}

// A run that fails while an override is armed attributes its failure to
// the override model (TS `ActiveRun.model` in `handleRunFailure`).
#[tokio::test]
async fn failed_run_tags_the_override_model() {
    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
        }
    }

    let stream_fn: crate::stream::StreamFn = std::sync::Arc::new(
        |_requested: Model,
         _context: crate::stream::LlmContext,
         _options: crate::stream::StreamRequestOptions| {
            Box::pin(async { Err(anyhow::anyhow!("provider exploded")) })
        },
    );
    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("session-model")),
            thinking_level: Some(crate::types::ThinkingLevel::Off),
            system_prompt: Some("s".to_string()),
            ..Default::default()
        },
        stream_fn: Some(stream_fn),
        ..Default::default()
    });
    agent.set_model_override(Some(AgentModelOverride {
        model: model("image-model"),
        thinking_level: crate::types::ThinkingLevel::Off,
    }));
    let result = agent.prompt(AgentPromptInput::text("hi")).await;
    assert!(result.is_err(), "the failing provider errors the run");
    let state = agent.state().await;
    let failure = state
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            crate::types::AgentMessage::Standard(crate::types::Message::Assistant(a)) => {
                Some(a.clone())
            }
            _ => None,
        })
        .expect("the failure assistant row");
    assert_eq!(failure.model, "image-model");
    assert_eq!(failure.stop_reason, crate::types::StopReason::Error);
}

// A model switch re-syncs the request's carried level in ONE
// agent-lock acquisition: the loop snapshots model and thinking
// level together (the same lock), so a concurrently admitted turn
// must never observe the new model with the old level — the mixed
// state only exists between two separate acquisitions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_switch_updates_the_model_and_level_atomically() {
    fn model(id: &str) -> Model {
        Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: String::new(),
            reasoning: true,
            cost: crate::types::UsageCost::default(),
            context_window: 200_000,
            max_tokens: 8_192,
        }
    }

    // The initial pair matches the writer's first target pair, so a
    // reader that samples before the writer's first update observes
    // a consistent state, not the boot default.
    let agent = Arc::new(Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            model: Some(model("model-a")),
            thinking_level: Some(crate::types::ThinkingLevel::High),
            ..Default::default()
        },
        ..Default::default()
    }));
    let writer = Arc::clone(&agent);
    let switcher = tokio::spawn(async move {
        for _ in 0..2_000 {
            writer
                .set_model_and_thinking_level(model("model-a"), crate::types::ThinkingLevel::High)
                .await;
            writer
                .set_model_and_thinking_level(model("model-b"), crate::types::ThinkingLevel::Off)
                .await;
        }
    });
    let reader = Arc::clone(&agent);
    let observed = tokio::spawn(async move {
        let mut mixed = 0u64;
        let mut samples = 0u64;
        while samples < 20_000 {
            let state = reader.state().await;
            let mixed_state = (state.model.id == "model-a"
                && state.thinking_level != crate::types::ThinkingLevel::High)
                || (state.model.id == "model-b"
                    && state.thinking_level != crate::types::ThinkingLevel::Off);
            mixed += u64::from(mixed_state);
            samples += 1;
        }
        mixed
    });
    switcher.await.unwrap();
    let mixed = observed.await.unwrap();
    assert_eq!(
        mixed, 0,
        "every snapshot carries a consistent (model, level) pair"
    );
}
