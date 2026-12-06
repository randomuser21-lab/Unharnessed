//! The print goal surface's methods: the usage-accounting publication, the
//! armed budget steer and threshold-held continuation, and the driver
//! continuation loop (the queue drain and the session-command continuation).

use super::{
    compact_rlm_text, custom_message_text, custom_message_to_loop_row, json, timed_run, Agent,
    AgentEvent, AgentMessage, Arc, AtomicBool, CustomMessage, Message, Mutex, NaturalContinuation,
    Ordering, PrintGoalSurface, QueueLane, QueuedGoalTurn, SessionEngine, UsageOutcome, Value,
};

#[cfg(test)]
use super::EventSink;

impl PrintGoalSurface {
    pub(crate) fn new(json_mode: bool) -> Self {
        Self {
            json_mode,
            sink: Arc::new(|event| println!("{event}")),
            budget_crossed: AtomicBool::new(false),
            queued: Mutex::new(None),
            active_label: Mutex::new(None),
            running_frame_at_turn_start: AtomicBool::new(false),
            last_action_snapshot: Mutex::new(Value::Null),
            last_published_goal: Mutex::new(uh_types::goal::empty_goal_state()),
        }
    }

    /// A surface with an explicit event sink (json-mode verifiers; the
    /// product path always uses [`PrintGoalSurface::new`]).
    #[cfg(test)]
    pub(crate) fn with_sink(json_mode: bool, sink: EventSink) -> Self {
        Self {
            json_mode,
            sink,
            budget_crossed: AtomicBool::new(false),
            queued: Mutex::new(None),
            active_label: Mutex::new(None),
            running_frame_at_turn_start: AtomicBool::new(false),
            last_action_snapshot: Mutex::new(Value::Null),
            last_published_goal: Mutex::new(uh_types::goal::empty_goal_state()),
        }
    }

    fn emit(&self, event: &Value) {
        if self.json_mode {
            (self.sink)(event);
        }
    }

    /// Seed the publish dedupe's baseline from the current state: the state
    /// that exists when the stream attaches (the seeded `--goal`, or a
    /// resumed session's persisted goal) never announces itself — TS's
    /// construction-time mutations land before the print client subscribes,
    /// so the first `goal_update` on the stream is the first change the
    /// run observes.
    pub(crate) async fn seed_publish_baseline(&self, engine: &SessionEngine) {
        *self.last_published_goal.lock().await = engine.goal_state().await;
    }

    /// Publish the current goal state as a `goal_update` when it changed
    /// (TS `_setGoalState` -> `_emitGoalUpdate` at every mutation site).
    pub(crate) async fn publish_goal_update(&self, engine: &SessionEngine) {
        let goal = engine.goal_state().await;
        let published = {
            let mut last = self.last_published_goal.lock().await;
            // The dedupe is age-invariant: the creation-based timer's age
            // ticks with the wall clock (a second boundary between reads
            // must not re-emit an unchanged goal).
            if uh_core::goals::goal_update_dedupe_projection(&last)
                == uh_core::goals::goal_update_dedupe_projection(&goal)
            {
                None
            } else {
                // Serialize before the state moves into the dedupe slot, so
                // the publish pays no `Goal` clone.
                let value = serde_json::to_value(&goal).unwrap_or(Value::Null);
                *last = goal;
                Some(value)
            }
        };
        if let Some(value) = published {
            self.emit(&json!({
                "type": "goal_update",
                "goal": value,
            }));
        }
    }

    /// The queue snapshot frame (TS `getSessionActionSnapshot` ->
    /// `_emitQueueUpdate`): an unchanged projection stays silent.
    async fn emit_action_snapshot(&self, snapshot: Value) {
        let mut last = self.last_action_snapshot.lock().await;
        if *last == snapshot {
            return;
        }
        *last = snapshot.clone();
        drop(last);
        self.emit(&json!({ "type": "session_action_update", "actions": snapshot }));
    }

    /// The snapshot of a queue holding one minted goal turn (the queued
    /// preview is the full row text, TS `queuedAgentMessagePreview`).
    fn queued_snapshot(turn: &QueuedGoalTurn) -> Value {
        let preview = custom_message_text(&turn.message);
        match turn.lane {
            QueueLane::Steering => json!({
                "queuedCount": 1,
                "steering": [preview],
                "followUps": [],
            }),
            QueueLane::FollowUp => json!({
                "queuedCount": 1,
                "steering": [],
                "followUps": [preview],
            }),
        }
    }

