//! Agent-driven dynamic compaction (billion-context style), on the session
//! journal: `compress` folds a range into a summary, `decompress` unmasks a
//! block (or renders one folded entry), `search_context` greps the folded
//! originals and the block summaries, and `acp_status` reports the real
//! numbers.
//!
//! Design from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported.
//!
//! All four read the SESSION, never a side store. A `compression_block` row
//! plus the journaled `expanded` / `retired` transitions are the whole state:
//! masking happens at rebuild time
//! ([`crate::session::build_session_context`]), so "decompressing" is
//! appending one transition row — nothing is restored, and a restart renders
//! exactly what the previous process rendered (objective C6).
//!
//! `compress` is the fifth entry point ([`acp_compress`]); its decision and
//! commit live in [`crate::tools::compress::exec`].
//!
//! # Failure list (written BEFORE the code; one test per family)
//!
//! Transitions:
//! 1. `decompress b1` twice appends the `expanded` transition twice (the
//!    second one is a journal write for a state that is already served);
//! 2. the expansion lives in memory only: a restart masks the block again;
//! 3. an unknown block id is answered with the whole call failing AFTER a
//!    valid block in the same call was already expanded (partial effect);
//! 4. a `retired` block is resurrected by `decompress` (it must stay
//!    audit-only: no transition route exists in the tool contract);
//! 5. a block whose coverage left the branch (a rewind) is reported as
//!    expanded while nothing can come back.
//!
//! Entry refs:
//! 6. a ref renders ANOTHER entry's content (the ref → message map is built
//!    off the served rows only, so a folded entry resolves to its neighbour);
//! 7. an unknown ref is answered with an empty body instead of a named error;
//! 8. an elided tool result is rendered as if its full output came back (the
//!    entry only holds the source-truncated text plus its note — the note is
//!    part of what is returned);
//! 9. `decompress({refs})` also unmasks the block the entry belongs to,
//!    inflating the context behind the caller's back;
//! 10. `toFile` silently overwrites an existing file;
//! 11. `toFile` writes the file AND inflates the context anyway.
//!
//! Search:
//! 12. only block summaries are searched, so a motif that exists only in a
//!     folded original is reported missing;
//! 13. a hit in a folded entry does not say which block hides it;
//! 14. an empty query matches everything;
//! 15. the hit set is not deterministic / `limit` is not applied.
//!
//! Status:
//! 16. the context estimate is recomputed from the MASKED rows (the folded
//!     tokens are counted as if they were served);
//! 17. the folded/foldable numbers are labelled with positions (`m{start:05}`)
//!     instead of the rows' persisted refs;
//! 18. a foldable run that spans an active block is offered as foldable (the
//!     batch would then be refused as straddling the block).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use uh_agent::agent::Agent;
use uh_types::ai::{AssistantContentBlock, UserContentBlock};
use uh_types::session::AgentMessage as SessionAgentMessage;

use super::super::compaction::{
    compaction_threshold, estimate_context_tokens, estimate_tokens, CompactionSettings,
};
use super::super::compaction_arms::{AcpNotification, NotificationSink, WindowCredit};
use super::nudge;
use crate::context::{BlockJournal, CompressionBlockState};
use crate::session::manager::SessionManager;
use crate::session::SessionContext;

/// The shared runtime the ACP tools reach: the live session (the served branch
/// and the block append), the agent (context rebuild), the model window and the
/// recent-keep budget.
pub struct AcpRuntime {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub agent: OnceLock<Arc<Agent>>,
    pub window: u64,
    pub keep_recent: u64,
    /// `compaction.reserveTokens`: the configured headroom under the combined
    /// input+output ceiling. The status must report the SAME threshold the
    /// automatic trigger and `_meta.unharnessed.usage.compactAt` use, which
    /// read the configured reserve, never the default.
    pub reserve_tokens: u64,
    /// The output budget the trigger reserves
    /// ([`crate::session_engine::compaction::output_reserve`]). A zero here
    /// (the old hard-coded call) made the reported threshold LATER than the
    /// real one, so the model read a number the engine would never honour.
    pub max_output_tokens: u64,
    /// The `compress` window credit (the forcing scale's state): the tool
    /// refuses outside it, and only the nudge / forced-turn seams open it.
    window_credit: Arc<WindowCredit>,
    /// The folding events a transport drains to publish them as ACP updates.
    notifications: Arc<NotificationSink>,
}

impl AcpRuntime {
    #[must_use]
    pub fn new(
        session: Arc<tokio::sync::Mutex<SessionManager>>,
        window: u64,
        keep_recent: u64,
    ) -> Self {
        Self {
            session,
            agent: OnceLock::new(),
            window,
            keep_recent,
            reserve_tokens: super::super::compaction::DEFAULT_RESERVE_TOKENS,
            max_output_tokens: 0,
            window_credit: Arc::new(WindowCredit::default()),
            notifications: Arc::new(NotificationSink::default()),
        }
    }

