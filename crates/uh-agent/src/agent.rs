//! The `Agent` class, porting `packages/agent/src/agent.ts`.
//!
//! Owns agent state, the steering/follow-up message queues, event listeners,
//! and the active-run lifecycle. The low-level loop comes from
//! [`crate::agent_loop`]; every event the loop emits is reduced into state here
//! (TS `processEvents`) and then awaited by listeners in subscription order.

use std::sync::{Arc, Mutex};

use crate::abort::AbortSignal;
use crate::agent_loop::{AgentLoopConfig, GetContinuationMessagesFn, ShouldStopAfterTurnFn};
use crate::stream::StreamFn;
use crate::types::{AgentEvent, AgentMessage, AgentTool, Model, ThinkingLevel, ToolExecutionMode};

mod inner;
mod types;

pub use inner::Subscription;
pub use types::{
    AgentContinueError, AgentContinueErrorCode, AgentInitialState, AgentMessageBatch,
    AgentModelOverride, AgentOptions, AgentPromptInput, AgentStateSnapshot, QueueMode,
};

use inner::{AgentInner, Shared};
use types::{MutableAgentState, PendingMessageQueue};

/// The public `Agent` (TS `class Agent`).
pub struct Agent {
    inner: Arc<AgentInner>,
}

impl Agent {
    pub fn new(options: AgentOptions) -> Self {
        let initial = options.initial_state;
        let state = MutableAgentState {
            system_prompt: initial.system_prompt.unwrap_or_default(),
            model: initial.model.unwrap_or_else(Model::unknown),
            thinking_level: initial.thinking_level.unwrap_or(ThinkingLevel::Off),
            tools: initial.tools.unwrap_or_default(),
            messages: Arc::new(initial.messages.unwrap_or_default()),
            ..MutableAgentState::default()
        };
        let inner = Arc::new(AgentInner {
            event_lock: tokio::sync::Mutex::new(()),
            shared: tokio::sync::Mutex::new(Shared {
                state,
                listeners: Vec::new(),
                next_listener_id: 0,
            }),
            steering_queue: Mutex::new(PendingMessageQueue::new(
                options.steering_mode.unwrap_or(QueueMode::OneAtATime),
            )),
            follow_up_queue: Mutex::new(PendingMessageQueue::new(
                options.follow_up_mode.unwrap_or(QueueMode::OneAtATime),
            )),
            run: Mutex::new(None),
            convert_to_llm: options
                .convert_to_llm
                .unwrap_or_else(AgentLoopConfig::default_convert_to_llm),
            transform_context: options.transform_context,
            stream_fn: options.stream_fn,
            get_api_key: options.get_api_key,
            before_tool_call: options.before_tool_call,
            should_stop_after_turn: Mutex::new(options.should_stop_after_turn),
            should_stop_before_turn: options.should_stop_before_turn,
            get_continuation_messages: Mutex::new(options.get_continuation_messages),
            output_limit_message: options.output_limit_message,
            model_override: Mutex::new(None),
            session_id: options.session_id,
            tool_execution: options
                .tool_execution
                .unwrap_or(ToolExecutionMode::Parallel),
        });
        Agent { inner }
    }

    fn from_inner(inner: Arc<AgentInner>) -> Self {
        Agent { inner }
    }

    /// Subscribe to agent lifecycle events (TS `subscribe`).
    ///
    /// Listener futures are awaited in subscription order and are included in
    /// the current run's settlement; a failing listener fails the run (a
    /// `throw` in a TS listener). `agent_end` is the final emitted event for a
    /// run, but the agent becomes idle only after all awaited listeners for
    /// that event finish.
    pub async fn subscribe<F>(&self, listener: F) -> Subscription
    where
        F: Fn(AgentEvent, AbortSignal) -> crate::BoxFut<'static, anyhow::Result<()>>
            + Send
            + Sync
            + 'static,
    {
        let mut shared = self.inner.shared.lock().await;
        let id = shared.next_listener_id;
        shared.next_listener_id += 1;
        shared.listeners.push((id, Arc::new(listener)));
        drop(shared);
        Subscription {
            agent: Some(Arc::clone(&self.inner)),
            id,
        }
    }

    /// Current agent state (snapshot).
    pub async fn state(&self) -> AgentStateSnapshot {
        let shared = self.inner.shared.lock().await;
        AgentStateSnapshot {
            system_prompt: shared.state.system_prompt.clone(),
            model: shared.state.model.clone(),
            thinking_level: shared.state.thinking_level,
            tools: shared.state.tools.clone(),
            messages: shared.state.messages.clone(),
            is_streaming: shared.state.is_streaming,
            streaming_message: shared.state.streaming_message.as_deref().cloned(),
            pending_tool_calls: shared.state.pending_tool_calls.clone(),
            error_message: shared.state.error_message.clone(),
        }
    }

