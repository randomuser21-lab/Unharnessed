//! Real-provider stream adapter: uh-ai completion streaming bridged into the
//! uh-agent loop's `StreamFn`/`ModelStream`. Messages, tools, models, and
//! events cross the crate boundary through the typed field-by-field
//! conversions in [`uh_agent::ai_convert`] — no `serde_json::Value` per token.
//! Shared by uh-cli (print/json modes) and uh-daemon (session workers).

use std::sync::Arc;

use uh_agent::stream::{LlmContext, ModelStream, StreamFn, StreamRequestOptions};
use uh_agent::types::{Model as AgentModel, ThinkingLevel};
use uh_types::ai::Model;

/// Thinking-level mapping across the two crates.
#[must_use]
pub fn map_thinking_level(level: uh_types::ai::ModelThinkingLevel) -> ThinkingLevel {
    match level {
        uh_types::ai::ModelThinkingLevel::Off => ThinkingLevel::Off,
        uh_types::ai::ModelThinkingLevel::Minimal => ThinkingLevel::Minimal,
        uh_types::ai::ModelThinkingLevel::Low => ThinkingLevel::Low,
        uh_types::ai::ModelThinkingLevel::Medium => ThinkingLevel::Medium,
        uh_types::ai::ModelThinkingLevel::High => ThinkingLevel::High,
        uh_types::ai::ModelThinkingLevel::Xhigh => ThinkingLevel::Xhigh,
        uh_types::ai::ModelThinkingLevel::Max => ThinkingLevel::Max,
    }
}

/// The inverse of [`map_thinking_level`]: the uh-types view of the agent
/// state's thinking level.
#[must_use]
pub fn model_thinking_level(level: ThinkingLevel) -> uh_types::ai::ModelThinkingLevel {
    match level {
        ThinkingLevel::Off => uh_types::ai::ModelThinkingLevel::Off,
        ThinkingLevel::Minimal => uh_types::ai::ModelThinkingLevel::Minimal,
        ThinkingLevel::Low => uh_types::ai::ModelThinkingLevel::Low,
        ThinkingLevel::Medium => uh_types::ai::ModelThinkingLevel::Medium,
        ThinkingLevel::High => uh_types::ai::ModelThinkingLevel::High,
        ThinkingLevel::Xhigh => uh_types::ai::ModelThinkingLevel::Xhigh,
        ThinkingLevel::Max => uh_types::ai::ModelThinkingLevel::Max,
    }
}

/// Adapt the loop-level payload hook to the uh-ai hook shape: the two
/// crates' `Model` values cross by the shared wire shape. A model that
/// fails the round-trip (a wire-shape mismatch bug) keeps the payload
/// unchanged — hooks are advisory and must never fail the request.
fn agent_payload_hook_to_ai(hook: uh_agent::stream::OnPayloadHook) -> uh_ai::types::OnPayloadHook {
    std::sync::Arc::new(move |payload: serde_json::Value, model: &Model| {
        let agent_model = uh_agent::types::Model::from(model.clone());
        hook(payload, &agent_model)
    })
}

/// Adapt the loop-level response hook to the uh-ai hook shape. The
/// `{status, headers}` response converts field-by-field; a model that
/// fails the round-trip drops the hook call (advisory, never fatal).
fn agent_response_hook_to_ai(
    hook: uh_agent::stream::OnResponseHook,
) -> uh_ai::types::OnResponseHook {
    std::sync::Arc::new(
        move |response: uh_ai::types::ProviderResponse, model: &Model| {
            let agent_response = uh_agent::stream::ProviderResponse {
                status: response.status,
                headers: response.headers,
            };
            let agent_model = uh_agent::types::Model::from(model.clone());
            hook(agent_response, &agent_model);
        },
    )
}

