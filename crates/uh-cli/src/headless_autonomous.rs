//! The autonomous run state for headless print/json runs — the verifier and
//! eval composition surface. CLI autonomous flags build the run state (TS
//! `runtimeAutonomousConfigFromArgs`); after every settled model turn the
//! [`ShellAutonomousDriver`] runs the configured gate commands in the
//! session cwd (the #98 seams, reused unmodified). The continuation itself
//! rides the agent's natural-turn-end hook
//! ([`crate::print_autonomous`], the TS in-run shape): continuations land
//! as durable user rows churned inside the one prompt wait, and a stop
//! surfaces only through the process exit code and its stderr line (the TS
//! print-mode contract, `print-mode.ts` + the selection half of
//! `headless-completion.ts`, which live in uh-core).

use std::path::PathBuf;
use std::sync::Arc;

use uh_core::autonomous::{
    autonomous_limit_reason, autonomous_status, create_autonomous_runtime_state,
    describe_autonomous_limit, latest_autonomous_gate_attempt, now_millis, AgentAutonomousConfig,
    AutonomousDriver, AutonomousFollowUp, AutonomousRuntimeState, ShellAutonomousDriver,
};
use uh_core::session_engine::engine::SessionEngine;
use uh_types::ai::Model;
use uh_types::session::CustomMessage;

use crate::args::AutonomousConfig;

/// The autonomous runtime config from the typed CLI flags (TS
/// `runtimeAutonomousConfigFromArgs`: any autonomous flag enables the run).
pub fn autonomous_runtime_config(config: &AutonomousConfig) -> AgentAutonomousConfig {
    AgentAutonomousConfig {
        enabled: Some(true),
        max_continuations: config.max_continuations.map(u64::from),
        max_turns: config.max_turns.map(u64::from),
        max_tokens: config.max_tokens,
        timeout_ms: config.timeout_ms,
        continuation_prompt: None,
        gates: config
            .gates
            .as_ref()
            .map(|gates| uh_core::autonomous::AgentAutonomousGateConfig {
                commands: Some(gates.commands.clone()),
                max_retries: gates.max_retries.map(u64::from),
                timeout_ms: gates.timeout_ms,
            }),
    }
}

/// One headless autonomous run: the runtime state plus the shell-gate
/// driver, shared with the per-message accounting subscription, the in-run
/// continuation hook, and the session-command executor (`/autonomous`
/// rewrites the same state live).
pub struct HeadlessAutonomous {
    state: Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
    driver: ShellAutonomousDriver,
    /// The continuation the threshold arm minted ahead of its compaction
    /// (TS `_queueAutonomousContinuationForThresholdCompaction`): held for
    /// the settled boundary's queued `followUp` admission.
    held: tokio::sync::Mutex<Option<String>>,
}

impl HeadlessAutonomous {
    /// Build the run from the CLI flags; the gates run in the session cwd.
    pub fn from_cli(config: &AutonomousConfig, cwd: impl Into<PathBuf>) -> Self {
        let runtime_config = autonomous_runtime_config(config);
        tracing::info!(
            target: "harness.cli",
            event = "autonomous_start",
            max_turns = runtime_config.max_turns,
            max_tokens = runtime_config.max_tokens,
            max_continuations = runtime_config.max_continuations,
            timeout_ms = runtime_config.timeout_ms,
        );
        let state = create_autonomous_runtime_state(Some(&runtime_config), None);
        Self::from_state(state, cwd)
    }

    /// The session's default run (TS `createAgentSession` always carries an
    /// autonomous state; a print run without CLI flags starts disabled, and
    /// `/autonomous on` rewrites it live).
    pub fn disabled(cwd: impl Into<PathBuf>) -> Self {
        let state = create_autonomous_runtime_state(None, None);
        Self::from_state(state, cwd)
    }

    fn from_state(state: AutonomousRuntimeState, cwd: impl Into<PathBuf>) -> Self {
        Self {
            state: Arc::new(tokio::sync::Mutex::new(state)),
            driver: ShellAutonomousDriver::new(cwd),
            held: tokio::sync::Mutex::new(None),
        }
    }

