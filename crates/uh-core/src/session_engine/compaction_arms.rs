// The compaction arms of the session, plus the agent-driven FORCING tranche
// (nudge bands, escalation, forced turn). The band / escalation design is
// adapted from billion-context (<https://github.com/ranxianglei/billion-context>,
// MIT); no code is ported: the bands are measured on the raw window, the nudge
// is an ephemeral request-tail row, and the forced turn is a journaled row the
// loop admits itself.
use std::sync::atomic::Ordering;
use std::sync::Arc;

use super::compact_session::nudge::{self, NudgeBand, NudgeState};
use super::compact_session::CompactOutcome;
use super::{
    compaction, compaction_trace, ipython_state, provider_adapter, rebuilt_loop_messages,
    session_message_to_loop, standard_message, AgentMessage, AgentSession, SessionAgentMessage,
    TrailingAssistantFilter,
};

// The arms are one concern of the session; the helpers they lean on, the
// window credit / notification queue of the forcing scale, and their tests
// are children of this module.
mod helpers;
pub mod window;

pub use window::{AcpNotification, NotificationSink, WindowCredit};

// The typed loop/session conversion pair is also reached through this
// path by `compact_session::acp` and `session_commands`.
pub(crate) use helpers::rebuilt_loop_messages_typed;
use helpers::{
    compaction_summary_timestamp, early_growth_due_with_masked, masked_tokens_by_block,
    threshold_due_with_masked,
};
use nudge::ForcingPolicy;

/// How many completed model turns the IN-RUN compaction boundary skips between
/// two evaluations. The boundary rebuilds the served context (the fold masking
/// and the token estimate), so running it on every turn of a 300-tool-call run
/// would pay that walk 300 times; running it only at host boundaries (the old
/// shape) never runs it at all inside such a run, which is the case the nudge
/// is written for.
const IN_RUN_BOUNDARY_TURNS: u64 = 2;

/// One turn-boundary decision over the session's served context, shared by the
/// two seams that can ask (the host turn boundary in [`AgentSession::auto_compaction_due`]
/// and the in-loop continuation seam the forced turn rides): ONE read of the
/// session, ONE decision, ONE place where the nudge's text is rendered.
async fn boundary_decision(
    nudge_state: &tokio::sync::Mutex<NudgeState>,
    session: &tokio::sync::Mutex<crate::session::manager::SessionManager>,
    window: u64,
    policy: ForcingPolicy,
    settings: &compaction::CompactionSettings,
    runtime: Option<&super::compact_session::acp::AcpRuntime>,
) -> (nudge::BoundaryOutcome, helpers::NudgeView) {
    let view = {
        let session = session.lock().await;
        helpers::nudge_view(&session.active_context(), settings.keep_recent_tokens)
    };
    let mut state = nudge_state.lock().await;
    if !state.seeded {
        // A resumed session recovers the escalation its branch journaled: the
        // request row's own position and the fold lines after it say whether a
        // forced turn went out and whether the model honored it. Without this,
        // every process restart would re-issue the escalation for the same
        // band.
        if state.forced.is_none() {
            if let Some((at_issue, honored)) = view.journaled_forced {
                if let Some(band) = nudge::band_for(at_issue, window)
                    .or_else(|| nudge::band_for(view.estimate_tokens, window))
                {
                    state.forced = Some(nudge::ForcedTurn {
                        band,
                        folds: view.folds,
                        honored,
                    });
                }
            }
        }
        state.seeded = true;
    }
    let (mut next, outcome) = nudge::decide_boundary(
        state.clone(),
        nudge::BoundaryInput {
            estimate_tokens: view.estimate_tokens,
            window,
            folds: view.folds,
            force_turn: policy.force_turn,
        },
    );
    // The boundary decision, on one line: which band the context sits in, and
    // whether this boundary fired a nudge or issued the forced turn. Without
    // it, a session log says a request went out with a nudge appended and
    // nothing about why, or why not.
    tracing::info!(
        event = "acp_nudge",
        band = ?outcome.band,
        fired = outcome.nudge.is_some(),
        force = outcome.force,
        estimate_tokens = view.estimate_tokens,
        window,
        folds = view.folds,
        ranges = view.ranges.len(),
        forced = state.forced.is_some(),
    );
    if let Some(band) = outcome.nudge {
        // The window alone, never the anchored estimate: with BOTH numbers in
        // the text the model computes the consumed ratio at every crossing,
        // which "never reveal the percentage" forbids.
        let breakdown = format!("Context window: {window} tokens");
        let text = nudge::render_nudge(&breakdown, &view.ranges, &view.block_map);
        if let Some(runtime) = runtime {
            // One event per crossing (the crossing state above is what makes
            // this fire once), and the window the model may fold in opens
            // with it.
            runtime.notifications().push(AcpNotification::Nudge {
                band,
                text: text.clone(),
            });
            runtime.window_credit().open();
        }
        next.pending = Some(text);
    }
    *state = next;
    // The view goes back to the caller: the forced turn names the SAME ranges
    // and the same active-block map the nudge measured (a range rendered from a
    // second walk could cross an active block and be refused whole), and it is
    // rendered there, only when a forced turn is actually admitted — this runs
    // at EVERY turn boundary.
    (outcome, view)
}