/// The switchable provider target a running engine reads per call: the
/// composition passes it in so a picker model switch swaps the live target
/// (TS `setModel`'s stream re-registration). Defined once here because both
/// the in-process print runtime and the ACP daemon hand each other values.
pub type ProviderTargetSlot = std::sync::Arc<std::sync::RwLock<Option<ProviderTarget>>>;

/// The mutable provider target a live session's stream reads per call:
/// daemon `set_model` swaps it without rebuilding the session, and the
/// provider-failover switch swaps it for the switched-to provider.
#[derive(Clone)]
pub struct ProviderTarget {
    pub api_key: Option<String>,
    pub model: Model,
    pub service_tier: Option<uh_types::ai::ServiceTier>,
    /// The provider-request headers the resolved auth composed (model,
    /// auth-storage, provider-config, and per-model headers): a live
    /// `set_model` carries them through to the stream the same way the
    /// build-time resolution does.
    pub headers: Option<std::collections::BTreeMap<String, String>>,
}

// Manual `Debug`: this is a credential carrier (api_key plus composed request
// headers), and every other one in the tree redacts. A `{:?}` of it must never
// be the reason a key lands in a log.
impl std::fmt::Debug for ProviderTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderTarget")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("model", &self.model)
            .field("service_tier", &self.service_tier)
            .field("headers", &self.headers.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

/// A real uh-ai provider stream adapter for the agent loop, reading its
/// target from a shared slot the host can swap live (`set_model`, provider
/// failover). The slot is `None` only before the host sets the build-time
/// target; the adapter never runs before that.
///
/// # Errors
///
/// Yields a typed stream error (never a panic) when the target slot was
/// never set before the first stream; a poisoned target lock is recovered
/// with `into_inner`, the pattern used across the session engine.
pub fn switchable_stream_fn(target: Arc<std::sync::RwLock<Option<ProviderTarget>>>) -> StreamFn {
    Arc::new(
        move |_requested: AgentModel, context: LlmContext, options: StreamRequestOptions| {
            let target = target
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move {
                let Some(ProviderTarget {
                    api_key,
                    model,
                    service_tier,
                    headers,
                }) = target
                else {
                    return Err(anyhow::anyhow!(
                        "provider target not set before the first stream"
                    ));
                };
                stream_once(&model, api_key, service_tier, headers, context, options)
            })
        },
    )
}

/// Stream one completion against `model` with `api_key` and the
/// auth-resolved request `headers`.
/// Stream one completion against `model` (the per-request tail the
/// switchable seams and the CLI's route-authoritative variant share).
/// `pub`: the CLI headless's route-authoritative stream reads the armed
/// image target ahead of the shared slot and streams with the same tail.
///
/// # Errors
///
/// Returns the provider stream's error when the request fails (the
/// per-attempt failures the retry driver classifies).
pub fn stream_once(
    model: &Model,
    api_key: Option<String>,
    service_tier: Option<uh_types::ai::ServiceTier>,
    headers: Option<std::collections::BTreeMap<String, String>>,
    context: LlmContext,
    options: StreamRequestOptions,
) -> anyhow::Result<Box<dyn ModelStream>> {
    // `convert_to_llm` already produced the wire messages: move them straight
    // through. The only remaining conversions are the tools, which the loop
    // still hands over in its own definition type.
    let tools: Vec<uh_types::ai::Tool> = context.tools.iter().map(Into::into).collect();
    let ai_context = uh_types::ai::Context {
        system_prompt: context.system_prompt,
        messages: context.messages,
        tools: Some(tools),
    };
    // The turn's abort signal reaches the transport (TS passes the run's
    // AbortController signal into the stream options, so the fetch itself
    // cancels): the in-flight request races this token, and the loop's
    // abort paths fire it through [`ModelStream::close`] (TS
    // `closeIterator`) or the stream's drop, long before the response
    // would settle on its own.
    let cancel = tokio_util::sync::CancellationToken::new();
    let stream_options = uh_ai::types::SimpleStreamOptions {
        base: uh_ai::types::StreamOptions {
            temperature: options.temperature,
            max_tokens: options.max_tokens,
            signal: Some(cancel.clone()),
            api_key,
            transport: None,
            service_tier,
            cache_retention: None,
            session_id: options.session_id.clone(),
            // The loop-level request hooks (TS `onPayload`/`onResponse`
            // riding `SimpleStreamOptions` into the provider client) cross
            // the crate boundary here: the payload hook may replace the
            // wire payload, the response hook observes the headers.
            on_payload: options.on_payload.map(agent_payload_hook_to_ai),
            on_response: options.on_response.map(agent_response_hook_to_ai),
            // StreamOptions carries a plain map; the target's ordered
            // (BTreeMap) resolution converts here.
            headers: headers.map(|headers| headers.into_iter().collect()),
            metadata: None,
            timeout_ms: None,
        },
        reasoning: Some(model_thinking_level(options.reasoning)),
    };
    let stream = uh_ai::stream_simple(model, &ai_context, Some(stream_options))
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    // Pull provider events lazily instead of pumping them through an unbounded
    // channel: the loop's `next_event` drives the provider stream, so a slow
    // consumer applies backpressure end-to-end and memory stays bounded by the
    // uh-ai stream's own queue capacity rather than growing with every event
    // the provider produces.
    Ok(Box::new(PumpedStream {
        stream: Some(stream),
        cancel,
    }))
}

