//! The compaction-arm helpers: the typed loop/session conversion guards
//! and the two due-at-a-turn-boundary predicates.

use super::{
    compaction, provider_adapter, session_message_to_loop, AgentMessage, SessionAgentMessage,
};

use serde::Deserialize;

/// The nudge / escalation view of one served context: the anchored estimate
/// over the RAW window, the addressable rows' persisted `mNNNNN` refs (minus
/// the recent-keep tail), and the number of active compression blocks (the
/// honor signal of a forced turn).
///
/// This is its own walk on purpose: the nudge names refs, and a ref is the row's
/// persisted `seq` — an index into the served list would name the wrong entry
/// the moment a session resumes or a block masks a stretch.
pub(super) struct NudgeView {
    pub estimate_tokens: u64,
    pub ranges: Vec<(String, String, usize, u64)>,
    /// The active-block line the nudge carries (`Active blocks (n): b1=…`), so
    /// the model can name a block the closer forbids it to guess. Empty when
    /// no block is active.
    pub block_map: String,
    pub folds: usize,
    /// The branch's last `context_compaction_request` row: the anchored
    /// estimate when it was admitted, and whether a fold line landed after it.
    /// This is the journal's own record of the escalation, so a resumed
    /// session knows a forced turn already went out (and whether the model
    /// honored it) without persisting any engine state.
    pub journaled_forced: Option<(u64, bool)>,
}

/// The addressable rows of a served context with their persisted refs, the
/// anchored estimate over them, and the compressible head (everything outside
/// the recent-keep tail) as one oldest-first span.
/// Per-block masked token weights of a served context: what each active
/// block's hidden rows weigh, grouped by block id (sorted for determinism).
/// The fold-after-anchor correction
/// ([`compaction::estimate_tokens_with_fold_savings`]) consumes this: a
/// fold line served after the last-usage anchor hid rows the anchor still
/// counts, so its saving must be subtracted — per fold line, never all
/// blocks at once (pre-anchor folds are already in the measured prompt).
pub(super) fn masked_tokens_by_block(
    context: &crate::session::SessionContext,
) -> Vec<(String, u64)> {
    let mut by_block: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for row in &context.folded {
        let entry = by_block.entry(row.block_id.clone()).or_insert(0);
        *entry = entry.saturating_add(compaction::estimate_tokens(&row.message));
    }
    by_block.into_iter().collect()
}

pub(super) fn nudge_view(context: &crate::session::SessionContext, keep_recent: u64) -> NudgeView {
    // TWO accumulators, because the nudge needs two different sets: the
    // estimate covers EVERY served line (a `<context-fold>` line and a
    // compaction summary are served context too, they just carry no ref), while
    // the ranges may only ever name an addressable row. Sharing one accumulator
    // dropped the summaries' weight from the estimate, so the band under-read
    // the context it was measuring.
    let mut messages: Vec<SessionAgentMessage> = Vec::new();
    let mut refs: Vec<(String, u64)> = Vec::new();
    for row in &context.rows {
        let Some(message) = context.messages.get(row.message_index) else {
            continue;
        };
        if !super::super::messages::is_context_message(message) {
            continue;
        }
        let tokens = compaction::estimate_tokens(message);
        messages.push(message.clone());
        if let Some(reference) = row.reference.clone() {
            refs.push((reference, tokens));
        }
    }
    let masked = masked_tokens_by_block(context);
    let estimate_tokens =
        compaction::estimate_tokens_with_fold_savings(&messages, &masked).tokens;
    // The journal seed: the served order carries the forced request row and
    // the fold lines, so the two facts a resumed session must not forget are
    // both recoverable from the context itself.
    let mut request_at: Option<usize> = None;
    let mut folded_after = false;
    for (index, message) in context.messages.iter().enumerate() {
        let SessionAgentMessage::Custom(custom) = message else {
            continue;
        };
        if custom.custom_type == super::super::messages::CONTEXT_COMPACTION_REQUEST_CUSTOM_TYPE {
            request_at = Some(index);
            folded_after = false;
        } else if custom.custom_type == crate::context::CONTEXT_FOLD && request_at.is_some() {
            folded_after = true;
        }
    }
    let journaled_forced = request_at.map(|index| {
        (
            compaction::estimate_tokens_with_fold_savings(&context.messages[..index], &masked)
                .tokens,
            folded_after,
        )
    });
    // The recent-keep tail (by token budget) is not compressible, so the nudge
    // never points at it.
    let mut kept_tokens = 0u64;
    let mut keep_from = refs.len();
    for (index, (_, tokens)) in refs.iter().enumerate().rev() {
        if kept_tokens + tokens > keep_recent {
            break;
        }
        kept_tokens += tokens;
        keep_from = index;
    }
    // The recommendation IS the planner's predicate, not a second one: a single
    // span from the oldest served ref to the keep line straddles every active
    // block, and `compress` then refuses the whole batch by block name
    // (`AlreadyFolded`) at the exact moment the nudge asks the model to fold.
    // `foldable_runs` already drops the recent tail, the live ACP exchanges,
    // the rows a block masks and the unrecoverable media, so the two surfaces
    // cannot disagree.
    // `keep_from` is a position in `refs` (served rows only); the planner reads
    // the MERGED branch (served rows plus the rows blocks hide), so the boundary
    // travels as the last served ref of the kept tail, not as an index.
    let keep_edge = (keep_from > 0).then(|| refs[keep_from - 1].0.clone());
    let ranges = match keep_edge {
        None => Vec::new(),
        Some(edge) => foldable_head(context, &edge),
    };
    NudgeView {
        estimate_tokens,
        ranges,
        block_map: active_block_map(context),
        folds: active_fold_count(context),
        journaled_forced,
    }
}

