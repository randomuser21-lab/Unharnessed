//! Hierarchical rolling summarization compaction variant (fully automatic,
//! no agent tools). Instead of the default single flat summary, content is
//! folded into tiers: T1 summarizes the oldest raw messages, and accumulated
//! T1 summaries are re-summarized into a T2 (summary-of-summaries), then a T3
//! (ultra-condense). The tier decision is pure and unit-tested; the executor
//! reuses the `compact_session` summarizer and persists a tagged
//! [`CompactionEntry`] (its `details.hierarchicalTier` records the tier).

use std::time::Instant;

use uh_types::ai::{TextContent, UserContent, UserContentBlock, UserMessage};
use uh_types::session::{AgentMessage, CompactionEntry, FileEntry};

use super::compact_session::{prepare_compaction, CompactOptions, CompactOutcome, CompactRun};
use super::compaction::{self, find_cut_point};
use super::compaction_exec::{
    build_summarization_request, compaction_entry_for, complete_summary_call, details_for,
    CompactionDetails, CompactionResult,
};
use crate::session::manager::SessionManager;

/// A summarization tier. T1 folds raw messages into a summary; T2 folds T1
/// summaries into a summary-of-summaries; T3 ultra-condenses T2 summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    T1 = 1,
    T2 = 2,
    T3 = 3,
}

impl Tier {
    /// 0-based index (T1 -> 0).
    #[must_use]
    pub fn index(self) -> usize {
        (self as u8 - 1) as usize
    }

    /// The short label used in prompts and the persisted tier tag.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Tier::T1 => "T1",
            Tier::T2 => "T2",
            Tier::T3 => "T3",
        }
    }

    /// Parse a 1-based tier number (as persisted in `details.hierarchicalTier`).
    #[must_use]
    pub fn from_number(number: u64) -> Option<Tier> {
        match number {
            1 => Some(Tier::T1),
            2 => Some(Tier::T2),
            3 => Some(Tier::T3),
            _ => None,
        }
    }
}

/// Tier thresholds and promotion counts. The ratios are fractions of the
/// context window; the promote counts are how many accumulated summaries of a
/// tier trigger a re-summarization into the next tier.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HierarchicalConfig {
    pub t1_ratio: f64,
    pub t2_ratio: f64,
    pub t3_ratio: f64,
    pub t1_promote: usize,
    pub t2_promote: usize,
}

impl Default for HierarchicalConfig {
    fn default() -> Self {
        Self {
            t1_ratio: 0.40,
            t2_ratio: 0.65,
            t3_ratio: 0.85,
            t1_promote: 2,
            t2_promote: 2,
        }
    }
}

/// One accumulated summary of a tier, read back from a prior compaction entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierRecord {
    pub tier: Tier,
    pub tokens: u64,
}

/// What the hierarchical planner decided to do at this threshold crossing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierAction {
    /// Nothing to fold yet; the caller falls back to a T1 raw summarization so
    /// the automatic trigger still makes progress.
    Idle,
    /// Summarize the oldest raw messages into a new T1 summary.
    SummarizeRaw,
    /// Re-summarize `count` accumulated `from` summaries into one `to` summary.
    Promote { from: Tier, to: Tier, count: usize },
}

/// The pure tier decision: given the live context size, the window, the config
/// and the accumulated tier records (oldest first), which fold to run.
///
/// Highest tier first so the context stays bounded under the top threshold;
/// promotion only fires once enough summaries of the lower tier accumulated AND
/// the context has grown past that tier's ratio.
#[must_use]
pub fn decide_tier_action(
    context_tokens: u64,
    context_window: u64,
    config: &HierarchicalConfig,
    records: &[TierRecord],
) -> TierAction {
    if context_window == 0 {
        return TierAction::Idle;
    }
    let ratio = context_tokens as f64 / context_window as f64;
    let count = |tier: Tier| records.iter().filter(|record| record.tier == tier).count();
    if ratio >= config.t3_ratio && count(Tier::T2) >= config.t2_promote {
        return TierAction::Promote {
            from: Tier::T2,
            to: Tier::T3,
            count: count(Tier::T2),
        };
    }
    if ratio >= config.t2_ratio && count(Tier::T1) >= config.t1_promote {
        return TierAction::Promote {
            from: Tier::T1,
            to: Tier::T2,
            count: count(Tier::T1),
        };
    }
    if ratio >= config.t1_ratio {
        return TierAction::SummarizeRaw;
    }
    TierAction::Idle
}

