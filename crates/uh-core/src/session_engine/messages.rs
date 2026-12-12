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
        let fence = "`".repeat(longest.max(2) + 1);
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

/// Tool results whose chars/4 estimate exceeds this many tokens render as a
/// pointer instead of their body (design: the arrival placeholder, ported from
/// billion-context, MIT). The rule is CONTENT-ONLY and word-for-word stable:
/// the same result always renders the same pointer, so a new turn never
/// rewrites an earlier message's rendering, and no result is positional.
const LARGE_TOOL_RESULT_TOKENS: u64 = 4_000;

/// The chars one image block counts as in the estimate (the same flat weight
/// `compaction::estimate_tokens` uses).
const IMAGE_ESTIMATE_CHARS: u64 = 4_800;

/// The marker `ipython_jobs::truncate_tool_output` writes when a background
/// cell's captured output moved to a file, and the separator that ends the
/// path in that note.
const FULL_OUTPUT_NOTE: &str = "full output at: ";
const FULL_OUTPUT_NOTE_END: &str = " \u{2014} read it with: ";

/// The capture path named by a truncation note (`full output at: <path> —
/// read it with: ...`), or `None` when the text carries no note.
fn note_output_path(text: &str) -> Option<String> {
    let start = text.find(FULL_OUTPUT_NOTE)? + FULL_OUTPUT_NOTE.len();
    let rest = &text[start..];
    let end = rest
        .find(FULL_OUTPUT_NOTE_END)
        .or_else(|| rest.find('\n'))
        .unwrap_or(rest.len());
    let path = rest[..end].trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// The full-output file a tool result names: its `details.outputPath` (the
/// ipython background jobs record their capture there), else the truncation
/// note in its text. Deterministic: reads content only.
fn named_output_path(details: Option<&serde_json::Value>, texts: &[&str]) -> Option<String> {
    details
        .and_then(|details| details.get("outputPath"))
        .and_then(serde_json::Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .or_else(|| texts.iter().find_map(|text| note_output_path(text)))
}

/// The pointer a tool result over [`LARGE_TOOL_RESULT_TOKENS`] renders as in
/// model context: the tool, its stable `mNNNNN` ref when known, its size, and
/// the `ipython` capture path it names (with the read hint the model needs).
/// Plain content math, never the turn index or the clock.
fn large_tool_result_placeholder(
    tool_name: &str,
    chars: u64,
    reference: Option<&str>,
    output_path: Option<&str>,
) -> String {
    let tool_name = if tool_name.is_empty() {
        "tool"
    } else {
        tool_name
    };
    let reference = reference.map_or_else(String::new, |reference| format!(", ref {reference}"));
    let tokens = chars.div_ceil(4);
    match output_path {
        Some(path) => format!(
            "[tool result elided: {tool_name}{reference}, {chars} chars (~{tokens} tokens); \
             full output at: {path} \u{2014} read it with: print(open('{path}', encoding='utf-8').read())]"
        ),
        None => format!(
            "[tool result elided: {tool_name}{reference}, {chars} chars (~{tokens} tokens); \
             the session entry keeps it]"
        ),
    }
}

/// The chars a session tool result counts as (text blocks, a flat image
/// weight, un-modeled blocks zero) and the text blocks it carries.
fn session_tool_result_chars(result: &uh_types::ai::ToolResultMessage) -> (u64, Vec<&str>) {
    let mut chars = 0u64;
    let mut texts = Vec::new();
    for block in &result.content {
        match block {
            UserContentBlock::Text(text) => {
                chars = chars.saturating_add(text.text.chars().count() as u64);
                texts.push(text.text.as_str());
            }
            UserContentBlock::Image(_) => chars = chars.saturating_add(IMAGE_ESTIMATE_CHARS),
            UserContentBlock::Raw(_) => {}
        }
    }
    (chars, texts)
}

/// Whether a session tool result is over [`LARGE_TOOL_RESULT_TOKENS`].
fn is_large_tool_result(result: &uh_types::ai::ToolResultMessage) -> bool {
    session_tool_result_chars(result).0.div_ceil(4) > LARGE_TOOL_RESULT_TOKENS
}

/// The same test for a loop-wire tool result.
fn is_large_loop_tool_result(result: &uh_agent::types::ToolResultMessage) -> bool {
    loop_tool_result_chars(result).0.div_ceil(4) > LARGE_TOOL_RESULT_TOKENS
}

/// The chars a loop-wire tool result counts as and the text blocks it carries.
fn loop_tool_result_chars(result: &uh_agent::types::ToolResultMessage) -> (u64, Vec<&str>) {
    let mut chars = 0u64;
    let mut texts = Vec::new();
    for block in &result.content {
        match block {
            uh_agent::types::ToolResultContent::Text(text) => {
                chars = chars.saturating_add(text.text.chars().count() as u64);
                texts.push(text.text.as_str());
            }
            uh_agent::types::ToolResultContent::Image(_) => {
                chars = chars.saturating_add(IMAGE_ESTIMATE_CHARS);
            }
            uh_agent::types::ToolResultContent::Raw(_) => {}
        }
    }
    (chars, texts)
}

/// Replace the text blocks of a session tool result with `placeholder`, keeping
/// non-text blocks (images) and every other field untouched.
fn session_tool_result_with_placeholder(
    result: &uh_types::ai::ToolResultMessage,
    placeholder: &str,
) -> uh_types::ai::ToolResultMessage {
    let mut content: Vec<UserContentBlock> = Vec::with_capacity(result.content.len());
    let mut replaced = false;
    for block in &result.content {
        if matches!(block, UserContentBlock::Text(_)) {
            if !replaced {
                content.push(text_block(placeholder.to_string()));
                replaced = true;
            }
        } else {
            content.push(block.clone());
        }
    }
    if !replaced {
        content.insert(0, text_block(placeholder.to_string()));
    }
    uh_types::ai::ToolResultMessage {
        content,
        ..result.clone()
    }
}

/// The loop-wire twin of [`session_tool_result_with_placeholder`].
fn loop_tool_result_with_placeholder(
    result: &uh_agent::types::ToolResultMessage,
    placeholder: &str,
) -> uh_agent::types::ToolResultMessage {
    let mut content: Vec<uh_agent::types::ToolResultContent> =
        Vec::with_capacity(result.content.len());
    let mut replaced = false;
    for block in &result.content {
        if matches!(block, uh_agent::types::ToolResultContent::Text(_)) {
            if !replaced {
                content.push(uh_agent::types::ToolResultContent::Text(
                    uh_agent::types::TextContent {
                        text: placeholder.to_string(),
                        text_signature: None,
                        rest: serde_json::Map::default(),
                    },
                ));
                replaced = true;
            }
        } else {
            content.push(block.clone());
        }
    }
    if !replaced {
        content.insert(
            0,
            uh_agent::types::ToolResultContent::Text(uh_agent::types::TextContent {
                text: placeholder.to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            }),
        );
    }
    uh_agent::types::ToolResultMessage {
        content,
        ..result.clone()
    }
}

/// Whether `message` survives the LLM-boundary conversion as model context.
/// This is the SINGLE source of truth for the drop rules: `convert_to_llm`
/// applies them, and the agent-driven compaction's addressable index space
/// mirrors them so the `mNNNNN` tags `annotate()` assigns stay aligned with the
/// entries `acp_compress` slices (see `compact_session::acp::addressable`).
#[must_use]
pub fn is_context_message(message: &AgentMessage) -> bool {
    match message {
        AgentMessage::BashExecution(bash) => !bash.exclude_from_context.unwrap_or(false),
        AgentMessage::Custom(custom) => !matches!(
            custom.custom_type.as_str(),
            SESSION_SLASH_COMMAND_CUSTOM_TYPE
                | SESSION_SLASH_COMMAND_RESULT_CUSTOM_TYPE
                | COMPACTION_OUTCOME_CUSTOM_TYPE
                | REFINEMENT_OUTCOME_CUSTOM_TYPE
                | PROVIDER_RETRY_OUTCOME_CUSTOM_TYPE
        ),
        _ => true,
    }
}

/// The LLM message view of session messages: session-only roles become user
/// text turns; bookkeeping custom types drop out entirely. A tool result over
/// [`LARGE_TOOL_RESULT_TOKENS`] renders as its pointer
/// ([`large_tool_result_placeholder`]) instead of its body; the session entry
/// keeps the whole result, so nothing is destroyed and the rendering depends
/// on content only.
#[must_use]
pub fn convert_to_llm(messages: &[AgentMessage]) -> Vec<AgentMessage> {
    let mut out = Vec::new();
    for message in messages {
        // Bookkeeping rows and excluded bash never reach the model; the same
        // predicate defines the agent-driven compaction addressable space.
        if !is_context_message(message) {
            continue;
        }
        let converted = match message {
            AgentMessage::BashExecution(bash) => AgentMessage::User(UserMessage {
                content: UserContent::Blocks(vec![text_block(bash_execution_to_text(bash))]),
                timestamp: bash.timestamp,
                rest: serde_json::Map::default(),
            }),
            AgentMessage::Custom(custom) => {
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
                if is_large_tool_result(result) {
                    let (chars, texts) = session_tool_result_chars(result);
                    let path = named_output_path(result.details.as_ref(), &texts);
                    // TODO(integration: ref): `convert_to_llm` sees messages,
                    // not entries, so it has no persisted `seq` yet; the ref
                    // joins here once the rebuild passes it.
                    let placeholder = large_tool_result_placeholder(
                        &result.tool_name,
                        chars,
                        None,
                        path.as_deref(),
                    );
                    AgentMessage::ToolResult(session_tool_result_with_placeholder(
                        result,
                        &placeholder,
                    ))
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

/// One loop custom row as its session wire shape, when the row matches a
/// known session role (`custom`, `bashExecution`, `compactionSummary`). Unknown shapes read as unconvertible (TS drops
/// them via the exhaustive-switch default).
///
/// The custom -> session crossing goes through one JSON round-trip because
/// the two sides are distinct wire structs over the shared camelCase form; a
/// hand-written field-by-field map would be a second source of truth to keep
/// in sync with serde.
pub(crate) fn custom_message_to_session(
    custom: &uh_agent::types::CustomAgentMessage,
) -> Option<AgentMessage> {
    let wire = serde_json::to_value(custom).ok()?;
    serde_json::from_value(wire).ok()
}

/// One converted session row back into its loop wire shape (the shared
/// camelCase wire form crosses the uh-core/uh-agent boundary by JSON
/// round-trip, the twin of [`custom_message_to_session`] in the opposite
/// direction).
fn session_llm_row_to_loop(message: &AgentMessage) -> Option<uh_agent::types::Message> {
    serde_json::from_value(serde_json::to_value(message).ok()?).ok()
}

/// The loop-boundary conversion that produces the shared AI wire messages
/// directly, so the provider can move them into the request without a second
/// per-message pass. Standard rows convert by reference; custom rows keep the
/// exact session-wire rules of [`loop_convert_to_llm_ai`] and are converted
/// after those rules have produced a loop message.
#[must_use]
pub fn loop_convert_to_llm_ai(
    messages: Vec<uh_agent::types::AgentMessage>,
) -> Vec<uh_types::ai::Message> {
    let mut out = Vec::new();
    for message in messages {
        match message {
            uh_agent::types::AgentMessage::Standard(message) => {
                // The live provider path is this one (the session rules above
                // only run for custom rows), so the large-result placeholder
                // is applied here too, on the same content-only test.
                let message = match message {
                    uh_agent::types::Message::ToolResult(result)
                        if is_large_loop_tool_result(&result) =>
                    {
                        let (chars, texts) = loop_tool_result_chars(&result);
                        let path = named_output_path(result.details.as_ref(), &texts);
                        // TODO(integration: ref): no persisted `seq` here yet;
                        // the rebuild passes the ref once it lands.
                        let placeholder = large_tool_result_placeholder(
                            &result.tool_name,
                            chars,
                            None,
                            path.as_deref(),
                        );
                        uh_agent::types::Message::ToolResult(loop_tool_result_with_placeholder(
                            &result,
                            &placeholder,
                        ))
                    }
                    other => other,
                };
                match uh_types::ai::Message::try_from(&message) {
                    Ok(ai) => out.push(ai),
                    Err(error) => {
                        tracing::error!(error = %error, "agent-to-wire message conversion failed; dropping LLM row");
                    }
                }
            }
            uh_agent::types::AgentMessage::Custom(ref custom) => {
                let Some(session_message) = custom_message_to_session(custom) else {
                    continue;
                };
                for converted in convert_to_llm(std::slice::from_ref(&session_message)) {
                    if let Some(message) = session_llm_row_to_loop(&converted) {
                        match uh_types::ai::Message::try_from(&message) {
                            Ok(ai) => out.push(ai),
                            Err(error) => {
                                tracing::error!(error = %error, "agent-to-wire message conversion failed; dropping LLM row");
                            }
                        }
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
        let converted = loop_convert_to_llm_ai(vec![digest_row, user, outcome_row, unknown_row]);
        // The digest row converts to a user turn; bookkeeping custom rows
        // and unknown roles drop; standard rows pass through.
        assert_eq!(converted.len(), 2);
        match &converted[0] {
            uh_types::ai::Message::User(user) => {
                // The digest row converts to a text-block array (TS wraps
                // string custom content), not a bare string.
                assert!(
                    matches!(&user.content, uh_types::ai::UserContent::Blocks(blocks)
                        if blocks.iter().any(|block| matches!(block,
                            uh_types::ai::UserContentBlock::Text(text)
                                if text.text.contains("[harness-digest]"))))
                );
                assert_eq!(user.timestamp, 5);
            }
            _ => panic!("expected user message"),
        }
        match &converted[1] {
            uh_types::ai::Message::User(user) => {
                assert!(
                    matches!(&user.content, uh_types::ai::UserContent::Text(text)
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
        assert_eq!(convert_to_llm(std::slice::from_ref(&excluded)).len(), 0);
    }

    // -- The large-tool-result placeholder ---------------------------------
    //
    // Failure list written before the code (no test merely mirrors it):
    // F1 the bound is strict: exactly 4 000 tokens keeps the body, one char
    //    more elides it; F2 the pointer names the tool, the chars and the
    //    ~tokens and drops the body; F3 the rendering is byte-identical on a
    //    second call; F4 it does not depend on the message's position; F5
    //    `details.outputPath` is named; F6 the truncation note's path is
    //    named; F7 an image survives the replacement; F8 an empty tool name
    //    renders `tool`; F9 the live loop path applies the same rule.

    fn tool_result(
        tool_name: &str,
        text: &str,
        details: Option<serde_json::Value>,
    ) -> AgentMessage {
        AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
            tool_call_id: "call-1".to_string(),
            tool_name: tool_name.to_string(),
            content: vec![text_block(text.to_string())],
            details,
            is_error: false,
            timestamp: 1,
            rest: serde_json::Map::default(),
        })
    }

    fn rendered_text(message: &AgentMessage) -> String {
        match message {
            AgentMessage::ToolResult(result) => result
                .content
                .iter()
                .filter_map(|block| match block {
                    UserContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => panic!("expected a tool result"),
        }
    }

    #[test]
    fn large_tool_result_bound_is_strict_and_pointer_names_the_size() {
        // F1: exactly 4 000 estimated tokens (16 000 chars) keeps the body.
        let at_bound = tool_result("ipython", &"a".repeat(16_000), None);
        let rendered = rendered_text(&convert_to_llm(std::slice::from_ref(&at_bound))[0]);
        assert_eq!(rendered, "a".repeat(16_000));
        // One char more elides it (F2: tool, chars, ~tokens, no body).
        let over = tool_result("ipython", &"a".repeat(16_001), None);
        let rendered = rendered_text(&convert_to_llm(std::slice::from_ref(&over))[0]);
        assert!(
            rendered.starts_with("[tool result elided: ipython"),
            "{rendered}"
        );
        assert!(
            rendered.contains("16001 chars (~4001 tokens)"),
            "{rendered}"
        );
        assert!(!rendered.contains("aaa"), "the body leaked: {rendered}");
    }

    #[test]
    fn large_tool_result_pointer_is_stable_and_position_independent() {
        // F3/F4: same result, same bytes, whether it sits first or last.
        let big = tool_result("ipython", &"b".repeat(20_000), None);
        let small_a = tool_result("bash", "small a", None);
        let small_b = tool_result("bash", "small b", None);
        let first = convert_to_llm(&[big.clone(), small_a.clone(), small_b.clone()]);
        let last = convert_to_llm(&[small_a, small_b, big]);
        let first_pointer = rendered_text(&first[0]);
        let last_pointer = rendered_text(&last[2]);
        assert_eq!(first_pointer, last_pointer);
        assert_eq!(
            first_pointer,
            rendered_text(&convert_to_llm(std::slice::from_ref(&first[0]))[0])
        );
    }

    #[test]
    fn large_tool_result_pointer_names_the_ipython_capture_path() {
        // F5: the structured output path wins and is named verbatim.
        let from_details = tool_result(
            "ipython",
            &"c".repeat(20_000),
            Some(serde_json::json!({ "outputPath": "/tmp/s/ipython-output/bg-1.out" })),
        );
        let rendered = rendered_text(&convert_to_llm(std::slice::from_ref(&from_details))[0]);
        assert!(
            rendered.contains("full output at: /tmp/s/ipython-output/bg-1.out"),
            "{rendered}"
        );
        assert!(
            rendered.contains("print(open('/tmp/s/ipython-output/bg-1.out'"),
            "{rendered}"
        );
        // F6: without details, the truncation note in the text is enough.
        let note = "head\n\n[... 9000 chars omitted (total 20000 bytes); full output at: /tmp/s/bg-2.out \u{2014} read it with: print(open('/tmp/s/bg-2.out', encoding='utf-8').read()) ...]\n\ntail";
        let from_note = tool_result("ipython", &format!("{note}{}", "d".repeat(20_000)), None);
        let rendered = rendered_text(&convert_to_llm(std::slice::from_ref(&from_note))[0]);
        assert!(
            rendered.contains("full output at: /tmp/s/bg-2.out"),
            "{rendered}"
        );
    }

    #[test]
    fn large_tool_result_pointer_keeps_images_and_defaults_the_name() {
        // F7: an image block survives next to the placeholder.
        let with_image = AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
            tool_call_id: "call-2".to_string(),
            tool_name: String::new(),
            content: vec![
                text_block("e".repeat(20_000)),
                UserContentBlock::Image(uh_types::ai::ImageContent {
                    data: "png".to_string(),
                    mime_type: "image/png".to_string(),
                    rest: serde_json::Map::default(),
                }),
            ],
            details: None,
            is_error: false,
            timestamp: 1,
            rest: serde_json::Map::default(),
        });
        let converted = convert_to_llm(std::slice::from_ref(&with_image));
        let AgentMessage::ToolResult(result) = &converted[0] else {
            panic!("expected a tool result");
        };
        assert_eq!(result.content.len(), 2);
        assert!(matches!(result.content[1], UserContentBlock::Image(_)));
        // F8: no tool name still renders a usable pointer.
        assert!(
            rendered_text(&converted[0]).starts_with("[tool result elided: tool,"),
            "{}",
            rendered_text(&converted[0])
        );
    }

    #[test]
    fn large_tool_result_placeholder_applies_on_the_live_loop_path() {
        // F9: the provider path never calls `convert_to_llm` for standard
        // rows, so the rule must live there too.
        let standard: uh_agent::types::AgentMessage = serde_json::from_value(serde_json::json!({
            "role": "toolResult",
            "toolCallId": "call-3",
            "toolName": "ipython",
            "content": [ { "type": "text", "text": "f".repeat(20_000) } ],
            "isError": false,
            "timestamp": 1
        }))
        .unwrap();
        let converted = loop_convert_to_llm_ai(vec![standard]);
        let uh_types::ai::Message::ToolResult(result) = &converted[0] else {
            panic!("expected a tool result");
        };
        let text = result
            .content
            .iter()
            .filter_map(|block| match block {
                UserContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.starts_with("[tool result elided: ipython"), "{text}");
        assert!(text.contains("20000 chars (~5000 tokens)"), "{text}");
    }
}
