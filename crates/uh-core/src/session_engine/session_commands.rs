//! Session slash-command execution: the daemon-side behavior behind
//! `/compact`, and the user-facing dynamic-compaction surface (`/context`,
//! `/decompress`). Port of
//! agent-session.ts `_executeSelectedSessionCommand` (the durable echo
//! row) and `_executeQueuedSessionCommand` (the per-command executors and
//! their result rows).
//!
//! The host runtime owns persistence of what this returns: the messages
//! (echo, result, status rows) and the compaction record. Errors carry the
//! exact TS message; the host renders the `Command failed: ...` result row.
//!
//! # Failure list (written BEFORE the code; one check per family)
//!
//! Registration:
//! 1. `/context` or `/decompress` is not a session command, so it goes to the
//!    model as a prompt instead of running here;
//! 2. the TUI's command menu does not offer them, or offers them with no
//!    words for what they take.
//!
//! `/context`:
//! 3. it computes its own numbers and they diverge from `acp_status` for the
//!    same state (two truths);
//! 4. it reports a block whose coverage is not served on this branch, or
//!    counts a block that masks nothing;
//! 5. it shows a nudge band when none is computable (no window, agent-driven
//!    off), or a percentage in place of the band;
//! 6. agent-driven compaction off: it fabricates an empty state instead of
//!    saying the state does not exist;
//! 7. its result row is served to the model (a user-facing percentage leaking
//!    into a prompt layer).
//!
//! `/decompress`:
//! 8. no argument: it writes nothing and names what it takes instead of
//!    silently expanding the last block;
//! 9. an argument that is neither `bN` nor `mNNNNN` is taken for a block id;
//! 10. an unknown block id crashes the command instead of appending a named
//!     `Command failed:` row;
//! 11. an already-expanded block is reported as an error (it is a no-op
//!     success) or written a second time;
//! 12. two ids where one is unknown: the valid one is expanded anyway (a
//!     second unfold path, a partial write);
//! 13. a ref (`m00123`) does not work although the tool takes it;
//! 14. after the unfold the live loop still serves the folded context.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use uh_types::session::CustomMessage;