    /// Current requested reasoning level, without cloning the transcript.
    pub async fn thinking_level(&self) -> ThinkingLevel {
        self.inner.shared.lock().await.state.thinking_level
    }

    /// Whether a run is streaming, without cloning the transcript.
    pub async fn is_streaming(&self) -> bool {
        self.inner.shared.lock().await.state.is_streaming
    }

    /// A receiver that fires when the active run starts streaming, or at once
    /// when no run is registered yet. The ACP cancel guard waits on it while
    /// the admission call registers the run, so it never polls `is_streaming`.
    /// The guard re-checks `is_streaming` after every wake and gives up when
    /// the admission call returns (its `done_rx`), so a receiver that never
    /// fires again (the run settled without streaming) cannot park it.
    ///
    /// # Panics
    ///
    /// Panics if the internal run lock is poisoned.
    #[must_use]
    pub fn run_started_watcher(&self) -> tokio::sync::watch::Receiver<bool> {
        let run = self.inner.run.lock().unwrap();
        run.as_ref().map_or_else(
            || {
                // No run yet: an already-closed channel, so the guard's
                // `changed()` returns at once and it re-checks `is_streaming`
                // (the run registers within the admission call's await).
                let (tx, rx) = tokio::sync::watch::channel(false);
                drop(tx);
                rx
            },
            |run| run.started_tx.subscribe(),
        )
    }

    /// Current model, without cloning the transcript.
    pub async fn model(&self) -> Model {
        self.inner.shared.lock().await.state.model.clone()
    }

    /// Model and reasoning level under one lock (a model switch writes both
    /// together), without cloning the transcript.
    pub async fn model_and_thinking_level(&self) -> (Model, ThinkingLevel) {
        let shared = self.inner.shared.lock().await;
        (shared.state.model.clone(), shared.state.thinking_level)
    }

    /// Set the system prompt used for future turns.
    pub async fn set_system_prompt(&self, system_prompt: impl Into<String>) {
        self.inner.shared.lock().await.state.system_prompt = system_prompt.into();
    }

    /// Set the model used for future turns.
    pub async fn set_model(&self, model: Model) {
        self.inner.shared.lock().await.state.model = model;
    }

    /// Set the requested reasoning level for future turns.
    pub async fn set_thinking_level(&self, level: ThinkingLevel) {
        self.inner.shared.lock().await.state.thinking_level = level;
    }

    /// Set the model and the requested reasoning level in ONE state-lock
    /// acquisition: a model switch re-syncs the request's carried level
    /// (the loop snapshots both fields together), so a turn admitted
    /// mid-switch can never observe the new model with the old level.
    pub async fn set_model_and_thinking_level(&self, model: Model, thinking_level: ThinkingLevel) {
        let mut shared = self.inner.shared.lock().await;
        shared.state.model = model;
        shared.state.thinking_level = thinking_level;
    }

    /// Per-run model override (TS `Agent.modelOverride`): `Some` serves
    /// every LLM request of the runs started while it is set on the
    /// override model (with its own thinking level), `None` returns to the
    /// session model. Set right before a routed run and re-evaluated
    /// before the next dispatch.
    pub fn set_model_override(&self, model_override: Option<AgentModelOverride>) {
        *self
            .inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = model_override;
    }