    /// The threshold inputs the live trigger uses: the configured reserve and
    /// the output budget the model's request reserves.
    #[must_use]
    pub fn with_threshold(self, reserve_tokens: u64, max_output_tokens: u64) -> Self {
        Self {
            reserve_tokens,
            max_output_tokens,
            ..self
        }
    }

    /// Install the agent once it is built (the context rebuild target).
    pub fn set_agent(&self, agent: Arc<Agent>) {
        let _ = self.agent.set(agent);
    }

    /// The `compress` window credit: one shared handle, so the forcing seams
    /// that open it and the tool that spends it see the same state.
    #[must_use]
    pub fn window_credit(&self) -> &Arc<WindowCredit> {
        &self.window_credit
    }

    /// The folding-event queue a transport drains.
    #[must_use]
    pub fn notifications(&self) -> &Arc<NotificationSink> {
        &self.notifications
    }
}

/// One addressable row of the served branch, in branch order: the served rows
/// and the rows an active block hides, merged back by the ordinal they had in
/// the branch walk ([`crate::session::FoldedRow::position`]).
struct BranchEntry {
    /// The row's persisted `seq` as `mNNNNN` (always present: a row without one
    /// — the compaction summary and a fold line — is not addressable).
    reference: String,
    /// Entry id of the row (what a block's coverage names).
    entry_id: String,
    /// The message the row serves, or would serve if it were visible.
    message: SessionAgentMessage,
    /// The block whose coverage hides this row; `None` when it is served.
    covered_by: Option<String>,
    tokens: u64,
}

/// The branch both the model and the tools address: served rows plus the rows
/// active blocks hide, in branch order.
///
/// [`crate::tools::compress::exec`] merges the same two lists for the
/// planner; this is the read-only twin the three readout tools need, and it
/// owns each message so a caller can render it.
fn branch_entries(context: &SessionContext) -> Vec<BranchEntry> {
    let mut entries: Vec<BranchEntry> = Vec::new();
    let mut served = context.rows.iter().peekable();
    let mut folded = context.folded.iter().peekable();
    loop {
        let take_folded = match (served.peek(), folded.peek()) {
            (Some(row), Some(hidden)) => hidden.position <= row.position,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_folded {
            let Some(hidden) = folded.next() else { break };
            let Some(reference) = hidden.reference.clone() else {
                continue;
            };
            entries.push(BranchEntry {
                reference,
                entry_id: hidden.entry_id.clone(),
                tokens: estimate_tokens(&hidden.message),
                message: hidden.message.clone(),
                covered_by: Some(hidden.block_id.clone()),
            });
            continue;
        }
        let Some(row) = served.next() else { break };
        let Some(message) = context.messages.get(row.message_index) else {
            continue;
        };
        let Some(reference) = row.reference.clone() else {
            continue;
        };
        entries.push(BranchEntry {
            reference,
            entry_id: row.entry_id.clone(),
            tokens: estimate_tokens(message),
            message: message.clone(),
            covered_by: None,
        });
    }
    entries
}

/// Serve a rebuilt context to the live loop, after a journal transition.
async fn install_rebuilt(rt: &AcpRuntime, rebuilt: Vec<SessionAgentMessage>) {
    if let Some(agent) = rt.agent.get() {
        let loop_messages = super::super::compaction_arms::rebuilt_loop_messages_typed(rebuilt);
        agent.set_messages(loop_messages).await;
    }
}

/// Run a `compress` call: journal ONE compression block over the ranges the
/// model named, then rebuild the live loop context so the next turn serves one
/// `<context-fold bN …>` line where the covered messages used to be.
///
/// The decision and the commit live in
/// [`crate::tools::compress::exec::execute`] (pure stages, one atomic
/// append). Everything model-facing — a refusal, a success no-op, the fold
/// receipt — comes back as the tool result text; only a journal write failure
/// is an error.
///
/// # Errors
///
/// Returns an error when the block row cannot be appended to the session file.
pub async fn acp_compress(
    rt: &AcpRuntime,
    call_id: &str,
    content: &str,
) -> anyhow::Result<String> {
    let mut session = rt.session.lock().await;
    let receipt =
        crate::tools::compress::exec::execute(&mut session, call_id, content, rt.window_credit())?;
    // One event per block that actually landed: a refusal or a no-op journals
    // nothing and therefore publishes nothing.
    if let Some(fold) = &receipt.fold {
        rt.notifications().push(AcpNotification::Fold {
            block_id: fold.block_id.clone(),
            refs: fold.refs.clone(),
            tokens_before: fold.tokens_before,
            tokens_after: fold.tokens_after,
            gain: fold.gain,
        });
    }
    if !receipt.applied {
        // A refusal or a no-op changes nothing: the live context already
        // matches the journal, and rebuilding it would be a needless reset.
        return Ok(receipt.text);
    }
    let rebuilt = super::rebuilt_context_after_compaction(&session);
    drop(session);
    install_rebuilt(rt, rebuilt).await;
    Ok(receipt.text)
}

/// One foldable span of the served branch: the persisted refs of its first and
/// last row, the message count and the summed token estimate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressibleSpan {
    pub start_ref: String,
    pub end_ref: String,
    pub msgs: usize,
    pub tokens: u64,
}

