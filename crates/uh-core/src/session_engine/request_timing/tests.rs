//! The request-timing unit battery (moved with its concern): the flag,
//! the log's rotation + emit shape, the wiring correlation, the transform
//! and convert instrumentation, the stream seam's first-token capture, and
//! the summary's usage fields, and the session averages (the TS test port).

use super::*;
use uh_agent::stream::{event_stream, LlmContext};
use uh_agent::types::{AgentMessage, AssistantContent, UsageCost};

/// A wire-level user message of the shape `convert_to_llm` now produces.
pub(super) fn ai_user(text: &str) -> uh_types::ai::Message {
    uh_types::ai::Message::User(uh_types::ai::UserMessage {
        content: uh_types::ai::UserContent::Text(text.to_string()),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}

/// Tests that touch the `UNHARNESSED_REQUEST_TIMING` env serialize on this lock:
/// the process env is global across parallel test threads.
static REQUEST_TIMING_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub(super) fn test_model() -> uh_agent::types::Model {
    uh_agent::types::Model {
        id: "bench/bench-model".to_string(),
        name: "Bench".to_string(),
        api: "openai-completions".to_string(),
        provider: "bench".to_string(),
        base_url: "https://bench.test/v1".to_string(),
        reasoning: true,
        cost: UsageCost::default(),
        context_window: 1_000_000,
        max_tokens: 128_000,
    }
}

/// TS `PAYLOAD` (UTF-8 non-ASCII content included, so a code-unit count
/// would underreport).
pub(super) fn payload() -> Value {
    json!({"messages": [{"role": "user", "content": "hello \u{1F680}"}]})
}

/// TS `finalMessage()`: the usage the summary must account.
pub(super) fn final_message(model: &uh_agent::types::Model) -> uh_agent::types::AssistantMessage {
    let mut message = empty_partial(model);
    message.content = vec![AssistantContent::Thinking(
        uh_agent::types::ThinkingContent {
            thinking: "hm".to_string(),
            thinking_signature: None,
            redacted: None,
            rest: uh_types::JsonMap::new(),
        },
    )];
    message.usage = uh_agent::types::Usage {
        input: 800_000,
        output: 12,
        cache_read: 790_000,
        cache_write: 0,
        total_tokens: 800_012,
        cost: UsageCost::default(),
    };
    message
}

pub(super) fn empty_partial(model: &uh_agent::types::Model) -> uh_agent::types::AssistantMessage {
    uh_agent::types::AssistantMessage {
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_agent::types::Usage::zero(),
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: uh_types::JsonMap::new(),
    }
}

/// TS `createGate`.
pub(super) fn gate() -> (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
) {
    tokio::sync::oneshot::channel()
}

/// The timing entries from the JSONL log (TS `timingEntries()` filters
/// the sink by component).
pub(super) fn timing_entries(path: &Path) -> Vec<Value> {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    content
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry.get("component").and_then(Value::as_str) == Some(LOG_COMPONENT))
        .collect()
}

pub(super) fn phases_of(entries: &[Value]) -> Vec<&str> {
    entries
        .iter()
        .map(|entry| {
            entry
                .get("phase")
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect()
}

pub(super) async fn drain(mut stream: Box<dyn ModelStream>) {
    while stream.next_event().await.is_some() {}
}

/// TS `scriptedProvider`: the payload hook fires at request time, the
/// response hook (when the provider reports one) after the response
/// gate, then start / first-token / done behind their gates.
pub(super) fn scripted_provider(
    model: uh_agent::types::Model,
    response_gate: tokio::sync::oneshot::Receiver<()>,
    first_token_gate: tokio::sync::oneshot::Receiver<()>,
    done_gate: tokio::sync::oneshot::Receiver<()>,
    with_response_hook: bool,
) -> StreamFn {
    // An `Fn` stream seam cannot move its captures per call, so the
    // one-shot receivers ride an interior-mutable slot the task takes
    // them from.
    let response_gate = Arc::new(Mutex::new(Some(response_gate)));
    let first_token_gate = Arc::new(Mutex::new(Some(first_token_gate)));
    let done_gate = Arc::new(Mutex::new(Some(done_gate)));
    Arc::new(move |_model, _context, options| {
        let model = model.clone();
        let response_gate = Arc::clone(&response_gate);
        let first_token_gate = Arc::clone(&first_token_gate);
        let done_gate = Arc::clone(&done_gate);
        Box::pin(async move {
            let response_gate = response_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("one scripted request per provider");
            let first_token_gate = first_token_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("one scripted request per provider");
            let done_gate = done_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .expect("one scripted request per provider");
            let (handle, consumer) = event_stream();
            let hook_model = model.clone();
            let final_msg = final_message(&model);
            let task = async move {
                if let Some(on_payload) = options.on_payload.as_ref() {
                    let _ = on_payload(payload(), &hook_model);
                }
                let _ = response_gate.await;
                if with_response_hook {
                    if let Some(on_response) = options.on_response.as_ref() {
                        on_response(
                            uh_agent::stream::ProviderResponse {
                                status: 200,
                                headers: std::collections::BTreeMap::default(),
                            },
                            &hook_model,
                        );
                    }
                }
                handle.push(AssistantMessageEvent::Start {
                    partial: final_msg.clone(),
                });
                let _ = first_token_gate.await;
                handle.push(AssistantMessageEvent::ThinkingStart {
                    content_index: 0,
                    partial: final_msg.clone(),
                });
                let _ = done_gate.await;
                handle.push(AssistantMessageEvent::Done {
                    reason: StopReason::Stop,
                    message: final_msg,
                });
            };
            tokio::spawn(task);
            Ok(Box::new(consumer) as Box<dyn ModelStream>)
        })
    })
}

/// TS `runTimedRequest`: transform -> convert (prompt-built entry) ->
/// the instrumented stream seam, with timing always on.
pub(super) async fn run_timed_request(
    wiring: Arc<RequestTimingWiring>,
    stream_fn: StreamFn,
) -> anyhow::Result<Box<dyn ModelStream>> {
    let transform = instrument_transform_context(Arc::clone(&wiring), pass_through_transform());
    // TS converts identity; the loop's two message types differ, so the
    // fixture emits the single user message the context carries.
    let convert = instrument_convert_to_llm(
        Arc::clone(&wiring),
        Arc::new(|_messages: Vec<AgentMessage>| {
            Box::pin(async move { Ok(vec![ai_user("hello")]) })
        }),
    );
    let input = vec![AgentMessage::user("hello")];
    let llm_messages =
        convert(transform(input, uh_agent::abort::AbortSignal::default()).await?).await?;
    let options = StreamRequestOptions {
        session_id: Some("sess-timing".to_string()),
        ..Default::default()
    };
    let context = LlmContext {
        system_prompt: None,
        messages: llm_messages,
        tools: Vec::new(),
    };
    instrument_stream_fn(wiring, stream_fn)(test_model(), context, options).await
}

pub(super) fn timing_on(log_path: &Path) -> Arc<RequestTimingWiring> {
    Arc::new(RequestTimingWiring::new(
        Arc::new(|| true),
        RequestTimingLog::at(log_path),
    ))
}

// The request-timing tests are grouped by the seam they drive; the
// fixtures above are shared by all.
mod engine_wiring;
mod flags;
mod payload;
mod stats;
mod timeline;