    /// The current per-run model override (TS `Agent.modelOverride`).
    pub fn model_override(&self) -> Option<AgentModelOverride> {
        self.inner
            .model_override
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Set the tools available to future turns (the array is owned; the TS
    /// setter copies the top-level array).
    pub async fn set_tools(&self, tools: Vec<Arc<dyn AgentTool>>) {
        self.inner.shared.lock().await.state.tools = tools;
    }

    /// Replace the transcript (the array is owned; the TS setter copies the
    /// top-level array).
    pub async fn set_messages(&self, messages: Vec<AgentMessage>) {
        self.inner.shared.lock().await.state.messages = Arc::new(messages);
    }

    /// Append rows to the transcript under ONE state lock: the atomic form
    /// of the `state()` + `set_messages` read-modify-write the session
    /// engine's push sites use, so a concurrent writer's rows cannot be
    /// dropped between the two locks (TS's synchronous
    /// `agent.state.messages.push`).
    pub async fn append_messages(&self, messages: Vec<AgentMessage>) {
        Arc::make_mut(&mut self.inner.shared.lock().await.state.messages).extend(messages);
    }

    /// Mutate the transcript under ONE state lock: the atomic form of the
    /// `state()` + `set_messages` read-modify-write the removal arms use,
    /// so a concurrent writer's rows cannot be dropped between the two
    /// locks (the snapshot-then-replace race the stateless setters carry).
    pub async fn mutate_messages(&self, mutate: impl FnOnce(&mut Vec<AgentMessage>)) {
        mutate(Arc::make_mut(
            &mut self.inner.shared.lock().await.state.messages,
        ));
    }

    /// Set the steering queue's mode.
    ///
    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.inner.steering_queue.lock().unwrap().mode = mode;
    }

    /// The follow-up queue's mode.
    ///
    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    #[must_use]
    pub fn follow_up_mode(&self) -> QueueMode {
        self.inner.follow_up_queue.lock().unwrap().mode
    }

    /// Install or replace the natural-turn-end continuation hook (TS
    /// `_installAgentContinuationHook`'s seam: the embedding that owns the
    /// goal/autonomous continuation policy wires it after the agent exists).
    /// `None` uninstalls the hook; the loop's natural stop returns.
    ///
    /// # Panics
    ///
    /// Panics if the `get_continuation_messages` mutex is poisoned (another
    /// thread panicked while holding it).
    pub fn set_continuation_hook(&self, hook: Option<GetContinuationMessagesFn>) {
        *self.inner.get_continuation_messages.lock().unwrap() = hook;
    }

    /// Install or replace the after-turn stop hook (read at each run's
    /// config build). `None` uninstalls it.
    ///
    /// # Panics
    ///
    /// Panics if the `should_stop_after_turn` mutex is poisoned (another
    /// thread panicked while holding it).
    pub fn set_stop_after_turn_hook(&self, hook: Option<ShouldStopAfterTurnFn>) {
        *self.inner.should_stop_after_turn.lock().unwrap() = hook;
    }

    /// Set the follow-up queue's mode.
    ///
    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.inner.follow_up_queue.lock().unwrap().mode = mode;
    }

    /// Queue a message batch to be injected after the current assistant turn
    /// finishes (TS `steer`).
    ///
    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    pub fn steer(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .steering_queue
            .lock()
            .unwrap()
            .enqueue(message.into());
    }

    /// Queue a message batch to run only after the agent would otherwise stop
    /// (TS `followUp`).
    ///
    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    pub fn follow_up(&self, message: impl Into<AgentMessageBatch>) {
        self.inner
            .follow_up_queue
            .lock()
            .unwrap()
            .enqueue(message.into());
    }

