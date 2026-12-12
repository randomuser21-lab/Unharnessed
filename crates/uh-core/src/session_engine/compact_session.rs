//! `/compact` execution: resolve the cut over session entries, run the
//! summarizer, persist the compaction entry, and rebuild the agent context.

use uh_types::session::{AgentMessage, FileEntry};

use super::compaction::{estimate_context_tokens, find_cut_point, CutPointResult};
// The bare `compaction_exec` binding serves the child summarization module
// path literals; only the test-seam estimator references it now.
#[cfg(test)]
use super::compaction_exec;
use super::compaction_exec::{
    build_summarization_request, build_turn_prefix_request, compaction_entry_for,
    complete_summary_call, details_for, file_ops_block, split_summary, summed_usage,
    CompactionDetails, CompactionResult, SummaryCallError, SummaryDeltaSink, SummarySlice,
    NO_PRIOR_HISTORY,
};
use super::compaction_utils;
use crate::session::manager::SessionManager;

// The summarization math (the two summary calls' completion budgets, the
// chars/4 request estimate, and the exact-request window estimator the
// auxiliary-model routing consults) moved to the child module; the module
// bindings above keep the child's `super::compaction_exec::` and
// `super::compaction_utils::` path literals resolving unchanged.
mod summarization;

// The REPL's generic byte scratchpad (a disk-backed key -> content map) behind
// the `context.*` host handlers. It is NOT the compaction mechanism: dynamic
// compaction lives on the session journal (`mod acp` below).
pub mod scratchpad;
// Agent-driven dynamic compaction (billion-context style): `<acp>` history tags
// and the `compress` / `acp_status` tools the model drives itself. The gentle /
// emergency nudge that drives adoption lives in the child; both are adapted from
// billion-context (https://github.com/ranxianglei/billion-context, MIT).
pub mod acp;
#[cfg(test)]
mod acp_tests;
pub mod nudge;
use summarization::{history_summary_completion_budget, turn_prefix_summary_completion_budget};
// Re-exported for the test seam (`compact_session::tests` reaches it via
// `use super::*`); production builds the request bodies once and estimates
// from them with `required_summary_request_tokens`.
#[cfg(test)]
pub(crate) use summarization::estimate_summary_request_tokens;

// The recent-state-anchor selection (the newest retained assistant text
// the history summary anchors on, with its tail-truncation bound) moved to
// the child module; the pub(super) bump serves its cross-module caller
// (prepare_compaction).
mod recent_state_anchor;

// The preparation (the skip guards, the prior-compaction boundary and
// previous-summary anchors, the cut resolution, and the session-cut test
// seam) moved to the child module; the pub use re-exports keep every
// compact_session:: path stable (the facade's execute_compaction and
// the tests glob).
mod prepare;
pub use prepare::{prepare_compaction, CompactSkip, CompactionPreparation};

// The cut's resolution against the fold journal (`des-model` D3): a base
// compaction never cuts through an active block's coverage.
mod block_cut;
// The session-cut test seam is re-exported for the tests glob only (prod has no
// `compute_cut` re-export).
#[cfg(test)]
pub(crate) use prepare::compute_cut;

// The test mass (the in-file unit battery) moved to the child module at
// the same tree position (compact_session::tests) and splits by test
// family under compact_session::tests; the moved blocks keep their
// `super` and `super::super` path literals, and these session_engine
// module bindings re-anchor those literals one level deeper (the same
// pattern the summarization bindings above serve for
// `super::compaction_exec::`).
#[cfg(test)]
use super::{compaction, messages, session_message_to_loop};
#[cfg(test)]
mod tests;

