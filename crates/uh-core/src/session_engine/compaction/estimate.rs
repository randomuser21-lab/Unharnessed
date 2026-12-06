//! The message-anchored context estimate and the due checks that read it
//! (TS `estimateContextTokens`, `_getThresholdContextTokens`).

use uh_types::session::AgentMessage;

use super::thresholds::should_compact;
use super::tokens::{assistant_usage, calculate_context_tokens, estimate_tokens};
use super::CompactionSettings;

/// The message-anchored context estimate over the live loop context (TS
/// `estimateContextTokens`): the last valid assistant usage anchors the
/// estimate, and messages after it add their chars/4 heuristic estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextTokensEstimate {
    /// Usage tokens plus trailing estimates (TS `estimate.tokens`).
    pub tokens: u64,
    /// The live-message index the estimate anchored on (TS `lastUsageIndex`;
    /// `None` when the context carries no valid assistant usage).
    pub last_usage_index: Option<usize>,
}

/// Estimate the context tokens of the live messages (TS
/// `estimateContextTokens`): the last valid assistant usage plus chars/4
/// estimates for the messages that trail it.
///
/// # Panics
///
/// The `expect` on the usage at the found index cannot fire: the index
/// comes from an `rposition` over messages whose usage is present.
pub fn estimate_context_tokens(messages: &[AgentMessage]) -> ContextTokensEstimate {
    match messages
        .iter()
        .rposition(|message| assistant_usage(message).is_some())
    {
        Some(index) => {
            let usage = assistant_usage(&messages[index]).expect("index from rposition");
            let trailing: u64 = messages[index + 1..].iter().map(estimate_tokens).sum();
            ContextTokensEstimate {
                tokens: calculate_context_tokens(&usage) + trailing,
                last_usage_index: Some(index),
            }
        }
        None => ContextTokensEstimate {
            tokens: messages.iter().map(estimate_tokens).sum(),
            last_usage_index: None,
        },
    }
}

/// A message's timestamp (millis since the epoch; every role carries one).
fn message_timestamp(message: &AgentMessage) -> u64 {
    match message {
        AgentMessage::User(user) => user.timestamp,
        AgentMessage::Assistant(assistant) => assistant.timestamp,
        AgentMessage::Custom(custom) => custom.timestamp,
        AgentMessage::ToolResult(result) => result.timestamp,
        AgentMessage::BashExecution(bash) => bash.timestamp,
        AgentMessage::CompactionSummary(summary) => summary.timestamp,
    }
}

/// The newest compaction boundary's timestamp in `messages` (the latest
/// `CompactionSummary`): usage from before it measured the pre-compaction
/// context and must never re-trigger.
fn latest_compaction_timestamp(messages: &[AgentMessage]) -> Option<u64> {
    messages.iter().rev().find_map(|message| match message {
        AgentMessage::CompactionSummary(summary) => Some(summary.timestamp),
        _ => None,
    })
}

/// The threshold-crossing check behind the TS `_checkCompaction` threshold
/// arm (TS `_getThresholdContextTokens` + `shouldCompact`): whether the
/// live context crossed the effective threshold ([`compaction_threshold`]:
/// the percentage or the combined input+output ceiling, whichever comes
/// first) and an automatic compaction should run. `messages` is the
/// session's live loop context; the newest `CompactionSummary` in it is
/// the latest compaction boundary — usage from
/// before it reflects the pre-compaction context and never re-triggers
/// (the TS `assistantIsFromBeforeCompaction` / stale-usage guards).
#[must_use]
pub fn threshold_compaction_due(
    messages: &[AgentMessage],
    context_window: u64,
    max_output_tokens: u64,
    settings: &CompactionSettings,
) -> bool {
    if !settings.enabled {
        return false;
    }
    let compaction_timestamp = latest_compaction_timestamp(messages);
    let estimate = estimate_context_tokens(messages);
    let context_tokens = if let Some(index) = estimate.last_usage_index {
        // The usage anchor must postdate the latest compaction.
        if compaction_timestamp
            .is_some_and(|timestamp| message_timestamp(&messages[index]) <= timestamp)
        {
            return false;
        }
        estimate.tokens
    }
    // TS fallback: no valid usage in the context — the last assistant
    // message's raw usage decides; error turns never trigger.
    else {
        let Some(AgentMessage::Assistant(assistant)) = messages
            .iter()
            .rev()
            .find(|message| matches!(message, AgentMessage::Assistant(_)))
        else {
            return false;
        };
        if assistant.stop_reason == uh_types::ai::StopReason::Error {
            return false;
        }
        if compaction_timestamp.is_some_and(|timestamp| assistant.timestamp <= timestamp) {
            return false;
        }
        calculate_context_tokens(&assistant.usage)
    };
    should_compact(context_tokens, context_window, max_output_tokens, settings)
}

/// The live context's size as a reply measured it: the latest valid
/// usage plus the chars/4 estimates of the messages after it (the
/// threshold arm's estimate). `None` while no reply has measured it:
/// before the first one, when the provider reports no usage, and right
/// after a compaction (the usage before it measured the old context).
#[must_use]
pub fn measured_context_tokens(messages: &[AgentMessage]) -> Option<u64> {
    let estimate = estimate_context_tokens(messages);
    let index = estimate.last_usage_index?;
    let compacted_after = latest_compaction_timestamp(messages);
    if compacted_after.is_some_and(|timestamp| message_timestamp(&messages[index]) <= timestamp) {
        return None;
    }
    let usage = assistant_usage(&messages[index])?;
    (calculate_context_tokens(&usage) > 0).then_some(estimate.tokens)
}

/// The live context's size immediately after the last compaction: the
/// `CompactionSummary` message plus the kept tail that follows it
/// (`retained_message_count` messages). `None` when the session has never
/// compacted. This is the baseline the early-growth arm measures growth
/// from — the POST-compaction size, never the pre-compaction `tokens_before`
/// peak (which would require growth past the peak before re-triggering, a
/// bar the 0.95 backstop reaches first). When `retained_message_count` is
/// absent (older sessions) the baseline is the summary alone.
#[must_use]
pub fn post_compaction_tokens(messages: &[AgentMessage]) -> Option<u64> {
    let index = messages
        .iter()
        .rposition(|message| matches!(message, AgentMessage::CompactionSummary(_)))?;
    let retained = match &messages[index] {
        AgentMessage::CompactionSummary(summary) => summary.retained_message_count,
        _ => unreachable!("index from rposition"),
    };
    let mut tokens = estimate_tokens(&messages[index]);
    if let Some(count) = retained {
        let end = (index + 1 + count as usize).min(messages.len());
        for message in &messages[index + 1..end] {
            tokens = tokens.saturating_add(estimate_tokens(message));
        }
    }
    Some(tokens)
}
