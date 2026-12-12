//! Streaming one assistant response (TS `streamAssistantResponse`): context
//! transform, LLM-bound message conversion, the model stream event loop, and
//! the aborted-message finalize path. Section of the port of
//! `packages/agent/src/agent-loop.ts`.

use std::sync::Arc;

use crate::abort::{is_abort_error, AbortSignal};
use crate::stream::{
    AssistantMessageEvent, LlmContext, StreamFn, StreamRequestOptions, ToolDefinition,
};
use crate::types::{AgentContext, AgentEvent, AgentMessage, AssistantMessage};

use super::abort::{create_aborted_assistant_message, race_with_abort};
use super::{AgentEventSink, AgentLoopConfig};

// ---------------------------------------------------------------------------
// Streaming one assistant response
// ---------------------------------------------------------------------------

/// Port of `streamAssistantResponse`.
pub(crate) async fn stream_assistant_response(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
    stream_fn: Option<&StreamFn>,
) -> anyhow::Result<AssistantMessage> {
    let mut added_partial = false;
    let mut partial_snapshot: Option<Arc<AgentMessage>> = None;

    // The TS closure captures `partialMessage`/`addedPartial` by reference;
    // here the finish helper runs inline in the abort path below.
    macro_rules! finish_aborted_message {
        () => {{
            // Re-source the partial from the message snapshot the
            // `MessageStart`/`MessageUpdate` events published, rather than
            // duplicating it into the last delta event.
            let partial = partial_snapshot.as_deref().and_then(|m| match m {
                AgentMessage::Standard(crate::types::Message::Assistant(assistant)) => {
                    Some(assistant)
                }
                _ => None,
            });
            let final_message = create_aborted_assistant_message(config, partial);
            if added_partial {
                *Arc::make_mut(&mut context.messages).last_mut().unwrap() =
                    AgentMessage::from(final_message.clone());
            } else {
                Arc::make_mut(&mut context.messages)
                    .push(AgentMessage::from(final_message.clone()));
                emit(AgentEvent::MessageStart {
                    message: AgentMessage::from(final_message.clone()),
                })
                .await?;
            }
            emit(AgentEvent::MessageEnd {
                message: AgentMessage::from(final_message.clone()),
            })
            .await?;
            final_message
        }};
    }

    let result = stream_assistant_response_inner(
        context,
        config,
        signal,
        emit,
        stream_fn,
        &mut added_partial,
        &mut partial_snapshot,
    )
    .await;

    match result {
        Ok(message) => Ok(message),
        Err(error) => {
            if signal.is_some_and(AbortSignal::is_aborted) && is_abort_error(&error) {
                return Ok(finish_aborted_message!());
            }
            Err(error)
        }
    }
}

