//! The compaction-arm helpers: the typed loop/session conversion guards
//! and the two due-at-a-turn-boundary predicates.

use super::{
    compaction, provider_adapter, session_message_to_loop, AgentMessage, SessionAgentMessage,
};

use serde::Deserialize;

/// The compaction boundary timestamp one loop message carries, read as a
/// typed field instead of serializing every message to `Value` and back:
/// only a custom `compactionSummary` row can hold a summary, so every other
/// row is skipped by shape.
///
#[must_use]
pub(super) fn compaction_summary_timestamp(message: &AgentMessage) -> Option<u64> {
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
pub(crate) fn session_message_to_loop_typed(message: SessionAgentMessage) -> Option<AgentMessage> {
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
pub(crate) fn rebuilt_loop_messages_typed(rebuilt: Vec<SessionAgentMessage>) -> Vec<AgentMessage> {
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
pub(super) fn early_growth_due(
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
pub(super) fn threshold_due(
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
