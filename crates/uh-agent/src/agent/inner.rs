//! The shared agent internals: the event-listener type, the [`Subscription`]
//! handle, the mutable state, the active-run bookkeeping, and [`AgentInner`]
//! with the loop-driving methods.

use std::any::Any;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::sync::watch;

use crate::abort::{AbortController, AbortSignal};
use crate::agent_loop::{
    AgentEventSink, AgentLoopConfig, BeforeToolCallFn, ConvertToLlmFn, GetContinuationMessagesFn,
    OutputLimitMessageFn, PollMessagesFn, RefreshContextFn, ShouldStopAfterTurnFn,
    ShouldStopBeforeTurnFn, TransformContextFn,
};
use crate::stream::StreamFn;
use crate::types::{AgentEvent, AgentMessage, Model, ToolExecutionMode, Usage};

use super::types::{AgentModelOverride, AgentPromptInput, MutableAgentState, PendingMessageQueue};

type AgentEventListener = Arc<
    dyn Fn(AgentEvent, AbortSignal) -> crate::BoxFut<'static, anyhow::Result<()>> + Send + Sync,
>;

/// Unsubscribe handle mirroring the TS `unsubscribe` function returned by
/// `agent.subscribe`. Dropping the handle does NOT unsubscribe (TS semantics);
/// call [`Subscription::unsubscribe`] explicitly to remove the listener.
pub struct Subscription {
    pub(crate) agent: Option<Arc<AgentInner>>,
    pub(crate) id: u64,
}

impl Subscription {
    /// Remove the listener this handle owns (the TS `unsubscribe()` call).
    pub async fn unsubscribe(mut self) {
        if let Some(agent) = self.agent.take() {
            agent.remove_listener(self.id).await;
        }
    }
}

pub(crate) struct Shared {
    pub(crate) state: MutableAgentState,
    pub(crate) listeners: Vec<(u64, AgentEventListener)>,
    pub(crate) next_listener_id: u64,
}

pub(crate) struct ActiveRun {
    pub(crate) controller: AbortController,
    pub(crate) idle_tx: watch::Sender<bool>,
    /// Set true the moment the run registers (`is_streaming` flips true).
    /// The ACP cancel guard parks on this instead of polling `is_streaming`
    /// every millisecond while it waits for the run to appear.
    pub(crate) started_tx: watch::Sender<bool>,
    /// Model serving the run when it started; failures stay attributed to
    /// it (TS `ActiveRun.model`).
    pub(crate) model: Model,
}

/// RAII backstop for an active run: armed when the run registers and
/// disarmed by the `finishRun` cleanup in `run_with_lifecycle` on every
/// non-unwinding exit. If unwinding escapes `run_with_lifecycle` while
/// armed — a panic the executor catch there cannot reach (e.g. inside the
/// failure handling itself) — Drop performs the same `finishRun` clearing
/// synchronously, so the run slot is freed and idle waiters wake instead of
/// the agent staying "already processing" forever. The `shared` lock is
/// async, so Drop can only `try_lock` it: the executor-panic path runs the
/// awaited cleanup first and disarms this guard, so the `try_lock` is only
/// the backstop for secondary panics, when the lock is normally free (the
/// panicking frame drops its guards before this one).
struct RunSlotGuard {
    inner: Arc<AgentInner>,
    armed: bool,
}

impl RunSlotGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RunSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut shared) = self.inner.shared.try_lock() {
            shared.state.is_streaming = false;
            shared.state.streaming_message = None;
            shared.state.pending_tool_calls.clear();
        }
        let mut run = self
            .inner
            .run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = run.take() {
            let _ = active.idle_tx.send(true);
        }
    }
}

/// The `&str`/`String` payload most panics carry (`panic!("...")`), or a
/// generic stand-in for non-string payloads.
fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_string())
}

