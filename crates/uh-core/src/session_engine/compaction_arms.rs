use std::sync::atomic::Ordering;
use std::sync::Arc;

use serde::Deserialize;

use super::compact_session::nudge::{self, NudgeVoice};
use super::compact_session::CompactOutcome;
use super::{
    compaction, compaction_trace, ipython_state, provider_adapter, rebuilt_loop_messages,
    session_message_to_loop, standard_message, AgentMessage, AgentSession, SessionAgentMessage,
    TrailingAssistantFilter,
};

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
    pub async fn auto_compaction_due(&self, model: &uh_types::ai::Model) -> bool {
        // Agent-driven adoption nudge (billion-context style): at this turn
        // boundary, inject the gentle / emergency nudge into the live loop
        // context when agent-driven compaction is on (a no-op otherwise).
        self.maybe_inject_agent_nudge().await;
        // Read the live loop context under its own state lock instead of the
        // `state()` snapshot, which deep-clones the whole transcript (and the
        // tools, prompt and streaming row) for a read-only threshold check.
        // The thinking level is read without cloning the transcript too.
        let thinking_level = self.agent.thinking_level().await;
        let settings = self.compaction_settings();
        let mut due = false;
        self.agent
            .mutate_messages(|messages| {
                // The 0.95 backstop (combined input+output ceiling included).
                due = threshold_due(messages.as_slice(), model, thinking_level, &settings);
                // Early trigger: past COMPACT_TRIGGER_RATIO of the window AND
                // grown by at least COMPACT_GROWTH_FLOOR_TOKENS since the last
                // compaction. The 0.95 backstop above stays as the net.
                if !due {
                    due = early_growth_due(messages.as_slice(), model, &settings);
                }
            })
            .await;
        due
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

    /// Install the agent-driven compaction runtime (billion-context style): the
    /// turn boundary reads its window / keep-recent budget and compressible spans
    /// to build the adoption nudge. `None` (hierarchical path) leaves the nudge
    /// dormant.
    pub fn set_acp_runtime(&mut self, runtime: Option<Arc<super::compact_session::acp::AcpRuntime>>) {
        self.acp = runtime;
    }

    /// The agent-driven adoption nudge (billion-context style): at a turn
    /// boundary, when agent-driven compaction is on, decide whether the context
    /// is due for a gentle efficiency reminder (well before the limit) or an
    /// emergency alert (at the limit), and — when it fires — inject the rendered
    /// text as a `display:false` custom message into the live loop context so the
    /// model sees it and humans do not. Gated to at most once per
    /// [`nudge::NUDGE_MIN_TURNS`] turns and per growth floor (the emergency voice
    /// bypasses the turn gate). A no-op on the hierarchical path.
    pub async fn maybe_inject_agent_nudge(&self) {
        let Some(runtime) = self.acp.as_ref() else {
            return;
        };
        let (estimate, spans) = {
            let session = self.session.lock().await;
            super::compact_session::acp::nudge_inputs(runtime, &session)
        };
        let window = runtime.window;
        let mut state = self.nudge.lock().await;
        let growth = estimate.saturating_sub(state.last_nudge_tokens);
        let last_ratio = if window > 0 {
            state.last_nudge_tokens as f64 / window as f64
        } else {
            0.0
        };
        // The turn gate: a gentle nudge waits at least NUDGE_MIN_TURNS turns;
        // the emergency voice is never gated (the limit is here).
        let decision = match nudge::decide_nudge(estimate, window, growth, last_ratio) {
            Some(NudgeVoice::Gentle) if state.turns_since_nudge < nudge::NUDGE_MIN_TURNS => None,
            other => other,
        };
        state.turns_since_nudge = state.turns_since_nudge.saturating_add(1);
        let Some(voice) = decision else {
            return;
        };
        let ranges = spans
            .iter()
            .map(|span| {
                (
                    format!("m{:05}", span.start),
                    format!("m{:05}", span.end),
                    span.msgs,
                    span.tokens,
                )
            })
            .collect();
        let breakdown = format!(
            "Context breakdown: ~{} tokens / window {}{}",
            estimate,
            window,
            if growth > 0 {
                format!(" (+{} since last nudge)", growth)
            } else {
                String::new()
            }
        );
        let text = nudge::render_nudge(voice, &breakdown, ranges, "");
        state.last_nudge_tokens = estimate;
        state.turns_since_nudge = 0;
        drop(state);
        let custom = uh_types::session::CustomMessage {
            custom_type: "agent_nudge".to_string(),
            content: uh_types::ai::UserContent::Text(text),
            display: false,
            details: None,
            timestamp: super::messages::now_millis(),
            rest: serde_json::Map::default(),
        };
        if let Some(loop_message) =
            super::session_message_to_loop(&SessionAgentMessage::Custom(custom))
        {
            self.agent
                .mutate_messages(|messages| messages.push(loop_message))
                .await;
        }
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
        let hook: uh_agent::agent_loop::ShouldStopAfterTurnFn = Arc::new(move |context| {
            let (agent, settings, live_model, stopped, steering) = (
                agent.clone(),
                Arc::clone(&settings),
                Arc::clone(&live_model),
                Arc::clone(&stopped),
                steering.clone(),
            );
            Box::pin(async move {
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
                let thinking_level = agent.thinking_level().await;
                let settings = *settings
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let due =
                    threshold_due(&context.context.messages, &model, thinking_level, &settings);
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
        // walks `branch_cost` + `branch_cache` each did.
        let (cost, (cache_reusable, cache_reused, cache_saved)) = session.branch_usage_totals();
        compaction::SessionUsage {
            tokens: compaction::measured_context_tokens(&context.messages),
            context_window: model.context_window,
            compact_at,
            cost,
            cache_reusable,
            cache_reused,
            cache_saved,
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
                if messages.last().is_some_and(&matches_filter) {
                    messages.pop();
                }
            })
            .await;
    }

    /// Drop the failed continuation pair from the live loop context (the
    /// 402 diagnosis's (c)): the trailing no-progress assistant row (a
    /// terminal provider failure or an empty settle) together with the
    /// `goal_context` continuation row that drove it, directly under it.
    /// The failed cycle's rows stop riding the context into every next
    /// request — a fresh mint queues a fresh continuation row instead, and
    /// a manual prompt runs on a context free of the corpse pair. A failed
    /// USER turn's corpse (no continuation row under it) stays, like every
    /// other non-goal row; the durable transcript keeps everything (this
    /// drops only the live loop, like [`Self::drop_trailing_assistant`]).
    pub async fn drop_failed_goal_continuation(&self) {
        // The whole drop runs under ONE state lock (the atomic mutate):
        // a concurrent append's rows cannot be dropped between a stale
        // snapshot and the replace.
        self.agent
            .mutate_messages(|messages| {
                // The failed assistant row: the LAST assistant, not the
                // last row — a trailing `provider_retry_outcome`
                // disclosure (a restored loop replays it after the
                // corpse) must not hide the pair from the cleanup.
                let Some(corpse_index) = messages
                    .iter()
                    .rposition(|message| standard_message(message).is_some())
                else {
                    return;
                };
                let Some(uh_agent::types::Message::Assistant(corpse)) =
                    messages.get(corpse_index).and_then(standard_message)
                else {
                    return;
                };
                let no_progress = corpse.stop_reason == uh_agent::types::StopReason::Error
                    || super::goal_driver::turn_produced_no_output(corpse);
                if !no_progress {
                    return;
                }
                // The driving continuation row sits under the corpse,
                // possibly behind trailing display rows (the
                // `provider_retry_outcome` disclosure): scan backward
                // over Custom rows only — the first goal_context
                // continuation row wins, and every display row it
                // scanned past stays.
                let goal_context_row_at = messages[..corpse_index]
                    .iter()
                    .enumerate()
                    .rev()
                    .take_while(|(_, message)| {
                        matches!(message, uh_agent::types::AgentMessage::Custom(_))
                    })
                    .find(|(_, message)| {
                        let uh_agent::types::AgentMessage::Custom(custom) = message else {
                            return false;
                        };
                        custom
                            .payload
                            .get("customType")
                            .and_then(serde_json::Value::as_str)
                            == Some("goal_context")
                            && custom
                                .payload
                                .get("details")
                                .and_then(|details| details.get("kind"))
                                .and_then(serde_json::Value::as_str)
                                == Some("continuation")
                    })
                    .map(|(index, _)| index);
                let Some(context_index) = goal_context_row_at else {
                    return;
                };
                // Remove the later index first so the earlier one keeps
                // its position (a trailing disclosure row keeps the
                // corpse above the removal pair).
                messages.remove(corpse_index);
                messages.remove(context_index);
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
        // An explicit `/compact <focus>` wins. Otherwise the durable task
        // ledger becomes the summarizer's guidance: decisions, ruled-out
        // approaches and exact strings the model wrote from tool evidence
        // are authoritative and must not be paraphrased away.
        let ledger_instructions = if custom_instructions.is_none() {
            let session = self.session.lock().await;
            session
                .active_ledger_state()
                .as_ref()
                .and_then(crate::ledger::compaction_instructions)
        } else {
            None
        };
        let instructions = custom_instructions.or(ledger_instructions.as_deref());
        compaction_trace::trace(
            "compact.enter",
            &serde_json::json!({
                "customInstructions": instructions.is_some(),
            }),
        );
        let settings = self.compaction_settings();
        let mut outcome = {
            let mut session = self.session.lock().await;
            let summary_delta = self
                .compaction_summary_sink
                .lock()
                .expect("compaction summary sink lock")
                .clone();
            let options = crate::session_engine::compact_session::CompactOptions {
                model: model.clone(),
                api_key,
                custom_instructions: instructions,
                settings,
                abort,
                auxiliary: self.auxiliary_model.as_ref(),
                summary_delta,
            };
<<<<<<< HEAD
            if hierarchical {
                crate::session_engine::hierarchical_compaction::execute_hierarchical_compaction(
                    &mut session,
                    options,
                    crate::session_engine::hierarchical_compaction::HierarchicalConfig::default(),
                )
                .await?
            } else {
                crate::session_engine::compact_session::execute_compaction(&mut session, options)
                    .await?
            }
=======
            crate::session_engine::hierarchical_compaction::execute_hierarchical_compaction(
                &mut session,
                options,
                crate::session_engine::hierarchical_compaction::HierarchicalConfig::default(),
            )
            .await?
>>>>>>> cleanup/static-dynamic
        };
        if matches!(outcome, CompactOutcome::Skipped(_)) {
            compaction_trace::trace("compact.skipped", &serde_json::Value::Null);
            return Ok(outcome);
        }
        // Rebuild the loop context from the post-compaction session.
        let rebuilt = {
            let session = self.session.lock().await;
            crate::session_engine::compact_session::rebuilt_context_after_compaction(&session)
        };
        let loop_messages = rebuilt_loop_messages_typed(rebuilt);
        let rebuilt_message_count = loop_messages.len();
        self.agent.set_messages(loop_messages).await;
        compaction_trace::trace(
            "compact.rebuilt_context",
            &serde_json::json!({ "messages": rebuilt_message_count }),
        );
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
        {
            let mut session = self.session.lock().await;
            let (_, write_error) = session.append_custom_message_retained(
                &row.custom_type,
                row.content.clone(),
                row.display,
                row.details.clone(),
            );
            if let Some(error) = write_error {
                eprintln!("uh-core: compaction outcome row not persisted: {error}");
            }
        }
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
        Ok(row)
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
        Ok(())
    }
}

/// The compaction boundary timestamp one loop message carries, read as a
/// typed field instead of serializing every message to `Value` and back:
/// only a custom `compactionSummary` row can hold a summary, so every other
/// row is skipped by shape.
///
#[must_use]
fn compaction_summary_timestamp(message: &AgentMessage) -> Option<u64> {
    let AgentMessage::Custom(custom) = message else {
        return None;
    };
    if custom.role != "compactionSummary" {
        return None;
    }
    let summary = uh_types::session::CompactionSummaryMessage::deserialize(&custom.payload).ok()?;
    Some(summary.timestamp)
}

/// Whether the typed loop -> session conversion produces exactly the row the
/// old JSON round-trip did. The agent types carry no `rest` catch-all, so the
/// only values that need the slow path are ones the session wire types
/// cannot represent: negative loop timestamps (session timestamps are
/// `u64`), non-object tool-call arguments (`JsonMap`), non-finite usage costs
/// (`JsNumber` rejects the `null` a non-finite `f64` serializes to), and
/// diagnostics whose loosely typed `error`/`details` payloads do not fit
/// the session diagnostic shape. Custom rows need no check: the typed helper
/// converts them through the very same role gate and JSON round-trip.
#[must_use]
fn typed_session_conversion_safe(message: &AgentMessage) -> bool {
    use uh_agent::types::{AgentMessage as LoopMessage, AssistantContent, Message};
    match message {
        LoopMessage::Custom(_) => true,
        LoopMessage::Standard(Message::User(user)) => user.timestamp >= 0,
        LoopMessage::Standard(Message::ToolResult(result)) => result.timestamp >= 0,
        LoopMessage::Standard(Message::Assistant(assistant)) => {
            assistant.timestamp >= 0
                && [
                    assistant.usage.cost.input,
                    assistant.usage.cost.output,
                    assistant.usage.cost.cache_read,
                    assistant.usage.cost.cache_write,
                    assistant.usage.cost.total,
                ]
                .iter()
                .all(|value| value.is_finite())
                && assistant.content.iter().all(|block| match block {
                    AssistantContent::ToolCall(call) => call.arguments.is_object(),
                    AssistantContent::Text(_) | AssistantContent::Thinking(_) => true,
                })
                && diagnostics_session_safe(assistant.diagnostics.as_deref())
        }
    }
}

/// Serde's exact requirements for an assistant diagnostic to survive the
/// session round-trip (a malformed `error`/`details` used to drop the whole
/// assistant message, while the typed conversion would keep it).
#[must_use]
fn diagnostics_session_safe(
    diagnostics: Option<&[uh_agent::types::AssistantMessageDiagnostic]>,
) -> bool {
    diagnostics.is_none_or(|items| {
        items.iter().all(|diagnostic| {
            diagnostic.timestamp >= 0
                && match &diagnostic.details {
                    None | Some(serde_json::Value::Object(_)) => true,
                    Some(_) => false,
                }
                && match &diagnostic.error {
                    None => true,
                    Some(serde_json::Value::Object(map)) => {
                        map.get("message").is_some_and(serde_json::Value::is_string)
                            && map.get("code").is_none_or(|code| {
                                code.is_string() || code.is_number() || code.is_null()
                            })
                            && ["name", "stack"]
                                .iter()
                                .all(|key| map.get(*key).is_none_or(serde_json::Value::is_string))
                    }
                    Some(_) => false,
                }
        })
    })
}

/// One loop message in session shape for the threshold check: typed on the
/// common path (no intermediate `Value` tree), with the old round-trip kept
/// only for the loose values the typed conversion cannot reproduce.
#[must_use]
fn threshold_session_message(message: &AgentMessage) -> Option<SessionAgentMessage> {
    if typed_session_conversion_safe(message) {
        provider_adapter::agent_message_to_session(message)
    } else {
        serde_json::from_value(serde_json::to_value(message).ok()?).ok()
    }
}

/// One session row in the loop's shape, typed on the roles the loop models
/// as standard messages: the live-context rebuild converts a whole
/// transcript row by row, and the shared wire-shape path it replaces built a
/// `Value` tree per row and parsed it straight back. The rows the loop only
/// carries as custom rows (app custom rows, `bashExecution`,
/// `compactionSummary`) keep that path: their payload is the wire object
/// itself, so only the round-trip reproduces it.
#[must_use]
pub(super) fn session_message_to_loop_typed(message: SessionAgentMessage) -> Option<AgentMessage> {
    use uh_agent::types::{CustomAgentMessage, Message};
    let standard = match message {
        SessionAgentMessage::User(user) => Message::User(user.into()),
        SessionAgentMessage::Assistant(assistant) => Message::Assistant(assistant.into()),
        SessionAgentMessage::ToolResult(result) => Message::ToolResult(result.into()),
        SessionAgentMessage::BashExecution(bash) => {
            return Some(AgentMessage::Custom(CustomAgentMessage {
                role: "bashExecution".to_string(),
                payload: serde_json::to_value(&bash).ok()?,
            }));
        }
        other => return session_message_to_loop(&other),
    };
    Some(AgentMessage::Standard(standard))
}

/// The live-context rebuild's conversion half: the rebuilt session rows in
/// the loop's shape, converted row by row without the per-row JSON
/// round-trip. Rows the shared wire-shape conversion cannot represent drop,
/// exactly like the inline closures this replaced.
pub(super) fn rebuilt_loop_messages_typed(rebuilt: Vec<SessionAgentMessage>) -> Vec<AgentMessage> {
    rebuilt
        .into_iter()
        .filter_map(session_message_to_loop_typed)
        .collect()
}

/// The early growth trigger over loop messages: whether the live context is
/// past [`compaction::COMPACT_TRIGGER_RATIO`] of the model's window AND has
/// grown by at least [`compaction::compact_growth_floor`] tokens since the
/// last compaction. The baseline is the POST-compaction context size (the
/// kept tail after the last compaction, [`compaction::post_compaction_tokens`]),
/// not the pre-compaction `tokensBefore` peak; the whole context when the
/// session has never compacted. Growth is measured against that baseline so
/// the arm is reachable before the 0.95 backstop in [`threshold_due`], which
/// stays as the net. Respects `settings.enabled` like the threshold arm.
fn early_growth_due(
    messages: &[AgentMessage],
    model: &uh_types::ai::Model,
    settings: &compaction::CompactionSettings,
) -> bool {
    if !settings.enabled || model.context_window == 0 {
        return false;
    }
    // The live loop context in session shape, the same conversion the
    // threshold arm uses.
    let messages: Vec<SessionAgentMessage> = messages
        .iter()
        .filter_map(threshold_session_message)
        .collect();
    let Some(context_tokens) = compaction::measured_context_tokens(&messages) else {
        return false;
    };
    let ratio = context_tokens as f64 / model.context_window as f64;
    if ratio <= compaction::COMPACT_TRIGGER_RATIO {
        return false;
    }
    // Baseline on the post-compaction size, never the pre-compaction peak.
    let baseline = compaction::post_compaction_tokens(&messages).unwrap_or(0);
    let growth = context_tokens.saturating_sub(baseline);
    growth >= compaction::compact_growth_floor(model.context_window)
}

/// The threshold decision over loop messages: the context against the
/// model's window with its request output budget.
fn threshold_due(
    messages: &[AgentMessage],
    model: &uh_types::ai::Model,
    thinking_level: uh_agent::types::ThinkingLevel,
    settings: &compaction::CompactionSettings,
) -> bool {
    // The live loop context in session shape, converted field by field
    // instead of serializing every message to `Value` twice per check.
    let messages: Vec<SessionAgentMessage> = messages
        .iter()
        .filter_map(threshold_session_message)
        .collect();
    compaction::threshold_compaction_due(
        &messages,
        model.context_window,
        // The live thinking level decides whether the request folds a
        // thinking budget on top of the base output budget.
        compaction::output_reserve(
            model,
            provider_adapter::model_thinking_level(thinking_level),
        ),
        settings,
    )
}

#[cfg(test)]
mod typed_conversion_tests {
    use super::*;

    fn row(value: serde_json::Value) -> SessionAgentMessage {
        serde_json::from_value(value).expect("wire row")
    }

    /// The typed session -> loop conversion must produce exactly the row the
    /// shared JSON round-trip produced: the live-context rebuild swaps the
    /// round-trip for the typed path, and a row the two disagree on would
    /// change what the next request carries.
    #[test]
    fn typed_matches_the_json_round_trip() {
        let rows = vec![
            row(serde_json::json!({ "role": "user", "content": "hi", "timestamp": 1 })),
            row(
                serde_json::json!({ "role": "user", "content": [{ "type": "text", "text": "hi" }], "timestamp": 2 }),
            ),
            row(
                serde_json::json!({ "role": "assistant", "content": [{ "type": "text", "text": "yo" }], "api": "openai-completions", "provider": "p", "model": "m", "usage": { "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 3, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } }, "stopReason": "stop", "timestamp": 3 }),
            ),
            row(
                serde_json::json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "c1", "name": "bash", "arguments": { "command": "ls" } }], "api": "openai-completions", "provider": "p", "model": "m", "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } }, "stopReason": "toolUse", "timestamp": 4 }),
            ),
            row(
                serde_json::json!({ "role": "toolResult", "toolCallId": "c1", "toolName": "bash", "content": [{ "type": "text", "text": "out" }], "isError": false, "timestamp": 5 }),
            ),
            row(
                serde_json::json!({ "role": "bashExecution", "command": "ls", "output": "out", "cancelled": false, "truncated": false, "timestamp": 6 }),
            ),
            row(
                serde_json::json!({ "role": "custom", "customType": "goal_context", "content": "ctx", "display": false, "timestamp": 7 }),
            ),
            row(
                serde_json::json!({ "role": "compactionSummary", "summary": "s", "tokensBefore": 10, "timestamp": 8 }),
            ),
        ];
        for row in rows {
            let typed = session_message_to_loop_typed(row.clone());
            let json = session_message_to_loop(&row);
            assert_eq!(typed, json, "row {row:?}");
        }
    }
}

#[cfg(test)]
mod early_growth_tests {
    use super::*;
    use uh_types::ai::{AssistantMessage, StopReason, TextContent, Usage, UsageCost};

    fn test_model(context_window: u64) -> uh_types::ai::Model {
        serde_json::from_value(serde_json::json!({
            "id": "m", "name": "m", "api": "openai-completions", "provider": "test",
            "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": context_window, "maxTokens": 1000
        }))
        .unwrap()
    }

    fn user(text: &str, timestamp: u64) -> SessionAgentMessage {
        SessionAgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp,
            rest: serde_json::Map::default(),
        })
    }

    fn assistant(total: u64, timestamp: u64) -> SessionAgentMessage {
        SessionAgentMessage::Assistant(AssistantMessage {
            content: vec![uh_types::ai::AssistantContentBlock::Text(TextContent {
                text: "ok".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            })],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage {
                input: total,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                total_tokens: total,
                cost: UsageCost::default(),
            },
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp,
            rest: serde_json::Map::default(),
        })
    }

    fn summary(tokens_before: u64, retained: Option<u64>, timestamp: u64) -> SessionAgentMessage {
        SessionAgentMessage::CompactionSummary(uh_types::session::CompactionSummaryMessage {
            summary: "the story so far".to_string(),
            tokens_before,
            retained_message_count: retained,
            custom_instructions: None,
            harness_digest: None,
            harness_state_fingerprint: None,
            timestamp,
        })
    }

    fn to_loop(rows: &[SessionAgentMessage]) -> Vec<AgentMessage> {
        rows.iter().filter_map(session_message_to_loop).collect()
    }

    fn settings(enabled: bool) -> compaction::CompactionSettings {
        compaction::CompactionSettings {
            enabled,
            ..Default::default()
        }
    }

    // Regression: the baseline is the POST-compaction size, not the
    // pre-compaction `tokensBefore` peak. Here the peak (90k) is above the
    // live context (60k): the old code computed growth = 0 and never fired;
    // the fixed code measures growth from the kept tail and fires.
    #[test]
    fn early_growth_measures_from_post_compaction_not_the_peak() {
        let model = test_model(100_000);
        let rows = vec![
            summary(90_000, Some(1), 1),
            user("kept", 2),
            assistant(60_000, 3),
        ];
        let messages = to_loop(&rows);
        assert!(early_growth_due(&messages, &model, &settings(true)));
    }

    // The scaled floor: on a 100k window the floor is 45k (not the fixed
    // 50k), so a 47k context (never compacted, baseline 0) clears it.
    #[test]
    fn early_growth_uses_the_scaled_floor_on_small_windows() {
        let model = test_model(100_000);
        let rows = vec![assistant(47_000, 1)];
        let messages = to_loop(&rows);
        assert!(early_growth_due(&messages, &model, &settings(true)));
    }

    // Below the scaled floor the early arm stays quiet.
    #[test]
    fn early_growth_quiet_below_the_floor() {
        let model = test_model(100_000);
        let rows = vec![assistant(44_000, 1)];
        let messages = to_loop(&rows);
        assert!(!early_growth_due(&messages, &model, &settings(true)));
    }

    // The early arm respects settings.enabled like the threshold arm.
    #[test]
    fn early_growth_respects_disabled_settings() {
        let model = test_model(100_000);
        let rows = vec![
            summary(90_000, Some(1), 1),
            user("kept", 2),
            assistant(60_000, 3),
        ];
        let messages = to_loop(&rows);
        assert!(!early_growth_due(&messages, &model, &settings(false)));
    }
}