/// A stream adapter pinned to one target: the headless runtimes (print and
/// json modes) resolve their model once, so the slot never changes.
#[must_use]
pub fn real_stream_fn(api_key: Option<String>, model: Model) -> StreamFn {
    switchable_stream_fn(Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
        api_key,
        model,
        service_tier: None,
        headers: None,
    }))))
}

/// Convert a loop message into its durable session form via typed wire
/// conversions. Custom app messages have no session counterpart (the old
/// round-trip dropped them too) and yield `None`.
#[must_use]
pub fn agent_message_to_session(
    message: &uh_agent::types::AgentMessage,
) -> Option<uh_types::session::AgentMessage> {
    use uh_agent::types::AgentMessage;
    match message {
        AgentMessage::Standard(inner) => {
            let ai: uh_types::ai::Message = match uh_types::ai::Message::try_from(inner) {
                Ok(ai) => ai,
                Err(error) => {
                    tracing::error!(error = %error, "agent-to-wire message conversion failed; dropping session row");
                    return None;
                }
            };
            Some(match ai {
                uh_types::ai::Message::User(message) => {
                    uh_types::session::AgentMessage::User(message)
                }
                uh_types::ai::Message::Assistant(message) => {
                    uh_types::session::AgentMessage::Assistant(message)
                }
                uh_types::ai::Message::ToolResult(message) => {
                    uh_types::session::AgentMessage::ToolResult(message)
                }
                // No session role models an un-modeled wire row: drop it with
                // a trace instead of inventing a role (same policy as the
                // failed-conversion arm above).
                uh_types::ai::Message::Raw(value) => {
                    tracing::warn!(value = %value, "un-modeled wire message has no session role; dropping row");
                    return None;
                }
            })
        }
        // Custom rows cross through the existing session-role gate (the
        // headless terminal result is a custom row).
        AgentMessage::Custom(custom) => {
            crate::session_engine::messages::custom_message_to_session(custom)
        }
    }
}

/// Convert one uh-ai stream event into the uh-agent loop's event enum with
/// typed field-by-field conversions. This is the per-token hot path: no
/// `serde_json::Value`, no `expect` on wire data, no panic on a shape the
/// agent types do not model.
#[must_use]
pub fn convert_stream_event(
    event: &uh_types::ai::AssistantMessageEvent,
) -> Option<uh_agent::stream::AssistantMessageEvent> {
    uh_agent::ai_convert::stream_event_from_ai_ref(event)
}