    /// Queue one minted goal turn (TS `_queuePreparedPrompt` at the mint
    /// site): the queue snapshot publishes at the moment of the mint.
    async fn queue_turn(&self, turn: QueuedGoalTurn) {
        let snapshot = Self::queued_snapshot(&turn);
        *self.queued.lock().await = Some(turn);
        self.emit_action_snapshot(snapshot).await;
    }

    /// Arm the budget-limit wrap-up steer: the crossing turn's message end
    /// queues it (the `budget_crossed` flag the driver's settle consult
    /// reads, TS `_steeringStopPending` owning the boundary).
    async fn arm_budget_steer(&self, message: CustomMessage) {
        self.budget_crossed.store(true, Ordering::SeqCst);
        self.queue_turn(QueuedGoalTurn {
            message,
            lane: QueueLane::Steering,
        })
        .await;
    }

    /// Hold the threshold-compaction continuation (TS
    /// `_queueGoalContinuationForThresholdCompaction`: the mint precedes the
    /// compaction; the held turn runs as the post-compaction turn).
    async fn hold_threshold_continuation(&self, message: CustomMessage) {
        self.queue_turn(QueuedGoalTurn {
            message,
            lane: QueueLane::FollowUp,
        })
        .await;
    }

    /// The settle consult's budget-steer read: the crossing's queued turn,
    /// consumed once. The armed crossing is the steer's own flag, so a
    /// different lane's hold can never be mistaken for it.
    pub(crate) async fn take_budget_steer(&self) -> Option<CustomMessage> {
        if !self.budget_crossed.swap(false, Ordering::SeqCst) {
            return None;
        }
        let mut queued = self.queued.lock().await;
        match queued.as_ref().map(|turn| turn.lane) {
            Some(QueueLane::Steering) => queued.take().map(|turn| turn.message),
            _ => None,
        }
    }

    /// The driver's threshold-hold read: the continuation the in-loop hook
    /// minted ahead of the boundary's compaction, consumed once.
    pub(crate) async fn take_threshold_continuation(&self) -> Option<CustomMessage> {
        let mut queued = self.queued.lock().await;
        match queued.as_ref().map(|turn| turn.lane) {
            Some(QueueLane::FollowUp) => queued.take().map(|turn| turn.message),
            _ => None,
        }
    }

