//! Print-mode session slash-command execution: the print driver runs
//! `/compact` and `/autonomous` prompts through the uh-core session-command
//! executor (the same seam the daemon worker drives — no parallel
//! implementation) and streams the TS print-json shapes: the
//! `session_action_update` phase frames around the durable echo row, the
//! per-command events (`compaction_start`/`compaction_end`, the
//! `autonomous_status` row), the result rows, and the settled queue frame.
//!
//! TS ground truth (probed against the installed binary over the shared
//! faux-provider harness): session commands never reach the model loop —
//! `AgentSession._normalizeSubmission` classifies them before admission,
//! so `_runPreTurnCompaction` never fires for them and the prompt's turn
//! never exists. A failed command rejects the prompt wait: the print
//! run prints the raw error to stderr, exits 1, and never runs later
//! prompts (TS `runPrintMode`'s catch).

use std::sync::Arc;

use serde_json::json;
use uh_core::autonomous::AutonomousRuntimeState;
use uh_core::session_engine::engine::SessionEngine;
use uh_core::session_engine::session_commands::{
    execute_session_command, session_command_echo_row, SessionCommandExecution,
    SessionCommandParams,
};
use uh_core::session_engine::slash_commands::SessionSlashCommand;
use uh_types::ai::Model;

use crate::print_boundary::{compaction_end_success_event, compaction_end_unsuccessful_event};
use crate::print_surface::PrintSurface;

/// `/compact <args>`: the args are the summary-focus instructions (the
/// `customInstructions` field of both compaction events).
fn compact_custom_instructions(command: &SessionSlashCommand) -> Option<String> {
    let args = command.args.trim();
    (!args.is_empty()).then(|| args.to_string())
}