/// Inner body of `streamAssistantResponse` (the TS `try` block).
// Direct port of the TS `try` block; refactoring is out of scope for this
// zero-behavior-change sweep.
#[allow(clippy::too_many_lines)]
async fn stream_assistant_response_inner(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    signal: Option<&AbortSignal>,
    emit: &AgentEventSink,
    stream_fn: Option<&StreamFn>,
    added_partial: &mut bool,
    partial_snapshot: &mut Option<Arc<AgentMessage>>,
) -> anyhow::Result<AssistantMessage> {
    crate::abort::throw_if_aborted_signal(signal)?;

    // Borrow the shared history as-is when no transform is installed: the
    // common path bumps one refcount instead of deep-cloning every message
    // on every response. A transform takes an owned `Vec` (see
    // `TransformContextFn`), so installing one costs a deep clone per
    // response; the converted vec is wrapped back into an `Arc` for the
    // `convert_to_llm` stage below.
    let messages: Arc<Vec<AgentMessage>> = match config.transform_context.as_ref() {
        Some(transform) => {
            race_with_abort(
                transform(
                    context.messages.as_ref().clone(),
                    signal.cloned().unwrap_or_default(),
                ),
                signal,
            )
            .await?
            .into()
        }
        None => Arc::clone(&context.messages),
    };

    // `ConvertToLlmFn` takes an owned `Vec`; the shared history must not be
    // consumed, so the hand-off clones. (The Arc-sharing optimization this
    // replaces was half-landed in 240ae2d49 and is reverted for now; redo it
    // as a single dedicated change covering both hook types at once.)
    let llm_messages = race_with_abort((config.convert_to_llm)(messages.to_vec()), signal).await?;

    let stream_fn = stream_fn.ok_or_else(|| {
        anyhow::anyhow!(
            "No stream function provided; the agent loop requires a model stream function (uh-ai integration supplies the default)"
        )
    })?;

    let resolved_api_key = match config.get_api_key.as_ref() {
        Some(get_api_key) => {
            match race_with_abort(get_api_key(config.model.provider.clone()), signal).await? {
                Some(key) => Some(key),
                None => config.api_key.clone(),
            }
        }
        None => config.api_key.clone(),
    };

    let llm_context = LlmContext {
        system_prompt: Some(context.system_prompt.clone()),
        messages: llm_messages,
        tools: context
            .tools
            .iter()
            .map(|tool| ToolDefinition {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters().clone(),
            })
            .collect(),
    };

    let options = StreamRequestOptions {
        temperature: config.temperature,
        max_tokens: config.max_tokens,
        reasoning: config.reasoning,
        session_id: config.session_id.clone(),
        service_tier: config.service_tier,
        api_key: resolved_api_key,
        signal: signal.cloned().unwrap_or_default(),
        // The TS loop config extends `SimpleStreamOptions`, so its own
        // `onPayload`/`onResponse` ride every stream call; the Rust loop
        // config carries no hooks yet, and the request-timing seam wrapper
        // composes them per request at the `StreamFn` boundary instead.
        on_payload: None,
        on_response: None,
    };

    let mut response = race_with_abort(
        stream_fn(config.model.clone(), llm_context, options),
        signal,
    )
    .await?;

    loop {
        let next = match signal {
            Some(signal) => {
                // TS races the iterator with `closeIterator` as the abort
                // callback: cancel the stream when the user aborts mid-read.
                let result = crate::abort::race_with_abort(response.next_event(), signal).await;
                if result.is_err() {
                    response.close();
                }
                result?
            }
            None => response.next_event().await,
        };
        let Some(event) = next else {
            break;
        };

        match event {
            crate::stream::AssistantMessageEvent::Start { partial } => {
                let message = AgentMessage::from(partial);
                *added_partial = true;
                Arc::make_mut(&mut context.messages).push(message.clone());
                emit(AgentEvent::MessageStart { message }).await?;
            }
            mut event if event.is_delta() => {
                // The stream hands us the event by value with the accumulated
                // partial inside. Move that partial into the snapshot the
                // listeners share instead of cloning it per delta; every other
                // delta keeps only the slim delta. The one exception is
                // `thinking_end`: its wire shape
                // (`session_events.rs::thinking_block_text`) reads the thinking
                // text out of the event's own `partial`, so that event keeps
                // the partial it arrived with -- emptying it there emits empty
                // thinking content on the JSON wire.
                let thinking_end = matches!(event, AssistantMessageEvent::ThinkingEnd { .. });
                let partial = event_partial_mut(&mut event).map(|partial| {
                    if thinking_end {
                        // One clone on the single thinking-end event per block;
                        // every other delta still moves its partial out.
                        partial.clone()
                    } else {
                        std::mem::replace(partial, empty_partial())
                    }
                });
                let message = Arc::new(AgentMessage::from(
                    partial.expect("a delta event carries a partial"),
                ));
                *partial_snapshot = Some(Arc::clone(&message));
                let event = Arc::new(event);
                emit(AgentEvent::MessageUpdate {
                    message,
                    assistant_message_event: event,
                })
                .await?;
            }
            ref event if event.terminal_message().is_some() => {
                let mut final_message = event.terminal_message().unwrap().clone();
                match race_with_abort(response.result(), signal).await {
                    Ok(result_message) => final_message = result_message,
                    Err(error) => {
                        let aborted = signal.is_some_and(AbortSignal::is_aborted);
                        if !(aborted && is_abort_error(&error)) {
                            return Err(error);
                        }
                    }
                }
                if *added_partial {
                    *Arc::make_mut(&mut context.messages).last_mut().unwrap() =
                        AgentMessage::from(final_message.clone());
                } else {
                    Arc::make_mut(&mut context.messages)
                        .push(AgentMessage::from(final_message.clone()));
                }
                if !*added_partial {
                    emit(AgentEvent::MessageStart {
                        message: AgentMessage::from(final_message.clone()),
                    })
                    .await?;
                }
                emit(AgentEvent::MessageEnd {
                    message: AgentMessage::from(final_message.clone()),
                })
                .await?;
                return Ok(final_message);
            }
            _ => {}
        }
    }

    // Stream ended without a terminal event: resolve the final message (TS
    // awaits `response.result()` here too; a stream that ends cleanly always
    // pushed done/error first).
    let final_message = race_with_abort(response.result(), signal).await?;
    if *added_partial {
        *Arc::make_mut(&mut context.messages).last_mut().unwrap() =
            AgentMessage::from(final_message.clone());
    } else {
        Arc::make_mut(&mut context.messages).push(AgentMessage::from(final_message.clone()));
        emit(AgentEvent::MessageStart {
            message: AgentMessage::from(final_message.clone()),
        })
        .await?;
    }
    emit(AgentEvent::MessageEnd {
        message: AgentMessage::from(final_message.clone()),
    })
    .await?;
    Ok(final_message)
}

/// The empty partial a moved-out delta leaves behind: the loop reads the
/// accumulated message from the event only to move it into the snapshot, so
/// the field's value after the move is never observed.
fn empty_partial() -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: String::new(),
        provider: String::new(),
        model: String::new(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: crate::types::Usage::zero(),
        stop_reason: crate::types::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: uh_types::JsonMap::new(),
    }
}

/// Mutable accessor to a delta's partial, used to move an owned delta's
/// accumulated partial into the shared `AgentMessage` snapshot instead of
/// cloning it per delta.
fn event_partial_mut(
    event: &mut crate::stream::AssistantMessageEvent,
) -> Option<&mut AssistantMessage> {
    match event {
        crate::stream::AssistantMessageEvent::Start { partial }
        | crate::stream::AssistantMessageEvent::TextStart { partial, .. }
        | crate::stream::AssistantMessageEvent::TextDelta { partial, .. }
        | crate::stream::AssistantMessageEvent::TextEnd { partial, .. }
        | crate::stream::AssistantMessageEvent::ThinkingStart { partial, .. }
        | crate::stream::AssistantMessageEvent::ThinkingDelta { partial, .. }
        | crate::stream::AssistantMessageEvent::ThinkingEnd { partial, .. }
        | crate::stream::AssistantMessageEvent::ToolCallStart { partial, .. }
        | crate::stream::AssistantMessageEvent::ToolCallDelta { partial, .. }
        | crate::stream::AssistantMessageEvent::ToolCallEnd { partial, .. } => Some(partial),
        _ => None,
    }
}