/// Options for `execute_compaction`.
pub struct CompactOptions<'a> {
    /// The model used for summarization.
    pub model: uh_types::ai::Model,
    /// Resolved API key (None falls back to provider env resolution).
    pub api_key: Option<String>,
    /// `/compact <instructions>` guidance.
    pub custom_instructions: Option<&'a str>,
    /// Compaction settings (reserve/keep budgets).
    pub settings: super::compaction::CompactionSettings,
    /// The run's abort signal (TS `AbortSignal` threaded through
    /// `_performCompaction` -> `compact`): checked before the summarizer
    /// request and again after it resolves, before the compaction commits —
    /// a late abort never lands a committed compaction. `None` for
    /// surfaces without an abort trigger (headless runs).
    pub abort: Option<&'a uh_agent::abort::AbortSignal>,
    /// The auxiliary-model routing context (TS #2411): when present, the
    /// summarizer wire calls resolve their model through the
    /// `auxiliaryModel` setting with a context-window fit check, falling
    /// back to the caller's session model. `None` keeps the session model.
    pub auxiliary: Option<&'a super::auxiliary_model::AuxiliaryModelContext>,
    /// The live summary-delta sink ([`SummaryDeltaSink`]): the history
    /// summarizer call streams its text deltas through it live, in
    /// arrival order, and the run flushes the parts the live stream
    /// cannot carry in order — a split turn's marker with its completed
    /// turn-prefix summary (the concurrent call's raw chunks would
    /// interleave out of final order) and the file-operations suffix —
    /// so a client accumulating every delta holds exactly the summary
    /// the run commits (the daemon's `compaction_summary_delta`
    /// broadcast for the expanded TUI's live block). `None` keeps the
    /// one-shot completion — the summarizer call itself is identical
    /// either way; only the stream consumption differs.
    pub summary_delta: Option<SummaryDeltaSink>,
}

/// The model-visible message produced by a session entry (summarizer input).
/// Tool results are kept: they hold what the cells observed, which the
/// summary must carry (the serializer bounds each one).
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
        // Prior compactions are kept context, not summarizer input; the new
        // compaction covers their retained span.
        _ => None,
    }
}

/// The pre-compaction context estimate the compaction entry records as
/// `tokensBefore` (TS `prepareCompaction`:
/// `estimateContextTokens(buildSessionContext(pathEntries).messages)`): the
/// last non-error/aborted assistant usage — the probe-measured context of
/// the live provider — plus a chars/4 estimate of the messages that trail
/// it, or a full chars/4 estimate when no valid usage exists yet. Error
/// and aborted turns never anchor the estimate: their usage is not a real
/// measurement, and TS `getLastAssistantUsageInfo` skips them too.
fn context_tokens(entries: &[FileEntry], leaf_id: Option<&str>) -> u64 {
    let context = crate::session::build_session_context(entries, leaf_id);
    estimate_context_tokens(&context.messages).tokens
}

/// The post-compaction ceiling a re-anchored cut must respect: the compaction
/// exists to bring the context back under `window - reserve`, so a cut moved
/// back to keep an active block whole is accepted only while the retained tail
/// still fits that ceiling. Beyond it the block is retired instead, and the
/// compaction still reaches its target.
///
/// An unknown window (0) falls back to [`super::compaction::DEFAULT_CONTEXT_WINDOW`]
/// like the threshold arithmetic does; the reserve is the session's resolved
/// `compaction.reserveTokens`.
fn post_compaction_ceiling(options: &CompactOptions<'_>) -> u64 {
    let window = if options.model.context_window == 0 {
        super::compaction::DEFAULT_CONTEXT_WINDOW
    } else {
        options.model.context_window
    };
    window.saturating_sub(options.settings.reserve_tokens)
}

/// The loaded rows on the leaf's ancestor path, in file order. A local
/// equivalent of `SessionManager::get_branch` that (a) resolves the leaf
/// fallback without needing a durable marker and (b) works on a windowed
/// load, where the index-based manager accessor asserts.
fn branch_entries(entries: &[FileEntry], leaf_id: Option<&str>) -> Vec<FileEntry> {
    let Some(leaf_id) = leaf_id else {
        return Vec::new();
    };
    let by_id: std::collections::HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id, index)))
        .collect();
    let mut path = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut current = Some(leaf_id);
    while let Some(id) = current {
        let Some(&index) = by_id.get(id) else {
            break;
        };
        if !visited.insert(index) {
            break;
        }
        path.push(entries[index].clone());
        current = entries[index].parent_id();
    }
    path.reverse();
    path
}