/// Execute one session command and stream its surface. The driver owns
/// the exit contract: the execution's `error` field carries the raw
/// failure (TS `promptAndWait` rejects with it — the print run prints it
/// to stderr, exits 1, and stops the prompt loop); the failure result row
/// is already durable and on the stream.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_prompt_session_command(
    engine: &Arc<SessionEngine>,
    surface: &Arc<PrintSurface>,
    model: &Model,
    api_key: Option<String>,
    autonomous: &Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
    command: &SessionSlashCommand,
) -> SessionCommandExecution {
    let started = std::time::Instant::now();
    tracing::info!(
        target: "harness.cli",
        event = "run_start",
        mode = "session_command",
        command = command.name,
    );
    // TS `_executeSelectedSessionCommand`: the action's `preparing` and
    // `running` phase frames bookend the durable echo row, and `/compact`'s
    // `compaction_start` goes out before the summarizer runs.
    surface.emit_command_phase("preparing", &command.text).await;
    surface.emit_command_phase("running", &command.text).await;
    surface.emit_row_pair(&session_command_echo_row(command));
    let is_compact = command.name == "compact";
    let custom_instructions = compact_custom_instructions(command);
    if is_compact {
        let mut event = json!({ "type": "compaction_start", "reason": "manual" });
        if let Some(instructions) = &custom_instructions {
            event["customInstructions"] = json!(instructions);
        }
        surface.emit_stream_event(&event);
    }
    // Take the autonomous state out under a short lock, run the executor
    // unlocked, then lock and write the result back (clone-in/clone-out).
    let mut autonomous_state = autonomous.lock().await.clone();
    let mut params = SessionCommandParams {
        model,
        api_key,
        autonomous: &mut autonomous_state,
    };
    let execution = execute_session_command(engine, &mut params, command).await;
    // Write the mutated state back.
    *autonomous.lock().await = autonomous_state;
    // `/compact`: the settled `compaction_end` precedes any failure result
    // row; a skip stays silent beyond the event (TS `CompactionSkippedError`
    // catch arm records nothing).
    if is_compact {
        if let Some(message) = execution
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.ipython_state.as_ref())
        {
            surface.emit_row_pair(message);
        }
        let end = if let Some(compaction) = execution.compaction.as_ref() {
            compaction_end_success_event(
                "manual",
                &compaction.result,
                &compaction.entry,
                false,
                custom_instructions.as_deref(),
            )
        } else if let Some(skipped) = execution.compaction_skipped {
            compaction_end_unsuccessful_event(
                "manual",
                skipped,
                Some("warning"),
                custom_instructions.as_deref(),
            )
        } else {
            let error = execution
                .error
                .as_deref()
                .unwrap_or("compaction did not run");
            compaction_end_unsuccessful_event(
                "manual",
                &format!("Compaction failed: {error}"),
                Some("error"),
                custom_instructions.as_deref(),
            )
        };
        surface.emit_stream_event(&end);
    }
    // The executor's first row is the echo (already streamed); the rest —
    // result rows, the `autonomous_status` row, the failure row — follow
    // in order.
    for row in execution.messages.iter().skip(1) {
        surface.emit_row_pair(row);
    }
    surface.emit_queue_idle().await;
    tracing::info!(
        target: "harness.cli",
        event = "run_end",
        mode = "session_command",
        command = command.name,
        duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        exit_code = i32::from(execution.error.is_some()),
        error = execution.error.as_deref().unwrap_or("-"),
    );
    execution
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::print_surface::PrintSurface;
    use serde_json::{json, Value};
    use uh_core::session_engine::slash_commands::{parse_session_command, SlashCommandRegistry};

    /// One test at a time over the global faux registry (the same contract
    /// `print_boundary` tests hold).
    static FAUX_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    type Frames = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

    fn capture_sink() -> (Frames, crate::print_surface::EventSink) {
        let frames: Frames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: crate::print_surface::EventSink = {
            let frames = Arc::clone(&frames);
            Arc::new(move |event: &Value| {
                frames.lock().unwrap().push(event.clone());
            })
        };
        (frames, sink)
    }

    /// The captured stream's compact event trace: one line per event with
    /// the kind and the distinguishing fields (the frame phases, the row
    /// types, the compaction outcome).
    fn trace(frames: &Frames) -> Vec<String> {
        frames
            .lock()
            .unwrap()
            .iter()
            .map(|event| match event["type"].as_str().unwrap_or_default() {
                "session_action_update" => {
                    let actions = &event["actions"];
                    let active = &actions["active"];
                    if active.is_null() {
                        format!(
                            "sau:idle:{}",
                            actions["queuedCount"].as_u64().unwrap_or_default()
                        )
                    } else {
                        format!(
                            "sau:{}:{}",
                            active["kind"].as_str().unwrap_or_default(),
                            active["phase"].as_str().unwrap_or_default()
                        )
                    }
                }
                "message_start" | "message_end" => format!(
                    "{}:{}",
                    event["type"].as_str().unwrap(),
                    event["message"]["customType"].as_str().unwrap_or("message")
                ),
                "compaction_start" => "compaction_start:manual".to_string(),
                "compaction_end" => {
                    if event.get("result").is_some() {
                        "compaction_end:manual:success".to_string()
                    } else {
                        format!(
                            "compaction_end:manual:{}",
                            event["errorSeverity"].as_str().unwrap_or_default()
                        )
                    }
                }
                other => other.to_string(),
            })
            .collect()
    }

    /// One durable transcript row as (customType, text head).
    async fn custom_rows(engine: &Arc<SessionEngine>) -> Vec<(String, String)> {
        engine
            .session
            .entries()
            .await
            .into_iter()
            .filter_map(|entry| match entry {
                uh_types::session::FileEntry::CustomMessage { payload, .. } => Some((
                    payload.custom_type.clone(),
                    match &payload.content {
                        uh_types::ai::UserContent::Text(text) => text.clone(),
                        uh_types::ai::UserContent::Blocks(_) => String::new(),
                    },
                )),
                _ => None,
            })
            .collect()
    }

    struct Bed {
        engine: Arc<SessionEngine>,
        model: Model,
        surface: Arc<PrintSurface>,
        autonomous: Arc<tokio::sync::Mutex<AutonomousRuntimeState>>,
        frames: Frames,
        _dir: tempfile::TempDir,
    }

    /// The faux engine bed: a persisted session over its own tempdir, the
    /// wired surface with a capture sink, and the default autonomous state.
    async fn bed(script: Value) -> Bed {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(agent_dir.join("settings.json"), json!({}).to_string()).unwrap();
        let parsed = uh_ai::faux::script::parse_faux_script(&script).unwrap();
        let registration =
            uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
                models: Some(vec![parsed.model.clone()]),
                ..Default::default()
            });
        registration.set_responses(parsed.responses);
        registration.set_repeat_last_response(parsed.repeat_last_response);
        let model = registration.get_model();
        let stream_fn =
            uh_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
        let agent_model: uh_agent::types::Model =
            serde_json::from_value(serde_json::to_value(&model).unwrap()).unwrap();
        let session_manager = uh_core::session::manager::SessionManager::persisted(
            dir.path(),
            &dir.path().join("sessions"),
        );
        let engine = Arc::new(
            uh_core::session_engine::engine::create_session(
                uh_core::session_engine::engine::SessionEngineConfig {
                    cwd: dir.path().to_path_buf(),
                    agent_dir,
                    mcp_manager: None,
                    model: Some(agent_model),
                    thinking_level: None,
                    stream_fn: Some(stream_fn),
                    tools: Vec::new(),
                    custom_system_prompt: None,
                    prompt_guidelines: Vec::new(),
                    session_manager: Some(session_manager),
                    additional_skill_paths: Vec::new(),
                    additional_prompt_paths: Vec::new(),
                    extra_builtin_skill_overrides: Vec::new(),
                    model_info: Some(model.clone()),
                    prewarm_ipython_kernel: None,
                    queued_steering_probe: None,
                    image_model_router: None,
                },
            )
            .await
            .unwrap(),
        );
        let (frames, sink) = capture_sink();
        let surface = Arc::new(PrintSurface::with_sink(true, sink));
        let run = crate::headless_autonomous::HeadlessAutonomous::disabled(dir.path());
        let autonomous = run.state_handle();
        Bed {
            engine,
            model,
            surface,
            autonomous,
            frames,
            _dir: dir,
        }
    }

    fn command(text: &str) -> SessionSlashCommand {
        let registry = SlashCommandRegistry::builtin();
        parse_session_command(&registry, text).expect("the test text is a session command")
    }

    /// The driver's session-command branch (`print_runtime`'s loop body).
    async fn run_command(bed: &Bed, text: &str) -> Option<String> {
        let execution = execute_prompt_session_command(
            &bed.engine,
            &bed.surface,
            &bed.model,
            None,
            &bed.autonomous,
            &command(text),
        )
        .await;
        execution.error
    }

    fn script(responses: &Value) -> Value {
        json!({
            "engine": "faux",
            "modelId": "faux-1",
            "modelName": "Faux Model",
            "reasoning": false,
            "contextWindow": 128_000,
            "responses": responses,
        })
    }

    #[tokio::test]
    async fn compact_skip_warns_without_a_row() {
        let _guard = FAUX_TEST_LOCK.lock().await;
        let test = bed(script(&json!([]))).await;
        assert_eq!(run_command(&test, "/compact").await, None);
        // A skip records nothing beyond the echo (TS CompactionSkippedError
        // catch arm) and the end event carries the warning.
        assert_eq!(
            trace(&test.frames),
            vec![
                "sau:session_command:preparing",
                "sau:session_command:running",
                "message_start:session_slash_command",
                "message_end:session_slash_command",
                "compaction_start:manual",
                "compaction_end:manual:warning",
                "sau:idle:0",
            ]
        );
        assert_eq!(
            custom_rows(&test.engine).await,
            vec![("session_slash_command".to_string(), "/compact".to_string())]
        );
    }
}