/// The request-build seam of the passive nudge: the pending nudge (if any) is
/// taken and appended to the OUTGOING request's tail only. The loop context,
/// the session file and the served refs never see it, and it is removed from
/// the shared state by the take, so one nudge reaches exactly one request.
#[must_use]
pub fn with_ephemeral_nudge(
    state: Arc<tokio::sync::Mutex<NudgeState>>,
) -> uh_agent::agent_loop::TransformContextFn {
    Arc::new(move |mut messages, _signal| {
        let state = Arc::clone(&state);
        Box::pin(async move {
            let pending = { state.lock().await.pending.take() };
            if let Some(text) = pending {
                let row = crate::session_engine::messages::create_agent_nudge_message(text);
                if let Some(message) = session_message_to_loop(&SessionAgentMessage::Custom(row)) {
                    messages.push(message);
                }
            }
            Ok(messages)
        })
    })
}

impl AgentSession {
    /// The latest compaction boundary in the live loop context, if any
    /// (the TS `getLatestCompactionEntry` guard source): the timestamp of
    /// the newest compaction summary in the agent state.
    pub async fn latest_compaction_timestamp(&self) -> Option<u64> {
        let state = self.agent.state().await;
        state
            .messages
            .iter()
            .filter_map(compaction_summary_timestamp)
            .max()
    }

    /// Whether an automatic threshold compaction is due at a turn boundary
    /// (the TS `_checkCompaction` threshold arm, fired at `agent_end` and
    /// before the next admitted prompt): the live loop context over the
    /// model's context window against the effective threshold
    /// (`compaction::compaction_threshold`: the percentage ceiling or the
    /// combined input+output ceiling, whichever comes first). Usage
    /// from before the latest compaction never re-triggers.
    ///
    /// The same boundary is where the agent-driven dynamics run: the raw-window
    /// band decides whether a nudge is armed for the next request's tail
    /// (passive, ephemeral) — and, with agent-driven compaction ON, the base
    /// engine's 45 % / 75 % arms are switched off here
    /// ([`nudge::automatic_arm_due`]): only the 95 % backstop (and the overflow
    /// recovery, a different arm) keeps compacting on its own.
    pub async fn auto_compaction_due(&self, model: &uh_types::ai::Model) -> bool {
        let agent_driven = self.agent_driven();
        if agent_driven {
            // The nudge / escalation boundary of this same turn (its own side
            // effect: the armed nudge). It never gates the compaction arm: the
            // effective threshold is the arm (see [`nudge::automatic_arm_due`]).
            let _ = self.acp_turn_boundary(model).await;
        }
        // Read the live loop context under its own state lock instead of the
        // `state()` snapshot, which deep-clones the whole transcript (and the
        // tools, prompt and streaming row) for a read-only threshold check.
        // The thinking level is read without cloning the transcript too.
        let thinking_level = self.agent.thinking_level().await;
        let settings = self.compaction_settings();
        // The masked weights the fold-after-anchor correction needs: read
        // from the session context (the loop messages carry the fold
        // lines but not the rows they hide).
        let masked = {
            let session = self.session.lock().await;
            let context = session.active_context();
            masked_tokens_by_block(&context)
        };
        let mut due = false;
        self.agent
            .mutate_messages(|messages| {
                // The 0.95 backstop (combined input+output ceiling included).
                let threshold = threshold_due_with_masked(
                    messages.as_slice(),
                    model,
                    thinking_level,
                    &settings,
                    &masked,
                );
                // Early trigger: past COMPACT_TRIGGER_RATIO of the window AND
                // grown by at least COMPACT_GROWTH_FLOOR_TOKENS since the last
                // compaction. The 0.95 backstop above stays as the net.
                let early = !threshold
                    && early_growth_due_with_masked(
                        messages.as_slice(),
                        model,
                        &settings,
                        &masked,
                    );
                due = nudge::automatic_arm_due(agent_driven, threshold, early);
            })
            .await;
        due
    }

