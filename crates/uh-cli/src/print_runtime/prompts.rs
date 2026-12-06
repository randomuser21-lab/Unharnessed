//! The print prompt loop: admit prompts, cross the turn boundaries, stream
//! json events when requested, and decide the exit code from the headless
//! terminal result plus the autonomous gate contract. Shared by the real and
//! faux paths.

use uh_core::session_engine::headless::{HeadlessTerminalResult, COMPACTION_OUTCOME_CUSTOM_TYPE};
use uh_core::session_engine::session_events::agent_event_json;
use uh_types::ai::Model;
use uh_types::session::AgentMessage;
use uh_types::slash_commands::SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE;

use crate::headless_autonomous::HeadlessAutonomous;
use crate::mode::{AppMode, RunOptions};
use crate::print_runtime::ProviderTargetSlot;

/// The session header line: the session file's `type: "session"` entry in
/// the TS wire shape and field order (`getSessionHeader` ->
/// `JSON.stringify`), so a fresh run reports the same identity row the TS
/// json stream leads with.
async fn session_header_json(
    engine: &uh_core::session_engine::engine::SessionEngine,
) -> Option<String> {
    let persistence = engine.session.shared_persistence();
    let session = persistence.lock().await;
    let header = session.get_header()?;
    // The TS field order, optional fields only when present.
    let mut object = serde_json::Map::new();
    let field = |map: &mut serde_json::Map<String, serde_json::Value>,
                 key: &str,
                 value: Option<serde_json::Value>| {
        if let Some(value) = value {
            map.insert(key.to_string(), value);
        }
    };
    field(&mut object, "type", Some(serde_json::json!("session")));
    field(
        &mut object,
        "version",
        header.version.map(serde_json::Value::from),
    );
    field(&mut object, "id", Some(serde_json::json!(header.id)));
    field(
        &mut object,
        "timestamp",
        Some(serde_json::json!(header.timestamp)),
    );
    field(&mut object, "cwd", Some(serde_json::json!(header.cwd)));
    field(
        &mut object,
        "parentSession",
        header
            .parent_session
            .as_ref()
            .map(|parent| serde_json::json!(parent)),
    );
    field(
        &mut object,
        "rlmDepth",
        header.rlm_depth.map(serde_json::Value::from),
    );
    field(
        &mut object,
        "git",
        header
            .git
            .as_ref()
            .map(|git| serde_json::to_value(git).unwrap_or(serde_json::Value::Null)),
    );
    Some(serde_json::Value::Object(object).to_string())
}

/// How long `-p` waits, once idle, for a pending wake (`--background-wait-ms`).
const DEFAULT_BACKGROUND_WAIT_MS: u64 = 10 * 60 * 1000;