/// The foldable spans of the served context, oldest first, as
/// `(startRef, endRef, msgs, tokens)`: [`plan::foldable_runs`] over the
/// addressable branch of `context`, trimmed to the rows before `keep_from`.
///
/// The branch is merged exactly the way `compress`'s executor merges it —
/// served rows plus the rows active blocks hide, in branch order — because a
/// ref the tool cannot resolve is not a range the nudge may name. A span that
/// starts at or past the keep line is the recent tail and is not recommended.
fn foldable_head(
    context: &crate::session::SessionContext,
    keep_edge: &str,
) -> Vec<(String, String, usize, u64)> {
    use crate::tools::compress::plan::{foldable_runs, OwnedEntry};
    let mut served = context.rows.iter().peekable();
    let mut folded = context.folded.iter().peekable();
    let mut owned: Vec<OwnedEntry> = Vec::new();
    loop {
        let take_folded = match (served.peek(), folded.peek()) {
            (Some(row), Some(hidden)) => hidden.position <= row.position,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_folded {
            let Some(hidden) = folded.next() else { break };
            let Some(reference) = hidden.reference.as_deref() else {
                continue;
            };
            owned.push(OwnedEntry::from_message(
                reference,
                &hidden.entry_id,
                u32::try_from(compaction::estimate_tokens(&hidden.message)).unwrap_or(u32::MAX),
                &hidden.message,
                Some(&hidden.block_id),
            ));
            continue;
        }
        let Some(row) = served.next() else { break };
        let Some(message) = context.messages.get(row.message_index) else {
            continue;
        };
        let Some(reference) = row.reference.as_deref() else {
            continue;
        };
        owned.push(OwnedEntry::from_message(
            reference,
            &row.entry_id,
            u32::try_from(compaction::estimate_tokens(message)).unwrap_or(u32::MAX),
            message,
            None,
        ));
    }
    let edge = owned.iter().position(|entry| entry.id == keep_edge);
    let head = edge.map_or(&owned[..], |at| &owned[..=at]);
    let head_ids: std::collections::HashSet<&str> = head.iter().map(|e| e.id.as_str()).collect();
    foldable_runs(&owned)
        .into_iter()
        .filter(|run| head_ids.contains(run.start_ref.as_str()))
        .map(|run| (run.start_ref, run.end_ref, run.msgs, run.tokens))
        .collect()
}

/// The number of compression blocks masking rows on the served branch: the
/// honor signal of a forced turn (the model folded since it was issued).
pub(super) fn active_fold_count(context: &crate::session::SessionContext) -> usize {
    let mut ids: Vec<&str> = context
        .folded
        .iter()
        .map(|row| row.block_id.as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids.len()
}

/// The nudge's active-block line: `Active blocks (2): b1=m00012–m00019 ·
/// b2=m00030`, one entry per block whose coverage still hides rows on this
/// branch, block ids in id order and each entry naming the FIRST and LAST ref
/// that block still masks.
///
/// The nudge's own closer ("Only use IDs from visible messages above") is
/// unanswerable without this line: the block ids it asks the model to use are
/// not visible messages at all, they are folded ranges. Empty when nothing is
/// folded (an `Active blocks (0)` line would be noise on every nudge of a
/// session that never folded).
pub(super) fn active_block_map(context: &crate::session::SessionContext) -> String {
    active_block_map_from(&context.folded)
}

/// [`active_block_map`] over the raw folded rows (the context only forwards
/// them): the block id, its first ref and its last ref, in id order.
pub(super) fn active_block_map_from(folded: &[crate::session::FoldedRow]) -> String {
    let mut blocks: std::collections::BTreeMap<&str, (Option<&str>, Option<&str>)> =
        std::collections::BTreeMap::new();
    for row in folded {
        let entry = blocks.entry(row.block_id.as_str()).or_default();
        let Some(reference) = row.reference.as_deref() else {
            continue;
        };
        if entry.0.is_none() {
            entry.0 = Some(reference);
        }
        entry.1 = Some(reference);
    }
    if blocks.is_empty() {
        return String::new();
    }
    let entries = blocks
        .iter()
        .map(|(block_id, (first, last))| match (first, last) {
            (Some(first), Some(last)) if first != last => {
                format!("{block_id}={first}\u{2013}{last}")
            }
            (Some(reference), _) => format!("{block_id}={reference}"),
            _ => (*block_id).to_string(),
        })
        .collect::<Vec<_>>()
        .join(" \u{b7} ");
    format!("Active blocks ({}): {entries}", blocks.len())
}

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
/// the arm is reachable before the 0.95 backstop in [`threshold_due_with_masked`], which
/// stays as the net. Respects `settings.enabled` like the threshold arm.
// Kept for the early-growth test battery (production arms call the
// fold-corrected variant directly).
#[allow(dead_code)]
pub(super) fn early_growth_due(
    messages: &[AgentMessage],
    model: &uh_types::ai::Model,
    settings: &compaction::CompactionSettings,
) -> bool {
    early_growth_due_with_masked(messages, model, settings, &[])
}

/// [`early_growth_due`] with the fold-after-anchor correction: a fold
/// served after the anchor usage lowers the measured context, so growth
/// is measured on what the next request will actually serve.
pub(super) fn early_growth_due_with_masked(
    messages: &[AgentMessage],
    model: &uh_types::ai::Model,
    settings: &compaction::CompactionSettings,
    masked_tokens_by_block: &[(String, u64)],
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
    let Some(context_tokens) =
        compaction::measured_context_tokens_with_fold_savings(&messages, masked_tokens_by_block)
    else {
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

/// The threshold decision over loop messages, with the fold-after-anchor
/// correction (see [`early_growth_due_with_masked`]): without it a successful fold is
/// invisible to the threshold until the next reply re-measures, and the
/// arm fires a spurious base compaction over the pre-fold size.
pub(super) fn threshold_due_with_masked(
    messages: &[AgentMessage],
    model: &uh_types::ai::Model,
    thinking_level: uh_agent::types::ThinkingLevel,
    settings: &compaction::CompactionSettings,
    masked_tokens_by_block: &[(String, u64)],
) -> bool {
    // The live loop context in session shape, converted field by field
    // instead of serializing every message to `Value` twice per check.
    let messages: Vec<SessionAgentMessage> = messages
        .iter()
        .filter_map(threshold_session_message)
        .collect();
    compaction::threshold_compaction_due_with_fold_savings(
        &messages,
        masked_tokens_by_block,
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