    /// Clear the steering queue.
    ///
    /// # Panics
    ///
    /// Panics if the `steering_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    pub fn clear_steering_queue(&self) {
        self.inner.steering_queue.lock().unwrap().clear();
    }

    /// Clear the follow-up queue.
    ///
    /// # Panics
    ///
    /// Panics if the `follow_up_queue` mutex is poisoned (another thread
    /// panicked while holding it).
    fn clear_follow_up_queue(&self) {
        self.inner.follow_up_queue.lock().unwrap().clear();
    }

    pub fn clear_all_queues(&self) {
        self.clear_steering_queue();
        self.clear_follow_up_queue();
    }

    /// The loop's provider stream function (the side-thread clone passes the
    /// same function to its own loop, TS `parent.streamFn`).
    #[must_use]
    pub fn stream_fn(&self) -> Option<&StreamFn> {
        self.inner.stream_fn.as_ref()
    }

    /// Abort the active run (TS `abort`).
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned (another thread panicked while
    /// holding it).
    pub fn abort(&self) {
        if let Some(run) = self.inner.run.lock().unwrap().as_ref() {
            run.controller.abort();
        }
    }

    /// Resolve when the current run and all awaited event listeners have
    /// finished - after `agent_end` listeners settle (TS `waitForIdle`).
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned (another thread panicked while
    /// holding it).
    pub async fn wait_for_idle(&self) {
        let idle_rx = {
            let run = self.inner.run.lock().unwrap();
            run.as_ref().map(|run| run.idle_tx.subscribe())
        };
        // No run slot: nothing is active, so the agent is already idle.
        let Some(mut idle_rx) = idle_rx else {
            return;
        };
        loop {
            if *idle_rx.borrow_and_update() {
                return;
            }
            if idle_rx.changed().await.is_err() {
                // The active run slot was taken (finished) without a final
                // notification; treat as idle.
                return;
            }
        }
    }

    /// Reset the transcript and queued messages (TS `reset`).
    pub async fn reset(&self) {
        {
            let mut shared = self.inner.shared.lock().await;
            Arc::make_mut(&mut shared.state.messages).clear();
            shared.state.is_streaming = false;
            shared.state.streaming_message = None;
            shared.state.pending_tool_calls.clear();
            shared.state.error_message = None;
        }
        self.clear_follow_up_queue();
        self.clear_steering_queue();
    }

    /// Run the loop with a new prompt (TS `prompt`).
    ///
    /// # Errors
    ///
    /// Errors with the TS message when a run is already active; use `steer()`
    /// or `follow_up()` to queue messages instead. Otherwise the result of the
    /// run started by this prompt is propagated, so it errors if that run
    /// fails.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned (another thread panicked while
    /// holding it).
    pub async fn prompt(&self, input: impl Into<AgentPromptInput>) -> anyhow::Result<()> {
        if self.inner.run.lock().unwrap().is_some() {
            anyhow::bail!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = AgentInner::normalize_prompt_input(input.into());
        self.inner.run_prompt_messages(messages, false).await
    }

    /// Port of `promptUntilAccepted` (TS `_prompt` with
    /// `returnAfterAccepted: true`): admit the prompt, return once its
    /// run registers, and let the run settle on its own — the turn's
    /// events follow through the subscriptions and later run failures
    /// ride them (the admission has already returned).
    ///
    /// # Errors
    ///
    /// Errors with the TS message when a run is already active (use
    /// `steer()` or `follow_up()` to queue messages instead), or when the
    /// run refuses to start after admission; a failure AFTER the run
    /// registers rides the events, not this result.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned (another task panicked while
    /// holding it).
    pub async fn prompt_until_accepted(
        &self,
        input: impl Into<AgentPromptInput>,
    ) -> anyhow::Result<()> {
        if self.inner.run.lock().unwrap().is_some() {
            anyhow::bail!(
                "Agent is already processing a prompt. Use steer() or followUp() to queue messages, or wait for completion."
            );
        }
        let messages = AgentInner::normalize_prompt_input(input.into());
        let inner = Arc::clone(&self.inner);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (failed_tx, failed_rx) = tokio::sync::oneshot::channel::<anyhow::Error>();
        tokio::spawn(async move {
            let result = inner
                .run_prompt_messages_with_start_signal(messages, false, Some(started_tx))
                .await;
            if let Err(error) = result {
                // After the start signal this is a post-admission failure
                // (it rides the events); before it, it is the refusal the
                // waiting admission returns.
                let _ = failed_tx.send(error);
            }
        });
        // The start signal fires inside the run's executor (after the run
        // registers); a dropped signal means the run refused to start
        // before its executor ran, and the failure channel carries the
        // refusal. A failure AFTER the start signal is post-admission
        // (it rides the events); the started outcome wins.
        if started_rx.await.is_ok() {
            return Ok(());
        }
        Err(failed_rx
            .await
            .unwrap_or_else(|_| anyhow::anyhow!("agent run task panicked before admission")))
    }

    /// Continue from the current context (TS `continue`).
    ///
    /// Returns typed [`AgentContinueError`] failures inside `anyhow::Error`;
    /// downcast with `error.downcast_ref::<AgentContinueError>()`.
    ///
    /// # Errors
    ///
    /// Returns an [`AgentContinueError`] wrapped in `anyhow::Error`: code
    /// `Busy` when a run is already active, or code `NothingToContinue` when
    /// there is nothing to continue from. Errors from running queued messages
    /// and the result of the continuation run are propagated as well.
    ///
    /// # Panics
    ///
    /// Panics if the `run` mutex is poisoned (another thread panicked while
    /// holding it).
    pub async fn continue_run(&self) -> anyhow::Result<()> {
        if self.inner.run.lock().unwrap().is_some() {
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::Busy,
                "Agent is already processing. Wait for completion before continuing.",
            )));
        }

        let last_message = {
            let shared = self.inner.shared.lock().await;
            shared.state.messages.last().cloned()
        };

        let Some(last_message) = last_message else {
            if self.inner.run_queued_messages().await? {
                return Ok(());
            }
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::NothingToContinue,
                "No messages to continue from",
            )));
        };

        let role = last_message.role().to_string();
        if role == "assistant" {
            if self.inner.run_queued_messages().await? {
                return Ok(());
            }
            return Err(anyhow::Error::new(AgentContinueError::new(
                AgentContinueErrorCode::NothingToContinue,
                "Cannot continue from message role: assistant",
            )));
        }

        if role == "custom" && self.inner.run_queued_messages().await? {
            return Ok(());
        }

        self.inner.run_continuation().await
    }
}

impl Clone for Agent {
    fn clone(&self) -> Self {
        Agent::from_inner(Arc::clone(&self.inner))
    }
}

#[cfg(test)]
mod tests;
