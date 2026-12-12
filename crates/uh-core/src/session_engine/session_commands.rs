//! Session slash-command execution: the daemon-side behavior behind
//! `/compact`. Port of
//! agent-session.ts `_executeSelectedSessionCommand` (the durable echo
//! row) and `_executeQueuedSessionCommand` (the per-command executors and
//! their result rows).
//!
//! The host runtime owns persistence of what this returns: the messages
//! (echo, result, status rows) and the compaction record. Errors carry the
//! exact TS message; the host renders the `Command failed: ...` result row.

use uh_types::session::CustomMessage;

use super::compact_session::CompactOutcome;
use super::engine::SessionEngine;
use super::messages::{
    SESSION_SLASH_COMMAND_CUSTOM_TYPE, SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE,
};
use super::slash_commands::SessionSlashCommand;

/// Inputs the host runtime supplies to one execution.
pub struct SessionCommandParams<'a> {
    /// The resolved model for summarizer calls.
    pub model: &'a uh_types::ai::Model,
    /// Resolved API key (None falls back to provider resolution).
    pub api_key: Option<String>,
}

/// A completed compaction to persist: the session record plus the
/// client-facing result.
#[derive(Debug, Clone)]
pub struct CompactionExecution {
    pub entry: uh_types::session::CompactionEntry,
    pub result: super::compaction_exec::CompactionResult,
    /// The post-compaction `ipython_state` notice row when a kernel was
    /// running (already durable; hosts broadcast its `message_start` /
    /// `message_end` pair).
    pub ipython_state: Option<CustomMessage>,
}

/// What one execution produced.
#[derive(Debug, Default)]
pub struct SessionCommandExecution {
    /// Durable custom messages in order: the command echo, then any result
    /// or status rows.
    pub messages: Vec<CustomMessage>,
    /// A compaction that ran (no result row: the TS `/compact` outcome is
    /// the compaction record itself).
    pub compaction: Option<CompactionExecution>,
    /// A compaction skipped (TS `CompactionSkippedError`): the message the
    /// wire `compaction_end` event carries so attached surfaces can warn
    /// (the durable transcript itself records nothing, matching the TS
    /// queued-command catch arm that returns silently).
    pub compaction_skipped: Option<&'static str>,
    /// `/compact` in agent-driven mode: the base summarizer did not run and the
    /// engine must admit the forced folding turn once the command's own rows
    /// are durable and the live context is synced (the run must not start
    /// before that sync, which would wipe its in-flight context).
    pub force_turn: bool,
    /// An injected custom row the follow-up turn runs on: the loop
    /// admission carries the row itself, so the
    /// transcript holds ONE representation of the turn (the custom row),
    /// like TS's prepared-turn primary record. It is NOT part of
    /// `messages` — the loop's `message_end` persists it once the turn
    /// is admitted.
    pub continuation_message: Option<CustomMessage>,
    /// The command failed: the TS error message. The failure result row
    /// (`Command failed: ...`) is already appended to `messages`.
    pub error: Option<String>,
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or_default(|duration| duration.as_millis() as u64)
}