    async fn emit_action_phase(&self, phase: &str, label: &str) {
        *self.active_label.lock().await = Some(label.to_string());
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "turn", "phase": phase, "label": label },
        }))
        .await;
    }

    /// The `running` phase frame: the agent's `agent_start` of the turn the
    /// driver admitted (the subscription completes the phase transition
    /// after the loop's own `agent_start` line, the TS order).
    async fn emit_action_running_if_armed(&self) {
        let mut active = self.active_label.lock().await;
        let Some(label) = active.take() else {
            return;
        };
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "turn", "phase": "running", "label": label },
        }))
        .await;
    }

    /// The `session_command` action's phase frame (TS
    /// `_executeSelectedSessionCommand`'s `preparing`/`running`
    /// transitions: the snapshot's `active` entry, kind `session_command`).
    pub(crate) async fn emit_command_phase(&self, phase: &str, label: &str) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
            "active": { "kind": "session_command", "phase": phase, "label": label },
        }))
        .await;
    }

    /// The queue frame of a session command that scheduled a goal
    /// continuation: the queued preview rides while the command action is
    /// still the active one (TS `_runOrQueueGoalContext` ->
    /// `_emitQueueUpdate`).
    pub(crate) async fn emit_command_queue_hold(
        &self,
        command_label: &str,
        continuation: &CustomMessage,
    ) {
        let preview = custom_message_text(continuation);
        self.emit_action_snapshot(json!({
            "queuedCount": 1,
            "steering": [],
            "followUps": [preview],
            "active": {
                "kind": "session_command",
                "phase": "running",
                "label": command_label,
            },
        }))
        .await;
    }

    /// The settled command's queue frame: the action completed, the queued
    /// continuation stays (TS `_emitQueueUpdate` after the command action
    /// settles, ahead of the queued turn's admission).
    pub(crate) async fn emit_command_queue_drain(&self, continuation: &CustomMessage) {
        let preview = custom_message_text(continuation);
        self.emit_action_snapshot(json!({
            "queuedCount": 1,
            "steering": [],
            "followUps": [preview],
        }))
        .await;
    }

    /// The empty-projection idle frame (a settled command that scheduled
    /// nothing; TS `_emitQueueUpdate` with the empty queue).
    pub(crate) async fn emit_queue_idle(&self) {
        self.emit_action_snapshot(json!({
            "queuedCount": 0,
            "steering": [],
            "followUps": [],
        }))
        .await;
    }

    /// One durable row's `message_start`/`message_end` pair on the stream
    /// (rows appended outside the agent loop — the session-command echo,
    /// result, and status rows).
    pub(crate) fn emit_row_pair(&self, row: &CustomMessage) {
        let value = crate::headless_autonomous::custom_row_wire_value(row);
        for event_type in ["message_start", "message_end"] {
            self.emit(&json!({ "type": event_type, "message": value }));
        }
    }

    /// One raw stream event (the session-command events:
    /// `compaction_start`, `compaction_end`).
    pub(crate) fn emit_stream_event(&self, event: &Value) {
        self.emit(event);
    }

    /// The unconditional goal-state publish (TS `_emitGoalUpdate` in the
    /// goal command arms): the dedupe baseline follows the published state
    /// so later settled-turn publishes stay quiet until it changes again.
    pub(crate) async fn publish_goal_update_forced(&self, engine: &SessionEngine) {
        let goal = engine.goal_state().await;
        *self.last_published_goal.lock().await = goal.clone();
        self.emit(&json!({
            "type": "goal_update",
            "goal": serde_json::to_value(&goal).unwrap_or(Value::Null),
        }));
    }

    /// Arm the `running`-frame-at-`turn_start` position for the next
    /// queued-turn drain (the session-command continuation's TS order).
    pub(crate) fn arm_running_frame_at_turn_start(&self) {
        self.running_frame_at_turn_start
            .store(true, Ordering::SeqCst);
    }

    /// The live queue projection (TS `getSessionActionSnapshot`): a pending
    /// turn's preview when one is still queued, the empty idle projection
    /// otherwise. A completed action's drain must not claim an empty queue
    /// while a follow-up turn is still pending.
    async fn live_queue_snapshot(&self) -> Value {
        match self.queued.lock().await.as_ref() {
            Some(turn) => Self::queued_snapshot(turn),
            None => json!({
                "queuedCount": 0,
                "steering": [],
                "followUps": [],
            }),
        }
    }

    /// The drained-queue frame (the admitted action completed; TS
    /// `_emitQueueUpdate` with the queue's real remaining state — empty only
    /// when nothing is still pending).
    async fn emit_action_drained(&self) {
        *self.active_label.lock().await = None;
        let snapshot = self.live_queue_snapshot().await;
        self.emit_action_snapshot(snapshot).await;
    }

    /// Wire the goal usage accounting (and the phase/`goal_update`
    /// publications) onto the engine's event feed: settled non-error,
    /// non-aborted assistant turns spend the goal budget; the crossing arms
    /// the wrap-up steer; every state change (usage, budget, or a kernel-side
    /// complete) publishes `goal_update`; an armed action's `agent_start`
    /// completes its phase frame.
    pub(crate) async fn wire_accounting(
        self: &Arc<Self>,
        engine: &Arc<SessionEngine>,
        agent: &Arc<Agent>,
    ) -> uh_agent::agent::Subscription {
        let engine = Arc::clone(engine);
        let surface = Arc::clone(self);
        agent
            .subscribe(move |event, _signal| {
                let engine = Arc::clone(&engine);
                let surface = Arc::clone(&surface);
                Box::pin(async move {
                    if let AgentEvent::MessageEnd {
                        message: AgentMessage::Standard(Message::Assistant(assistant)),
                    } = &event
                    {
                        let wire = uh_types::ai::AssistantMessage::from(assistant);
                        {
                            // TS `_accountGoalUsageForAssistantMessage`: only
                            // turns that were neither errors nor aborted spend
                            // the budget, and only while the goal is active;
                            // the crossing flips the goal to `budget_limited`
                            // (the state change publishes before the steer
                            // queues) and arms the wrap-up steer.
                            if !matches!(
                                wire.stop_reason,
                                uh_types::ai::StopReason::Error | uh_types::ai::StopReason::Aborted
                            ) {
                                // The message identity for the double-counting
                                // guard: the loop does not assign message ids
                                // in-process.
                                let message_id = format!("a-{}", wire.timestamp);
                                // TS `_shouldStopAfterTurn`'s catch: goal
                                // accounting must not interrupt the loop;
                                // a failed persist only warns.
                                let outcome =
                                    engine.record_goal_usage(&message_id, &wire.usage).await;
                                surface.publish_goal_update(&engine).await;
                                match outcome {
                                    Ok(UsageOutcome::BudgetReached) => {
                                        if let Some(steer) = engine.goal_budget_limit_steer().await
                                        {
                                            surface.arm_budget_steer(steer).await;
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(error) => {
                                        eprintln!(
                                            "uh-cli: goal usage accounting persist failed: {error:#}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if matches!(event, AgentEvent::AgentStart)
                        && !surface.running_frame_at_turn_start.load(Ordering::SeqCst)
                    {
                        surface.emit_action_running_if_armed().await;
                    }
                    if matches!(event, AgentEvent::TurnStart)
                        && surface
                            .running_frame_at_turn_start
                            .swap(false, Ordering::SeqCst)
                    {
                        surface.emit_action_running_if_armed().await;
                    }
                    // A goal state change from any other source (a kernel-side
                    // `goal.complete`/`goal.create` mid-turn) publishes at the
                    // moment it happened; the dedupe keeps settled turns from
                    // re-announcing.
                    surface.publish_goal_update(&engine).await;
                    Ok(())
                })
            })
            .await
    }

    /// The goal arm of the natural-turn-end consult (TS
    /// `_getContinuationMessages`'s goal arm plus its boundary gates): at
    /// each natural turn end, queued input (the armed steer) and a
    /// compaction due (requested or threshold, TS
    /// `_shouldStopForThresholdCompaction` stopping the loop) gate the mint
    /// — the threshold arm mints the goal's continuation ahead of the
    /// compaction and holds it for the driver (TS
    /// `_queueGoalContinuationForThresholdCompaction`) — and an active goal
    /// mints its next continuation turn, which the composed hook runs
    /// inside the same agent run. [`NaturalContinuation::FallThrough`]
    /// hands the boundary to the autonomous arm.
    pub(crate) async fn natural_continuation(
        &self,
        engine: &Arc<SessionEngine>,
        model: &uh_types::ai::Model,
    ) -> NaturalContinuation {
        // TS `_getContinuationMessages`: queued session input owns
        // the boundary before any goal work — the armed budget steer
        // ends the run so the queue drains it.
        if self.queued.lock().await.is_some() {
            return NaturalContinuation::QueuedInput;
        }
        // The threshold arm: the crossing turn mints BEFORE the loop
        // stops (the mint's `goal_update` and queue frame land between
        // `turn_end` and `agent_end`, the TS event order); the boundary
        // compacts, and the driver runs the held turn as the
        // post-compaction turn.
        if engine.session.auto_compaction_due(model).await {
            if let Some(message) = engine.mint_goal_continuation().await {
                self.publish_goal_update(engine).await;
                self.hold_threshold_continuation(message).await;
            }
            // A mint that refused may have finished the goal.
            self.publish_goal_update(engine).await;
            return NaturalContinuation::ThresholdDue;
        }
        // The natural continuation mint: the goal's context turn runs
        // as the next turn of the same run (TS pendingMessages). The
        // handoff to the run loop is the admission: the driver's pending
        // guard releases here — a row that cannot convert drops the mint
        // with the guard (the next boundary re-mints).
        if let Some(message) = engine.mint_goal_continuation().await {
            self.publish_goal_update(engine).await;
            engine.clear_pending_goal_continuation().await;
            return match custom_message_to_loop_row(&message) {
                Some(row) => NaturalContinuation::GoalRow(Box::new(row)),
                None => NaturalContinuation::FallThrough,
            };
        }
        self.publish_goal_update(engine).await;
        NaturalContinuation::FallThrough
    }

    /// The settled boundary's goal drain (the print driver's queue loop):
    /// the threshold-held continuation and the armed budget steer run as
    /// this invocation's follow-up turns, each crossing the same boundary
    /// pair; a turn that still ends in a terminal error fails an active
    /// goal once the arms could not save it (TS
    /// `_finishGoalForTerminalAssistantMessage` at `agent_end`, after
    /// `_checkCompaction`). Returns whether an active goal still owns the
    /// boundary (TS `_getContinuationMessages`: the goal arm takes
    /// exclusive priority — the autonomous arm is never consulted while a
    /// goal is active).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn drive_boundary(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
    ) -> Result<bool, String> {
        loop {
            if let Some(message) = self.take_threshold_continuation().await {
                // A goal that went inactive mid-turn (a kernel-side
                // complete) drops its queued continuation (TS
                // `_clearQueuedGoalContexts`).
                if engine.goal_state().await.status == uh_types::goal::GoalStatus::Active {
                    self.run_queued_turn(engine, boundary, model, api_key.clone(), &message)
                        .await?;
                    continue;
                }
            }
            if let Some(steer) = self.take_budget_steer().await {
                self.run_queued_turn(engine, boundary, model, api_key.clone(), &steer)
                    .await?;
                continue;
            }
            if let Some(message) = crate::headless_autonomous::latest_assistant_error(engine).await
            {
                engine
                    .fail_goal_for_terminal_error(message.as_deref())
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                self.publish_goal_update(engine).await;
            }
            return Ok(engine.goal_state().await.status == uh_types::goal::GoalStatus::Active);
        }
    }

    /// Admit a session command's scheduled continuation (a `/goal` start or
    /// resume) as the print invocation's next run — the TS
    /// `promptAndWait` drain, with the command surface's frame order: the
    /// action's `preparing`/`committing` frames ahead of the turn, the
    /// `running` frame at the turn's `turn_start` (the probed TS order for
    /// the command-continuation admission), the settled boundary's arms
    /// (`_checkCompaction` at `agent_end`), then the terminal-error goal
    /// fail's `goal_update`, then the drained-queue frame (the pump
    /// completing the action after the run settled).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_session_command_continuation(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        timed_run(
            "session_command_continuation",
            self.run_session_command_continuation_inner(engine, boundary, model, api_key, message),
        )
        .await
    }

    async fn run_session_command_continuation_inner(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        self.arm_running_frame_at_turn_start();
        self.run_injected_turn(engine, boundary, model, api_key, message)
            .await?;
        if let Some(error_message) =
            crate::headless_autonomous::latest_assistant_error(engine).await
        {
            engine
                .fail_goal_for_terminal_error(error_message.as_deref())
                .await
                .map_err(|error| format!("{error:#}"))?;
            self.publish_goal_update(engine).await;
        }
        self.emit_action_drained().await;
        Ok(())
    }

    /// Admit one queued goal turn as the print invocation's next run (the
    /// queue drain: TS `resumeQueuedWork` -> `_createPreparedTurnAction`
    /// admission). The action's phase frames bookend the turn — `preparing`
    /// and `committing` ahead of it, the `running` frame on the loop's
    /// `agent_start`, the drained-queue frame after the run settles — and the
    /// turn crosses the same boundary pair every print turn crosses (TS
    /// `_prepareForCommit` -> `_runPreTurnCompaction` before, the `agent_end`
    /// checks after). The drained frame follows the settled boundary so any
    /// compaction it records stays inside this action, matching
    /// [`Self::run_session_command_continuation`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_queued_turn(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        timed_run(
            "queued_turn",
            self.run_queued_turn_inner(engine, boundary, model, api_key, message),
        )
        .await
    }

    async fn run_queued_turn_inner(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        // The queued goal turn's run completes its admission: the held
        // threshold continuation leaves the hold, so the driver's pending
        // guard releases before the boundary's next consult (the budget
        // steer consumed no slot — releasing is a no-op for it).
        engine.clear_pending_goal_continuation().await;
        self.run_injected_turn(engine, boundary, model, api_key, message)
            .await?;
        self.emit_action_drained().await;
        Ok(())
    }

    /// Drive one injected turn through the shared print-turn boundary pair:
    /// the action's `preparing`/`committing` frames ahead of the turn, the
    /// prompt, the idle wait, then the settled boundary's checks. Shared by
    /// [`Self::run_session_command_continuation`] and [`Self::run_queued_turn`];
    /// each caller adds its own pre-turn arming and post-settled follow-ups.
    async fn run_injected_turn(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
        message: &CustomMessage,
    ) -> Result<(), String> {
        let label = compact_rlm_text(&custom_message_text(message), 160);
        self.emit_action_phase("preparing", &label).await;
        self.emit_action_phase("committing", &label).await;
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        engine
            .session
            .prompt_injected_message(message)
            .await
            .map_err(|error| format!("{error:#}"))?;
        engine.session.agent().wait_for_idle().await;
        boundary.run_at_settled_turn(engine, model, api_key).await?;
        Ok(())
    }
}