/// The foldable spans of the served branch: maximal runs of SERVED rows the
/// `compress` planner would actually fold, oldest first.
///
/// This is the one predicate the `acp_status` readout offers, and it must agree
/// with [`crate::tools::compress::plan`] — a surface that recommends a range the
/// tool refuses sends the model round a loop it cannot win. The protection
/// rules are therefore the planner's own, imported from its public constants:
///
/// - the last [`plan::RECENT_MESSAGES`] entries and the last
///   [`plan::RECENT_TOKENS`] tokens are never foldable (suffix window, not a
///   count);
/// - the newest [`plan::COMPRESS_EXCHANGE_KEEP_RECENT`] live
///   `compress`/`decompress` exchanges stay visible (a failed exchange is not
///   metadata and stays foldable);
/// - a run shorter than [`MIN_COVERAGE_TOKENS`] is not offered: the tool
///   refuses it as too small, so offering it would be advice it cannot honour;
/// - a run never straddles an active block (its covered rows split the runs).
///
/// The media rule of the planner is not mirrored here: an entry whose media has
/// no re-access handle is not filtered out, so a span can still be refused as
/// all-media-blocked. That is the one remaining divergence between this
/// readout and the tool (declared, see the objective R6); the media decision
/// lives in `tools/compress/plan.rs`'s `Media` and should be exported with the
/// same predicate.
#[must_use]
pub fn compressible_spans(_rt: &AcpRuntime, session: &SessionManager) -> Vec<CompressibleSpan> {
    let context = session.active_context();
    let entries = branch_entries(&context);
    let protected = protected_entries(&entries);
    let mut spans: Vec<CompressibleSpan> = Vec::new();
    let mut run: Option<(usize, usize, u64)> = None;
    for (index, entry) in entries.iter().enumerate() {
        if entry.covered_by.is_some() || protected.contains(&index) {
            if let Some((start, end, tokens)) = run.take() {
                offer_span(&entries, start, end, tokens, &mut spans);
            }
            continue;
        }
        run = Some(match run {
            Some((start, _, tokens)) => (start, index, tokens.saturating_add(entry.tokens)),
            None => (index, index, entry.tokens),
        });
    }
    if let Some((start, end, tokens)) = run {
        offer_span(&entries, start, end, tokens, &mut spans);
    }
    spans
}

/// Push one run when it is large enough for the planner's coverage floor.
fn offer_span(
    entries: &[BranchEntry],
    start: usize,
    end: usize,
    tokens: u64,
    spans: &mut Vec<CompressibleSpan>,
) {
    if tokens < u64::from(crate::tools::compress::range::MIN_COVERAGE_TOKENS) {
        return;
    }
    spans.push(span_of(entries, start, end, tokens));
}

/// The indices the planner's protection removes: the recent tail (by the last
/// N entries and by the last N tokens) plus the newest live ACP exchanges.
fn protected_entries(entries: &[BranchEntry]) -> HashSet<usize> {
    let mut protected: HashSet<usize> = HashSet::new();
    for at in entries.len().saturating_sub(crate::tools::compress::plan::RECENT_MESSAGES)
        ..entries.len()
    {
        protected.insert(at);
    }
    let mut suffix = 0u64;
    for at in (0..entries.len()).rev() {
        if suffix < u64::from(crate::tools::compress::plan::RECENT_TOKENS) {
            protected.insert(at);
        }
        suffix = suffix.saturating_add(entries[at].tokens);
    }
    let recent = recent_acp_exchanges(entries);
    if !recent.is_empty() {
        for (at, entry) in entries.iter().enumerate() {
            if exchange_id(&entry.message).is_some_and(|id| recent.contains(id)) {
                protected.insert(at);
            }
        }
    }
    protected
}