/// Read the accumulated tier records from the compaction entries on the branch.
/// Only entries tagged with `details.hierarchicalTier` count (the default
/// single-summary compactions are ignored).
#[must_use]
pub fn parse_tier_records(entries: &[FileEntry]) -> Vec<TierRecord> {
    let mut records = Vec::new();
    for entry in entries {
        let FileEntry::Compaction { payload, .. } = entry else {
            continue;
        };
        let Some(tier) = payload
            .details
            .as_ref()
            .and_then(|details| details.get("hierarchicalTier"))
            .and_then(serde_json::Value::as_u64)
            .and_then(Tier::from_number)
        else {
            continue;
        };
        records.push(TierRecord {
            tier,
            tokens: payload.tokens_before,
        });
    }
    records
}

/// The tier a persisted compaction entry was tagged with, if any.
fn entry_tier(payload: &uh_types::session::CompactionEntry) -> Option<Tier> {
    payload
        .details
        .as_ref()
        .and_then(|details| details.get("hierarchicalTier"))
        .and_then(serde_json::Value::as_u64)
        .and_then(Tier::from_number)
}

/// The pre-compaction context estimate (the `tokensBefore` the entry records).
fn context_tokens(entries: &[FileEntry], leaf_id: Option<&str>) -> u64 {
    let context = crate::session::build_session_context(entries, leaf_id);
    compaction::estimate_context_tokens(&context.messages).tokens
}

/// The model-visible message for a session entry (summarizer input), mirroring
/// `compact_session::message_from_entry`.
fn message_from_entry(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => Some(message.clone()),
        FileEntry::CustomMessage { payload, .. } => {
            Some(AgentMessage::Custom(uh_types::session::CustomMessage {
                custom_type: payload.custom_type.clone(),
                content: payload.content.clone(),
                display: payload.display,
                details: payload.details.clone(),
                timestamp: crate::session::timestamp_to_millis(entry.timestamp()),
                rest: serde_json::Map::default(),
            }))
        }
        _ => None,
    }
}

/// The summary-of-summaries request: the accumulated lower-tier summaries under
/// a re-summarization instruction targeting the higher tier.
#[must_use]
pub fn build_promotion_request(from: Tier, to: Tier, summaries: &[String]) -> Vec<AgentMessage> {
    let joined = summaries
        .iter()
        .enumerate()
        .map(|(index, summary)| format!("### Summary {}\n{summary}", index + 1))
        .collect::<Vec<_>>()
        .join("\n\n");
    let instruction = match to {
        Tier::T2 => {
            "The summaries below are T1 context checkpoints. Re-summarize them into ONE denser T2 summary-of-summaries that preserves every goal, decision, file path and next step. Be concise."
        }
        Tier::T3 => {
            "The summaries below are T2 summaries-of-summaries. Ultra-condense them into ONE T3 paragraph that preserves only the essential goal, the latest state, and the immediate next step."
        }
        Tier::T1 => "Re-summarize the summaries below into one concise summary.",
    };
    let text = format!(
        "<summaries tier=\"{}\">\n{joined}\n</summaries>\n\n{instruction}",
        from.label()
    );
    vec![AgentMessage::User(UserMessage {
        content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent {
            text,
            text_signature: None,
            rest: serde_json::Map::default(),
        })]),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })]
}

/// Tag a compaction entry's `details` with its tier (1-based).
fn tag_tier(entry: &mut CompactionEntry, tier: Tier) {
    let details = entry
        .details
        .get_or_insert_with(|| serde_json::Value::Object(Default::default()));
    if let Some(object) = details.as_object_mut() {
        object.insert(
            "hierarchicalTier".to_string(),
            serde_json::Value::from(tier as u8),
        );
    }
}

