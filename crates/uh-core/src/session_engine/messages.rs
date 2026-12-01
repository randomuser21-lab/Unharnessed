//! LLM-facing message conversion. Port of convertToLlm and the message
//! presentation constants in core/messages.ts.

use std::fmt::Write as _;
use uh_types::ai::{TextContent, UserContent, UserContentBlock, UserMessage};
use uh_types::session::AgentMessage;

pub const COMPACTION_SUMMARY_PREFIX: &str = "[compaction-summary]\n\nThe conversation history before this point was compacted into the following summary.\nThe retained messages below are authoritative; this summary may lag behind them.\n\n<summary>\n";
pub const COMPACTION_SUMMARY_SUFFIX: &str = "\n</summary>";

pub use uh_types::slash_commands::{
    SESSION_SLASH_COMMAND_CUSTOM_TYPE, SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE,
};
pub const COMPACTION_OUTCOME_CUSTOM_TYPE: &str = "compaction_outcome";
/// Refinement outcome rows persisted by earlier builds (the removed
/// `/refine`): still dropped from model context when such a session resumes.
pub const REFINEMENT_OUTCOME_CUSTOM_TYPE: &str = "refinement_outcome";
/// The durable single-row disclosure of one provider-retry episode
/// (SANCTIONED DIVERGENCE from TS, operator ruling 2026-09-23: the TS chat
/// leaves one error row per failed attempt, which a 429-storm turned into
/// chat spam): a `provider_retry_outcome` custom message carrying the one
/// resolved/terminal row of the whole episode, with
/// `{success, attempts, finalError}` details. Like the compaction outcome
/// it is a user-facing disclosure, never model context — `convert_to_llm`
/// drops it.
pub const PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE: &str = "provider_retry_outcome";
/// TS `ASYNC_BASH_COMPLETION_CUSTOM_TYPE`: the durable row a detached
/// kernel bash completion admits as the woken turn's injected prompt.
pub const ASYNC_BASH_COMPLETION_CUSTOM_TYPE: &str = "async_bash_completion";
/// Durable row for a finished detached `ipython` cell.
pub const IPYTHON_DONE_CUSTOM_TYPE: &str = "ipython_done";
/// TS `ASYNC_BASH_COMPLETION_PREVIEW_LABEL`: the queue-strip label the
/// notice's queued row carries (the TUI renders it with its own label,
/// no lane prefix).
pub const ASYNC_BASH_COMPLETION_PREVIEW_LABEL: &str = "Background command finished";
/// The row the agent loop adds when the provider cut a response at the
/// output limit: the model reads it as the user's turn and goes on.
pub const OUTPUT_LIMIT_CUSTOM_TYPE: &str = "output_limit";

/// Why an unsuccessful compaction ran (TS `CompactionOutcomeReason`): the
/// automatic threshold trigger or the overflow recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOutcomeReason {
    /// The context crossed the auto-compaction threshold.
    Threshold,
    /// A context-overflow recovery attempt.
    Overflow,
}

impl CompactionOutcomeReason {
    /// The wire `reason` string: the outcome row's `details.reason` and the
    /// `compaction_end` event's `reason`.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::Threshold => "threshold",
            Self::Overflow => "overflow",
        }
    }
}

/// How an unsuccessful compaction ended (TS `CompactionOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOutcomeKind {
    /// Nothing to summarize (TS `CompactionSkippedError`).
    Skipped,
    /// Aborted mid-run.
    Cancelled,
    /// The summarization failed.
    Failed,
}