pub(crate) struct AgentInner {
    /// Serializes whole `process_events` calls (state reduction AND listener
    /// awaits) in emission order, mirroring the single-threaded TS event loop.
    /// Kept separate from `shared` so a listener can re-enter async agent
    /// methods that take `shared` (`state`, `set_model`, `subscribe`, ...) while
    /// it is awaited: holding `shared` here would deadlock that callback.
    pub(crate) event_lock: tokio::sync::Mutex<()>,
    /// Guards only the state snapshot/reduction, never held across a listener
    /// await (see [`AgentInner::process_events`]).
    pub(crate) shared: tokio::sync::Mutex<Shared>,
    pub(crate) steering_queue: Mutex<PendingMessageQueue>,
    pub(crate) follow_up_queue: Mutex<PendingMessageQueue>,
    /// Active-run bookkeeping. A plain mutex: never held across awaits.
    pub(crate) run: Mutex<Option<ActiveRun>>,
    pub(crate) convert_to_llm: ConvertToLlmFn,
    pub(crate) transform_context: Option<TransformContextFn>,
    pub(crate) stream_fn: Option<StreamFn>,
    pub(crate) get_api_key: Option<crate::agent_loop::GetApiKeyFn>,
    pub(crate) before_tool_call: Option<BeforeToolCallFn>,
    /// Settable after construction like the continuation hook below (the
    /// session installs its threshold stop once it exists).
    pub(crate) should_stop_after_turn: Mutex<Option<ShouldStopAfterTurnFn>>,
    pub(crate) should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    /// The natural-turn-end continuation hook (TS `agent.getContinuationMessages`):
    /// settable after construction so an embedding that assembles the
    /// session engine first can install it once its own state exists. A plain mutex: cloned at run-config build, never
    /// held across an await.
    pub(crate) get_continuation_messages: Mutex<Option<GetContinuationMessagesFn>>,
    pub(crate) output_limit_message: Option<OutputLimitMessageFn>,
    /// Per-run model override (TS `Agent.modelOverride`): when set, the
    /// loop config serves every LLM request of the run on this model with
    /// its own thinking level, while the agent state keeps identifying the
    /// session model. A plain mutex: read at run-config build, never held
    /// across an await. The owner sets it right before starting a routed
    /// run and clears it before the next dispatch, so retries and
    /// post-compaction continuations of a routed turn keep serving it.
    pub(crate) model_override: Mutex<Option<AgentModelOverride>>,
    pub(crate) session_id: Option<String>,
    pub(crate) tool_execution: ToolExecutionMode,
}

impl AgentInner {
    /// Remove a listener by id ([`Subscription::unsubscribe`]).
    pub(crate) async fn remove_listener(self: &Arc<Self>, id: u64) {
        let mut shared = self.shared.lock().await;
        shared
            .listeners
            .retain(|(listener_id, _)| *listener_id != id);
    }
}

impl AgentInner {
    pub(crate) fn current_signal(&self) -> Option<AbortSignal> {
        let run = self.run.lock().unwrap();
        run.as_ref().map(|run| run.controller.signal())
    }

    /// Port of `processEvents`: reduce the event into state, then await
    /// listeners in subscription order.
    ///
    /// The state lock is released before the listener awaits. Only the
    /// dedicated `event_lock` spans them, preserving emission order without
    /// deadlocking a listener that re-enters an async agent method.
    pub(crate) async fn process_events(self: &Arc<Self>, event: AgentEvent) -> anyhow::Result<()> {
        let _event_guard = self.event_lock.lock().await;

        let (signal, listeners) = {
            let mut shared = self.shared.lock().await;

            match &event {
                AgentEvent::MessageStart { message } => {
                    shared.state.streaming_message = Some(Arc::new(message.clone()));
                }
                AgentEvent::MessageUpdate { message, .. } => {
                    shared.state.streaming_message = Some(Arc::clone(message));
                }
                AgentEvent::MessageEnd { message } => {
                    shared.state.streaming_message = None;
                    Arc::make_mut(&mut shared.state.messages).push(message.clone());
                }
                AgentEvent::ToolExecutionStart { tool_call_id, .. } => {
                    shared.state.pending_tool_calls.insert(tool_call_id.clone());
                }
                AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                    shared.state.pending_tool_calls.remove(tool_call_id);
                }
                AgentEvent::TurnEnd { message, .. } => {
                    if let AgentMessage::Standard(crate::types::Message::Assistant(assistant)) =
                        message
                    {
                        if let Some(error_message) = &assistant.error_message {
                            shared.state.error_message = Some(error_message.clone());
                        }
                    }
                }
                AgentEvent::AgentEnd { .. } => {
                    shared.state.streaming_message = None;
                }
                AgentEvent::AgentStart
                | AgentEvent::TurnStart
                | AgentEvent::ToolExecutionUpdate { .. } => {}
            }

            let signal = self
                .current_signal()
                .ok_or_else(|| anyhow::anyhow!("Agent listener invoked outside active run"))?;

            let listeners: Vec<AgentEventListener> = shared
                .listeners
                .iter()
                .map(|(_, listener)| Arc::clone(listener))
                .collect();
            (signal, listeners)
        };