/// The ids of the [`plan::COMPRESS_EXCHANGE_KEEP_RECENT`] newest live
/// `compress`/`decompress` exchanges (call halves, oldest first). A failed
/// exchange applied nothing and is not metadata, so it never protects.
fn recent_acp_exchanges(entries: &[BranchEntry]) -> HashSet<&str> {
    let mut order: Vec<&str> = Vec::new();
    for entry in entries {
        let SessionAgentMessage::Assistant(assistant) = &entry.message else {
            continue;
        };
        let Some(call) = assistant.content.iter().find_map(|block| match block {
            AssistantContentBlock::ToolCall(call)
                if crate::tools::compress::plan::ACP_TOOLS
                    .iter()
                    .any(|tool| tool.eq_ignore_ascii_case(&call.name)) =>
            {
                Some(call)
            }
            _ => None,
        }) else {
            continue;
        };
        if !order.iter().any(|id| *id == call.id) {
            order.push(call.id.as_str());
        }
    }
    // The result half of a failed call is not metadata; drop those ids.
    let failed: HashSet<&str> = entries
        .iter()
        .filter(|entry| exchange_failed(&entry.message))
        .filter_map(|entry| exchange_id(&entry.message))
        .collect();
    order
        .into_iter()
        .filter(|id| !failed.contains(id))
        .rev()
        .take(crate::tools::compress::plan::COMPRESS_EXCHANGE_KEEP_RECENT)
        .collect()
}

/// The exchange id a row carries (a tool call's id, or a tool result's).
fn exchange_id(message: &SessionAgentMessage) -> Option<&str> {
    match message {
        SessionAgentMessage::Assistant(assistant) => assistant.content.iter().find_map(|block| {
            match block {
                AssistantContentBlock::ToolCall(call) => Some(call.id.as_str()),
                _ => None,
            }
        }),
        SessionAgentMessage::ToolResult(result) => Some(result.tool_call_id.as_str()),
        _ => None,
    }
}

/// Whether this is the result half of a `compress`/`decompress` exchange that
/// applied NOTHING. Read from the receipt's own prefix (the same three the
/// executor writes), so a failed exchange stays foldable.
fn exchange_failed(message: &SessionAgentMessage) -> bool {
    let SessionAgentMessage::ToolResult(result) = message else {
        return false;
    };
    if !crate::tools::compress::plan::ACP_TOOLS
        .iter()
        .any(|tool| tool.eq_ignore_ascii_case(&result.tool_name))
    {
        return false;
    }
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim_start();
    ["[Compression FAILED", "[Compression refused", "[Compression no-op"]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// The span naming the persisted refs of `entries[start..=end]`.
fn span_of(entries: &[BranchEntry], start: usize, end: usize, tokens: u64) -> CompressibleSpan {
    CompressibleSpan {
        start_ref: entries[start].reference.clone(),
        end_ref: entries[end].reference.clone(),
        msgs: end - start + 1,
        tokens,
    }
}

/// The context readout, from ONE walk: `acp_status` (the model-facing text)
/// and the ACP `_meta.unharnessed.context` payload both render this, so a
/// surface can never report numbers the tool's own readout contradicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextStatus {
    /// The anchored context estimate the served loop pays (masked rows are not
    /// served, so a fold lowers it).
    pub estimate_tokens: u64,
    /// The model's context window.
    pub window: u64,
    /// The automatic compaction threshold on that window.
    pub threshold: u64,
    /// The served messages (block fold lines included).
    pub served_messages: usize,
    /// The active blocks' ids, sorted.
    pub blocks: Vec<String>,
    /// The rows those blocks mask.
    pub masked_entries: usize,
    /// The token estimate of those masked rows.
    pub masked_tokens: u64,
    /// The token estimate of the summaries served in their place.
    pub summary_tokens: u64,
    /// What is left foldable, oldest first.
    pub foldable: Vec<CompressibleSpan>,
}

impl ContextStatus {
    /// The tokens the active folds save: what they mask minus what the
    /// summaries serving in its place cost.
    #[must_use]
    pub fn saved_tokens(&self) -> u64 {
        self.masked_tokens.saturating_sub(self.summary_tokens)
    }

    /// The nudge band this estimate sits in on the window (`None` below the
    /// first band, and for an unknown window).
    #[must_use]
    pub fn band(&self) -> Option<nudge::NudgeBand> {
        nudge::band_for(self.estimate_tokens, self.window)
    }
}