/// The durable command echo row (`session_slash_command`). Public for the
/// host transports that emit the echo before execution (TS
/// `_executeSelectedSessionCommand` records it before the command runs).
#[must_use]
pub fn session_command_echo_row(command: &SessionSlashCommand) -> CustomMessage {
    CustomMessage {
        custom_type: SESSION_SLASH_COMMAND_CUSTOM_TYPE.to_string(),
        content: uh_types::ai::UserContent::Text(command.text.clone()),
        display: true,
        details: Some(command_details(command)),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The command description carried by echo and result rows.
fn command_details(command: &SessionSlashCommand) -> serde_json::Value {
    serde_json::json!({
        "command": {
            "name": command.name,
            "args": command.args,
            "text": command.text,
        }
    })
}

/// The durable result row (`session_slash_command_result`).
fn slash_command_result(
    command: &SessionSlashCommand,
    content: String,
    success: bool,
    severity: &'static str,
    error: Option<&str>,
    display: bool,
) -> CustomMessage {
    let mut details = command_details(command);
    details["success"] = serde_json::json!(success);
    details["severity"] = serde_json::json!(severity);
    if let Some(error) = error {
        details["error"] = serde_json::json!(error);
    }
    CustomMessage {
        custom_type: SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE.to_string(),
        content: uh_types::ai::UserContent::Text(content),
        display,
        details: Some(details),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// Execute one session command against the engine's session. The echo row
/// is durable whether the command succeeds or fails (TS
/// `_executeSelectedSessionCommand` appends it before execution); a failure
/// appends the `Command failed: ...` result row and reports `error`.
pub async fn execute_session_command(
    engine: &SessionEngine,
    params: &mut SessionCommandParams<'_>,
    command: &SessionSlashCommand,
) -> SessionCommandExecution {
    let mut execution = SessionCommandExecution::default();
    // TS `_appendDurableSessionCommandMessage` records the attempted
    // command BEFORE the queue runs it, so the command's own work (the
    // compaction branch) sees the echo row in the session branch.
    let echo = session_command_echo_row(command);
    execution.messages.push(echo.clone());
    if let Err(error) = persist_rows(engine, std::iter::once(&echo)).await {
        execution.error = Some(error);
        return execution;
    }
    let result = match command.name {
        "compact" => execute_compact(engine, params, command, &mut execution).await,
        other => Err(format!("Unknown session command: {other}")),
    };
    if let Err(message) = result {
        execution.messages.push(slash_command_result(
            command,
            format!("Command failed: {message}"),
            false,
            "error",
            Some(&message),
            true,
        ));
        execution.error = Some(message);
    }
    // The echo row is already durable (persisted ahead of the command);
    // the result and status rows follow in order.
    if let Err(error) = persist_rows(engine, execution.messages.iter().skip(1)).await {
        execution.error = Some(error);
    }
    sync_live_context(engine).await;
    // `/compact` in agent-driven mode: the folding turn is a real turn
    // (`context_compaction_request`), admitted only now that the command's rows
    // and the live context agree.
    if execution.force_turn {
        match engine.session.start_forced_compaction_turn().await {
            Ok(true) => {}
            Ok(false) => tracing::info!(
                event = "dynamic_compact_deferred",
                "the folding turn could not start (no agent-driven runtime, or a run \
                 already owns the turn); the next request carries the escalation seam"
            ),
            Err(error) => {
                let message = format!("Dynamic compaction turn failed to start: {error:#}");
                tracing::warn!(event = "dynamic_compact_failed", error = %error);
                execution.error = Some(message);
            }
        }
    }
    execution
}

/// The live agent context mirrors the durable rows (TS
/// `_appendDurableSessionCommandMessage` pushes each row onto
/// `agent.state.messages`, so the next admitted turn's request and every
/// state snapshot carry them). The post-execution rebuild is idempotent
/// for the compaction path, which rebuilds mid-execution, and normalizes
/// the command path's live context onto the durable one.
async fn sync_live_context(engine: &SessionEngine) {
    let session = engine.session.session_handle().clone();
    let rebuilt = {
        let session = session.lock().await;
        session.active_context().messages.clone()
    };
    // The raw session messages (not the LLM view): custom rows keep their
    // wire identity in the live context, like TS's state push.
    let loop_messages = super::compaction_arms::rebuilt_loop_messages_typed(rebuilt);
    engine.session.agent().set_messages(loop_messages).await;
}

/// `/compact`: summarize and cut, or skip silently (TS `CompactionSkippedError`).
///
/// With agent-driven compaction on it does NOT summarize: the base summarizer
/// would throw away the very refs the model folds, so the command becomes the
/// explicit trigger of the forced folding turn (the same
/// `context_compaction_request` row the automatic escalation issues). Without
/// agent-driven compaction nothing changes — that is the non-regression
/// guarantee.
async fn execute_compact(
    engine: &SessionEngine,
    params: &SessionCommandParams<'_>,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    if engine.session.agent_driven() {
        execution.messages.push(slash_command_result(
            command,
            "Dynamic compaction: asking the model to fold consumed ranges now \
             (agent-driven mode); the base summarizer did not run."
                .to_string(),
            true,
            "info",
            None,
            true,
        ));
        execution.force_turn = true;
        return Ok(());
    }
    let instructions = (!command.args.is_empty()).then_some(command.args.as_str());
    let outcome = engine
        .session
        .compact(instructions, params.model, params.api_key.clone(), None)
        .await
        .map_err(|error| format!("{error:#}"))?;
    match outcome {
        CompactOutcome::Skipped(message) => {
            execution.compaction_skipped = Some(message);
        }
        CompactOutcome::Ran(run) => {
            execution.compaction = Some(CompactionExecution {
                entry: run.entry,
                result: run.result,
                ipython_state: run.ipython_state,
            });
        }
    }
    Ok(())
}

/// The rows are durable in the session's own entry chain: the live
/// context rebuild and a later `/compact` see the same rows the host
/// runtime persists (TS pushes each row onto `agent.state.messages`).
async fn persist_rows<'a>(
    engine: &SessionEngine,
    messages: impl Iterator<Item = &'a CustomMessage>,
) -> Result<(), String> {
    let session = engine.session.session_handle().clone();
    let mut session = session.lock().await;
    for message in messages {
        session
            .append_custom_message(
                &message.custom_type,
                message.content.clone(),
                message.display,
                message.details.clone(),
            )
            .map_err(|error| error.to_string())?;
    }
    session.flush_now().map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(name: &'static str, args: &str) -> SessionSlashCommand {
        let text = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        SessionSlashCommand {
            name,
            args: args.to_string(),
            text,
        }
    }

    fn message_text(message: &CustomMessage) -> String {
        message.content.text()
    }

    #[test]
    fn echo_row_shape_matches_ts() {
        let echo = session_command_echo_row(&command("compact", "focus on tests"));
        assert_eq!(echo.custom_type, "session_slash_command");
        assert_eq!(message_text(&echo), "/compact focus on tests");
        assert!(echo.display);
        let details = echo.details.unwrap();
        assert_eq!(
            details["command"],
            serde_json::json!({
                "name": "compact",
                "args": "focus on tests",
                "text": "/compact focus on tests",
            })
        );
    }

    #[test]
    fn result_row_shape_matches_ts() {
        let result = slash_command_result(
            &command("compact", "focus"),
            "Compacted.".to_string(),
            true,
            "info",
            None,
            true,
        );
        assert_eq!(result.custom_type, "session_slash_command_result");
        assert_eq!(message_text(&result), "Compacted.");
        let details = result.details.unwrap();
        assert_eq!(details["success"], serde_json::json!(true));
        assert_eq!(details["severity"], serde_json::json!("info"));

        let failed = slash_command_result(
            &command("compact", ""),
            "Command failed: boom".to_string(),
            false,
            "error",
            Some("boom"),
            true,
        );
        assert_eq!(failed.details.unwrap()["error"], serde_json::json!("boom"));
    }
}