impl CompactionOutcomeKind {
    /// The wire `outcome` string: the outcome row's `details.outcome`.
    #[must_use]
    pub fn wire(self) -> &'static str {
        match self {
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

pub(crate) fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// The resolved-line text of a retry episode that recovered: the last
/// error plus how many retries it took. This is the ONE line the episode
/// leaves in the chat (live and rebuilt), replacing the per-attempt error
/// rows TS keeps.
#[must_use]
pub fn provider_retry_recovered_text(attempts: u32, last_error: &str) -> String {
    format!("Recovered after {attempts} retries: {last_error}")
}

/// The terminal-line text of a retry episode that gave up: the same text
/// the TS `auto_retry_end` live row carries, so the durable row and the
/// live one read identically. A zero-attempt failure (the
/// failure-scoped disclosure of a permanent classification on the first
/// attempt) never retried, so it reads as the plain provider failure it
/// is — TS never emits this shape (that omission is the silent empty
/// message the disclosure now covers).
#[must_use]
pub fn provider_retry_exhausted_text(attempts: u32, final_error: &str) -> String {
    if attempts == 0 {
        format!("\u{26a0} Error: {final_error}")
    } else {
        format!("\u{26a0} Error: Retry failed after {attempts} attempts: {final_error}")
    }
}

/// The durable disclosure row of one provider-retry episode (see
/// [`PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE`]): `content` carries the row text
/// the chat renders, `details` the structured verdict.
#[must_use]
pub fn create_provider_retry_outcome_message(
    success: bool,
    attempts: u32,
    error: &str,
) -> uh_types::session::CustomMessage {
    let content = if success {
        provider_retry_recovered_text(attempts, error)
    } else {
        provider_retry_exhausted_text(attempts, error)
    };
    uh_types::session::CustomMessage {
        custom_type: PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(serde_json::json!({
            "success": success,
            "attempts": attempts,
            "finalError": error,
        })),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The durable disclosure row for an unsuccessful compaction (TS
/// `createCompactionOutcomeMessage`): a `compaction_outcome` custom message
/// carrying the outcome message and `{reason, outcome}` details. It is a
/// user-facing disclosure, never model context — `convert_to_llm` drops it,
/// so the KV-cacheable prefix is unaffected.
#[must_use]
pub fn create_compaction_outcome_message(
    content: &str,
    reason: CompactionOutcomeReason,
    outcome: CompactionOutcomeKind,
) -> uh_types::session::CustomMessage {
    uh_types::session::CustomMessage {
        custom_type: COMPACTION_OUTCOME_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content.to_string()),
        display: true,
        details: Some(serde_json::json!({
            "reason": reason.wire(),
            "outcome": outcome.wire(),
        })),
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// The detached kernel bash completion notice (TS
/// `createAsyncBashCompletionMessage`): an `async_bash_completion`
/// custom message carrying `[bash-done pid:N exit:M]` plus the
/// JSON-encoded command, with the completion's `{pid, command,
/// exitCode}` in details. The `bash.completed` host handler
/// (`session_engine::wakes`) queues the row as the woken turn's injected
/// prompt (the turn runs on the row, so the transcript renders the
/// bash-done component); a later kernel read that reaches the model
/// first withdraws it through its details (`bash.consumed`).
#[must_use]
pub fn create_async_bash_completion_message(
    pid: u32,
    command: &str,
    exit_code: i64,
    timestamp: u64,
) -> uh_types::session::CustomMessage {
    // TS `JSON.stringify(details.command)`: the quoted, escaped command.
    let encoded_command = serde_json::to_string(command).unwrap_or_default();
    let content = format!("[bash-done pid:{pid} exit:{exit_code}]\n\nCommand: {encoded_command}");
    uh_types::session::CustomMessage {
        custom_type: ASYNC_BASH_COMPLETION_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(serde_json::json!({
            "pid": pid,
            "command": command,
            "exitCode": exit_code,
        })),
        timestamp,
        rest: serde_json::Map::default(),
    }
}

/// The finished detached `ipython` cell notice. It is a custom row injected
/// as a user turn to the provider (like `async_bash_completion`), but the TUI
/// renders it as a system notice rather than a user message.
#[must_use]
pub fn create_async_ipython_completion_message(
    notice: &super::ipython_jobs::JobNotice,
    timestamp: u64,
) -> uh_types::session::CustomMessage {
    let status = notice.outcome.state.as_str();
    let content = format!(
        "[ipython-done {}] status={status}\n\n{}",
        notice.handle, notice.outcome.summary
    );
    uh_types::session::CustomMessage {
        custom_type: IPYTHON_DONE_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(content),
        display: true,
        details: Some(serde_json::json!({
            "handle": notice.handle,
            "status": status,
            "durationMs": notice.outcome.duration_ms,
            "outputPath": notice.outcome.output_path,
        })),
        timestamp,
        rest: serde_json::Map::default(),
    }
}

/// The kernel stopped the command because it still ran after its `bash()`
/// timeout (`timeoutSeconds` on `bash.completed`): the notice says so, or
/// the model would only see a signal's exit code.
pub fn mark_async_bash_timeout(
    message: &mut uh_types::session::CustomMessage,
    timeout_seconds: f64,
) {
    if let UserContent::Text(content) = &mut message.content {
        let _ = write!(
            content,
            "\n\nKilled: still running after its {timeout_seconds} s timeout."
        );
    }
    if let Some(details) = message
        .details
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    {
        details.insert(
            "timeoutSeconds".to_string(),
            serde_json::json!(timeout_seconds),
        );
    }
}

/// The row that asks the model to go on after the provider cut its
/// response at the output limit (see [`OUTPUT_LIMIT_CUSTOM_TYPE`]).
#[must_use]
pub fn create_output_limit_message() -> uh_types::session::CustomMessage {
    uh_types::session::CustomMessage {
        custom_type: OUTPUT_LIMIT_CUSTOM_TYPE.to_string(),
        content: UserContent::Text(
            "Your response hit the output limit and was cut off. Continue from where it stopped; break the remaining work into smaller steps."
                .to_string(),
        ),
        display: true,
        details: None,
        timestamp: now_millis(),
        rest: serde_json::Map::default(),
    }
}

/// Bash output rendered as a fenced block with a fence longer than any
/// backtick run inside the output.
fn bash_output_to_text(
    output: &str,
    exit_code: Option<i64>,
    cancelled: bool,
    truncated: bool,
    full_output_path: Option<&str>,
) -> String {
    let mut text = String::new();
    if output.is_empty() {
        text.push_str("(no output)");
    } else {
        let longest = output
            .match_indices('`')
            .fold(0usize, |longest, (index, _)| {
                let mut run = 0usize;
                let mut chars = output[index..].chars();
                while chars.next() == Some('`') {
                    run += 1;
                }
                run.max(longest)
            });
        let fence = "`".repeat(longest.max(3).max(longest + 1));
        text.push_str(&fence);
        text.push('\n');
        text.push_str(output);
        text.push('\n');
        text.push_str(&fence);
    }
    if cancelled {
        text.push_str("\n\n(command cancelled)");
    } else if let Some(code) = exit_code {
        if code != 0 {
            let _ = write!(text, "\n\nCommand exited with code {code}");
        }
    }
    if truncated {
        match full_output_path {
            Some(path) => {
                let _ = write!(text, "\n\n[Output truncated. Full output: {path}]");
            }
            None => text.push_str("\n\n[Output truncated.]"),
        }
    }
    text
}

/// Bash execution as user-facing text for LLM context.
#[must_use]
pub fn bash_execution_to_text(message: &uh_types::session::BashExecutionMessage) -> String {
    format!(
        "Ran `{}`\n{}",
        message.command,
        bash_output_to_text(
            &message.output,
            message.exit_code,
            message.cancelled,
            message.truncated,
            message.full_output_path.as_deref(),
        )
    )
}

fn text_block(text: String) -> UserContentBlock {
    UserContentBlock::Text(TextContent {
        text,
        text_signature: None,
        rest: serde_json::Map::default(),
    })
}

/// How many of the most recent tool-result pairs keep their full content;
/// older tool results collapse to a [`cleared_tool_result_marker`].
const KEPT_TOOL_RESULT_PAIRS: usize = 3;

/// The placeholder a cleared tool result carries in model context: the tool
/// name and the file path it acted on (empty when the call named none).
fn cleared_tool_result_marker(tool_name: &str, path: &str) -> String {
    format!("[tool result cleared: {tool_name} {path}]")
}

/// The file path a tool call acted on, read from its `path` argument.
fn tool_call_path(call: &uh_types::ai::ToolCall) -> String {
    call.arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// The LLM message view of session messages: session-only roles become user
/// text turns; bookkeeping custom types drop out entirely. Tool results older
/// than the last [`KEPT_TOOL_RESULT_PAIRS`] pairs collapse to a
/// [`cleared_tool_result_marker`], keeping the recent tool output intact.
#[must_use]
pub fn convert_to_llm(messages: &[AgentMessage]) -> Vec<AgentMessage> {
    // How many tool results to keep whole: the newest
    // `KEPT_TOOL_RESULT_PAIRS`; the rest clear. The common case (a handful
    // of results) allocates nothing: the call-id -> path map is built only
    // when a result is actually cleared.
    let total_tool_results = messages
        .iter()
        .filter(|message| matches!(message, AgentMessage::ToolResult(_)))
        .count();
    let cleared_tool_results = total_tool_results.saturating_sub(KEPT_TOOL_RESULT_PAIRS);
    let call_paths = if cleared_tool_results == 0 {
        std::collections::HashMap::new()
    } else {
        let mut paths = std::collections::HashMap::new();
        for message in messages {
            if let AgentMessage::Assistant(assistant) = message {
                for block in &assistant.content {
                    if let uh_types::ai::AssistantContentBlock::ToolCall(call) = block {
                        paths.insert(call.id.clone(), tool_call_path(call));
                    }
                }
            }
        }
        paths
    };
    let mut tool_result_seen = 0usize;
    let mut out = Vec::new();
    for message in messages {
        let converted = match message {
            AgentMessage::BashExecution(bash) => {
                if bash.exclude_from_context.unwrap_or(false) {
                    continue;
                }
                AgentMessage::User(UserMessage {
                    content: UserContent::Blocks(vec![text_block(bash_execution_to_text(bash))]),
                    timestamp: bash.timestamp,
                    rest: serde_json::Map::default(),
                })
            }
            AgentMessage::Custom(custom) => {
                if matches!(
                    custom.custom_type.as_str(),
                    SESSION_SLASH_COMMAND_CUSTOM_TYPE
                        | SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE
                        | COMPACTION_OUTCOME_CUSTOM_TYPE
                        | REFINEMENT_OUTCOME_CUSTOM_TYPE
                        | PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE
                ) {
                    continue;
                }
                // TS wraps a string content into a text-part array and
                // passes block content through (the request's cacheable
                // shape is the array either way).
                let content = match custom.content.clone() {
                    UserContent::Text(text) => UserContent::Blocks(vec![text_block(text)]),
                    blocks @ UserContent::Blocks(_) => blocks,
                };
                AgentMessage::User(UserMessage {
                    content,
                    timestamp: custom.timestamp,
                    rest: serde_json::Map::default(),
                })
            }
            AgentMessage::CompactionSummary(summary) => AgentMessage::User(UserMessage {
                content: UserContent::Blocks(vec![text_block(format!(
                    "{COMPACTION_SUMMARY_PREFIX}{}{COMPACTION_SUMMARY_SUFFIX}",
                    summary.summary
                ))]),
                timestamp: summary.timestamp,
                rest: serde_json::Map::default(),
            }),
            AgentMessage::ToolResult(result) => {
                let index = tool_result_seen;
                tool_result_seen += 1;
                if index < cleared_tool_results {
                    let path = call_paths
                        .get(&result.tool_call_id)
                        .cloned()
                        .unwrap_or_default();
                    let marker = cleared_tool_result_marker(&result.tool_name, &path);
                    AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
                        content: vec![text_block(marker)],
                        ..result.clone()
                    })
                } else {
                    message.clone()
                }
            }
            AgentMessage::User(_) | AgentMessage::Assistant(_) => message.clone(),
        };
        out.push(converted);
    }
    out
}

/// The loop-boundary LLM conversion wired into the agent's `convert_to_llm`
/// seam (TS `convertToLlm` at the agent prompt/request boundary): standard
/// rows pass through; custom rows cross through the session wire shape so
/// the session conversion rules apply — bookkeeping custom types and
/// unknown roles drop, everything else becomes a user turn.
#[must_use]
pub fn loop_convert_to_llm(
    messages: Vec<uh_agent::types::AgentMessage>,
) -> Vec<uh_agent::types::Message> {
    let mut out = Vec::new();
    for message in messages {
        match message {
            uh_agent::types::AgentMessage::Standard(message) => out.push(message),
            uh_agent::types::AgentMessage::Custom(custom) => {
                let Some(session_message) = custom_message_to_session(&custom) else {
                    continue;
                };
                for converted in convert_to_llm(std::slice::from_ref(&session_message)) {
                    if let Some(message) = session_llm_row_to_loop(&converted) {
                        out.push(message);
                    }
                }
            }
        }
    }
    out
}

/// One loop custom row as its session wire shape, when the row matches a
/// known session role (`custom`, `bashExecution`, `compactionSummary`). Unknown shapes read as unconvertible (TS drops
/// them via the exhaustive-switch default).
// ASSUMED (B.2): the custom -> session crossing goes through one JSON
// round-trip because the two sides are distinct wire structs over the shared
// camelCase form; a hand-written field-by-field map would be a second source
// of truth to keep in sync with serde. The round-trip is the boundary, kept
// deliberately (behaviour unchanged).
pub(crate) fn custom_message_to_session(
    custom: &uh_agent::types::CustomAgentMessage,
) -> Option<AgentMessage> {
    let wire = serde_json::to_value(custom).ok()?;
    serde_json::from_value(wire).ok()
}

/// One converted session row back into its loop wire shape (the shared
/// camelCase wire form crosses the uh-core/uh-agent boundary by JSON
/// round-trip).
// ASSUMED (B.2): the session -> loop crossing is the twin of
// [`custom_message_to_session`]'s round-trip, in the opposite direction; kept
// as the boundary (behaviour unchanged).
fn session_llm_row_to_loop(message: &AgentMessage) -> Option<uh_agent::types::Message> {
    serde_json::from_value(serde_json::to_value(message).ok()?).ok()
}

/// The loop-boundary conversion that produces the shared AI wire messages
/// directly, so the provider can move them into the request without a second
/// per-message pass. Standard rows convert by reference; custom rows keep the
/// exact session-wire rules of [`loop_convert_to_llm`] and are converted only
/// after those rules have produced a loop message.
#[must_use]
pub fn loop_convert_to_llm_ai(
    messages: Vec<uh_agent::types::AgentMessage>,
) -> Vec<uh_types::ai::Message> {
    let mut out = Vec::new();
    for message in messages {
        match message {
            uh_agent::types::AgentMessage::Standard(message) => out.push((&message).into()),
            uh_agent::types::AgentMessage::Custom(ref custom) => {
                let Some(session_message) = custom_message_to_session(custom) else {
                    continue;
                };
                for converted in convert_to_llm(std::slice::from_ref(&session_message)) {
                    if let Some(message) = session_llm_row_to_loop(&converted) {
                        out.push((&message).into());
                    }
                }
            }
        }
    }
    out
}

/// The `ConvertToLlmFn` handed to the uh-agent loop: infallible by contract
/// (a failed wire round-trip drops the row, mirroring the TS default arm).
#[must_use]
pub fn engine_convert_to_llm() -> uh_agent::agent_loop::ConvertToLlmFn {
    std::sync::Arc::new(|messages: Vec<uh_agent::types::AgentMessage>| {
        Box::pin(async move { Ok(loop_convert_to_llm_ai(messages)) })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The retry-outcome row (SANCTIONED DIVERGENCE, operator ruling
    /// 2026-09-23): one durable line per episode — the recovered and
    /// exhausted texts, the structured details — and never model context.
    #[test]
    fn provider_retry_outcome_row_is_the_one_line_and_never_context() {
        let recovered =
            create_provider_retry_outcome_message(true, 3, "429 Too many concurrent requests");
        assert_eq!(recovered.custom_type, PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE);
        assert_eq!(
            recovered.content,
            UserContent::Text(
                "Recovered after 3 retries: 429 Too many concurrent requests".to_string()
            )
        );
        assert!(recovered.display);
        assert_eq!(
            recovered.details,
            Some(serde_json::json!({
                "success": true,
                "attempts": 3,
                "finalError": "429 Too many concurrent requests",
            }))
        );
        let exhausted = create_provider_retry_outcome_message(false, 2, "provider down");
        assert_eq!(
            exhausted.content,
            UserContent::Text(
                "\u{26a0} Error: Retry failed after 2 attempts: provider down".to_string()
            )
        );
        // The disclosure never enters the model context.
        let converted = convert_to_llm(&[AgentMessage::Custom(recovered)]);
        assert!(
            converted.is_empty(),
            "outcome row must not convert to LLM context"
        );
    }

    #[test]
    fn bash_output_fences_and_status() {
        let rendered = bash_output_to_text(
            "has `ticks` inside",
            Some(1),
            false,
            true,
            Some("/tmp/full.txt"),
        );
        assert!(rendered.contains("```\nhas `ticks` inside\n```")); // default fence
        assert!(rendered.contains("Command exited with code 1"));
        assert!(rendered.contains("[Output truncated. Full output: /tmp/full.txt]"));
        assert!(bash_output_to_text("", None, false, false, None).contains("(no output)"));
        let cancelled = bash_output_to_text("x", None, true, false, None);
        assert!(cancelled.contains("(command cancelled)"));
        // A 3-backtick run in the output forces a 4-backtick fence.
        let fenced = bash_output_to_text("a ``` b", None, false, false, None);
        assert!(fenced.contains("````\na ``` b\n````"));
    }

    #[test]
    fn conversion_wraps_summaries_and_drops_bookkeeping() {
        let messages = vec![
            AgentMessage::User(UserMessage {
                content: UserContent::Text("keep me".to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
            AgentMessage::Custom(uh_types::session::CustomMessage {
                custom_type: SESSION_SLASH_COMMAND_CUSTOM_TYPE.to_string(),
                content: UserContent::Text("/model".to_string()),
                display: true,
                details: None,
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
            AgentMessage::Custom(uh_types::session::CustomMessage {
                custom_type: "arbitrary_note".to_string(),
                content: UserContent::Text("a note".to_string()),
                display: true,
                details: None,
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
            AgentMessage::CompactionSummary(uh_types::session::CompactionSummaryMessage {
                summary: "the story".to_string(),
                tokens_before: 1,
                retained_message_count: None,
                custom_instructions: None,
                harness_digest: None,
                harness_state_fingerprint: None,
                timestamp: 0,
            }),
        ];
        let converted = convert_to_llm(&messages);
        // Bookkeeping custom dropped; other custom becomes user.
        assert_eq!(converted.len(), 3);
        assert!(matches!(converted[0], AgentMessage::User(_)));
        let note = match &converted[1] {
            AgentMessage::User(user) => user.content.text(),
            _ => panic!("expected user"),
        };
        assert_eq!(note, "a note");
        let compaction = match &converted[2] {
            AgentMessage::User(user) => user.content.text(),
            _ => panic!("expected user"),
        };
        assert!(compaction.contains("[compaction-summary]"));
        assert!(compaction.contains("the story"));
    }

    #[test]
    fn loop_conversion_applies_session_rules_to_custom_rows() {
        let digest_row: uh_agent::types::AgentMessage = serde_json::from_value(serde_json::json!({
            "role": "custom",
            "customType": "harness_digest",
            "content": "[harness-digest]

<harness_state>
state
</harness_state>",
            "display": false,
            "details": { "digest": "state" },
            "timestamp": 5
        }))
        .unwrap();
        let outcome_row: uh_agent::types::AgentMessage =
            serde_json::from_value(serde_json::json!({
                "role": "custom",
                "customType": "compaction_outcome",
                "content": "compacted",
                "display": true,
                "details": { "reason": "threshold", "outcome": "failed" },
                "timestamp": 6
            }))
            .unwrap();
        let unknown_row: uh_agent::types::AgentMessage =
            serde_json::from_value(serde_json::json!({ "role": "arbitrary", "payload": "x" }))
                .unwrap();
        let user = uh_agent::types::AgentMessage::user("keep");
        let converted = loop_convert_to_llm(vec![digest_row, user, outcome_row, unknown_row]);
        // The digest row converts to a user turn; bookkeeping custom rows
        // and unknown roles drop; standard rows pass through.
        assert_eq!(converted.len(), 2);
        match &converted[0] {
            uh_agent::types::Message::User(user) => {
                // The digest row converts to a text-part array (TS wraps
                // string custom content), not a bare string.
                assert!(
                    matches!(&user.content, uh_agent::types::UserContent::Parts(parts)
                        if parts.iter().any(|part| matches!(part,
                            uh_agent::types::UserPart::Text(text)
                                if text.text.contains("[harness-digest]"))))
                );
                assert_eq!(user.timestamp, 5);
            }
            _ => panic!("expected user message"),
        }
        match &converted[1] {
            uh_agent::types::Message::User(user) => {
                assert!(
                    matches!(&user.content, uh_agent::types::UserContent::Text(text)
                        if text == "keep")
                );
            }
            _ => panic!("expected user message"),
        }
    }

    #[test]
    fn async_bash_completion_message_matches_the_ts_shape() {
        // TS `createAsyncBashCompletionMessage`: the custom type, the
        // `[bash-done pid:N exit:M]` header with the JSON-encoded
        // command, display, and the `{pid, command, exitCode}` details.
        let message =
            create_async_bash_completion_message(4321, "sleep 12; echo RW_WAKE_DONE", 0, 1_000);
        assert_eq!(message.custom_type, "async_bash_completion");
        assert!(message.display);
        assert_eq!(message.timestamp, 1_000);
        assert_eq!(
            message.content,
            UserContent::Text(
                "[bash-done pid:4321 exit:0]\n\nCommand: \"sleep 12; echo RW_WAKE_DONE\""
                    .to_string()
            )
        );
        let details = message.details.unwrap();
        assert_eq!(details["pid"], 4321);
        assert_eq!(details["command"], "sleep 12; echo RW_WAKE_DONE");
        assert_eq!(details["exitCode"], 0);
        // A nonzero exit and embedded quotes round the same shape.
        let message = create_async_bash_completion_message(11, "echo \"done\" && exit 2", 2, 2_000);
        assert_eq!(message.timestamp, 2_000);
        assert!(matches!(message.content, UserContent::Text(text)
            if text.starts_with("[bash-done pid:11 exit:2]\n\nCommand: \"echo \\\"done\\\" && exit 2\"")));
        let details = message.details.unwrap();
        assert_eq!(details["exitCode"], 2);
    }

    #[test]
    fn bash_execution_becomes_user_text() {
        let bash = AgentMessage::BashExecution(uh_types::session::BashExecutionMessage {
            command: "cargo test".to_string(),
            output: "ok".to_string(),
            exit_code: Some(0),
            cancelled: false,
            truncated: false,
            full_output_path: None,
            timestamp: 0,
            exclude_from_context: None,
        });
        let converted = convert_to_llm(std::slice::from_ref(&bash));
        match &converted[0] {
            AgentMessage::User(user) => {
                assert!(user.content.text().starts_with("Ran `cargo test`"));
                assert!(user.content.text().contains("```"));
            }
            _ => panic!("expected user"),
        }
        // Excluded executions drop out entirely.
        let excluded = AgentMessage::BashExecution(uh_types::session::BashExecutionMessage {
            exclude_from_context: Some(true),
            command: "secret".to_string(),
            output: String::new(),
            exit_code: None,
            cancelled: false,
            truncated: false,
            full_output_path: None,
            timestamp: 0,
        });
        assert!(convert_to_llm(std::slice::from_ref(&excluded)).is_empty());
    }
}