/// Read the context status: the estimate, the window, the threshold, what the
/// active blocks mask and what is left foldable.
///
/// Every ref is a row's persisted `mNNNNN`; no count is positional. The
/// masked/served token counts are read from the same walk the rebuild serves.
#[must_use]
pub fn acp_context_status(rt: &AcpRuntime, session: &SessionManager) -> ContextStatus {
    let context = session.active_context();
    let estimate = estimate_context_tokens(&context.messages);
    // R5: the same three inputs as the live trigger and
    // `_meta.unharnessed.usage.compactAt` — the configured reserve and the
    // request's output budget. The old call used the default reserve and a
    // zero output budget, so the status announced a threshold the engine
    // would never fire on.
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: rt.reserve_tokens,
        keep_recent_tokens: rt.keep_recent,
    };
    let threshold = compaction_threshold(rt.window, rt.max_output_tokens, &settings);
    let masked_tokens: u64 = context
        .folded
        .iter()
        .map(|row| estimate_tokens(&row.message))
        .sum();
    // R8: count from the JOURNAL, not from what currently masks. A block whose
    // coverage a rewind removed still exists and still answers `decompress b1`
    // ("covers rows this branch no longer holds"), so announcing it as absent
    // contradicted the tool. The journal is the block count; the masked figures
    // stay the served walk's.
    let mut blocks: Vec<String> = match BlockJournal::scan(session.retained_entries()) {
        Ok(journal) => journal
            .blocks()
            .iter()
            .filter(|block| !block.expanded && !block.retired)
            .map(|block| block.block.block_id.clone())
            .collect(),
        // An unreadable journal serves the context unmasked; report what the
        // served walk sees rather than inventing block ids.
        Err(_) => context
            .folded
            .iter()
            .map(|row| row.block_id.clone())
            .collect(),
    };
    blocks.sort_unstable();
    blocks.dedup();
    let summary_tokens: u64 = context
        .messages
        .iter()
        .filter(|message| {
            matches!(
                message,
                SessionAgentMessage::Custom(custom)
                    if custom.custom_type == crate::context::CONTEXT_FOLD
            )
        })
        .map(estimate_tokens)
        .sum();
    ContextStatus {
        estimate_tokens: estimate.tokens,
        window: rt.window,
        threshold,
        served_messages: context.messages.len(),
        blocks,
        masked_entries: context.folded.len(),
        masked_tokens,
        summary_tokens,
        foldable: compressible_spans(rt, session),
    }
}

/// Report the context estimate, the window, the compaction threshold, what the
/// active blocks mask and what is left foldable, as the model reads it.
#[must_use]
pub fn acp_status(rt: &AcpRuntime, session: &SessionManager) -> String {
    let status = acp_context_status(rt, session);
    let mut out = format!(
        "context: ~{} tokens / window {} (threshold {})\nmessages: {} served\ncompressed: {} active block(s) mask {} entr{} (~{} tokens) behind ~{} tokens of summaries",
        status.estimate_tokens,
        status.window,
        status.threshold,
        status.served_messages,
        status.blocks.len(),
        status.masked_entries,
        if status.masked_entries == 1 { "y" } else { "ies" },
        status.masked_tokens,
        status.summary_tokens
    );
    if status.foldable.is_empty() {
        out.push_str("\nfoldable: (none)");
    } else {
        for span in &status.foldable {
            let _ = write!(
                out,
                "\nfoldable: {}–{} ({} msg(s), ~{} tokens)",
                span.start_ref, span.end_ref, span.msgs, span.tokens
            );
        }
    }
    out
}

/// One `search_context` hit, in report order.
struct Hit {
    label: String,
    snippet: String,
}

/// Run a `search_context` call: grep the **folded originals** and the block
/// summaries for `query` (case-insensitive).
///
/// A hit in a folded entry names the block that hides it (it is out of the
/// served context but still readable through `decompress({refs})`); a hit in a
/// summary names its block and the block's journal state. The served messages
/// are deliberately not searched — the model can already see them.
#[must_use]
pub fn acp_search(session: &SessionManager, query: &str, limit: Option<usize>) -> String {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return "search_context: empty query matches nothing".to_string();
    }
    let context = session.active_context();
    let entries = branch_entries(&context);
    let journal = match BlockJournal::scan(session.retained_entries()) {
        Ok(journal) => journal,
        Err(error) => return format!("search_context: {error}"),
    };
    let mut hits: Vec<Hit> = Vec::new();
    // Blocks first (journal order), then the folded originals (branch order):
    // both derive from the file, so the same session answers the same list.
    for block in journal.blocks() {
        let state = if block.retired {
            "retired"
        } else if block.expanded {
            "expanded"
        } else {
            "active"
        };
        if let Some(snippet) = snippet_around(&block.block.summary, &needle) {
            hits.push(Hit {
                label: format!(
                    "block {} ({state}, {} covered entr{}, {} chars)",
                    block.block.block_id,
                    block.block.coverage.len(),
                    if block.block.coverage.len() == 1 {
                        "y"
                    } else {
                        "ies"
                    },
                    block.block.summary.chars().count()
                ),
                snippet,
            });
        }
    }
    for entry in entries.iter().filter(|entry| entry.covered_by.is_some()) {
        let text = entry_text(&entry.message);
        let Some(snippet) = snippet_around(&text, &needle) else {
            continue;
        };
        let block = entry.covered_by.as_deref().unwrap_or_default();
        hits.push(Hit {
            label: format!(
                "{} (folded into {block}, {} chars)",
                entry.reference,
                text.chars().count()
            ),
            snippet,
        });
    }
    if hits.is_empty() {
        return format!("search_context: no folded block or summary matches {query:?}");
    }
    let limit = limit.unwrap_or(5).max(1);
    let total = hits.len();
    let shown = hits.iter().take(limit).collect::<Vec<_>>();
    let mut out = format!(
        "search_context: {total} match(es) for {query:?}{} (showing {})",
        if total > shown.len() {
            format!(", {} more", total - shown.len())
        } else {
            String::new()
        },
        shown.len()
    );
    for hit in shown {
        let _ = write!(out, "\n- {}: {}", hit.label, hit.snippet);
    }
    out
}