    /// The runtime state handle (the session-command executor mutates the
    /// same state the accounting subscription and the drive loop read).
    pub(crate) fn state_handle(&self) -> Arc<tokio::sync::Mutex<AutonomousRuntimeState>> {
        Arc::clone(&self.state)
    }

    /// Per-message usage accounting: every settled assistant message is
    /// forwarded to the driver as it arrives (the daemon worker runs the
    /// same policy through its own subscription).
    pub async fn wire_accounting(
        &self,
        agent: &Arc<uh_agent::agent::Agent>,
    ) -> uh_agent::agent::Subscription {
        let state = Arc::clone(&self.state);
        let driver = self.driver.clone();
        agent
            .subscribe(move |event, _signal| {
                let state = Arc::clone(&state);
                let driver = driver.clone();
                Box::pin(async move {
                    if let uh_agent::types::AgentEvent::MessageEnd {
                        message:
                            uh_agent::types::AgentMessage::Standard(
                                uh_agent::types::Message::Assistant(assistant),
                            ),
                    } = &event
                    {
                        let message = match uh_types::ai::AssistantMessage::try_from(assistant) {
                            Ok(message) => message,
                            Err(error) => {
                                tracing::error!(error = %error, "agent-to-wire assistant conversion failed; skipping usage accounting");
                                return Ok(());
                            }
                        };
                        {
                            let mut state = state.lock().await;
                            driver.account_message(&mut state, &message);
                        }
                    }
                    Ok(())
                })
            })
            .await
    }

    /// The in-run continuation decision for one settled turn (TS
    /// `nextAutonomousContinuation` inside `_getContinuationMessages`):
    /// the driver decides, a `Continue` returns the continuation text, a
    /// stop (or an inactive mode) ends the loop. The budget bump rides
    /// the driver's decision (the caller owns the admission: the in-run
    /// hook runs the text as the next turn, the threshold arm holds it).
    pub(crate) async fn follow_up_text(
        &self,
        message: &uh_agent::types::AssistantMessage,
    ) -> Option<String> {
        let message = match uh_types::ai::AssistantMessage::try_from(message) {
            Ok(message) => message,
            Err(error) => {
                tracing::error!(error = %error, "agent-to-wire assistant conversion failed; ending autonomous follow-up");
                return None;
            }
        };
        // `after_turn` runs the shell gates (seconds to minutes): deciding
        // against a clone keeps the state mutex free for the accounting
        // subscription and live `/autonomous` rewrites meanwhile. Only the
        // fields the driver owns are committed back, briefly, afterwards:
        // the continuation delta and the gate counters/failure records it
        // changed — turns/tokens accounted concurrently are preserved.
        let snapshot = self.state.lock().await.clone();
        let mut candidate = snapshot.clone();
        let follow_up = self.driver.after_turn(&mut candidate, &message).await;
        {
            let mut state = self.state.lock().await;
            state.continuations_used += candidate
                .continuations_used
                .saturating_sub(snapshot.continuations_used);
            for (command, attempts) in &candidate.gate_attempts {
                if snapshot.gate_attempts.get(command) != Some(attempts) {
                    state.gate_attempts.insert(command.clone(), *attempts);
                }
            }
            if candidate.last_gate_failure != snapshot.last_gate_failure {
                state
                    .last_gate_failure
                    .clone_from(&candidate.last_gate_failure);
            }
            if candidate.last_gate_failure_snapshot != snapshot.last_gate_failure_snapshot {
                state
                    .last_gate_failure_snapshot
                    .clone_from(&candidate.last_gate_failure_snapshot);
            }
        }
        match follow_up {
            AutonomousFollowUp::Continue { text } => Some(text),
            AutonomousFollowUp::Inactive | AutonomousFollowUp::Stop { .. } => None,
        }
    }

    /// Hold the continuation the threshold arm minted ahead of its
    /// compaction (TS `_queueAutonomousContinuationForThresholdCompaction`
    /// queues it as a `followUp` admission): the print boundary compacts
    /// at the settled turn, then [`HeadlessAutonomous::drive_boundary`]
    /// admits the held turn through the boundary pair.
    pub(crate) async fn hold_threshold_continuation(&self, text: String) {
        *self.held.lock().await = Some(text);
    }