    /// The session's forcing policy (`compaction.agentDriven` / `forceTurn`).
    #[must_use]
    pub fn forcing_policy(&self) -> ForcingPolicy {
        *self
            .forcing
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether agent-driven dynamic compaction is on for this session (the
    /// runtime installed by the engine wiring AND the policy's flag).
    #[must_use]
    pub fn agent_driven(&self) -> bool {
        self.acp.is_some() && self.forcing_policy().agent_driven
    }

    /// Record the full model the loop now runs (engine build and every
    /// model switch): the threshold stop hook measures against it.
    pub fn set_live_model(&self, model: Option<uh_types::ai::Model>) {
        *self
            .live_model
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = model;
    }

    /// Set the per-session spend cap in dollars (settings
    /// `cost.maxSessionUsd`); `None` leaves spending uncapped. A negative
    /// cap is ignored (it is invalid and the settings loader drops it).
    pub fn set_cost_cap(&self, cap: Option<f64>) {
        *self
            .cost_cap
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            cap.filter(|value| value.is_finite() && *value >= 0.0);
    }

    /// The per-session spend cap in dollars, if one is set.
    pub fn cost_cap(&self) -> Option<f64> {
        *self
            .cost_cap
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Enforce the per-session spend cap at a turn boundary: logs a warning
    /// once the active branch has spent 80% of the cap, and reports `true`
    /// (a hard stop) once it has spent 100%. `false` when no cap is set or
    /// the spend is still below the ceiling.
    pub async fn cost_cap_exceeded(&self) -> bool {
        let Some(cap) = self.cost_cap() else {
            return false;
        };
        if cap <= 0.0 {
            return false;
        }
        let session = self.session.lock().await;
        let spent = session.branch_cost();
        if spent >= cap {
            tracing::warn!(
                event = "cost_cap_exceeded",
                spent,
                cap,
                "session reached its cost cap"
            );
            return true;
        }
        if spent >= cap * 0.8 {
            tracing::warn!(
                event = "cost_cap_warning",
                spent,
                cap,
                "session passed 80% of its cost cap"
            );
        }
        false
    }

    /// The agent-driven compaction runtime, when the session has one: the same
    /// handle the `compress` tool bridge carries, which is how a transport
    /// reaches the forcing scale's window credit and notification queue.
    #[must_use]
    pub fn acp_runtime(&self) -> Option<&Arc<super::compact_session::acp::AcpRuntime>> {
        self.acp.as_ref()
    }

    /// Install the agent-driven compaction runtime (billion-context style): the
    /// turn boundary reads its window / keep-recent budget and compressible spans
    /// to build the adoption nudge. `None` (agent-driven compaction off) leaves
    /// the nudge dormant.
    pub fn set_acp_runtime(
        &mut self,
        runtime: Option<Arc<super::compact_session::acp::AcpRuntime>>,
    ) {
        self.acp = runtime;
    }

    /// The agent-driven turn boundary (billion-context style): over the RAW
    /// window, decide whether this boundary crosses a nudge band, and — when it
    /// does — arm the rendered text for the next request's tail. The nudge is
    /// **ephemeral per request**, not per context: [`with_ephemeral_nudge`]
    /// takes it and appends it to the OUTGOING request's tail only, so the text
    /// never enters the live loop context, the session file (JSONL) or the
    /// served `mNNNNN` refs, and it is consumed by that one request. It fires
    /// once per band per crossing (the crossing state is what makes it
    /// single-shot), so consecutive boundaries inside one band arm nothing. A
    /// no-op returning `None` when no runtime is installed. Returns the band the
    /// context sits in.
    pub async fn acp_turn_boundary(&self, model: &uh_types::ai::Model) -> Option<NudgeBand> {
        self.acp.as_ref()?;
        let settings = self.compaction_settings();
        if !settings.enabled {
            return None;
        }
        let (outcome, _) = boundary_decision(
            &self.nudge,
            &self.session,
            model.context_window,
            self.forcing_policy(),
            &settings,
            self.acp.as_deref(),
        )
        .await;
        compaction_trace::trace(
            "acp.turn_boundary",
            &serde_json::json!({
                "band": outcome.band.map(nudge::NudgeBand::ratio),
                "nudge": outcome.nudge.is_some(),
            }),
        );
        outcome.band
    }

    /// Install the in-loop continuation seam (TS
    /// `_installAgentContinuationHook`'s counterpart): when the loop would
    /// naturally end a turn and the agent-driven contract says a forced turn is
    /// due, the seam returns the `context_compaction_request` row as the next
    /// turn's input. The loop admits it as a normal message (so its OWN
    /// `message_end` persistence writes the visible row exactly once) and asks
    /// the model again — a real forced turn, inside the run, without the host
    /// loop having to know anything. A no-op unless agent-driven compaction is
    /// on and `compaction.forceTurn` allows the escalation.
    pub fn install_continuation_hook(&self) {
        let settings = Arc::clone(&self.compaction);
        let live_model = Arc::clone(&self.live_model);
        let forcing = Arc::clone(&self.forcing);
        let nudge_state = Arc::clone(&self.nudge);
        let session = Arc::clone(&self.session);
        // The forcing scale's observability: the same runtime the boundary
        // seam publishes through.
        let runtime = self.acp.clone();
        let hook: uh_agent::agent_loop::GetContinuationMessagesFn =
            Arc::new(move |_context, _signal| {
                let settings = Arc::clone(&settings);
                let live_model = Arc::clone(&live_model);
                let forcing = Arc::clone(&forcing);
                let nudge_state = Arc::clone(&nudge_state);
                let session = Arc::clone(&session);
                let runtime = runtime.clone();
                Box::pin(async move {
                    let policy = *forcing
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !policy.agent_driven || !policy.force_turn {
                        return Ok(Vec::new());
                    }
                    let settings = *settings
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if !settings.enabled {
                        return Ok(Vec::new());
                    }
                    let Some(model) = live_model
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                    else {
                        return Ok(Vec::new());
                    };
                    if model.context_window == 0 {
                        return Ok(Vec::new());
                    }
                    let (outcome, view) = boundary_decision(
                        &nudge_state,
                        &session,
                        model.context_window,
                        policy,
                        &settings,
                        runtime.as_deref(),
                    )
                    .await;
                    if !outcome.force {
                        return Ok(Vec::new());
                    }
                    compaction_trace::trace(
                        "acp.forced_turn",
                        &serde_json::json!({
                            "band": outcome.band.map(nudge::NudgeBand::ratio),
                        }),
                    );
                    if let Some(runtime) = runtime.as_deref() {
                        // The escalation's one event, emitted where the turn
                        // is actually admitted (a boundary that merely decided
                        // force admits nothing).
                        runtime
                            .notifications()
                            .push(AcpNotification::CompactionRequest {
                                band: outcome.band,
                                escalation: true,
                            });
                        runtime.window_credit().open();
                    }
                    // The forced turn carries the SAME rules and the same
                    // ranges as the nudge it escalates from: it is journaled
                    // (unlike the ephemeral nudge), so the rules must be in the
                    // row, not only in a request tail the model already lost.
                    let body = nudge::render_fold_request(
                        model.context_window,
                        &view.ranges,
                        &view.block_map,
                    );
                    let row = crate::session_engine::messages::
                        create_context_compaction_request_message_with(&body);
                    Ok(session_message_to_loop(&SessionAgentMessage::Custom(row))
                        .into_iter()
                        .collect())
                })
            });
        self.agent.set_continuation_hook(Some(hook));
    }

    /// `/compact` in agent-driven mode: the base summarizer does not run;
    /// instead the engine admits the same `context_compaction_request` turn the
    /// escalation uses (one row, one journey), and awaits it. Returns what
    /// actually happened, so the command's receipt can say it.
    ///
    /// # Errors
    ///
    /// Returns the prompt-admission error when the forced turn cannot start.
    pub async fn start_forced_compaction_turn(
        &self,
    ) -> anyhow::Result<super::compact_session::nudge::ForcedTurnStart> {
        use super::compact_session::nudge::ForcedTurnStart;
        if !self.agent_driven() {
            return Ok(ForcedTurnStart::NotAgentDriven);
        }
        // An in-flight run already owns the turn (the escalation rides its own
        // seam): nothing to start here, and nothing to consume either.
        if self.agent.is_streaming().await {
            return Ok(ForcedTurnStart::RunInFlight);
        }
        let settings = self.compaction_settings();
        let window = self
            .live_model
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or(0, |model| model.context_window);
        let (band, folds, body) = {
            let view = {
                let session = self.session.lock().await;
                helpers::nudge_view(&session.active_context(), settings.keep_recent_tokens)
            };
            // `/compact` asks for the same fold the passive nudge and the
            // escalation ask for, so it carries the same rules and the same
            // ranges instead of a bare request: the user just paid a turn for
            // that summary.
            let body = nudge::render_fold_request(window, &view.ranges, &view.block_map);
            let mut state = self.nudge.lock().await;
            // The queued nudge belongs to the context the user just overrode:
            // serving it after the folding turn would name ranges the command
            // already handed to the model as a request.
            state.pending = None;
            (
                nudge::band_for(view.estimate_tokens, window),
                view.folds,
                body,
            )
        };
        let row =
            crate::session_engine::messages::create_context_compaction_request_message_with(&body);
        let Some(message) = session_message_to_loop(&SessionAgentMessage::Custom(row)) else {
            anyhow::bail!("the folding request row could not be built");
        };
        if let Some(runtime) = self.acp.as_deref() {
            // `/compact` admits the same turn the escalation does, and the
            // event says which one this is: a user command, not an escalation.
            // It opens the window like a nudge does — the user asked for
            // exactly that fold, and the folding turn's own `compress` calls
            // need the credit while it runs.
            runtime
                .notifications()
                .push(AcpNotification::CompactionRequest {
                    band,
                    escalation: false,
                });
            runtime.window_credit().open();
        }
        // The explicit command is not an escalation: `forceTurn = false`
        // silences the automatic turn, not the user's own request. The turn is
        // awaited (like `/compact`'s summarizer always was): the command ends
        // when the model has folded, so nothing races the host's settle.
        self.agent.prompt(message).await?;
        // Consumed only NOW: had the prompt been refused, the band would have
        // been spent without a single turn going out, and the automatic
        // escalation could never fire for it again.
        let mut state = self.nudge.lock().await;
        if let Some(band) = band {
            state.last_band = Some(band);
            state.forced = Some(nudge::ForcedTurn {
                band,
                folds,
                honored: false,
            });
        }
        drop(state);
        Ok(ForcedTurnStart::Ran)
    }

    /// Install the loop's after-turn stop (TS `_shouldStopAfterTurn`): a
    /// queued steer (`steering`), or a tool turn whose context crossed the
    /// compaction threshold (TS `_shouldStopForThresholdCompaction`) —
    /// the loop would otherwise send the next request over it. That stop
    /// leaves the tool results unanswered; the turn boundary compacts,
    /// then re-issues the turn ([`Self::take_threshold_stop`]).
    pub fn install_stop_after_turn(&self, steering: Option<Arc<dyn Fn() -> bool + Send + Sync>>) {
        let agent = Arc::downgrade(&self.agent);
        let settings = Arc::clone(&self.compaction);
        let live_model = Arc::clone(&self.live_model);
        let stopped = Arc::clone(&self.threshold_stop);
        // The compress window's clock: this hook runs exactly once per
        // completed model turn, so it is where a turn of the credit is spent.
        let window = self
            .acp
            .as_ref()
            .map(|runtime| Arc::clone(runtime.window_credit()));
        // The in-run boundary's own handles (see the hook body): the same
        // session state the host boundary reads, plus the turn clock that
        // throttles it.
        let in_run = self.acp.clone();
        let in_run_nudge = Arc::clone(&self.nudge);
        let in_run_session = Arc::clone(&self.session);
        let in_run_forcing = Arc::clone(&self.forcing);
        let in_run_turns = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let hook: uh_agent::agent_loop::ShouldStopAfterTurnFn = Arc::new(move |context| {
            let (agent, settings, live_model, stopped, steering) = (
                agent.clone(),
                Arc::clone(&settings),
                Arc::clone(&live_model),
                Arc::clone(&stopped),
                steering.clone(),
            );
            let window = window.clone();
            let in_run = in_run.clone();
            let in_run_nudge = Arc::clone(&in_run_nudge);
            let in_run_session = Arc::clone(&in_run_session);
            let in_run_forcing = Arc::clone(&in_run_forcing);
            let in_run_turns = Arc::clone(&in_run_turns);
            Box::pin(async move {
                if let Some(window) = window.as_deref() {
                    window.tick();
                }
                // Describes this turn only: a stale stop never resumes a run.
                stopped.store(false, Ordering::SeqCst);
                if steering.as_ref().is_some_and(|probe| probe()) {
                    return Ok(true);
                }
                // A final reply ends the loop anyway: its boundary checks.
                if context.tool_results.is_empty() {
                    return Ok(false);
                }
                let model = live_model
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let (Some(model), Some(agent)) = (model, agent.upgrade()) else {
                    return Ok(false);
                };
                let settings = *settings
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // The IN-RUN nudge boundary. A single prompt can carry hundreds
                // of tool turns with no host boundary between them (the ACP
                // case), and the nudge is written for exactly that run: it rides
                // the next request's tail through the same seam a host boundary
                // arms. Throttled, because the decision rebuilds the served
                // context.
                if let Some(runtime) = in_run.as_deref() {
                    let policy = *in_run_forcing
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let turn = in_run_turns.fetch_add(1, Ordering::Relaxed) + 1;
                    if policy.agent_driven
                        && settings.enabled
                        && model.context_window > 0
                        && turn.is_multiple_of(IN_RUN_BOUNDARY_TURNS)
                    {
                        let _ = boundary_decision(
                            &in_run_nudge,
                            &in_run_session,
                            model.context_window,
                            policy,
                            &settings,
                            Some(runtime),
                        )
                        .await;
                    }
                }
                let thinking_level = agent.thinking_level().await;
                let masked = {
                    let session = in_run_session.lock().await;
                    let session_context = session.active_context();
                    masked_tokens_by_block(&session_context)
                };
                let due = threshold_due_with_masked(
                    &context.context.messages,
                    &model,
                    thinking_level,
                    &settings,
                    &masked,
                );
                stopped.store(due, Ordering::SeqCst);
                Ok(due)
            })
        });
        self.agent.set_stop_after_turn_hook(Some(hook));
    }

    /// Whether the threshold stop ended the last run with tool results the
    /// model has not answered yet: the boundary re-issues the turn once it
    /// compacted (TS `_continueAfterThresholdCompaction`, kept even when
    /// the compaction skipped or failed — the stop was ours). Consumed.
    /// The context then ends with those results or the compaction's
    /// notice, never with a reply (TS `lastMessage.role !== "assistant"`).
    pub async fn take_threshold_stop(&self) -> bool {
        if !self.threshold_stop.swap(false, Ordering::SeqCst) {
            return false;
        }
        !matches!(
            self.agent.state().await.messages.last(),
            None | Some(AgentMessage::Standard(uh_agent::types::Message::Assistant(
                _
            )))
        )
    }

    /// What the session has used ([`compaction::SessionUsage`]): the
    /// context as the latest reply measured it, over `model`'s window and
    /// the threshold the automatic compaction checks (with the output
    /// budget [`Self::auto_compaction_due`] reserves), and what the active
    /// branch cost. Read from the persisted session, never the agent's
    /// state: the loop's event listeners, which hold that state's lock,
    /// can ask.
    pub async fn usage(&self, model: &uh_types::ai::Model) -> compaction::SessionUsage {
        let session = self.session.lock().await;
        let context = session.active_context();
        let settings = self.compaction_settings();
        let thinking =
            uh_types::ai::thinking_levels::thinking_level_from_str(&context.thinking_level)
                .unwrap_or(uh_types::ai::ModelThinkingLevel::Off);
        let compact_at = (settings.enabled && model.context_window > 0)
            .then(|| {
                compaction::compaction_threshold(
                    model.context_window,
                    compaction::output_reserve(model, thinking),
                    &settings,
                )
            })
            .filter(|threshold| *threshold > 0);
        // One branch walk feeds both folds: `branch_usage_totals` returns the
        // cost and the cache reuse over a single pass, instead of the two
        // parent-chain walks a `branch_cost` + cache-reuse pair of getters
        // used to do.
        let (cost, (cache_reusable, cache_reused, cache_saved)) = session.branch_usage_totals();
        let averages = self.timing_stats.snapshot();
        compaction::SessionUsage {
            tokens: compaction::measured_context_tokens_with_fold_savings(
                &context.messages,
                &masked_tokens_by_block(&context),
            ),
            context_window: model.context_window,
            compact_at,
            cost,
            cache_reusable,
            cache_reused,
            cache_saved,
            avg_ttft_ms: averages.avg_ttft_ms,
            avg_tokens_per_sec: averages.avg_tokens_per_sec,
        }
    }

    /// Remove the trailing assistant message from the loop context (TS retry:
    /// `messages.slice(0, -1)`), so a re-issued request does not re-send the
    /// failed turn's error message. The session history keeps it (it already
    /// persisted through the message-end hook).
    ///
    /// [`TrailingAssistantFilter::ErrorOnly`] matches the TS
    /// compact-and-retry will-retry branch: only an error assistant message
    /// drops (a compaction rebuild may leave any other trailing assistant
    /// in place).
    pub async fn drop_trailing_assistant(&self, filter: TrailingAssistantFilter) {
        // The whole drop runs under ONE state lock (the atomic mutate): the
        // `state()` + `set_messages` pair cloned the whole transcript twice
        // and let a concurrent append's rows be dropped between the locks.
        self.agent
            .mutate_messages(|messages| {
                let matches_filter = |message: &uh_agent::types::AgentMessage| {
                    let Some(uh_agent::types::Message::Assistant(assistant)) =
                        standard_message(message)
                    else {
                        return false;
                    };
                    match filter {
                        TrailingAssistantFilter::Any => true,
                        TrailingAssistantFilter::ErrorOnly => {
                            assistant.stop_reason == uh_agent::types::StopReason::Error
                        }
                    }
                };
                if messages.last().is_some_and(matches_filter) {
                    messages.pop();
                }
            })
            .await;
    }

    /// The last assistant message in the live loop context (TS
    /// `_findLastAssistantMessage`), in the session wire shape: trailing
    /// non-assistant rows (a compaction outcome disclosure, a compaction
    /// summary) are skipped, not matched.
    pub async fn last_assistant_message(&self) -> Option<SessionAgentMessage> {
        let state = self.agent.state().await;
        state.messages.iter().rev().find_map(|message| {
            // A custom-shaped row can still name the assistant role on the
            // wire, so it keeps the shared round-trip; the standard rows
            // convert field by field.
            if matches!(message, AgentMessage::Custom(_)) {
                let value = serde_json::to_value(message).ok()?;
                let converted: SessionAgentMessage = serde_json::from_value(value).ok()?;
                return matches!(converted, SessionAgentMessage::Assistant(_)).then_some(converted);
            }
            let converted = provider_adapter::agent_message_to_session(message)?;
            matches!(converted, SessionAgentMessage::Assistant(_)).then_some(converted)
        })
    }

    /// Execute `/compact`: summarize the pre-cut prefix, persist the
    /// compaction entry, and rebuild the loop context summary-first. A skip
    /// (already compacted, or nothing to summarize) leaves the session
    /// untouched, matching the TS `CompactionSkippedError` flow. `abort`
    /// is the run's abort signal (TS `_performCompaction`'s `signal`):
    /// an aborted run returns the abort error and never commits.
    ///
    /// # Errors
    ///
    /// Returns the abort error when the run was aborted, or the compaction
    /// failure when the summarizer call or the compaction entry's persist
    /// fails. A skip is a normal `Ok` outcome carrying the skip message.
    ///
    /// # Panics
    ///
    /// Panics when the compaction summary sink slot's mutex is poisoned.
    pub async fn compact(
        &self,
        custom_instructions: Option<&str>,
        model: &uh_types::ai::Model,
        api_key: Option<String>,
        abort: Option<&uh_agent::abort::AbortSignal>,
    ) -> anyhow::Result<CompactOutcome> {
        compaction_trace::trace(
            "compact.enter",
            &serde_json::json!({
                "customInstructions": custom_instructions.is_some(),
            }),
        );
        let settings = self.compaction_settings();
        let summary_delta = self
            .compaction_summary_sink
            .lock()
            .expect("compaction summary sink lock")
            .clone();
        // Snapshot under the lock, RELEASE it across the summarizer wire
        // calls (the session mutex must not be held over LLM calls: every
        // other surface — prompts, tools, ACP — stalls behind it), then
        // re-acquire only for the short commit.
        let snapshot = {
            let session = self.session.lock().await;
            crate::session_engine::compact_session::CompactionSnapshot::from_session(&session)
        };
        let options = crate::session_engine::compact_session::CompactOptions {
            model: model.clone(),
            api_key,
            custom_instructions,
            settings,
            abort,
            auxiliary: self.auxiliary_model.as_ref(),
            summary_delta,
        };
        // The base harness engine: one history summary (update mode on the
        // prior summary) plus the turn-prefix summary when the cut lands
        // mid-turn, so nothing between the boundary and the kept tail is
        // dropped unsummarized.
        let prepared =
            crate::session_engine::compact_session::prepare_and_summarize(snapshot, options)
                .await?;
        let mut outcome = match prepared {
            crate::session_engine::compact_session::PreparedOutcome::Skipped(message) => {
                compaction_trace::trace("compact.skipped", &serde_json::Value::Null);
                return Ok(CompactOutcome::Skipped(message));
            }
            crate::session_engine::compact_session::PreparedOutcome::Ready(prepared) => {
                {
                    let mut session = self.session.lock().await;
                    crate::session_engine::compact_session::commit_compaction(
                        &mut session,
                        &prepared,
                    )?;
                }
                CompactOutcome::Ran(Box::new(
                    crate::session_engine::compact_session::CompactRun {
                        result: prepared.result,
                        entry: prepared.entry,
                        duration_ms: prepared.duration_ms,
                        ipython_state: None,
                    },
                ))
            }
        };
        // Rebuild the loop context from the post-compaction session and
        // install it ATOMICALLY under the session lock: the old
        // snapshot-then-`set_messages` pair dropped the lock in between, so
        // a concurrent append landing in that window was clobbered by the
        // stale rebuilt list. `mutate_messages` replaces under the agent
        // state lock; holding the session lock across it means no session
        // append can interleave (the state lock itself is only ever held
        // briefly and never waits on the session lock while held).
        {
            let session = self.session.lock().await;
            let rebuilt =
                crate::session_engine::compact_session::rebuilt_context_after_compaction(&session);
            let loop_messages = rebuilt_loop_messages_typed(rebuilt);
            let rebuilt_message_count = loop_messages.len();
            self.agent
                .mutate_messages(|messages| *messages = loop_messages)
                .await;
            compaction_trace::trace(
                "compact.rebuilt_context",
                &serde_json::json!({ "messages": rebuilt_message_count }),
            );
        }
        // A nudge queued before this compaction measured the context it just
        // replaced: its refs may no longer be served and its ranges may name
        // rows the summary absorbed. So does the crossing that armed it — the
        // band was decided on the replaced estimate, and the armed text never
        // reached the model (it was dropped, not served). Drop BOTH, exactly
        // like `rewind_to` and `/compact` drop the queued text, so the next
        // boundary re-arms from the rebuilt context instead of counting a band
        // it never announced as served.
        //
        // Measured on the real binary (window 262 144 / max output 32 000, one
        // turn reported at 95.4 %): the same boundary crossed a band AND the
        // effective threshold, and the next request's tail carried "Context
        // limit reached" naming ranges the generic summary had just removed.
        {
            let mut state = self.nudge.lock().await;
            state.pending = None;
            state.last_band = None;
        }
        // TS `_performCompaction` ends with
        // `_syncKernelStateAfterCompaction()`: a kernel that survived the
        // compaction gets its persistence notice — a durable
        // `ipython_state` row that is also model context, and the row that
        // keeps a back-to-back second `/compact` preparing (update mode)
        // instead of skipping as already compacted. The row rides the run
        // so each surface broadcasts it as a `message_start` /
        // `message_end` pair.
        let kernel_state = match self.kernel_state.as_ref() {
            Some(probe) => {
                ipython_state::sync_after_compaction(probe.as_ref(), &self.session, &self.agent)
                    .await
            }
            None => None,
        };
        let notice_landed = kernel_state.is_some();
        if let CompactOutcome::Ran(run) = &mut outcome {
            run.ipython_state = kernel_state;
        }
        compaction_trace::trace(
            "compact.returned",
            &serde_json::json!({
                "notice": notice_landed,
            }),
        );
        Ok(outcome)
    }

    /// Record an unsuccessful compaction outcome (TS
    /// `_persistCompactionOutcome`): append the durable `compaction_outcome`
    /// row to the session entries and push it onto the live loop context,
    /// returning it for the caller to broadcast as a `message_start` /
    /// `message_end` pair. The row is a user-facing disclosure, never model
    /// context: `convert_to_llm` drops it, so the KV-cacheable prefix is
    /// unaffected (the TS contract — `agent-session-compaction.test.ts`
    /// asserts the outcome "stays out of model context"). The append is
    /// retained in the in-memory entry chain even when the disk write
    /// fails, so every in-process context rebuild (compaction, tree
    /// navigation) keeps the disclosure — the TS `_unpersistedOutcomes`
    /// guarantee, held structurally.
    ///
    /// # Errors
    ///
    /// Returns an error when the disclosure row cannot be appended or
    /// surfaced to the live loop; the row is retained in memory either way.
    pub async fn record_compaction_outcome(
        &self,
        reason: crate::session_engine::messages::CompactionOutcomeReason,
        outcome: crate::session_engine::messages::CompactionOutcomeKind,
        content: &str,
    ) -> anyhow::Result<uh_types::session::CustomMessage> {
        let row = crate::session_engine::messages::create_compaction_outcome_message(
            content, reason, outcome,
        );
        let write_error = {
            let mut session = self.session.lock().await;
            let (_, write_error) = session.append_custom_message_retained(
                &row.custom_type,
                row.content.clone(),
                row.display,
                row.details.clone(),
            );
            write_error
        };
        // TS pushes the row onto `agent.state.messages` after the append:
        // the live context owns the disclosure; the loop's converter filters
        // custom rows out of the provider request.
        if let Some(loop_message) =
            session_message_to_loop(&SessionAgentMessage::Custom(row.clone()))
        {
            // The atomic append: one state lock, no whole-transcript clone
            // and no window where a concurrent writer's rows are dropped.
            self.agent.append_messages(vec![loop_message]).await;
        }
        // The row is retained in memory either way (that is the point of the
        // retained append), but a failed disk write is RETURNED instead of
        // printed: the caller's frame is the only surface a client reads, and
        // the disclosure was promised to be durable.
        match write_error {
            Some(error) => Err(anyhow::anyhow!(
                "the compaction outcome row was retained in memory but not persisted: {error}"
            )),
            None => Ok(row),
        }
    }

    /// Move the session back to `entry_id`, an entry on its current
    /// branch, and rebuild the live loop context from there: the next
    /// prompt follows it, and what came after stays in the file on a
    /// branch of its own.
    ///
    /// # Errors
    ///
    /// Returns an error when the full history cannot be read, or when
    /// `entry_id` is not on the current branch.
    pub async fn rewind_to(&self, entry_id: &str) -> anyhow::Result<()> {
        let rebuilt = {
            let mut session = self.session.lock().await;
            session.ensure_full_history().await?;
            let on_branch = session
                .get_branch(None)
                .iter()
                .any(|entry| entry.id() == Some(entry_id));
            anyhow::ensure!(on_branch, "{entry_id} is not in the conversation");
            session.branch(entry_id);
            session.active_context().messages.clone()
        };
        // A rewind is a user action, not the compaction rebuild: it keeps the
        // shared wire-shape conversion (the typed rebuild serves the hot
        // compaction path).
        self.agent
            .set_messages(rebuilt_loop_messages(rebuilt))
            .await;
        // The nudge queued for the next request describes the context the user
        // just rewound AWAY from: its refs may no longer be served, and its
        // ranges may name rows that are gone. Drop it with the band it belonged
        // to; the next crossing re-arms it from the rebuilt context.
        {
            let mut state = self.nudge.lock().await;
            state.pending = None;
            // The band too (contrast the old rewind, which cleared only the
            // queued text): the crossing was measured on the context the
            // user rewound away from, so the same band must be able to
            // re-nudge from the rebuilt context instead of counting a band
            // it never announced as served.
            state.last_band = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod typed_conversion_tests;

#[cfg(test)]
mod early_growth_tests;

#[cfg(test)]
mod nudge_view_tests;