/// A window of `content` around the first match of `needle` (already
/// lowercased), bounded to keep the snippet short.
///
/// Lowercasing can CHANGE byte lengths (`İ` lowercases to two chars, `ẞ` to
/// `ß`), so a byte offset found in the lowercased copy does not index the
/// original: searching the original with the lowercased copy's offset sliced a
/// window that drifted by one byte per such character. The offset is therefore
/// mapped back through a per-char table built while lowering.
pub(crate) fn snippet_around(content: &str, needle: &str) -> Option<String> {
    const RADIUS: usize = 80;
    let (lower, to_original) = lowercase_with_offsets(content);
    let at = lower.find(needle)?;
    // The match spans `at..at + needle.len()` of the lowercased copy; map its
    // start and end back to byte offsets of the original.
    let start_at = offset_in_original(&to_original, at);
    let end_at = offset_in_original(&to_original, at.saturating_add(needle.len()));
    let start = char_boundary_at(content, start_at.saturating_sub(RADIUS));
    let end = char_boundary_at(content, end_at.saturating_add(RADIUS).min(content.len()));
    let mut snippet = content[start..end].to_string();
    if start > 0 {
        snippet.insert_str(0, "...");
    }
    if end < content.len() {
        snippet.push_str("...");
    }
    Some(snippet)
}

/// `content.to_lowercase()` plus, for every byte offset of the lowercase form,
/// the byte offset of the original character that produced it.
///
/// `to_original` is non-decreasing and ends at `content.len()`; an offset past
/// its last entry maps to the end of the original.
fn lowercase_with_offsets(content: &str) -> (String, Vec<usize>) {
    let mut lower = String::with_capacity(content.len());
    let mut to_original: Vec<usize> = Vec::with_capacity(content.len() + 1);
    for (original_offset, character) in content.char_indices() {
        let before = lower.len();
        for lowered in character.to_lowercase() {
            lower.push(lowered);
        }
        let produced = lower.len() - before;
        // Every byte the character produced maps back to its own start; the
        // final sentinel maps the end of the string.
        to_original.extend(std::iter::repeat_n(original_offset, produced));
    }
    to_original.push(content.len());
    (lower, to_original)
}

/// The original byte offset for a lowercased byte offset (`lower.len()` and
/// past map to the end of the original).
fn offset_in_original(to_original: &[usize], at: usize) -> usize {
    to_original
        .get(at)
        .copied()
        .or_else(|| to_original.last().copied())
        .unwrap_or(0)
}