use super::compact_session::acp::{acp_decompress, acp_status, AcpRuntime};
use super::compact_session::nudge;
use super::compact_session::nudge::ForcedTurnStart;
use super::compact_session::CompactOutcome;
use super::compaction::estimate_tokens;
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
        "context" => execute_context(engine, command, &mut execution).await,
        "credits" => execute_credits(command, &mut execution).await,
        "decompress" => execute_decompress(engine, command, &mut execution).await,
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
    // and the live context agree. Its receipt is written AFTER the attempt and
    // says what actually happened: the command used to promise "asking the
    // model to fold" before it knew whether the turn could start at all, and
    // even when the prompt failed.
    if execution.force_turn {
        let receipt = match engine.session.start_forced_compaction_turn().await {
            Ok(ForcedTurnStart::Ran) => slash_command_result(
                command,
                "Dynamic compaction: the folding turn ran (agent-driven mode); the base \
                 summarizer did not run."
                    .to_string(),
                true,
                "info",
                None,
                true,
            ),
            Ok(ForcedTurnStart::NotAgentDriven | ForcedTurnStart::RunInFlight) => {
                // No turn started, so no fold happened and nothing was spent:
                // the band stays available for the automatic escalation.
                tracing::info!(
                    event = "dynamic_compact_deferred",
                    "the folding turn could not start; nothing was folded and the \
                     escalation is not consumed"
                );
                slash_command_result(
                    command,
                    "Dynamic compaction: the folding turn did NOT start (a run already \
                     owns the turn). Nothing was folded and nothing was consumed; the \
                     automatic escalation still applies to this band."
                        .to_string(),
                    false,
                    "info",
                    None,
                    true,
                )
            }
            Err(error) => {
                let message = format!("Dynamic compaction turn failed to start: {error:#}");
                tracing::warn!(event = "dynamic_compact_failed", error = %error);
                execution.error = Some(message.clone());
                slash_command_result(command, message, false, "error", None, true)
            }
        };
        // The row is durable like every other command row, and it lands AFTER
        // the folding turn's own rows: a receipt that claims a fold comes after
        // the turn it describes, never before.
        if let Err(error) = persist_rows(engine, std::iter::once(&receipt)).await {
            execution.error = Some(error);
        }
        execution.messages.push(receipt);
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
        // No receipt here: it is written after the forced turn, once the engine
        // knows whether that turn started (see `execute_session_command`).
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

/// The agent-driven runtime, or the reason this surface does not exist for
/// the session. `/context` and `/decompress` are the user's readout and
/// controls over the dynamic compaction state: with `compaction.agentDriven`
/// off that state (and the journal it reads) is not there, so pretending it
/// is would be a lie the user cannot check.
fn acp_runtime(engine: &SessionEngine) -> Result<std::sync::Arc<AcpRuntime>, String> {
    engine.session.acp.clone().ok_or_else(|| {
        "dynamic compaction is off (compaction.agentDriven is not enabled), so there \
         is no block journal to report or unfold"
            .to_string()
    })
}

/// `/context`: the user's readout of the dynamic compaction state. The shared
/// numbers come from [`acp_status`] itself (one computation, so the command and
/// the model's tool can never disagree); the block detail and the nudge band
/// are added around them.
///
/// The band is shown only when it is computable and honest: the runtime's raw
/// window and the served estimate feed the same [`nudge::band_for`] the turn
/// boundary uses. The *percentage of the window* the command may show is
/// user-facing only: the result row is a `session_slash_command_result`, which
/// [`super::messages::is_context_message`] never serves to the model, so it can
/// never reach a prompt layer.
/// `/credits`: the removed allowance, read from the server once. The read is a
/// blocking request, so it runs off the async workers; a launch without a
/// removed credential, or without a network, says so in the row instead of
/// failing the turn.
async fn execute_credits(
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let read = tokio::task::spawn_blocking(crate::removed::me::fetch).await;
    let (text, severity) = match read {
        Ok(Ok(usage)) => (usage.lines().join("\n"), "info"),
        Ok(Err(message)) => (message, "error"),
        Err(error) => (format!("Reading the removed allowance failed: {error}"), "error"),
    };
    execution.messages.push(slash_command_result(
        command,
        text,
        severity == "info",
        severity,
        (severity == "error").then_some("credits unavailable"),
        true,
    ));
    Ok(())
}

async fn execute_context(
    engine: &SessionEngine,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let runtime = acp_runtime(engine)?;
    let session = runtime.session.lock().await;
    let mut text = acp_status(&runtime, &session);
    let context = session.active_context();
    // Active blocks, in block-id order: the refs their coverage still hides on
    // this branch, and the tokens those rows carry. Read from the served
    // context (the same walk `acp_status` counts), never from a side store.
    let mut blocks: BTreeMap<&str, (Vec<&str>, u64)> = BTreeMap::new();
    for row in &context.folded {
        let entry = blocks.entry(row.block_id.as_str()).or_default();
        if let Some(reference) = row.reference.as_deref() {
            entry.0.push(reference);
        }
        entry.1 += estimate_tokens(&row.message);
    }
    // The journal's own words for each block: its topic and a preview of the
    // summary the rebuild serves in the block's place. The originals are in
    // the session; this is what the user sees without opening it.
    let summaries: BTreeMap<String, (String, String)> =
        crate::context::BlockJournal::scan(session.retained_entries()).map_or_else(
            |_| BTreeMap::new(),
            |journal| {
                journal
                    .blocks()
                    .iter()
                    .map(|block| {
                        (
                            block.block.block_id.clone(),
                            (block.block.topic.clone(), block.block.summary.clone()),
                        )
                    })
                    .collect()
            },
        );
    let estimate = super::compaction::estimate_context_tokens(&context.messages).tokens;
    drop(session);
    text.push_str("\nactive blocks:");
    if blocks.is_empty() {
        text.push_str(" (none)");
    } else {
        for (block_id, (references, tokens)) in &blocks {
            // The very header the rebuild serves for this block: the screen
            // and the model name the coverage the same way.
            let header = crate::context::fold_header(
                block_id,
                &references
                    .iter()
                    .map(|r| (*r).to_string())
                    .collect::<Vec<_>>(),
            );
            let _ = write!(
                text,
                "\n- {header} ({} entr{}, ~{tokens} tokens saved)",
                references.len(),
                if references.len() == 1 { "y" } else { "ies" },
            );
            if let Some((topic, summary)) = summaries.get(*block_id) {
                if !topic.is_empty() {
                    let _ = write!(text, " — {topic}:");
                }
                let _ = write!(text, " {}", summary_preview(summary));
            }
        }
    }
    match nudge::band_for(estimate, runtime.window) {
        Some(band) => {
            let _ = write!(
                text,
                "\nnudge: {} band (from {}% of the window) — the next request asks \
                 the model to fold",
                match band {
                    nudge::NudgeBand::EarlyGrowth => "early-growth",
                    nudge::NudgeBand::Eager => "eager",
                },
                (band.ratio() * 100.0) as u64,
            );
        }
        None => text.push_str("\nnudge: none (below the early-growth band)"),
    }
    execution.messages.push(slash_command_result(
        command, text, true, "info", None, true,
    ));
    Ok(())
}

/// The first words of a block's summary, on one line: enough for the user to
/// recognize what a block holds without dumping a summary the size of a page.
fn summary_preview(summary: &str) -> String {
    const MOST: usize = 160;
    let one_line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= MOST {
        return one_line;
    }
    let kept: String = one_line.chars().take(MOST).collect();
    format!("{kept}…")
}

/// `/decompress <blockId|mNNNNN>...`: unfold blocks, or restore one entry, by
/// the SAME executor the `decompress` tool uses. There is one unfold path, so
/// there is one truth: the tool's resolve-before-write, atomicity, already-
/// expanded no-op and named unknown-id error are all inherited, not re-derived.
async fn execute_decompress(
    engine: &SessionEngine,
    command: &SessionSlashCommand,
    execution: &mut SessionCommandExecution,
) -> Result<(), String> {
    let mut block_ids: Vec<String> = Vec::new();
    let mut refs: Vec<String> = Vec::new();
    for token in command.args.split([',', ' ', '\t', '\n', '\r']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if token.starts_with('b') {
            block_ids.push(token.to_string());
        } else if token.starts_with('m') {
            refs.push(token.to_string());
        } else {
            return Err(format!(
                "`/decompress` takes block ids (`b3`) or entry refs (`m00123`), not `{token}`"
            ));
        }
    }
    if block_ids.is_empty() && refs.is_empty() {
        return Err("`/decompress` needs a block id (`b3`) or an entry ref (`m00123`)".to_string());
    }
    let runtime = acp_runtime(engine)?;
    let text = acp_decompress(&runtime, &block_ids, &refs, None)
        .await
        .map_err(|error| format!("{error:#}"))?;
    execution.messages.push(slash_command_result(
        command, text, true, "info", None, true,
    ));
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