        for listener in listeners {
            listener(event.clone(), signal.clone()).await?;
        }
        Ok(())
    }

    /// Port of `handleRunFailure`.
    pub(crate) async fn handle_run_failure(self: &Arc<Self>, error: &anyhow::Error, aborted: bool) {
        // Read the std-guarded slots before taking the async `shared` lock: a
        // std guard must never ride it (see `run_with_lifecycle`).
        let (run_model, override_model) = {
            let run = self.run.lock().unwrap();
            let model_override = self.model_override.lock().unwrap();
            (
                run.as_ref().map(|run| run.model.clone()),
                model_override.as_ref().map(|routed| routed.model.clone()),
            )
        };
        let failure_message = {
            let shared = self.shared.lock().await;
            // The model that served the run when it started tags its
            // failures: a routed run keeps the override, and even a
            // mid-run override change cannot re-attribute an in-flight
            // request to a model that never saw it (TS `handleRunFailure`).
            let model = run_model
                .or(override_model)
                .unwrap_or_else(|| shared.state.model.clone());
            crate::types::AssistantMessage {
                content: vec![crate::types::AssistantContent::Text(
                    crate::types::TextContent {
                        text: String::new(),
                        text_signature: None,
                        rest: uh_types::JsonMap::new(),
                    },
                )],
                api: model.api.clone(),
                provider: model.provider.clone(),
                model: model.id,
                response_model: None,
                response_id: None,
                diagnostics: if aborted {
                    None
                } else {
                    Some(vec![crate::types::assistant_message_diagnostic(
                        "agent_lifecycle_failure",
                        error,
                        Some(serde_json::json!({ "source": "run_with_lifecycle" })),
                    )])
                },
                usage: Usage::zero(),
                stop_reason: if aborted {
                    crate::types::StopReason::Aborted
                } else {
                    crate::types::StopReason::Error
                },
                error_message: Some(format!("{error:#}")),
                stop_reason_raw: None,
                timestamp: crate::now_ms(),
                rest: uh_types::JsonMap::new(),
            }
        };
        {
            let mut shared = self.shared.lock().await;
            shared
                .state
                .error_message
                .clone_from(&failure_message.error_message);
        }
        // TS swallows listener errors on the failure path (`.catch(() => undefined)`).
        let _ = self
            .process_events(AgentEvent::MessageStart {
                message: AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                )),
            })
            .await;
        let _ = self
            .process_events(AgentEvent::MessageEnd {
                message: AgentMessage::Standard(crate::types::Message::Assistant(
                    failure_message.clone(),
                )),
            })
            .await;
        let _ = self
            .process_events(AgentEvent::AgentEnd {
                messages: Arc::new(vec![AgentMessage::Standard(
                    crate::types::Message::Assistant(failure_message.clone()),
                )]),
            })
            .await;
    }

    fn snapshot_locked(shared: &Shared) -> crate::types::AgentContext {
        crate::types::AgentContext {
            system_prompt: shared.state.system_prompt.clone(),
            messages: shared.state.messages.clone(),
            tools: shared.state.tools.clone(),
        }
    }

    pub(crate) fn loop_config(
        self: &Arc<Self>,
        shared: &Shared,
        skip_initial_steering_poll: bool,
        model_override: Option<&AgentModelOverride>,
    ) -> AgentLoopConfig {
        let skip_poll = Arc::new(std::sync::Mutex::new(skip_initial_steering_poll));
        let steering_inner = Arc::clone(self);
        let steering = {
            Arc::new(move || {
                let skip_poll = Arc::clone(&skip_poll);
                let inner = Arc::clone(&steering_inner);
                Box::pin(async move {
                    if *skip_poll.lock().unwrap() {
                        *skip_poll.lock().unwrap() = false;
                        return Ok(Vec::new());
                    }
                    Ok(inner.steering_queue.lock().unwrap().drain())
                }) as crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
            }) as PollMessagesFn
        };
        let follow_up_inner = Arc::clone(self);
        let follow_up = {
            Arc::new(move || {
                let inner = Arc::clone(&follow_up_inner);
                Box::pin(async move { Ok(inner.follow_up_queue.lock().unwrap().drain()) })
                    as crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
            }) as PollMessagesFn
        };
        let continuation = self.get_continuation_messages.lock().unwrap().clone();
        let should_stop_after_turn = self.should_stop_after_turn.lock().unwrap().clone();
        // The transcript snapshot the run serves at each turn boundary: a
        // rebuild installed mid-run (ACP fold/expansion, base compaction)
        // replaces the agent state, and the loop must re-read it or keep
        // serving the rows the session already masked.
        let refresh_inner = Arc::clone(self);
        let refresh = {
            Arc::new(move || {
                let inner = Arc::clone(&refresh_inner);
                Box::pin(async move { Some(inner.shared.lock().await.state.messages.clone()) })
                    as crate::BoxFut<'static, Option<Arc<Vec<AgentMessage>>>>
            }) as RefreshContextFn
        };

        // A routed run serves every LLM request on the override model with
        // its own thinking level (TS `createLoopConfig`'s `modelOverride`
        // reads); the agent state keeps identifying the session model. The
        // override is the run's own snapshot (read once per run, so a
        // concurrent `set_model_override` cannot split the run's model from
        // its request fields).
        let (model, reasoning) = match model_override {
            Some(routed) => (routed.model.clone(), routed.thinking_level),
            None => (shared.state.model.clone(), shared.state.thinking_level),
        };
        let mut config = AgentLoopConfig::new(model, Arc::clone(&self.convert_to_llm));
        config.reasoning = reasoning;
        config.session_id.clone_from(&self.session_id);
        config.transform_context.clone_from(&self.transform_context);
        config.get_api_key.clone_from(&self.get_api_key);
        config.should_stop_after_turn = should_stop_after_turn;
        config
            .should_stop_before_turn
            .clone_from(&self.should_stop_before_turn);
        config.get_steering_messages = Some(steering);
        config.get_follow_up_messages = Some(follow_up);
        config.get_continuation_messages = continuation;
        config
            .output_limit_message
            .clone_from(&self.output_limit_message);
        config.refresh_context = Some(refresh);
        config.tool_execution = self.tool_execution;
        config.before_tool_call.clone_from(&self.before_tool_call);
        config
    }

    /// Port of `runWithLifecycle`.
    pub(crate) async fn run_with_lifecycle<F, Fut>(
        self: &Arc<Self>,
        executor: F,
    ) -> anyhow::Result<()>
    where
        F: FnOnce(AbortSignal, Option<AgentModelOverride>) -> Fut,
        Fut: std::future::Future<Output = anyhow::Result<()>>,
    {
        let controller = AbortController::new();
        let (idle_tx, _idle_rx) = watch::channel(false);
        let (started_tx, _started_rx) = watch::channel(false);
        // The run's model-override snapshot, read ONCE (TS `ActiveRun.model`
        // + `createLoopConfig`'s `modelOverride` read the same value in the
        // same synchronous block): every LLM request of the run, and its
        // failure attribution, follow this one snapshot, so a concurrent
        // `set_model_override` cannot split the run's model from its
        // request fields or re-attribute an in-flight request to a model
        // that never saw it. Read before taking the run lock: the shared
        // lock awaits, and a std guard must never ride it.
        let run_override: Option<AgentModelOverride> = self.model_override.lock().unwrap().clone();
        let run_model = {
            let shared = self.shared.lock().await;
            run_override
                .as_ref()
                .map_or_else(|| shared.state.model.clone(), |routed| routed.model.clone())
        };
        {
            let mut run = self.run.lock().unwrap();
            if run.is_some() {
                anyhow::bail!("Agent is already processing.");
            }
            *run = Some(ActiveRun {
                controller: controller.clone(),
                idle_tx,
                started_tx: started_tx.clone(),
                model: run_model,
            });
        }
        // Armed from registration until `finishRun` below; see
        // `RunSlotGuard`.
        let mut run_guard = RunSlotGuard {
            inner: Arc::clone(self),
            armed: true,
        };
        let run_signal = controller.signal();

        {
            let mut shared = self.shared.lock().await;
            shared.state.is_streaming = true;
            shared.state.streaming_message = None;
            shared.state.error_message = None;
        }
        // The run is now streaming: wake any waiter parked on the start.
        let _ = started_tx.send(true);

        // A panic in the executor must not unwind past this function with
        // the run slot still taken: catch it at the poll boundary (the
        // future is not polled again after a panic), route it through the
        // same failure handling as an `Err`, run `finishRun`, and only then
        // resume the unwind with the original payload.
        let mut executor_fut = Box::pin(executor(run_signal, run_override));
        let executor_outcome: Result<anyhow::Result<()>, Box<dyn Any + Send + 'static>> =
            std::future::poll_fn(|cx: &mut Context<'_>| {
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    executor_fut.as_mut().poll(cx)
                })) {
                    Ok(poll) => poll.map(Ok),
                    Err(payload) => Poll::Ready(Err(payload)),
                }
            })
            .await;
        // Drop the completed (or panicked) executor future here, before any
        // failure handling, exactly as when it completed normally.
        drop(executor_fut);
        let (result, panic_payload) = match executor_outcome {
            Ok(result) => (result, None),
            Err(payload) => {
                let message = panic_payload_message(payload.as_ref());
                (
                    Err(anyhow::anyhow!("agent run executor panicked: {message}")),
                    Some(payload),
                )
            }
        };
        if let Err(error) = &result {
            let aborted = self
                .current_signal()
                .is_some_and(|signal| signal.is_aborted());
            self.handle_run_failure(error, aborted).await;
        }

        // finishRun
        {
            let mut shared = self.shared.lock().await;
            shared.state.is_streaming = false;
            shared.state.streaming_message = None;
            shared.state.pending_tool_calls.clear();
        }
        {
            let mut run = self.run.lock().unwrap();
            if let Some(active) = run.take() {
                let _ = active.idle_tx.send(true);
            }
        }
        // `finishRun` has freed the slot, so the guard must not clear again
        // on the way out (a new run may already have registered).
        run_guard.disarm();
        if let Some(payload) = panic_payload {
            std::panic::resume_unwind(payload);
        }
        result
    }

    pub(crate) async fn run_prompt_messages(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
    ) -> anyhow::Result<()> {
        self.run_prompt_messages_with_start_signal(messages, skip_initial_steering_poll, None)
            .await
    }

    /// The same run, firing `started` once the run registers (the
    /// [`Agent::prompt_until_accepted`] admission seam: the caller returns
    /// while this run settles on its own).
    pub(crate) async fn run_prompt_messages_with_start_signal(
        self: &Arc<Self>,
        messages: Vec<AgentMessage>,
        skip_initial_steering_poll: bool,
        started: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> anyhow::Result<()> {
        let inner = Arc::clone(self);
        self.run_with_lifecycle(|signal, model_override| async move {
            if let Some(started) = started {
                let _ = started.send(());
            }
            let (context, config) = {
                let shared = inner.shared.lock().await;
                (
                    Self::snapshot_locked(&shared),
                    inner.loop_config(&shared, skip_initial_steering_poll, model_override.as_ref()),
                )
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop(
                messages,
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    pub(crate) async fn run_continuation(self: &Arc<Self>) -> anyhow::Result<()> {
        let inner = Arc::clone(self);
        self.run_with_lifecycle(|signal, model_override| async move {
            let (context, config) = {
                let shared = inner.shared.lock().await;
                (
                    Self::snapshot_locked(&shared),
                    inner.loop_config(&shared, false, model_override.as_ref()),
                )
            };
            let emit: AgentEventSink = {
                let inner = Arc::clone(&inner);
                Arc::new(move |event| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move { inner.process_events(event).await })
                })
            };
            crate::agent_loop::run_agent_loop_continue(
                context,
                &config,
                emit,
                Some(&signal),
                inner.stream_fn.as_ref(),
            )
            .await
            .map(|_| ())
        })
        .await
    }

    /// Drains queued steering/follow-up messages as a run, mirroring the
    /// `runQueuedMessages` helper in `continue()`. Returns whether a run
    /// was started.
    pub(crate) async fn run_queued_messages(self: &Arc<Self>) -> anyhow::Result<bool> {
        let queued_steering = self.steering_queue.lock().unwrap().drain();
        if !queued_steering.is_empty() {
            self.run_prompt_messages(queued_steering, true).await?;
            return Ok(true);
        }
        let queued_follow_ups = self.follow_up_queue.lock().unwrap().drain();
        if !queued_follow_ups.is_empty() {
            self.run_prompt_messages(queued_follow_ups, false).await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Port of `normalizePromptInput`.
    pub(crate) fn normalize_prompt_input(input: AgentPromptInput) -> Vec<AgentMessage> {
        match input {
            AgentPromptInput::Messages(messages) => messages,
            AgentPromptInput::Text { text, images } => {
                let mut content = vec![crate::types::UserPart::Text(crate::types::TextContent {
                    text,
                    text_signature: None,
                    rest: uh_types::JsonMap::new(),
                })];
                for image in images {
                    content.push(crate::types::UserPart::Image(image));
                }
                vec![AgentMessage::Standard(crate::types::Message::User(
                    crate::types::UserMessage {
                        content: crate::types::UserContent::Parts(content),
                        timestamp: crate::now_ms(),
                        rest: uh_types::JsonMap::new(),
                    },
                ))]
            }
        }
    }
}