/// The nearest char boundary at or before `index`.
fn char_boundary_at(text: &str, index: usize) -> usize {
    let mut i = index.min(text.len());
    while i > 0 && !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The text an entry holds, exactly as the row stores it.
///
/// A tool result that was truncated AT THE SOURCE keeps its
/// `[... N chars omitted ...]` note: nothing here can recover bytes the
/// session never held, and pretending otherwise is the one lie a restore path
/// must not tell. Images render as a placeholder line (their bytes are not
/// text and are already archived on disk or behind a handle).
fn entry_text(message: &SessionAgentMessage) -> String {
    fn blocks(content: &[UserContentBlock]) -> String {
        content
            .iter()
            .filter_map(|block| match block {
                UserContentBlock::Text(text) => Some(text.text.clone()),
                UserContentBlock::Image(image) => Some(format!("[image {}]", image.mime_type)),
                UserContentBlock::Raw(raw) => raw
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    match message {
        SessionAgentMessage::User(user) => match &user.content {
            uh_types::ai::UserContent::Text(text) => text.clone(),
            uh_types::ai::UserContent::Blocks(content) => blocks(content),
        },
        SessionAgentMessage::Custom(custom) => match &custom.content {
            uh_types::ai::UserContent::Text(text) => text.clone(),
            uh_types::ai::UserContent::Blocks(content) => blocks(content),
        },
        SessionAgentMessage::ToolResult(result) => blocks(&result.content),
        SessionAgentMessage::Assistant(assistant) => assistant
            .content
            .iter()
            .filter_map(|block| match block {
                AssistantContentBlock::Text(text) => Some(text.text.clone()),
                AssistantContentBlock::ToolCall(call) => {
                    Some(format!("[tool call: {} {}]", call.name, call.id))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        SessionAgentMessage::BashExecution(bash) => bash.output.clone(),
        SessionAgentMessage::CompactionSummary(summary) => summary.summary.clone(),
    }
}

/// What one requested block resolved to, before anything is written.
enum BlockOutcome {
    /// Active and entirely on this branch: appending `expanded` restores it.
    Expand { maskable: bool },
    /// Already expanded: the coverage is already served.
    AlreadyExpanded,
    /// Audit-only: it never masks again, and no tool route makes it mask.
    Retired,
    /// A block row this build cannot parse (its id is still owned).
    Unparsable,
}

impl BlockOutcome {
    fn line(&self, block_id: &str, coverage: usize) -> String {
        match self {
            Self::Expand { maskable: true } => format!(
                "- {block_id} expanded: its {coverage} covered entr{} come back in place of the \
                 <context-fold {block_id} …> line",
                if coverage == 1 { "y" } else { "ies" }
            ),
            Self::Expand { maskable: false } => format!(
                "- {block_id} covers rows this branch no longer holds — nothing to bring back"
            ),
            Self::AlreadyExpanded => format!(
                "- {block_id} was already expanded — its coverage is already served, nothing written"
            ),
            Self::Retired => format!(
                "- {block_id} is retired (kept for audit, it never masks again) — nothing written"
            ),
            Self::Unparsable => format!(
                "- {block_id} has a journal row this build cannot parse — nothing to expand"
            ),
        }
    }
}

/// Run a `decompress` call.
///
/// Two selectors, two behaviours:
/// - `blockIds` journal an `expanded` transition per block, so the NEXT
///   rebuild serves the coverage in place of that block's `<context-fold …>`
///   line. Nothing is copied or restored: the originals never left the file.
/// - `refs` render the ORIGINAL content of one entry each — whether it is
///   folded or not — without changing what is masked. This is the recovery
///   path for a row whose bytes were elided at the source (the note travels
///   with it: the session never held more).
///
/// `toFile` writes that content to a file instead of returning it, and then
/// nothing is unmasked either: the point is not to re-inflate the context.
///
/// Every id and every ref is resolved BEFORE the first write, so a call naming
/// one unknown target writes nothing at all.
///
/// # Errors
///
/// Returns an error for an empty selector, an unknown block id or an unknown
/// ref (named), a `toFile` target that already exists, a file write failure, or
/// a journal append failure.
pub async fn acp_decompress(
    rt: &AcpRuntime,
    block_ids: &[String],
    refs: &[String],
    to_file: Option<&str>,
) -> anyhow::Result<String> {
    let block_ids: Vec<String> = block_ids
        .iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    let refs: Vec<String> = refs
        .iter()
        .map(|reference| reference.trim().to_string())
        .filter(|reference| !reference.is_empty())
        .collect();
    if block_ids.is_empty() && refs.is_empty() {
        anyhow::bail!(
            "decompress: pass blockIds (unfold blocks, e.g. [\"b3\"]) or refs (restore one \
             entry, e.g. [\"m00123\"])"
        );
    }
    let to_file = to_file.map(str::trim).filter(|path| !path.is_empty());

    let mut session = rt.session.lock().await;
    let context = session.active_context();
    let entries = branch_entries(&context);
    let journal = BlockJournal::scan(session.retained_entries())
        .map_err(|error| anyhow::anyhow!("decompress: {error}"))?;
    let branch_ids: HashSet<&str> = context
        .rows
        .iter()
        .map(|row| row.entry_id.as_str())
        .chain(context.folded.iter().map(|row| row.entry_id.as_str()))
        .collect();
    let by_ref: HashMap<&str, &BranchEntry> = entries
        .iter()
        .map(|entry| (entry.reference.as_str(), entry))
        .collect();

    // Phase 1: resolve everything, write nothing.
    let mut outcomes: Vec<(String, BlockOutcome)> = Vec::with_capacity(block_ids.len());
    for block_id in &block_ids {
        let outcome = match journal.get(block_id) {
            Some(block) if block.retired => BlockOutcome::Retired,
            Some(block) if block.expanded => BlockOutcome::AlreadyExpanded,
            Some(block) => BlockOutcome::Expand {
                maskable: block.coverage_is_on(&branch_ids),
            },
            None if journal.tombstones().iter().any(|id| id == block_id) => {
                BlockOutcome::Unparsable
            }
            None => anyhow::bail!(
                "decompress: no block {block_id} in this session's journal ({})",
                known_blocks(&journal)
            ),
        };
        outcomes.push((block_id.clone(), outcome));
    }
    let mut restored: Vec<(&BranchEntry, String)> = Vec::with_capacity(refs.len());
    for reference in &refs {
        let Some(entry) = by_ref.get(reference.as_str()) else {
            anyhow::bail!(
                "decompress: no entry with ref {reference} on the served branch \
                 (the refs are the ones the <acp> tags name)"
            );
        };
        restored.push((entry, entry_text(&entry.message)));
    }

    // `toFile`: the bytes go to disk and the context is left as it is.
    if let Some(path) = to_file {
        if std::path::Path::new(path).exists() {
            anyhow::bail!(
                "decompress: {path} already exists — pass a new path (decompress never \
                 overwrites a file)"
            );
        }
        let mut body = String::new();
        for (block_id, outcome) in &outcomes {
            let Some(block) = journal.get(block_id) else {
                continue;
            };
            if !matches!(outcome, BlockOutcome::Expand { maskable: true }) {
                continue;
            }
            for entry in &entries {
                if block.block.coverage.contains(&entry.entry_id) {
                    if !body.is_empty() {
                        body.push_str("\n\n");
                    }
                    let _ = writeln!(body, "# {block_id} {}", entry.reference);
                    body.push_str(&entry_text(&entry.message));
                }
            }
        }
        for (entry, text) in &restored {
            if !body.is_empty() {
                body.push_str("\n\n");
            }
            let _ = writeln!(body, "# {}", entry.reference);
            body.push_str(text);
        }
        let bytes = body.len();
        std::fs::write(path, &body)
            .map_err(|error| anyhow::anyhow!("decompress: write {path}: {error}"))?;
        return Ok(format!(
            "decompress: {bytes} byte(s) written to {path} (the context was not inflated)"
        ));
    }

    // In place: journal one transition per active block, then rebuild once.
    //
    // R7: the rebuild runs even when a later append FAILS. A failure on block 2
    // used to skip it, so block 1's transition reached the file while the loop
    // kept serving the pre-call context — journal and loop diverged with no
    // note. One transition per block is still one atomic append each (the
    // manager's own `append_entry`), and the error names exactly what landed,
    // so the live loop is never behind the journal.
    let transitions: Vec<&str> = outcomes
        .iter()
        .filter_map(|(block_id, outcome)| {
            matches!(outcome, BlockOutcome::Expand { maskable: true })
                .then_some(block_id.as_str())
        })
        .collect();
    let (applied, failure) = apply_expansions(&transitions, |block_id| {
        session.append_compression_block_state(&CompressionBlockState::expanded(block_id))
    });
    let mut lines: Vec<String> = Vec::with_capacity(outcomes.len());
    for (block_id, outcome) in &outcomes {
        let coverage = journal
            .get(block_id)
            .map_or(0, |block| block.block.coverage.len());
        lines.push(outcome.line(block_id, coverage));
    }
    let rebuilt = super::rebuilt_context_after_compaction(&session);
    drop(session);
    if !applied.is_empty() {
        install_rebuilt(rt, rebuilt).await;
    }
    if let Some(failure) = failure {
        anyhow::bail!(
            "{failure} \u{2014} the context was rebuilt from the journal; applied before the \
             failure: {}",
            if applied.is_empty() {
                "none".to_string()
            } else {
                applied.join(", ")
            }
        );
    }
    let mut out = lines.join("\n");
    for (entry, text) in &restored {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let block = entry.covered_by.as_deref().map_or_else(String::new, |block_id| {
            format!("folded into {block_id}, ")
        });
        let _ = write!(
            out,
            "decompress: {} ({block}{} chars)\n{text}",
            entry.reference,
            text.chars().count()
        );
    }
    Ok(out)
}

/// Apply the `expanded` transitions in order and stop at the first write
/// failure, returning what landed. Split out of [`acp_decompress`] so the
/// failure path is testable: the caller rebuilds whenever `applied` is
/// non-empty, even when `failure` is set, so the journal and the live loop can
/// never diverge (R7).
pub(crate) fn apply_expansions<'a>(
    transitions: &[&'a str],
    mut append: impl FnMut(&str) -> std::io::Result<String>,
) -> (Vec<&'a str>, Option<String>) {
    let mut applied: Vec<&'a str> = Vec::with_capacity(transitions.len());
    for block_id in transitions {
        if let Err(error) = append(block_id) {
            return (
                applied,
                Some(format!("decompress: journal {block_id}: {error}")),
            );
        }
        applied.push(block_id);
    }
    (applied, None)
}

/// The blocks a session journal holds, for an unknown-id refusal to name them.
fn known_blocks(journal: &BlockJournal) -> String {
    let mut ids: Vec<&str> = journal
        .blocks()
        .iter()
        .map(|block| block.block.block_id.as_str())
        .collect();
    ids.extend(journal.tombstones().iter().map(String::as_str));
    ids.sort_unstable();
    if ids.is_empty() {
        "the journal holds no block yet".to_string()
    } else {
        format!("known: {}", ids.join(", "))
    }
}