    /// The settled boundary's autonomous drain (the print driver's queue
    /// loop, the TS queued `followUp` admission): each held continuation
    /// runs as this invocation's follow-up turn through the boundary pair
    /// (the pre-turn compaction arm runs before it, the settled-turn arms
    /// after it), and its own natural end churns the in-run hook again —
    /// a re-crossing threshold holds the next continuation for the next
    /// drain.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn drive_boundary(
        &self,
        engine: &SessionEngine,
        boundary: &mut crate::print_boundary::TurnBoundary,
        model: &Model,
        api_key: Option<String>,
    ) -> Result<(), String> {
        // `loop` + a scoped guard, not `while let`: the scrutinee's guard
        // would otherwise live for the whole body, and the end-of-turn hook
        // re-locks `held` from inside `admit_continuation`.
        loop {
            let Some(text) = self.held.lock().await.take() else {
                break;
            };
            boundary
                .admit_continuation(engine, model, api_key.clone(), &text)
                .await?;
        }
        Ok(())
    }

    /// The running autonomous run's remaining wall-clock budget: the idle
    /// wake wait never outlasts it.
    pub(crate) async fn remaining_time(&self) -> Option<std::time::Duration> {
        let status = autonomous_status(&*self.state.lock().await);
        let started_at = status.started_at.filter(|_| status.enabled)?;
        let elapsed = now_millis().saturating_sub(started_at);
        Some(std::time::Duration::from_millis(
            status.limits.timeout_ms.saturating_sub(elapsed),
        ))
    }

    /// The TS print-mode exit contract: stderr text when the run must exit
    /// non-zero — a configured gate still failing (after its retry window,
    /// or with an autonomous limit reached), or an autonomous run without
    /// gates that stopped before terminal evidence.
    pub async fn exit_stderr(&self) -> Option<String> {
        let result = self.exit_stderr_inner().await;
        tracing::info!(
            target: "harness.cli",
            event = "autonomous_end",
            exit_code = i32::from(result.is_some()),
            error = result.as_deref().unwrap_or("-"),
        );
        result
    }

    async fn exit_stderr_inner(&self) -> Option<String> {
        let state = self.state.lock().await;
        let status = autonomous_status(&state);
        let now = now_millis();
        let limit = autonomous_limit_reason(&state, now);
        if let Some(failure) = status
            .last_gate_failure
            .as_ref()
            .filter(|_| status.enabled && !status.gates.commands.is_empty())
        {
            let limit_text = limit
                .map(|reason| {
                    format!(
                        "; autonomous limit reached: {}",
                        describe_autonomous_limit(&status, reason, now)
                    )
                })
                .unwrap_or_default();
            return Some(format!(
                "Autonomous quality gate still failing after attempt {}/{}: {}{}",
                latest_autonomous_gate_attempt(&status),
                status.gates.max_retries,
                failure.exit_text,
                limit_text
            ));
        }
        if status.enabled && status.gates.commands.is_empty() {
            if let Some(reason) = limit {
                return Some(format!(
                    "Autonomous run stopped before terminal evidence; {}",
                    describe_autonomous_limit(&status, reason, now)
                ));
            }
        }
        None
    }
}

/// The latest settled assistant message of the loop state, if any.
pub(crate) async fn latest_assistant_row(
    engine: &SessionEngine,
) -> Option<uh_agent::types::AssistantMessage> {
    let state = engine.session.agent().state().await;
    state
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            uh_agent::types::AgentMessage::Standard(uh_agent::types::Message::Assistant(
                assistant,
            )) => Some(assistant.clone()),
            _ => None,
        })
}

/// The wire shape of one durable custom row for the json event stream: the
/// custom message in the shared message wire form.
pub fn custom_row_wire_value(row: &CustomMessage) -> serde_json::Value {
    serde_json::to_value(uh_types::session::AgentMessage::Custom(row.clone()))
        .unwrap_or(serde_json::Value::Null)
}