/// The completion budget for a hierarchical summarizer call (0.8 * reserve).
fn summary_budget(reserve_tokens: u64) -> u64 {
    reserve_tokens.saturating_mul(4) / 5
}

/// Run one hierarchical compaction: decide the tier action, summarize the
/// oldest tier (raw messages for T1, accumulated summaries for a promotion),
/// persist a tier-tagged compaction entry, and return the rebuilt run. The
/// caller rebuilds the live loop context from the session, exactly like the
/// default path.
///
/// # Errors
///
/// Returns the abort error when the run was aborted, or the summarizer /
/// persistence error when a call fails. A skip (nothing new to summarize) is a
/// normal `Ok` outcome carrying the skip message.
pub async fn execute_hierarchical_compaction(
    session: &mut SessionManager,
    options: CompactOptions<'_>,
    config: HierarchicalConfig,
) -> anyhow::Result<CompactOutcome> {
    let started_at = Instant::now();
    let settings = options.settings;
    let leaf_id = session.get_leaf_id().map(str::to_string);
    let entries = session.retained_entries().to_vec();
    let records = parse_tier_records(&entries);
    let tokens_before = context_tokens(&entries, leaf_id.as_deref());
    let action = decide_tier_action(
        tokens_before,
        options.model.context_window,
        &config,
        &records,
    );
    // The automatic trigger fired but the tier planner saw no fold due: still
    // fold the oldest raw tier so the run makes progress.
    let action = match action {
        TierAction::Idle => TierAction::SummarizeRaw,
        other => other,
    };
    uh_agent::abort::throw_if_aborted_signal(options.abort)?;
    let budget = summary_budget(settings.reserve_tokens);
    let (request, tier, first_kept_entry_id, details): (
        Vec<AgentMessage>,
        Tier,
        String,
        CompactionDetails,
    ) = match action {
        TierAction::Promote { from, to, .. } => {
            let summaries: Vec<String> = entries
                .iter()
                .filter_map(|entry| match entry {
                    FileEntry::Compaction { payload, .. } if entry_tier(payload) == Some(from) => {
                        Some(payload.summary.clone())
                    }
                    _ => None,
                })
                .collect();
            let request = build_promotion_request(from, to, &summaries);
            let start = usize::from(matches!(entries.first(), Some(FileEntry::Header { .. })));
            let cut = find_cut_point(&entries, start, entries.len(), settings.keep_recent_tokens);
            let first_kept = entries
                .get(cut.first_kept_entry_index)
                .and_then(FileEntry::id)
                .unwrap_or_default()
                .to_string();
            let details = CompactionDetails {
                read_files: Vec::new(),
                modified_files: Vec::new(),
            };
            (request, to, first_kept, details)
        }
        _ => {
            let preparation = match prepare_compaction(&entries, settings.keep_recent_tokens) {
                Ok(preparation) => preparation,
                Err(skip) => return Ok(CompactOutcome::Skipped(skip.user_message())),
            };
            let cut = preparation.cut;
            let history_end = if cut.is_split_turn {
                cut.turn_start_index.unwrap_or(cut.first_kept_entry_index)
            } else {
                cut.first_kept_entry_index
            };
            let raw: Vec<AgentMessage> = entries[preparation.boundary_start..history_end]
                .iter()
                .filter_map(message_from_entry)
                .collect();
            let request = build_summarization_request(
                &raw,
                options.custom_instructions,
                preparation.previous_summary.as_deref(),
                preparation.recent_state_anchor.as_deref(),
                settings.reserve_tokens,
            );
            let first_kept = entries
                .get(cut.first_kept_entry_index)
                .and_then(FileEntry::id)
                .unwrap_or_default()
                .to_string();
            let prev_compaction_index = entries[..cut.first_kept_entry_index]
                .iter()
                .rposition(|entry| matches!(entry, FileEntry::Compaction { .. }));
            let details = details_for(&raw, &entries, prev_compaction_index);
            (request, Tier::T1, first_kept, details)
        }
    };
    let slice = complete_summary_call(
        &options.model,
        options.api_key.clone(),
        None,
        budget,
        request,
        options.summary_delta.clone(),
        "Hierarchical summarization failed",
    )
    .await?;
    if options
        .abort
        .is_some_and(uh_agent::abort::AbortSignal::is_aborted)
    {
        return Err(uh_agent::abort::aborted_error());
    }
    let result = CompactionResult {
        summary: slice.summary.clone(),
        first_kept_entry_id,
        tokens_before,
        usage: slice.usage.clone(),
    };
    let mut entry = compaction_entry_for(&result, &details, options.custom_instructions);
    tag_tier(&mut entry, tier);
    session.append_compaction(entry.clone())?;
    tracing::info!(
        event = "hierarchical_compaction_end",
        session_id = %session.get_session_id(),
        tier = tier.label(),
        tokens_before,
        outcome = "ok",
    );
    Ok(CompactOutcome::Ran(Box::new(CompactRun {
        result,
        entry,
        duration_ms: started_at.elapsed().as_millis() as u64,
        ipython_state: None,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(tier: Tier, tokens: u64) -> TierRecord {
        TierRecord { tier, tokens }
    }

    #[test]
    fn tier_promotion_accumulates_then_promotes() {
        let config = HierarchicalConfig::default();
        assert_eq!(
            decide_tier_action(5_000, 10_000, &config, &[]),
            TierAction::SummarizeRaw
        );
        let records = [record(Tier::T1, 100)];
        assert_eq!(
            decide_tier_action(5_000, 10_000, &config, &records),
            TierAction::SummarizeRaw
        );
        let records = [record(Tier::T1, 100), record(Tier::T1, 120)];
        assert_eq!(
            decide_tier_action(7_000, 10_000, &config, &records),
            TierAction::Promote {
                from: Tier::T1,
                to: Tier::T2,
                count: 2
            }
        );
        let records = [record(Tier::T2, 100), record(Tier::T2, 120)];
        assert_eq!(
            decide_tier_action(9_000, 10_000, &config, &records),
            TierAction::Promote {
                from: Tier::T2,
                to: Tier::T3,
                count: 2
            }
        );
    }

    #[test]
    fn tier_promotion_respects_ratio_gates() {
        let config = HierarchicalConfig::default();
        let records = [record(Tier::T1, 100), record(Tier::T1, 120)];
        assert_eq!(
            decide_tier_action(6_000, 10_000, &config, &records),
            TierAction::SummarizeRaw
        );
        assert_eq!(
            decide_tier_action(1_000, 10_000, &config, &records),
            TierAction::Idle
        );
        assert_eq!(
            decide_tier_action(9_000, 0, &config, &records),
            TierAction::Idle
        );
    }

    #[test]
    fn tier_numbers_round_trip() {
        for tier in [Tier::T1, Tier::T2, Tier::T3] {
            assert_eq!(Tier::from_number(tier as u64), Some(tier));
        }
        assert_eq!(Tier::from_number(0), None);
        assert_eq!(Tier::from_number(4), None);
        assert_eq!(Tier::T1.index(), 0);
        assert_eq!(Tier::T3.index(), 2);
    }

    #[test]
    fn promotion_request_names_the_target_tier() {
        let request = build_promotion_request(Tier::T1, Tier::T2, &["a".into(), "b".into()]);
        let AgentMessage::User(user) = &request[0] else {
            panic!("promotion request is a user message");
        };
        let UserContent::Blocks(blocks) = &user.content else {
            panic!("blocks");
        };
        let UserContentBlock::Text(text) = &blocks[0] else {
            panic!("text block");
        };
        assert!(text.text.contains("T2 summary-of-summaries"));
        assert!(text.text.contains("### Summary 1"));
        assert!(text.text.contains("### Summary 2"));
    }
}