/// Owned form of [`convert_stream_event`] for the stream pump: the event
/// arrives by value from `next_event`, so its partial and delta fields move
/// straight into the loop types (no per-token copy).
#[must_use]
pub fn convert_stream_event_owned(
    event: uh_types::ai::AssistantMessageEvent,
) -> Option<uh_agent::stream::AssistantMessageEvent> {
    uh_agent::ai_convert::stream_event_from_ai(event)
}

/// A `ModelStream` whose lifetime keeps the uh-ai pump task alive and owns
/// the fetch's cancellation token (the transport half of the turn-abort:
/// the token cancels the in-flight request exactly where TS's fetch
/// `AbortSignal` fires).
struct PumpedStream {
    /// The provider stream, pulled on demand. `None` after [`ModelStream::result`]
    /// consumes it.
    stream: Option<uh_ai::AssistantMessageEventStream>,
    cancel: tokio_util::sync::CancellationToken,
}

impl Drop for PumpedStream {
    fn drop(&mut self) {
        // A dropped consumer stops reading events, so the in-flight fetch
        // behind the pump cancels instead of running to completion
        // detached (TS: the fetch dies with its iterator).
        self.cancel.cancel();
    }
}

impl ModelStream for PumpedStream {
    fn next_event(
        &mut self,
    ) -> uh_agent::BoxFut<'_, Option<uh_agent::stream::AssistantMessageEvent>> {
        Box::pin(async move {
            let stream = self.stream.as_mut()?;
            while let Some(event) = stream.next_event().await {
                // The provider produced `event` by value: move it into the loop
                // conversion so the accumulating partial is never cloned here.
                if let Some(converted) = convert_stream_event_owned(event) {
                    return Some(converted);
                }
            }
            None
        })
    }

    fn result(
        &mut self,
    ) -> uh_agent::BoxFut<'_, anyhow::Result<uh_agent::types::AssistantMessage>> {
        Box::pin(async move {
            let Some(mut stream) = self.stream.take() else {
                return Err(anyhow::anyhow!("stream result polled twice"));
            };
            // Drain events the consumer did not read so the terminal result
            // (and the request_end log) settles.
            while stream.next_event().await.is_some() {}
            Ok(uh_agent::types::AssistantMessage::from(
                stream.result().await,
            ))
        })
    }

    /// Close/cancel the underlying stream (TS `iterator.return()` passed as
    /// `closeIterator` to the abort race): the in-flight fetch cancels
    /// immediately. Idempotent — the token's cancelled state is sticky.
    fn close(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    //! Regression guard for the uh-agent -> uh-ai message boundary: the wire
    //! round-trip must keep user messages. `UserPart` must stay `type`-tagged
    //! like the TS wire format; an untagged variant serializes parts without
    //! `"type"`, the uh-ai shape rejects them, and `real_stream_fn` silently
    //! dropped every prompt admitted via `AgentPromptInput::Text` (content
    //! parts), leaving the provider with a system prompt only.

    use super::*;

    /// Generic wire-shape round-trip for the wire-shape regression tests: every
    /// production boundary uses the typed [`uh_agent::ai_convert`] conversions
    /// instead.
    fn json_round_trip<T, U>(value: &T) -> Option<U>
    where
        T: serde::Serialize,
        U: serde::de::DeserializeOwned,
    {
        serde_json::to_value(value)
            .ok()
            .and_then(|value| serde_json::from_value(value).ok())
    }

    #[tokio::test]
    async fn live_target_service_tier_reaches_provider_and_reset() {
        let registration =
            uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
                api: Some("restored-service-tier-test".to_owned()),
                ..Default::default()
            });
        let received = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = received.clone();
        let factory =
            uh_ai::faux::FauxResponseStep::Factory(Arc::new(move |_, options, _, model| {
                captured.lock().unwrap().push((
                    model.id.clone(),
                    options.and_then(|options| options.service_tier),
                ));
                Ok(uh_ai::faux::faux_assistant_text_message(
                    "ok",
                    uh_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            }));
        registration.set_responses(vec![factory.clone(), factory]);
        let model = registration.get_model();
        let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
            api_key: None,
            model: model.clone(),
            service_tier: Some(uh_types::ai::ServiceTier::Priority),
            headers: None,
        })));
        let stream_fn = switchable_stream_fn(target.clone());
        for tier in [Some(uh_types::ai::ServiceTier::Priority), None] {
            target.write().unwrap().as_mut().unwrap().service_tier = tier;
            let mut stream = stream_fn(
                AgentModel::unknown(),
                LlmContext::default(),
                StreamRequestOptions::default(),
            )
            .await
            .unwrap();
            stream.result().await.unwrap();
        }
        assert_eq!(
            *received.lock().unwrap(),
            vec![
                (model.id.clone(), Some(uh_types::ai::ServiceTier::Priority)),
                (model.id, None),
            ]
        );
        registration.unregister();
    }

    #[test]
    fn prompt_text_message_round_trips() {
        let message = uh_agent::types::AgentMessage::Standard(uh_agent::types::Message::User(
            uh_agent::types::UserMessage {
                content: uh_agent::types::UserContent::Parts(vec![
                    uh_agent::types::UserPart::Text(uh_agent::types::TextContent {
                        text: "reply with ok".into(),
                        text_signature: None,
                        rest: uh_types::JsonMap::new(),
                    }),
                ]),
                timestamp: 1,
                rest: uh_types::JsonMap::new(),
            },
        ));
        let converted: Option<uh_types::ai::Message> = json_round_trip(&message);
        assert_eq!(
            converted,
            Some(uh_types::ai::Message::User(uh_types::ai::UserMessage {
                content: uh_types::ai::UserContent::Blocks(vec![
                    uh_types::ai::UserContentBlock::Text(uh_types::ai::TextContent {
                        text: "reply with ok".into(),
                        text_signature: None,
                        rest: serde_json::Map::default(),
                    }),
                ]),
                timestamp: 1,
                rest: serde_json::Map::default(),
            }))
        );
    }

    /// Regression guard for the uh-ai -> uh-agent boundary: provider
    /// signatures (`thinkingSignature`, `thoughtSignature`, `textSignature`)
    /// must survive the wire-shape round-trip. uh-agent has no catch-all
    /// field, so a key-casing mismatch silently dropped them — an
    /// unsigned thinking block degraded to plain text in the next
    /// provider request (see the anthropic convert), and a Rust-written
    /// session lost the signature TS-written ones carry.
    #[test]
    fn provider_signatures_round_trip_both_directions() {
        let thinking = uh_types::ai::ThinkingContent {
            thinking: "trace".into(),
            thinking_signature: Some("sig-1".into()),
            redacted: None,
            rest: serde_json::Map::default(),
        };
        let wire = serde_json::to_value(&thinking).unwrap();
        assert_eq!(
            wire.get("thinkingSignature").and_then(|v| v.as_str()),
            Some("sig-1"),
            "the TS wire key is camelCase: {wire}"
        );
        // uh-ai stream output -> the uh-agent loop's message form.
        let agent_thinking: uh_agent::types::ThinkingContent =
            serde_json::from_value(wire).unwrap();
        assert_eq!(agent_thinking.thinking_signature.as_deref(), Some("sig-1"));
        // The loop's message -> the provider-facing uh-ai form again.
        let back: uh_types::ai::ThinkingContent =
            serde_json::from_value(serde_json::to_value(&agent_thinking).unwrap()).unwrap();
        assert_eq!(back.thinking_signature.as_deref(), Some("sig-1"));
        // The tool-call thought signature (Google) rides the same boundary.
        let tool_call = uh_types::ai::ToolCall {
            id: "toolu_1".into(),
            name: "bash".into(),
            arguments: serde_json::Map::new(),
            thought_signature: Some("sig-2".into()),
            rest: serde_json::Map::default(),
        };
        let wire = serde_json::to_value(&tool_call).unwrap();
        assert_eq!(
            wire.get("thoughtSignature").and_then(|v| v.as_str()),
            Some("sig-2"),
            "the TS wire key is camelCase: {wire}"
        );
        let agent_tool_call: uh_agent::types::ToolCall = serde_json::from_value(wire).unwrap();
        assert_eq!(agent_tool_call.thought_signature.as_deref(), Some("sig-2"));
    }

    /// The turn-abort cancels the in-flight fetch at the seam: a delayed
    /// faux response holds the request mid-wait; `ModelStream::close`
    /// (the loop's `closeIterator` abort callback, fired the moment the
    /// run's signal aborts) cancels the fetch NOW, so the stream settles
    /// on the aborted message instead of waiting out the provider hold.
    #[tokio::test]
    async fn closing_the_stream_cancels_a_held_fetch_immediately() {
        let registration =
            uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
                api: Some("held-fetch-close-test".to_string()),
                ..Default::default()
            });
        let model = registration.get_model();
        registration.set_responses(vec![uh_ai::faux::FauxResponseStep::Delayed {
            message: uh_ai::faux::faux_assistant_text_message(
                "held reply",
                uh_ai::faux::FauxAssistantMessageOptions::default(),
            ),
            delay_ms: 60_000,
        }]);
        let target = Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
            api_key: None,
            model: model.clone(),
            service_tier: None,
            headers: None,
        })));
        let stream_fn = switchable_stream_fn(target);
        let mut stream = stream_fn(
            uh_agent::types::Model::unknown(),
            LlmContext::default(),
            StreamRequestOptions::default(),
        )
        .await
        .expect("stream start");
        // The hold keeps the response pending; abort the turn (the agent
        // loop's close-on-abort path) mid-wait.
        stream.close();
        let settled = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("the closed stream settles immediately, not after the 60s hold")
            .expect("stream result");
        assert_eq!(settled.stop_reason, uh_agent::types::StopReason::Aborted);
        assert_eq!(
            settled.error_message.as_deref(),
            Some("Request was aborted")
        );
        // The aborted turn records no usage (TS EMPTY_USAGE on a mid-wait
        // abort: no partial message ever streamed).
        let usage = settled.usage;
        assert_eq!(usage.total_tokens, 0);
        assert_eq!(usage.input, 0);
        assert_eq!(usage.output, 0);
        assert_eq!(usage.cost.total, 0.0);
        registration.unregister();
    }

    #[test]
    fn the_provider_targets_debug_hides_its_credentials() {
        let target = super::ProviderTarget {
            api_key: Some("sk-LIVE-SECRET".to_string()),
            model: uh_types::ai::Model {
                id: "m".to_string(),
                name: "m".to_string(),
                api: "openai-completions".to_string(),
                provider: "p".to_string(),
                base_url: "https://x/v1".to_string(),
                reasoning: false,
                thinking_level_map: None,
                input: vec![uh_types::ai::ModelInput::Text],
                cost: uh_types::ai::ModelCost {
                    input: 0.0.into(),
                    output: 0.0.into(),
                    cache_read: 0.0.into(),
                    cache_write: 0.0.into(),
                },
                featured: None,
                context_window: 1,
                max_tokens: 1,
                headers: None,
                compat: None,
            },
            service_tier: None,
            headers: Some(
                [("Authorization".to_string(), "Bearer sk-SECRET2".to_string())]
                    .into_iter()
                    .collect(),
            ),
        };
        let printed = format!("{target:?}");
        assert!(!printed.contains("sk-LIVE-SECRET"), "api_key: {printed}");
        assert!(!printed.contains("sk-SECRET2"), "headers: {printed}");
        assert!(
            printed.contains("\"m\""),
            "the model still identifies the target"
        );
    }
}