/// One completed compaction run: the result plus the entry to persist.
#[derive(Debug, Clone, PartialEq)]
pub struct CompactRun {
    pub result: CompactionResult,
    pub entry: uh_types::session::CompactionEntry,
    /// The whole compaction's wall duration (the `agent timing` compaction
    /// stage; measured here once, centrally, for every arm).
    pub duration_ms: u64,
    /// The post-compaction `ipython_state` kernel-persistence notice, when a
    /// kernel was running (TS `_syncKernelStateAfterCompaction`): the row is
    /// already durable and in the live context; surfaces broadcast it as a
    /// `message_start`/`message_end` pair.
    pub ipython_state: Option<uh_types::session::CustomMessage>,
}

/// What `/compact` did. `Skipped` carries the TS `CompactionSkippedError`
/// message; the caller treats a skip as a silent no-op (TS
/// `_executeQueuedSessionCommand` returns without a result row).
#[derive(Debug, Clone, PartialEq)]
pub enum CompactOutcome {
    Ran(Box<CompactRun>),
    Skipped(&'static str),
}

/// Run compaction over the session: summarize the pre-cut prefix, persist the
/// entry, and return the rebuilt post-compaction context messages.
///
/// # Errors
///
/// Returns an error when the compaction preparation or the summarizer call
/// fails, or when the compaction entry cannot be persisted. A skipped
/// compaction is a normal `Ok` outcome carrying the skip message.
pub async fn execute_compaction(
    session: &mut SessionManager,
    options: CompactOptions<'_>,
) -> anyhow::Result<CompactOutcome> {
    let started_at = std::time::Instant::now();
    // Compaction is a lifecycle step: one line at entry, one at commit.
    tracing::info!(
        event = "compaction_start",
        session_id = %session.get_session_id(),
    );
    let all_entries = session.retained_entries();
    // Resolve the cut over the active branch (the root-to-leaf path), never
    // the whole session file: after a rewind the abandoned rows remain in
    // the file, and a cut that lands on one names a `first_kept_entry_id`
    // the live context walk cannot find — dropping the entire kept tail.
    // A file loaded without a durable leaf marker falls back to its last
    // row, matching `build_session_context`'s leaf resolution. The
    // compaction row is still appended to the file by `append_compaction`
    // below; only the cut input is branch-scoped.
    let leaf_id = session
        .get_leaf_id()
        .or_else(|| all_entries.last().and_then(FileEntry::id));
    let entries = branch_entries(all_entries, leaf_id);
    let preparation = match prepare_compaction(&entries, options.settings.keep_recent_tokens) {
        Ok(preparation) => preparation,
        Err(skip) => {
            // Every arm settles the lifecycle pair: a skip is an outcome,
            // not a silent return.
            tracing::info!(
                event = "compaction_end",
                session_id = %session.get_session_id(),
                tokens_before = 0u64,
                tokens_after = 0u64,
                outcome = "skipped",
                reason = %skip.user_message(),
            );
            return Ok(CompactOutcome::Skipped(skip.user_message()));
        }
    };
    // D3 (`des-model`, LE POINT DE RUPTURE): a base compaction may not cut
    // through an active block's coverage. The cut is resolved against the
    // journal BEFORE anything is summarized: a stranded block either re-anchors
    // the cut back to its coverage head (the whole fold stays served, accepted
    // only while the retained tail still fits the post-compaction ceiling) or is
    // journaled `retired` once the compaction commits, so the journal never
    // claims an active coverage nobody serves.
    let plan = block_cut::resolve_cut_around_blocks(
        &entries,
        preparation.cut,
        preparation.boundary_start,
        post_compaction_ceiling(&options),
    );
    if plan.cut != preparation.cut || !plan.retired.is_empty() {
        super::compaction_trace::trace(
            "compact.block_cut",
            &serde_json::json!({
                "decision": if plan.retired.is_empty() { "shifted" } else { "retired" },
                "naturalCut": preparation.cut.first_kept_entry_index,
                "chosenCut": plan.cut.first_kept_entry_index,
                "variant": if plan.cut.is_split_turn { "split-turn" } else { "turn" },
                "retired": plan.retired,
            }),
        );
    }
    let cut = plan.cut;
    let previous_summary = preparation.previous_summary;
    let recent_state_anchor = preparation.recent_state_anchor;
    let first_kept_entry = entries
        .get(cut.first_kept_entry_index)
        .and_then(|entry| entry.id())
        .unwrap_or_default()
        .to_string();

    // Messages the summarizer sees (TS prepareCompaction): the conversation
    // since the prior compaction's retained boundary, plus the prefix of a
    // split turn (turnPrefixMessages).
    let history_end = if cut.is_split_turn {
        cut.turn_start_index.unwrap_or(cut.first_kept_entry_index)
    } else {
        cut.first_kept_entry_index
    };
    let history: Vec<AgentMessage> = entries[preparation.boundary_start..history_end]
        .iter()
        .filter_map(message_from_entry)
        .collect();
    let turn_prefix_messages: Vec<AgentMessage> = entries[history_end..cut.first_kept_entry_index]
        .iter()
        .filter_map(message_from_entry)
        .collect();
    super::compaction_trace::trace(
        "compact.cut_prepared",
        &serde_json::json!({
            "entries": entries.len(),
            "firstKeptEntryIndex": cut.first_kept_entry_index,
            "isSplitTurn": cut.is_split_turn,
            "historyMessages": history.len(),
            "turnPrefixMessages": turn_prefix_messages.len(),
        }),
    );
    // Reuse the branch walk above: the tokens-before estimate reads the
    // same root-to-leaf path, so it walks the branch slice instead of the
    // whole file (which a rewind leaves with abandoned rows).
    let tokens_before = context_tokens(&entries, leaf_id);
    super::compaction_trace::trace(
        "compact.tokens_before_computed",
        &serde_json::json!({ "tokensBefore": tokens_before }),
    );
    let prev_compaction_index = entries[..cut.first_kept_entry_index]
        .iter()
        .rposition(|entry| matches!(entry, FileEntry::Compaction { .. }));
    // A run aborted before the summarizer request never starts one (TS
    // `throwIfAborted` at the top of the provider call).
    uh_agent::abort::throw_if_aborted_signal(options.abort)?;

    // TS `compact`: a split-turn cut runs TWO summarizer calls — the
    // history summary (the normal summarizer, floor(0.8*reserve) tokens)
    // and the turn-prefix summary (its own instruction, floor(0.5*reserve)
    // tokens) — concurrently; a non-split cut makes the single history
    // call. A split with no summarizable history makes no history wire
    // call at all and stands in the literal "No prior history.". The
    // history call carries the previous-summary update mode on both paths
    // (TS passes the prior compaction's summary to `generateSummary`; the
    // turn-prefix call never gets it) — a non-split cut with no new
    // history still makes the update wire call.
    // TS #2411 (`_resolveAuxiliaryModel`): the summary calls run with
    // their own prompt prefix (a different system prompt, no tools), so
    // on the session model they can never hit the session's cached
    // prefix and re-read their whole input at peak price — route them to
    // the configured auxiliary model when it is set, usable, and its
    // known window fits the exact requests this run will issue; fall back
    // to the session model otherwise (the pre-#2411 behavior). The
    // resolution reads settings.json/models.json/auth storage (and a
    // `!command` secret key resolves a subprocess when configured), so it
    // runs on the blocking pool, never the async executor.
    // Build each summarizer wire body ONCE: the auxiliary-model window
    // estimate and the wire call below share the same request, so the
    // conversation is serialized and the prompt formatted a single time
    // per request instead of once per consumer. A split turn with no
    // summarizable history issues no history request (the literal
    // stand-in runs there).
    let issues_history_call =
        !history.is_empty() || !cut.is_split_turn || turn_prefix_messages.is_empty();
    let history_request = issues_history_call.then(|| {
        build_summarization_request(
            &history,
            options.custom_instructions,
            previous_summary.as_deref(),
            recent_state_anchor.as_deref(),
            options.settings.reserve_tokens,
        )
    });
    let turn_prefix_request = (!turn_prefix_messages.is_empty())
        .then(|| build_turn_prefix_request(&turn_prefix_messages));
    let (model, api_key, summary_headers) = match options.auxiliary {
        Some(context) => {
            let required = summarization::required_summary_request_tokens(
                history_request.as_deref(),
                turn_prefix_request.as_deref(),
                options.settings.reserve_tokens,
            );
            let join = {
                let context = context.clone();
                let session_model = options.model.clone();
                let session_api_key = options.api_key.clone();
                tokio::task::spawn_blocking(move || {
                    super::auxiliary_model::resolve_auxiliary_model(
                        &context,
                        "compaction summary",
                        &session_model,
                        session_api_key.as_deref(),
                        Some(required),
                    )
                })
            };
            // A JoinError (the closure panicked) degrades to the session
            // fallback; the resolver itself never panics — every unusable
            // selector resolves to the fallback with the warning. The
            // fallback keeps the merged headers (the registry's single
            // owner of the team header).
            let routed = join.await.unwrap_or_else(|_| {
                super::auxiliary_model::session_fallback_with_headers(
                    context,
                    &options.model,
                    options.api_key.clone(),
                )
            });
            (routed.model, routed.api_key, routed.headers)
        }
        None => (options.model.clone(), options.api_key.clone(), None),
    };
    let history_max_tokens = history_summary_completion_budget(options.settings.reserve_tokens);
    let turn_prefix_max_tokens =
        turn_prefix_summary_completion_budget(options.settings.reserve_tokens);
    super::compaction_trace::trace(
        "compact.summarizer_request",
        &serde_json::json!({
            "historyMaxTokens": history_max_tokens,
            "turnPrefixMaxTokens": turn_prefix_max_tokens,
        }),
    );
    let history_call = async {
        // A split turn whose kept cut leaves no summarizable history issues
        // no history wire call (TS `messagesToSummarize.length > 0 ?
        // generateSummary(...) : "No prior history."`): `history_request` is
        // `None` exactly then, and the literal stand-in is the history slice
        // the live block carries too (the flush below appends the split
        // marker and the prefix behind it, exactly like the committed
        // summary).
        let Some(request) = history_request else {
            if let Some(sink) = options.summary_delta.as_ref() {
                sink(NO_PRIOR_HISTORY);
            }
            super::compaction_trace::trace(
                "compact.summarizer_no_history",
                &serde_json::Value::Null,
            );
            return Ok(SummarySlice {
                summary: NO_PRIOR_HISTORY.to_string(),
                usage: None,
            });
        };
        complete_summary_call(
            &model,
            api_key.clone(),
            summary_headers.clone(),
            history_max_tokens,
            request,
            options.summary_delta.clone(),
            "Summarization failed",
        )
        .await
    };
    let turn_prefix_call = async {
        // `turn_prefix_request` is `None` unless the cut carries a turn
        // prefix (a non-split cut leaves the slice empty), so its absence is
        // the no-prefix-call arm.
        let Some(request) = turn_prefix_request else {
            return Ok::<Option<SummarySlice>, anyhow::Error>(None);
        };
        let slice = complete_summary_call(
            &model,
            api_key.clone(),
            summary_headers.clone(),
            turn_prefix_max_tokens,
            request,
            // The turn-prefix call never streams live: the split join
            // runs it concurrently with the history call, and its chunks
            // interleaved into the live sink would land out of the
            // final order (the committed summary is history, split
            // marker, prefix). The completed prefix flushes through the
            // sink after the join, so the live block converges to the
            // exact committed summary.
            None,
            "Turn prefix summarization failed",
        )
        .await?;
        Ok(Some(slice))
    };
    let (history_slice, turn_prefix_slice) = tokio::join!(history_call, turn_prefix_call);
    let history_slice = history_slice?;
    // A provider can refuse the turn prefix alone, read without the
    // history that frames it (a safety classifier on a bare fragment).
    // The history summary already covers everything before the turn, so
    // the cut moves back to the turn start and the whole turn stays.
    let refused_prefix = turn_prefix_slice.as_ref().err().is_some_and(|error| {
        error
            .downcast_ref::<SummaryCallError>()
            .is_some_and(SummaryCallError::is_content_refusal)
    }) && !history.is_empty();
    let (turn_prefix_slice, first_kept_entry, details) = if refused_prefix {
        super::compaction_trace::trace(
            "compact.turn_prefix_refused",
            &serde_json::json!({ "firstKeptEntryIndex": history_end }),
        );
        let first_kept_entry = entries[history_end].id().unwrap_or_default().to_string();
        let details = details_for(&history, &entries, prev_compaction_index);
        (None, first_kept_entry, details)
    } else {
        // Split turns retain their suffix, but their prefix file operations
        // still belong in the summary details (TS prepareCompaction extracts
        // from messagesToSummarize plus turnPrefixMessages). This arm owns
        // both slices, so the scan takes them by value instead of cloning
        // the history to append the prefix to it; the refused-prefix arm
        // above summarizes the history alone.
        let file_op_messages: Vec<AgentMessage> =
            history.into_iter().chain(turn_prefix_messages).collect();
        let details: CompactionDetails =
            details_for(&file_op_messages, &entries, prev_compaction_index);
        (turn_prefix_slice?, first_kept_entry, details)
    };
    super::compaction_trace::trace(
        "compact.summarizer_resolved",
        &serde_json::json!({
            "summaryBytes": history_slice.summary.len()
                + turn_prefix_slice
                    .as_ref()
                    .map_or(0, |slice| slice.summary.len()),
        }),
    );
    // A summarizer that produced no text must not be persisted as an empty
    // compaction (the audit's empty-summary repro): the model reply is the
    // summary, and an empty one is a failure, not a checkpoint. The
    // no-history split arm stands in the literal `NO_PRIOR_HISTORY`, so it
    // is non-empty here and never trips this guard.
    let mut model_summary_text = history_slice.summary.clone();
    if let Some(prefix) = turn_prefix_slice.as_ref() {
        model_summary_text.push_str(&prefix.summary);
    }
    if model_summary_text.trim().is_empty() {
        return Err(anyhow::anyhow!(
            "Summarization failed: the model produced an empty summary"
        ));
    }

    // The summarizer resolved while the run was aborted: the compaction is
    // cancelled before it commits (TS `_performCompaction`'s
    // `if (signal.aborted) throw` between the summary and the ledger).
    if options
        .abort
        .is_some_and(uh_agent::abort::AbortSignal::is_aborted)
    {
        tracing::info!(
            event = "compaction_end",
            session_id = %session.get_session_id(),
            tokens_before,
            tokens_after = tokens_before,
            outcome = "aborted",
        );
        return Err(uh_agent::abort::aborted_error());
    }

    // The live block converges to the exact committed summary: the
    // history streamed live above (its own call, in order), and the
    // parts the live stream has not carried — the split marker with the
    // completed turn-prefix summary (kept off the concurrent call so its
    // chunks never interleave out of final order) and the
    // file-operations suffix (which never flows through the summarizer)
    // flush through the sink here, in the final summary's own order. A
    // client accumulating every delta therefore holds precisely the text
    // the settled `compaction_end` carries.
    // The task ledger is spliced MECHANICALLY: the summarizer was told to
    // preserve it, but its output is lossy by design. What the model wrote
    // with `ledger.*` comes back verbatim, not as the summarizer's guess.
    let ledger_block = crate::ledger::ledger_block(session.active_ledger_state().as_ref());
    if let Some(sink) = options.summary_delta.as_ref() {
        let mut remainder = match &turn_prefix_slice {
            Some(prefix) => split_summary("", &prefix.summary),
            None => String::new(),
        };
        remainder.push_str(&file_ops_block(
            &details.read_files,
            &details.modified_files,
        ));
        if let Some(block) = &ledger_block {
            remainder.push_str("\n\n");
            remainder.push_str(block);
        }
        if !remainder.is_empty() {
            sink(&remainder);
        }
    }
    // Result + persistence (TS `compact`): the split join carries the
    // turn-prefix summary behind the history summary under the TS marker,
    // and the file-operation block rides the summary on both paths.
    let mut summary = match &turn_prefix_slice {
        Some(prefix) => split_summary(&history_slice.summary, &prefix.summary),
        None => history_slice.summary.clone(),
    };
    summary.push_str(&file_ops_block(
        &details.read_files,
        &details.modified_files,
    ));
    if let Some(block) = &ledger_block {
        summary.push_str("\n\n");
        summary.push_str(block);
    }
    let mut slices = vec![history_slice];
    if let Some(prefix) = turn_prefix_slice {
        slices.push(prefix);
    }
    let result = CompactionResult {
        summary,
        // Moved, not cloned: the entry builder and the append below are the
        // only other owners, and each takes its own copy from here.
        first_kept_entry_id: first_kept_entry,
        tokens_before,
        usage: summed_usage(&slices),
    };
    let entry = compaction_entry_for(&result, &details, options.custom_instructions);
    // TS `appendCompaction` persists the full record: `details`,
    // `fromHook`, `customInstructions` and `usage` ride on the durable row alongside the summary, boundary,
    // and token count.
    session.append_compaction(entry.clone())?;
    // The compaction is committed; the cut now decides what the journal must
    // say about the blocks it could not keep whole. One `retired` event per
    // stranded block — never a mutation — so a restart folds the same journal
    // the run served.
    for block_id in &plan.retired {
        match session.append_compression_block_state(
            &crate::context::CompressionBlockState::retired(block_id),
        ) {
            Ok(_) => super::compaction_trace::trace(
                "compact.block_retired",
                &serde_json::json!({ "blockId": block_id }),
            ),
            Err(error) => tracing::warn!(
                event = "compaction_block_retire_failed",
                block_id = %block_id,
                error = %error,
                "a base compaction cut through an active block and the retired \
                 transition could not be journaled"
            ),
        }
    }
    super::compaction_trace::trace(
        "compact.entry_appended",
        &serde_json::json!({
            "firstKeptEntryId": result.first_kept_entry_id,
            "persisted": session.is_persisted(),
        }),
    );
    // The committed compaction: token counts on both sides of the cut.
    let tokens_after = context_tokens(session.retained_entries(), session.get_leaf_id());
    tracing::info!(
        event = "compaction_end",
        session_id = %session.get_session_id(),
        tokens_before = result.tokens_before,
        tokens_after,
        model = %model.id,
        outcome = "ok",
    );
    Ok(CompactOutcome::Ran(Box::new(CompactRun {
        result,
        entry,
        duration_ms: started_at.elapsed().as_millis() as u64,
        ipython_state: None,
    })))
}

/// Rebuild the live agent context after compaction. Keep session-only roles
/// (especially the compaction boundary) until the provider conversion seam.
#[must_use]
pub fn rebuilt_context_after_compaction(session: &SessionManager) -> Vec<AgentMessage> {
    session.active_context().messages.clone()
}

#[cfg(test)]
mod branch_tests {
    use super::*;

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    /// A rewind leaves abandoned rows in the file; the cut input must
    /// follow the leaf's parent chain instead (the audit's rewind repro).
    #[test]
    fn branch_entries_follows_the_rewound_leaf() {
        let mut session = SessionManager::in_memory(std::path::Path::new("/tmp/uh-branch"));
        let first = session.append_message(user("first")).unwrap();
        let abandoned = session.append_message(user("abandoned")).unwrap();
        session.branch(&first);
        let kept = session.append_message(user("new prompt")).unwrap();
        session.append_message(user("abandoned tip")).unwrap();
        session.branch(&kept);

        let branch = branch_entries(session.retained_entries(), Some(&kept));
        let ids: Vec<&str> = branch.iter().filter_map(FileEntry::id).collect();
        // This in-memory fixture has no header row: the kept branch is
        // exactly `first` plus the new prompt appended after the rewind.
        assert_eq!(branch.len(), 2, "first + new prompt");
        assert!(ids.contains(&first.as_str()));
        assert!(ids.contains(&kept.as_str()));
        assert!(!ids.contains(&abandoned.as_str()));
    }
}