/// The boundaries every settled print turn crosses, prompt or wake.
#[allow(clippy::too_many_arguments)]
async fn settle_turn(
    engine: &uh_core::session_engine::engine::SessionEngine,
    boundary: &mut crate::print_boundary::TurnBoundary,
    goal: &crate::print_goal::PrintGoalSurface,
    autonomous: &HeadlessAutonomous,
    model: &Model,
    api_key: Option<String>,
) -> Result<(), String> {
    // The settled-turn boundary (TS `agent_end`): the provider retry of a
    // failed turn, the overflow compact-and-retry arm, and the threshold
    // arm. The outcomes persist in the session entries the
    // terminal result reads.
    boundary
        .run_at_settled_turn(engine, model, api_key.clone())
        .await?;
    // The goal boundary's queue drain: the threshold-held continuation
    // (minted ahead of the boundary's compaction) and the budget-limit
    // steer (armed at the crossing turn's message end) run as this
    // invocation's follow-up turns, each crossing the same boundary
    // pair; a turn that still ends in a terminal error fails an active
    // goal once the arms could not save it (TS
    // `_finishGoalForTerminalAssistantMessage` at `agent_end`, after
    // `_checkCompaction`).
    let goal_owns_boundary = goal
        .drive_boundary(engine, boundary, model, api_key.clone())
        .await?;
    // The autonomous arm runs only when the goal does not own the
    // boundary (TS `_getContinuationMessages`: the goal arm takes
    // exclusive priority; autonomous is never consulted while a goal
    // is active).
    if !goal_owns_boundary {
        // The held threshold continuation drains as this invocation's
        // follow-up turn (TS's queued `followUp` admission); its own
        // natural end churns the in-run hook again. The stop surfaces
        // only through the headless exit contract (TS: no row, no
        // stream frame).
        autonomous
            .drive_boundary(engine, boundary, model, api_key)
            .await
            .map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}

/// The rows the headless selector treats as a substantive terminal result:
/// an assistant message, or a slash-command result custom row. Kept in sync
/// with `headless::select_headless_terminal_result`'s primary arm.
fn is_headless_primary_message(message: &AgentMessage) -> bool {
    match message {
        AgentMessage::Assistant(_) => true,
        AgentMessage::Custom(custom) => {
            custom.custom_type == SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE
        }
        _ => false,
    }
}

/// Select the print path's terminal result, hiding trailing internal custom
/// rows from the shared selector.
///
/// The shared selector walks back from the last live message, collecting
/// `compaction_outcome` rows and stopping at the first other row. A resumed
/// session can end with a display-only disclosure (e.g. the
/// `provider_retry_outcome` row of a failed retry episode) AFTER its real
/// assistant result: the shared walk stops at the disclosure, finds no
/// primary, and a failed session would print nothing and exit 0. Present it
/// with the prefix through the last substantive row plus the trailing
/// compaction outcomes, so the real terminal assistant result stays the
/// primary while the outcome/exit-code semantics remain in uh-core.
fn select_print_terminal_result(messages: &[AgentMessage]) -> HeadlessTerminalResult {
    let Some(primary_index) = messages.iter().rposition(is_headless_primary_message) else {
        // No substantive row: let the shared selector handle the
        // outcomes-only case exactly as before.
        return uh_core::session_engine::headless::select_headless_terminal_result(messages);
    };
    let mut visible: Vec<AgentMessage> = messages[..=primary_index].to_vec();
    visible.extend(
        messages[primary_index + 1..]
            .iter()
            .filter(|message| {
                matches!(message, AgentMessage::Custom(custom) if custom.custom_type == COMPACTION_OUTCOME_CUSTOM_TYPE)
            })
            .cloned(),
    );
    uh_core::session_engine::headless::select_headless_terminal_result(&visible)
}

/// Admit prompts, stream json events when requested, and decide the exit code
/// from the headless terminal result plus the autonomous gate contract.
/// Shared by the real and faux paths. The turn-boundary compaction checks
/// (the overflow compact-and-retry arm and the threshold arm) run through
/// [`crate::print_boundary::TurnBoundary`] at every prompt's quiescent
/// boundaries. The autonomous continuation loop rides the agent's
/// natural-turn-end hook (the TS in-run shape: continuations churn inside
/// the one prompt wait with no run boundary between them); a held
/// threshold continuation drains through the boundary pair, and a stop
/// surfaces only through the headless exit contract (TS: no row, no
/// stream frame).
///
/// Once the prompts settle, the run waits for the session's wakes (a
/// background `bash()` that outlived its cell, the goal's backoff, a quota
/// park, a goal's wait on a command) and runs each as a turn through the same
/// boundaries. Each wait is bounded by `--background-wait-ms` and by the
/// autonomous run's deadline, except a goal's wait on a command, which has its
/// own window; the commands still alive at exit die with the kernel. A blocked
/// goal ends the run: nobody here can answer it.
pub(super) async fn run_prompts_and_emit(
    engine: &std::sync::Arc<uh_core::session_engine::engine::SessionEngine>,
    model: &Model,
    api_key: Option<String>,
    provider_target: &ProviderTargetSlot,
    options: &RunOptions,
) -> Result<i32, String> {
    let wake_limit = std::time::Duration::from_millis(
        options
            .config
            .background_wait_ms
            .unwrap_or(DEFAULT_BACKGROUND_WAIT_MS),
    );
    let json_mode = options.app_mode == AppMode::Json;
    let mut unsubscribe: Option<uh_agent::agent::Subscription> = None;
    if json_mode {
        if let Some(header) = session_header_json(engine).await {
            println!("{header}");
        }
        unsubscribe = Some(
            engine
                .session
                .agent()
                .subscribe(|event, _signal| {
                    Box::pin(async move {
                        if let Some(json) = agent_event_json(&event) {
                            println!("{json}");
                        }
                        Ok(())
                    })
                })
                .await,
        );
    }
    // The goal continuation surface (the #252 residue): the usage
    // accounting publishes `goal_update` frames, the in-loop hook runs an
    // active goal's continuations inside the same agent run (the TS
    // `getContinuationMessages` seam), and the driver drains the queued
    // turns (the budget-limit steer, the threshold-held continuation) as
    // this invocation's follow-up runs. Wired in every output mode — the
    // loop runs identically in text mode, only silently.
    let goal = std::sync::Arc::new(crate::print_goal::PrintGoalSurface::new(json_mode));
    goal.seed_publish_baseline(engine).await;
    let goal_accounting = goal.wire_accounting(engine, engine.session.agent()).await;
    // The autonomous run (the verifier/eval composition seam): the CLI
    // flags enable it, a no-flag session starts disabled and `/autonomous`
    // rewrites it live. Per-message accounting runs against the one shared
    // state, and the composed in-run continuation hook drives both the
    // CLI-flag run and the flipped session state (TS: the continuation rides
    // the agent loop's natural-turn-end hook, in-run).
    let autonomous = std::sync::Arc::new(match options.config.autonomous.as_ref() {
        Some(config) => HeadlessAutonomous::from_cli(config, &options.config.cwd),
        None => HeadlessAutonomous::disabled(&options.config.cwd),
    });
    let accounting = autonomous.wire_accounting(engine.session.agent()).await;
    // The composed natural-turn-end hook (TS `_getContinuationMessages`):
    // the goal arm first (exclusive priority), the autonomous arm on the
    // fall-through, the boundary gates shared (queued input, a requested
    // compaction, the threshold arm's held continuation).
    crate::print_autonomous::wire_continuation_hook(
        engine,
        engine.session.agent(),
        model,
        &goal,
        &autonomous,
    );
    let mut boundary = crate::print_boundary::TurnBoundary::new(json_mode).with_retry(
        crate::print_boundary::PrintRetry {
            cwd: options.config.cwd.clone(),
            agent_dir: options.config.agent_dir.clone(),
            provider_target: std::sync::Arc::clone(provider_target),
            failover: std::env::var_os("UNHARNESSED_FAUX_SCRIPT").is_none(),
            max_park: wake_limit,
        },
    );
    // The autonomous runtime state the session-command executor mutates —
    // the run's own shared state (the session always carries one, TS
    // `createAgentSession`), so `/autonomous` rewrites the state the hook,
    // the accounting, and the exit contract read.
    let autonomous_state = autonomous.state_handle();
    // A failed session command rejects the prompt wait (TS print-mode's
    // catch): the raw error prints to stderr and the run exits 1 without
    // the later prompts or the terminal selection.
    let mut command_failure: Option<String> = None;
    // The `@file` image attachments ride the initial prompt only (TS
    // `initialImages`); the later CLI messages stay text.
    'prompts: for (prompt, images) in options
        .initial_message
        .iter()
        .map(|prompt| (prompt, options.initial_images.clone()))
        .chain(options.messages.iter().map(|prompt| (prompt, Vec::new())))
    {
        // Session commands (TS `_normalizeSubmission`'s `sessionCommand`
        // arm) never reach the model loop: the pre-turn boundary stays
        // theirs to skip and the prompt's turn never exists.
        if let Some(command) = engine.session.classify_session_command(prompt) {
            let execution = crate::print_session_command::execute_prompt_session_command(
                engine,
                &goal,
                model,
                api_key.clone(),
                &autonomous_state,
                &command,
            )
            .await;
            if let Some(error) = execution.error {
                command_failure = Some(error);
                break 'prompts;
            }
            // A `/goal` start (or resume) scheduled its continuation as
            // queued session input: the prompt wait drains it inside the
            // same wait, as the queued turn with its action frames.
            if let Some(continuation) = execution.continuation_message {
                goal.run_session_command_continuation(
                    engine,
                    &mut boundary,
                    model,
                    api_key.clone(),
                    &continuation,
                )
                .await?;
            }
            // The same queue drain a settled turn gets: held continuations
            // and armed steers run as this prompt's follow-up turns.
            goal.drive_boundary(engine, &mut boundary, model, api_key.clone())
                .await?;
            continue;
        }
        // The pre-turn boundary (TS `_runPreTurnCompaction`, the full
        // `_checkCompaction` pass): a stale overflow error from a previous
        // run gets its recovery attempt, and a resumed context above the
        // reserve headroom compacts before the admitted prompt runs on the
        // compacted context.
        boundary
            .run_pre_turn(engine, model, api_key.clone())
            .await?;
        engine
            .session
            .prompt_with_images(
                prompt,
                images,
                uh_core::session_engine::PromptOptions::default(),
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
        engine.session.agent().wait_for_idle().await;
        settle_turn(
            engine,
            &mut boundary,
            &goal,
            &autonomous,
            model,
            api_key.clone(),
        )
        .await?;
    }
    // The idle wakes, each run as one more turn until none is left or a
    // wait runs out (UNHARNESSED_PLAN.md Q7). When the wait limit expires
    // with a handle still open, remember it: the exit is then bounded by
    // `--background-wait-ms`, not by that handle, and the user should see
    // why the run stopped before the command did.
    let mut wait_expired_with_background = false;
    if command_failure.is_none() {
        loop {
            // A finished goal ends the run: a completed one first stops the
            // commands it left running, so none of them wakes it again.
            if engine.stop_after_completed_goal().await
                || engine.goal_state().await.status == uh_types::goal::GoalStatus::Blocked
            {
                break;
            }
            let limit = autonomous
                .remaining_time()
                .await
                .map_or(wake_limit, |remaining| remaining.min(wake_limit));
            let Some(wake) = engine.next_wake(Some(limit)).await else {
                // `next_wake` only returns `None` early when nothing can wake
                // the session. With an open handle it returns `None` at the
                // limit instead, so a still-open handle here is exactly the
                // timeout case worth reporting.
                wait_expired_with_background = engine
                    .kernel_provisioner_weak()
                    .upgrade()
                    .and_then(|provisioner| provisioner.manager())
                    .is_some_and(|manager| manager.has_background_work());
                break;
            };
            boundary
                .run_pre_turn(engine, model, api_key.clone())
                .await?;
            match wake {
                uh_core::session_engine::wakes::Wake::BashDone(messages)
                | uh_core::session_engine::wakes::Wake::IpythonDone(messages) => {
                    engine.session.prompt_injected_messages(&messages).await
                }
                uh_core::session_engine::wakes::Wake::Marker(text) => {
                    engine
                        .session
                        .prompt(text, uh_core::session_engine::PromptOptions::default())
                        .await
                }
                uh_core::session_engine::wakes::Wake::GoalContinuation => {
                    let Some(message) = engine.take_owed_goal_continuation().await else {
                        continue;
                    };
                    engine.session.prompt_injected_message(&message).await
                }
            }
            .map_err(|error| format!("{error:#}"))?;
            engine.session.agent().wait_for_idle().await;
            settle_turn(
                engine,
                &mut boundary,
                &goal,
                &autonomous,
                model,
                api_key.clone(),
            )
            .await?;
        }
    }
    if wait_expired_with_background {
        eprintln!(
            "Background work was still running after {} ms; exiting now and stopping it with the kernel. Use --background-wait-ms <n> to wait longer.",
            wake_limit.as_millis()
        );
    }
    goal_accounting.unsubscribe().await;
    accounting.unsubscribe().await;
    if let Some(subscription) = unsubscribe {
        subscription.unsubscribe().await;
    }
    // The rejected prompt wait (TS print-mode's catch): print the raw
    // command error to stderr and exit 1 — no later prompts ran and the
    // terminal selection is skipped.
    if let Some(error) = command_failure {
        eprintln!("{error}");
        return Ok(1);
    }
    // The TS print-mode exit contract (modes/print-mode.ts): json mode
    // never derives the exit code from the terminal selection — the event
    // stream carries everything, and only the autonomous gates (or a thrown
    // error) exit non-zero. Text mode prints the primary message (an error
    // primary to stderr with exit 1, a settled answer to stdout) and the
    // trailing compaction-outcome disclosures to stderr. A run with no
    // terminal message — e.g. an overflow turn dropped by the
    // compact-and-retry recovery whose outcome row is the only surface —
    // prints nothing and leaves the exit code to the outcome rows.
    let mut exit_code = 0;
    if !json_mode {
        let state = engine.session.agent().state().await;
        let messages: Vec<uh_types::session::AgentMessage> = state
            .messages
            .iter()
            .filter_map(uh_core::session_engine::provider_adapter::agent_message_to_session)
            .collect();
        let result = select_print_terminal_result(&messages);
        if let Some(primary) = result.primary {
            if let Some(stderr) = primary.stderr_text(&mut exit_code) {
                eprintln!("{stderr}");
            } else if exit_code != 0 {
                // A failed slash-command result sets the exit code but
                // carries its explanation in `stdout_text`; stdout is
                // success-only, so without this the run exits 1 with no
                // output on either stream (e.g. a malformed `/goal
                // --budget`). Surface the content on stderr instead.
                let text = primary.stdout_text();
                eprintln!("{text}");
            }
            if exit_code == 0 {
                let text = primary.stdout_text();
                println!("{text}");
            }
        }
        for outcome in result.compaction_outcomes {
            eprintln!("{}", outcome.content);
            if outcome.outcome == "failed" {
                exit_code = 1;
            }
        }
    }
    // The TS print-mode autonomous contract applies to both output modes.
    let goal_blocked = engine.goal_state().await.status == uh_types::goal::GoalStatus::Blocked;
    if let Some(stderr) = autonomous.exit_stderr(goal_blocked).await {
        eprintln!("{stderr}");
        exit_code = 1;
    }
    Ok(exit_code)
}
