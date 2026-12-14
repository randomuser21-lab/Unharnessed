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
//!     batch would then be refused as straddling the block);
//! 19. a block whose coverage a rewind left off the branch is COUNTED as
//!     active, so the same readout says "1 active block(s) mask 0 entries" and
//!     `_meta.unharnessed.context.blocks` names a block that hides nothing
//!     (the count must be the masking walk's, not the journal's; the journal's
//!     answer — "covers rows this branch no longer holds" — belongs to the
//!     block's own `decompress` receipt).
//!
//! `toFile` (its own list is in `facp_tests` below):
//! 20. a call with NOTHING to write creates a zero-byte file and answers with
//!     a success line (already expanded / rewound / retired / active but
//!     serving no row);
//! 21. a relative `toFile` target resolves against the PROCESS cwd, not the
//!     session's, and the receipt names the caller's string, not the path;
//! 22. the archive walk asks `Vec::contains` per served row per block and
//!     composes the whole file in a `String` under the session lock.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, OnceLock};

use uh_agent::agent::Agent;
use uh_types::ai::{AssistantContentBlock, UserContentBlock};
use uh_types::session::AgentMessage as SessionAgentMessage;

use super::super::compaction::{
    compaction_threshold, estimate_tokens_with_fold_savings, estimate_tokens, CompactionSettings,
};
use super::super::compaction_arms::{AcpNotification, NotificationSink, WindowCredit};
use super::nudge;
use crate::context::{BlockJournal, CompressionBlockState};
use crate::search::{Algorithm, DocKind, DocRole, Options, SearchDoc};
use crate::session::manager::SessionManager;
use crate::session::SessionContext;
use crate::tools::compress::plan::OwnedEntry;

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
pub async fn acp_compress(rt: &AcpRuntime, call_id: &str, content: &str) -> anyhow::Result<String> {
    let mut session = rt.session.lock().await;
    let receipt =
        crate::tools::compress::exec::execute(&mut session, call_id, content, rt.window_credit())?;
    // One event per block that actually landed: a refusal or a no-op journals
    // nothing and therefore publishes nothing.
    if let Some(fold) = &receipt.fold {
        rt.notifications().push(AcpNotification::Fold {
            block_id: fold.block_id.clone(),
            run_id: fold.run_id.clone(),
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
    // Install while still holding the session lock: dropping it first let a
    // concurrent append land between the rebuild snapshot and the install,
    // and the stale rebuilt list clobbered it.
    install_rebuilt(rt, rebuilt).await;
    Ok(receipt.text)
}

/// The foldable spans of the served branch, THE planner's own predicate: a
/// re-export of [`crate::tools::compress::plan::FoldableRun`], so `acp_status`
/// and the nudge can never recommend a range the tool refuses — the
/// protection contract is applied once, in [`plan::foldable_runs`], and both
/// readers consume it.
///
/// (R6, resolved upstream on `fix-tools` and merged: the unique predicate is
/// [`plan::foldable_runs(branch: &[OwnedEntry])`]; this module no longer
/// recomputes the recent tail, the live ACP exchanges, the media rule or the
/// size floor locally.)
pub use crate::tools::compress::plan::FoldableRun as CompressibleSpan;

/// The foldable spans of the served branch, oldest first: the planner's own
/// [`plan::foldable_runs`] over the rows this readout serves.
///
/// The walk is the same [`branch_entries`] merge the three readout tools use;
/// each row is lifted into the planner's owned shape with
/// [`OwnedEntry::from_message`], so the extraction (role, exchange id, failed
/// receipt, media) has one home instead of one copy per caller.
#[must_use]
pub fn compressible_spans(_rt: &AcpRuntime, session: &SessionManager) -> Vec<CompressibleSpan> {
    let context = session.active_context();
    let entries = branch_entries(&context);
    let owned: Vec<OwnedEntry> = entries
        .iter()
        .map(|entry| {
            OwnedEntry::from_message(
                &entry.reference,
                &entry.entry_id,
                u32::try_from(entry.tokens).unwrap_or(u32::MAX),
                &entry.message,
                entry.covered_by.as_deref(),
            )
        })
        .collect();
    crate::tools::compress::plan::foldable_runs(&owned)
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
    /// The active blocks' ids, sorted: the blocks that mask at least one row
    /// of the served branch (a block whose coverage a rewind left off the
    /// branch is journaled, not active here).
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

/// Read the context status: the estimate, the window, the threshold, which
/// blocks mask what and what is left foldable.
///
/// Every ref is a row's persisted `mNNNNN`; no count is positional. The
/// masked/served token counts are read from the same walk the rebuild serves.
#[must_use]
pub fn acp_context_status(rt: &AcpRuntime, session: &SessionManager) -> ContextStatus {
    context_status(rt, session, true)
}

/// [`acp_context_status`], and whether the caller needs the foldable plan.
///
/// The plan is the most expensive part of the readout — it clones every served
/// and masked message, estimates each body and runs the planner over them — and
/// only the `acp_status` TEXT consumes it. The ACP `_meta.unharnessed.context`
/// update reads four numbers and is published on every assistant message, so it
/// asks for `false` and the work is not done at all (it used to be computed and
/// thrown away once per turn).
#[must_use]
pub fn acp_context_status_for_meta(rt: &AcpRuntime, session: &SessionManager) -> ContextStatus {
    context_status(rt, session, false)
}

fn context_status(rt: &AcpRuntime, session: &SessionManager, with_foldable: bool) -> ContextStatus {
    let context = session.active_context();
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
    // Failure 19: the active blocks are the ones that MASK on the branch this
    // readout serves — the same walk that produced `masked_entries` and
    // `masked_tokens`, so the four numbers of the readout can never contradict
    // each other. Counting the journal instead (the R8 rule) made a rewind
    // before a block print "1 active block(s) mask 0 entries" and put `b1` in
    // `_meta.unharnessed.context.blocks` while nothing was folded: the block is
    // journaled and still answers `decompress b1` ("covers rows this branch no
    // longer holds"), but from the served view it masks nothing, and `saved
    // tokens` was already 0. Two notions, two surfaces: the journal's answer
    // stays in the `decompress` receipt, the status reports what is served.
    let mut blocks: Vec<String> = context
        .folded
        .iter()
        .map(|row| row.block_id.clone())
        .collect();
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
    // THE ESTIMATOR DOES NOT SEE A FOLD. `estimate_context_tokens` anchors on
    // the last assistant usage and adds only what follows it; the masked rows a
    // fold removed sat BEFORE that anchor (they were part of the measured
    // prompt), so the fold's saving never reaches the number, while the served
    // fold line is counted on top of it. The correction is PER FOLD LINE:
    // `estimate_tokens_with_fold_savings` subtracts `(masked - fold line)`
    // only for fold lines served AFTER the anchor — a fold line at or before
    // the anchor was already folded into the measured prompt, so subtracting
    // it again double-counts (the old band-aid subtracted EVERY block's
    // saving whenever the LAST fold line was after the anchor). The same
    // correction now feeds the threshold/nudge arms
    // (`threshold_due_with_masked`), not just this readout. With no anchor
    // the estimate is already the sum of the SERVED messages (the masked
    // rows are not among them), so nothing is subtracted.
    let mut masked_by_block: HashMap<&str, u64> = HashMap::new();
    for row in &context.folded {
        let entry = masked_by_block.entry(row.block_id.as_str()).or_insert(0);
        *entry = entry.saturating_add(estimate_tokens(&row.message));
    }
    let masked_pairs: Vec<(String, u64)> = masked_by_block
        .into_iter()
        .map(|(id, tokens)| (id.to_string(), tokens))
        .collect();
    let estimate_tokens =
        estimate_tokens_with_fold_savings(&context.messages, &masked_pairs).tokens;
    ContextStatus {
        estimate_tokens,
        window: rt.window,
        threshold,
        served_messages: context.messages.len(),
        blocks,
        masked_entries: context.folded.len(),
        masked_tokens,
        summary_tokens,
        foldable: if with_foldable {
            compressible_spans(rt, session)
        } else {
            Vec::new()
        },
    }
}

/// Report the context estimate, the window, the compaction threshold, what the
/// active blocks mask and what is left foldable, as the model reads it.
#[must_use]
pub fn acp_status(rt: &AcpRuntime, session: &SessionManager) -> String {
    let status = acp_context_status(rt, session);
    // The numbers the model is shown, on one line: the audit trail of "what
    // did the harness believe about the context when it nudged" is otherwise
    // only reproducible from the conversation.
    tracing::info!(
        event = "acp_status",
        session_id = %session.get_session_id(),
        estimate_tokens = status.estimate_tokens,
        window = status.window,
        threshold = status.threshold,
        served_messages = status.served_messages,
        blocks = status.blocks.len(),
        masked_entries = status.masked_entries,
        masked_tokens = status.masked_tokens,
        foldable_runs = status.foldable.len(),
    );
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

/// Run a `search_context` call: search the **folded originals** and the block
/// summaries for `query`.
///
/// The matching and the ranking belong to [`crate::search`] (the reference's
/// `substring` algorithm: one lowercased substring count PER QUERY TERM, so a
/// multi-word query is an OR and not one literal phrase — the phrase-only
/// matcher this function used to carry answered "no match" to every query
/// whose words were not adjacent). This function owns only what the engine
/// cannot know: the labels (block state, covered count) and the snippets.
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
    // The branch's journal, not the file's: a hit is a promise that the same
    // branch can render that text (`decompress`), so a block a rewind left off
    // this branch is neither listed nor its summary searched. The file-wide
    // scan listed it while the originals half of this same answer (which walks
    // the branch) stayed silent, and `decompress` then refused the block with
    // "covers rows this branch no longer holds".
    let branch_ids = context.branch_entry_ids();
    let journal = match BlockJournal::scan_on_branch(session.retained_entries(), &branch_ids) {
        Ok(journal) => journal,
        Err(error) => return format!("search_context: {error}"),
    };
    let mut docs: Vec<SearchDoc> = Vec::new();
    let mut labels: Vec<(String, String)> = Vec::new();
    // Blocks first (journal order), then the folded originals (branch order):
    // both derive from the file, so the same session answers the same list.
    // A branch-scoped journal keeps every block row of the FILE (only the
    // transitions are scoped), so the rows this branch holds are selected here:
    // a block whose own row a rewind left behind is not a promise this branch
    // can keep.
    // The rows a summary stands in for: the SUBTREE, restricted to the rows
    // this branch can actually render (a block row is not an entry).
    let addressable: HashSet<&str> = entries
        .iter()
        .map(|entry| entry.entry_id.as_str())
        .collect();
    for block in journal
        .blocks()
        .iter()
        .filter(|block| block.is_anchored_on(&branch_ids))
    {
        let covered = journal
            .effective_coverage(&block.block.block_id, &branch_ids)
            .iter()
            .filter(|id| addressable.contains(**id))
            .count();
        // §5: a block whose own line is covered is (still) active, but it is
        // INSIDE another block: the id to unfold is the root, so the hit names
        // it. Without that the model read "active" and called
        // `decompress b1`, which the hierarchy refuses — three surfaces, two
        // answers.
        let inside = journal
            .covering_block(&block.block.block_id, &branch_ids)
            .map(|_| {
                journal
                    .root_block(&block.block.block_id, &branch_ids)
                    .to_string()
            });
        let state = match (&inside, block.retired, block.expanded) {
            (_, true, _) => "retired".to_string(),
            (_, _, true) => "expanded".to_string(),
            (Some(root), _, _) => format!("active, inside {root}"),
            (None, _, _) => "active".to_string(),
        };
        labels.push((
            format!(
                "block {} ({state}, {} covered entr{}, {} chars)",
                block.block.block_id,
                covered,
                if covered == 1 { "y" } else { "ies" },
                block.block.summary.chars().count()
            ),
            block.block.summary.clone(),
        ));
        docs.push(SearchDoc {
            kind: DocKind::Block,
            reference: block.block.block_id.clone(),
            // The summary alone. The reference scores `topic + summary`
            // (`blockDocs`), but its summaries do not carry the header line;
            // ours do (`content::header_line` stores it inside `summary`), so
            // prefixing the topic doubled every topic word's score and made the
            // snippet (built from the summary) disagree with what was searched.
            text: block.block.summary.clone(),
            block_id: Some(block.block.block_id.clone()),
            role: None,
            tokens: 0,
            order: docs.len(),
        });
    }
    for entry in entries.iter().filter(|entry| entry.covered_by.is_some()) {
        let text = entry_text(&entry.message);
        let block = entry.covered_by.as_deref().unwrap_or_default();
        labels.push((
            format!(
                "{} (folded into {block}, {} chars)",
                entry.reference,
                text.chars().count()
            ),
            text.clone(),
        ));
        docs.push(SearchDoc {
            kind: DocKind::Message,
            reference: entry.reference.clone(),
            text,
            block_id: Some(block.to_string()),
            role: Some(match entry.message {
                SessionAgentMessage::User(_) => DocRole::User,
                SessionAgentMessage::Assistant(_) => DocRole::Assistant,
                _ => DocRole::Tool,
            }),
            tokens: entry.tokens,
            order: docs.len(),
        });
    }
    let limit = limit.unwrap_or(5).max(1);
    // The engine ranks every doc (`search_context` keeps the reference's
    // substring algorithm and its ~zero floor, `src/decompress-shared.ts:869`:
    // one literal occurrence is a positive signal, and the fuzzy channel's
    // n-grams would turn a garbage query into a weak match).
    let ranked = crate::search::search_hits(
        &docs,
        &needle,
        Options {
            algorithm: Algorithm::Substring,
            limit: docs.len().max(1),
            min_score: 1e-9,
        },
    );
    tracing::info!(
        event = "acp_search",
        session_id = %session.get_session_id(),
        query = %needle,
        corpus = docs.len(),
        hits = ranked.len(),
        shown = ranked.len().min(limit),
        limit,
    );
    if ranked.is_empty() {
        return format!("search_context: no folded block or summary matches {query:?}");
    }
    let total = ranked.len();
    let shown = ranked.iter().take(limit).collect::<Vec<_>>();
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
        let (label, text) = &labels[hit.order];
        let snippet = snippet_for(text, &needle)
            .unwrap_or_else(|| crate::search::preview(text, &needle, 160));
        let _ = write!(out, "\n- {label}: {snippet}");
    }
    out
}

/// The snippet of `text` around the FIRST query term it holds.
///
/// `search_context` no longer requires the whole phrase (the words of a query
/// may sit in different places), so the window follows the first term that is
/// actually there instead of the literal query.
fn snippet_for(text: &str, needle: &str) -> Option<String> {
    needle
        .split_whitespace()
        .find_map(|term| snippet_around(text, term))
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
/// A tool CALL renders its name, its id and its arguments: the arguments are
/// what the row stores, and a restore path that dropped them served a
/// `[tool call: bash toolu_x]` placeholder where the promise is `the exact
/// bytes of entries`.
///
/// A tool result that was truncated AT THE SOURCE keeps its
/// `[... N chars omitted ...]` note: nothing here can recover bytes the
/// session never held, and pretending otherwise is the one lie a restore path
/// must not tell. Images render as a placeholder line (their bytes are not
/// text and are already archived on disk or behind a handle).
/// The rows of `block_id`'s SUBTREE that the branch can render, and how many of
/// them arrive through a covered block (§4: `34 covered entries (8 of them
/// through b1)`).
///
/// The count has to be the subtree — a receipt that counted the direct list
/// told the model "2 entries" for an archive holding 12 of them — and it has to
/// be restricted to ADDRESSABLE rows: a block row renders nothing, so counting
/// it inflated every parent by one per child.
/// §2.4 — is this block's fold line addressable on this branch?
///
/// ONE rule: the branch serves the line, or a block requested in the SAME call
/// uncovers it. The chain is walked up (a block may be covered by a covered
/// block), so `["b1","b2"]` is not enough when `b3` covers `b2` — the answer is
/// then a refusal naming `b3`, never a half-applied call.
fn addressable(
    journal: &BlockJournal,
    block_id: &str,
    requested: &HashSet<&str>,
    ids: &HashSet<&str>,
) -> bool {
    let mut id = block_id.to_string();
    let mut visited: HashSet<String> = HashSet::new();
    while visited.insert(id.clone()) {
        let Some(parent) = journal.covering_block(&id, ids) else {
            return true;
        };
        if !requested.contains(parent) {
            return false;
        }
        id = parent.to_string();
    }
    // A cycle: the fold refuses one (I3a), and refusing the call is the safe
    // answer for a hand-edited journal.
    false
}

/// The chain of a block up to the root, ROOT FIRST: the ids a call has to name,
/// in one batch, to uncover it.
fn chain_to_root(journal: &BlockJournal, block_id: &str, ids: &HashSet<&str>) -> Vec<String> {
    let mut chain = vec![block_id.to_string()];
    let mut guard: HashSet<String> = HashSet::new();
    while guard.insert(chain.last().cloned().unwrap_or_default()) {
        let Some(parent) = journal.covering_block(chain.last().map_or("", String::as_str), ids)
        else {
            break;
        };
        if chain.iter().any(|id| id == parent) {
            break;
        }
        chain.push(parent.to_string());
    }
    chain.reverse();
    chain
}

/// The blocks a `decompress` of `block_id` leaves folded: its direct coverage
/// names their rows, so they were only there as a source and their own fold
/// line comes back (§2.4 D1b) — unless the same call unfolds them too.
fn stays_folded(journal: &BlockJournal, block_id: &str, unfolding: &HashSet<&str>) -> Vec<String> {
    let Some(block) = journal.get(block_id) else {
        return Vec::new();
    };
    block
        .block
        .direct_coverage()
        .iter()
        .filter(|id| !unfolding.contains(id.as_str()))
        .filter_map(|id| {
            journal
                .blocks()
                .iter()
                .find(|child| child.entry_id == *id && child.is_active())
                .map(|child| child.block.block_id.clone())
        })
        .collect()
}

fn subtree_written<'a>(
    journal: &'a BlockJournal,
    block_id: &str,
    ids: &HashSet<&str>,
    addressable: &HashSet<&str>,
) -> (usize, Vec<(&'a str, usize)>) {
    let written = journal
        .effective_coverage(block_id, ids)
        .iter()
        .filter(|id| addressable.contains(**id))
        .count();
    let Some(block) = journal.get(block_id) else {
        return (written, Vec::new());
    };
    let mut through: Vec<(&str, usize)> = Vec::new();
    for id in block.block.direct_coverage() {
        let Some(child) = journal
            .blocks()
            .iter()
            .find(|child| child.entry_id == *id && child.is_active())
        else {
            continue;
        };
        let reached = journal
            .effective_coverage(&child.block.block_id, ids)
            .iter()
            .filter(|id| addressable.contains(**id))
            .count();
        if reached > 0 {
            through.push((child.block.block_id.as_str(), reached));
        }
    }
    (written, through)
}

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
                // The call's ARGUMENTS are the bytes that produced the
                // result next to it, and they are in the row: rendering the
                // name alone hid the command from every read surface while
                // `DECOMPRESS_DESCRIPTION` promised the exact bytes of the
                // entry. Compact JSON, so the render is the row's own bytes and
                // every escape (quotes, newlines, NUL, CJK) survives verbatim.
                AssistantContentBlock::ToolCall(call) => Some(format!(
                    "[tool call: {} {}] {}",
                    call.name,
                    call.id,
                    serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_string())
                )),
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

    /// The `toFile` line for a block this call did NOT write, so the receipt
    /// names what the file is missing instead of silently shipping a partial
    /// archive.
    fn skipped_line(&self, block_id: &str) -> String {
        match self {
            // Unreachable from the receipt (a writable block takes the other
            // arm there); it is the reason a `toFile` call with NOTHING to
            // write names for a block that is active but serves no row here.
            Self::Expand { maskable: true } => format!(
                "- {block_id} NOT written: it is active on this branch, but none of its covered \
                 rows is served here"
            ),
            Self::Expand { maskable: false } => format!(
                "- {block_id} NOT written: it covers rows this branch no longer holds, so the \
                 branch holds none of its text"
            ),
            Self::AlreadyExpanded => format!(
                "- {block_id} NOT written: it was already expanded, so its rows are already \
                 served in the context — read them there (or `decompress {{\"refs\":[…]}}` \
                 for one of them)"
            ),
            Self::Retired => format!(
                "- {block_id} NOT written: it is retired (kept for audit, it never masks again)"
            ),
            Self::Unparsable => {
                format!("- {block_id} NOT written: it has a journal row this build cannot parse")
            }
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
/// ref (named), a `toFile` call with nothing to write, a `toFile` target that
/// already exists, a file write failure, or a journal append failure.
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
    // R13: THE domain of "on the branch" — the rows this branch serves, the
    // rows an active block hides and the covered rows a coverage hides without
    // rendering — is [`SessionContext::branch_entry_ids`].
    let branch_ids: HashSet<&str> = context.branch_entry_ids();
    // TWO journals, on purpose, because two questions are asked:
    //
    // - the FILE's: "does this id exist, and is its row even parseable?" — the
    //   allocator's view, so an id from another branch is answered by this
    //   session's journal (tombstones included) and an unknown one is refused;
    // - the BRANCH's ([`BlockJournal::scan_on_branch`], the rebuild's own
    //   fold): "may this branch write a transition for it?" A transition row is
    //   a row like any other, so it belongs to the branch that wrote it. Reading
    //   the file's transitions made a rewind between a block's row and its
    //   `expanded` row answer "already expanded — its coverage is already
    //   served" while the branch served the fold line: no tool could ever
    //   unfold that block on that branch again.
    let file_journal = BlockJournal::scan(session.retained_entries())
        .map_err(|error| anyhow::anyhow!("decompress: {error}"))?;
    let journal = BlockJournal::scan_on_branch(session.retained_entries(), &branch_ids)
        .map_err(|error| anyhow::anyhow!("decompress: {error}"))?;
    let by_ref: HashMap<&str, &BranchEntry> = entries
        .iter()
        .map(|entry| (entry.reference.as_str(), entry))
        .collect();

    // One id named twice is ONE block: two outcomes used to journal the same
    // transition twice and print the line twice, for a state that changed once.
    let mut seen: HashSet<&str> = HashSet::with_capacity(block_ids.len());
    let block_ids: Vec<String> = block_ids
        .iter()
        .filter(|block_id| seen.insert(block_id.as_str()))
        .cloned()
        .collect();

    // §2.4, before anything else is decided: a fold line is addressable only
    // when the branch serves it or when a block expanded in THIS call uncovers
    // it. A call naming a covered child alone used to journal a transition whose
    // effect could not happen (the parent went on masking the child's row), so
    // the receipt said "done" and the context did not change — a lie of receipt,
    // and the exact class the review reports as arch C2 / invariants C1.
    let requested: HashSet<&str> = block_ids.iter().map(String::as_str).collect();
    if let Some(covered) = block_ids.iter().find(|block_id| {
        journal
            .get(block_id)
            .is_some_and(crate::context::Block::is_active)
            && !addressable(&journal, block_id, &requested, &branch_ids)
    }) {
        let chain = chain_to_root(&journal, covered, &branch_ids);
        let root = chain
            .first()
            .map_or(covered.as_str(), String::as_str)
            .to_string();
        let batch = chain
            .iter()
            .map(|id| format!("\"{id}\""))
            .collect::<Vec<_>>()
            .join(",");
        anyhow::bail!(
            "decompress: {covered} is a source of {root} — its own fold line is inside \
             {root}'s coverage, so unfolding it alone would change nothing the branch serves. \
             Nothing was written. Unfold the chain in one call \
             (`decompress({{\"blockIds\": [{batch}]}})`), or read single rows with \
             `decompress({{\"refs\": [\"m…\"]}})`."
        );
    }

    // Phase 1: resolve everything, write nothing.
    let mut outcomes: Vec<(String, BlockOutcome)> = Vec::with_capacity(block_ids.len());
    for block_id in &block_ids {
        let outcome = if !file_journal.contains(block_id) {
            anyhow::bail!(
                "decompress: no block {block_id} in this session's journal ({})",
                known_blocks(&file_journal)
            )
        } else if let Some(block) = journal.get(block_id) {
            if block.retired {
                BlockOutcome::Retired
            } else if block.expanded {
                BlockOutcome::AlreadyExpanded
            } else {
                BlockOutcome::Expand {
                    maskable: block.coverage_is_on(&branch_ids),
                }
            }
        } else if file_journal.tombstones().iter().any(|id| id == block_id) {
            BlockOutcome::Unparsable
        } else {
            // The file holds the block row; this branch does not fold it, so a
            // transition written here could not change what the branch serves.
            // That is the honest off-branch answer, and it needs no write.
            BlockOutcome::Expand { maskable: false }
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

    tracing::info!(
        event = "acp_decompress",
        session_id = %session.get_session_id(),
        blocks = block_ids.len(),
        refs = refs.len(),
        restored_entries = restored.len(),
        to_file = to_file.is_some(),
        outcomes = outcomes.len(),
    );
    // `toFile`: the bytes go to disk and the context is left as it is.
    if let Some(path) = to_file {
        // C4: the kernel resolved a relative target against the PROCESS cwd,
        // which is wherever the daemon started (`~`), while every other path
        // this session's tools resolve — `ipython` included — belongs to the
        // SESSION cwd. `decompress({toFile:"entry.md"})` in a session opened on
        // `~/projet/x` wrote `~/entry.md`: outside the project, or into another
        // session's tree on the same home, and nothing said so. The target is
        // resolved once, here, and the receipt names the absolute path so the
        // model can read the archive back with a tool that shares that cwd.
        let target = to_file_target(session.get_cwd(), path);
        // C8: the walk was the only SUPERLINEAR path in the feature. `coverage`
        // is a `Vec<String>`, and the archive loop asked `contains` once per
        // served row per block: O(blocks x rows x coverage) string comparisons
        // — 50 M of them on a 10 000-row branch that was never compacted — for
        // an index that depends on the journal alone. One hash set per writable
        // block, built once, is O(blocks x rows + blocks x coverage). And the
        // body was composed in a `String` before the write, so a 30 MB archive
        // was 30 MB of RAM under the session lock: the rows go straight to the
        // file through a `BufWriter`, and the byte count is counted as it is
        // written (the receipt's number and the file's size must agree).
        let mut writable: Vec<(&str, HashSet<&str>)> = Vec::with_capacity(outcomes.len());
        for (block_id, outcome) in &outcomes {
            if !matches!(outcome, BlockOutcome::Expand { maskable: true }) {
                continue;
            }
            if journal.get(block_id).is_none() {
                continue;
            }
            // §4: the archive of a block IS its subtree, in branch order. The
            // direct list wrote a file named "the content of b2" that was
            // missing everything b2 stands in for through a child — an archive
            // the model would then recopy into a summary, with nothing in the
            // file able to say what it lacked.
            writable.push((
                block_id.as_str(),
                journal
                    .effective_coverage(block_id, &branch_ids)
                    .into_iter()
                    .collect::<HashSet<&str>>(),
            ));
        }
        let any_row = writable.iter().any(|(_, coverage)| {
            entries
                .iter()
                .any(|entry| coverage.contains(entry.entry_id.as_str()))
        });
        // C9: a call with nothing to write used to create a ZERO-BYTE file and
        // answer with a success line. The model believed it had archived rows
        // that are served in the context instead (already expanded), or that
        // the branch no longer holds (rewound), or that it may never unfold
        // again (retired) — and the next compaction left that detail nowhere.
        // Nothing to write is an ERROR that names the outcome, and no file is
        // created: an empty archive is indistinguishable from a full one by
        // every check the model can run.
        if !any_row && restored.is_empty() {
            let mut reasons = String::new();
            for (block_id, outcome) in &outcomes {
                let _ = writeln!(reasons, "{}", outcome.skipped_line(block_id));
            }
            anyhow::bail!(
                "decompress: nothing to write to {} \u{2014} nothing was written and no file \
                 was created.\n{reasons}",
                target.display()
            );
        }
        // The target's parents are created, like every other path this
        // session writes: a `toFile: "archive/b3.md"` used to fail with
        // NotFound on a fresh `archive/`, and the model read that as "the
        // archive was written" because the receipt started with the block's
        // name (reference `decompress-shared.ts:250` does the same `mkdir -p`).
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|error| {
                    anyhow::anyhow!(
                        "decompress: cannot create {} for {}: {error} \u{2014} nothing was written",
                        parent.display(),
                        target.display()
                    )
                })?;
            }
        }
        let bytes = write_new_file_streaming(&target, |out| {
            use std::io::Write as _;
            let mut written: u64 = 0;
            let mut first = true;
            let mut separator =
                |out: &mut dyn std::io::Write, written: &mut u64| -> std::io::Result<()> {
                    if first {
                        first = false;
                        return Ok(());
                    }
                    out.write_all(b"\n\n")?;
                    *written += 2;
                    Ok(())
                };
            for (block_id, coverage) in &writable {
                for entry in &entries {
                    if !coverage.contains(entry.entry_id.as_str()) {
                        continue;
                    }
                    separator(out, &mut written)?;
                    let header = format!("# {block_id} {}\n", entry.reference);
                    out.write_all(header.as_bytes())?;
                    written += header.len() as u64;
                    let text = entry_text(&entry.message);
                    out.write_all(text.as_bytes())?;
                    written += text.len() as u64;
                }
            }
            for (entry, text) in &restored {
                separator(out, &mut written)?;
                let header = format!("# {}\n", entry.reference);
                out.write_all(header.as_bytes())?;
                written += header.len() as u64;
                out.write_all(text.as_bytes())?;
                written += text.len() as u64;
            }
            Ok(written)
        })?;
        // The receipt is the surface the model reads as a FACT, so it says what
        // the file holds and what it does not: a skipped block (already
        // expanded, retired, unparsable, off this branch) used to vanish from
        // the answer, and the caller believed it had archived two blocks while
        // the file held one.
        let addressable: HashSet<&str> = entries
            .iter()
            .map(|entry| entry.entry_id.as_str())
            .collect();
        let mut receipt = String::new();
        for (block_id, outcome) in &outcomes {
            if matches!(outcome, BlockOutcome::Expand { maskable: true }) {
                let (coverage, through) =
                    subtree_written(&journal, block_id, &branch_ids, &addressable);
                let _ = write!(
                    receipt,
                    "- {block_id} written: its {coverage} covered entr{}",
                    if coverage == 1 { "y" } else { "ies" }
                );
                if !through.is_empty() {
                    let reached: usize = through.iter().map(|(_, count)| count).sum();
                    let names: Vec<&str> = through.iter().map(|(id, _)| *id).collect();
                    let _ = write!(receipt, " ({reached} of them through {})", names.join(", "));
                }
                receipt.push('\n');
            } else {
                let _ = writeln!(receipt, "{}", outcome.skipped_line(block_id));
            }
        }
        for (entry, text) in &restored {
            let _ = writeln!(
                receipt,
                "- {} written ({} chars)",
                entry.reference,
                text.chars().count()
            );
        }
        return Ok(format!(
            "decompress: {bytes} byte(s) written to {} (the file holds exactly these rows; \
             the context was not inflated)\n{receipt}",
            target.display()
        ));
    }

    // C3: no call may re-inflate the context past the window it is served into.
    //
    // Nothing here used to consult the window, so one call naming every block
    // (12 x 10k tokens) served 120k tokens, the next request overflowed, and the
    // emergency compaction summarised away exactly the detail the call had just
    // brought back. The estimate of the REBUILT context is walked exactly as the
    // rebuild would serve it (masked rows dropped, active blocks' fold lines
    // kept, expanded ones restored), and a call that would cross the threshold
    // is refused BEFORE any transition is written, naming the blocks that would
    // have to stay folded so the model can unfold by batch.
    let refs_tokens: Vec<(String, u64)> = restored
        .iter()
        .map(|(entry, _text)| (entry.reference.clone(), entry.tokens))
        .collect();
    if let Some(refusal) = inflation_refusal(rt, &session, &context, &outcomes, &refs_tokens) {
        anyhow::bail!("{refusal}");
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
            matches!(outcome, BlockOutcome::Expand { maskable: true }).then_some(block_id.as_str())
        })
        .collect();
    let (applied, failure) = apply_expansions(&transitions, |block_id| {
        session.append_compression_block_state(&CompressionBlockState::expanded(block_id))
    });
    let addressable: HashSet<&str> = entries
        .iter()
        .map(|entry| entry.entry_id.as_str())
        .collect();
    let unfolding: HashSet<&str> = applied.iter().copied().collect();
    let mut lines: Vec<String> = Vec::with_capacity(outcomes.len());
    for (block_id, outcome) in &outcomes {
        // What comes back is ONE level (§2.4 D1b): the rows this block covers
        // directly that render on the branch. Rows a covered child hides stay
        // folded, and the next line says so — counting the subtree here would
        // promise rows the call does not bring back.
        let coverage = journal.get(block_id).map_or(0, |block| {
            block
                .masked_on(&branch_ids)
                .filter(|id| addressable.contains(*id))
                .count()
        });
        let mut line = outcome.line(block_id, coverage);
        for child in stays_folded(&journal, block_id, &unfolding) {
            let _ = write!(
                line,
                "\n  {child} stays folded (it is a source of {block_id}) — decompress \
                 {{\"blockIds\": [\"{child}\"]}} to bring its rows back"
            );
        }
        lines.push(line);
    }
    // The rebuild only runs when a transition actually landed, and the receipt
    // says exactly that: it used to claim "the context was rebuilt from the
    // journal" on a call whose FIRST append failed, when `install_rebuilt` was
    // never called and the live loop still served the pre-call context.
    let mut rebuilt = Vec::new();
    if !applied.is_empty() {
        rebuilt = super::rebuilt_context_after_compaction(&session);
    }
    // Install under the session lock (see `acp_compress`): no drop between
    // the rebuild snapshot and the install, so no concurrent append is
    // clobbered by the stale list.
    if !applied.is_empty() {
        install_rebuilt(rt, rebuilt).await;
    }
    if let Some(failure) = failure {
        anyhow::bail!("{}", expansion_failure_receipt(&failure, &applied));
    }
    let mut out = lines.join("\n");
    for (entry, text) in &restored {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let block = entry
            .covered_by
            .as_deref()
            .map_or_else(String::new, |block_id| format!("folded into {block_id}, "));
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
/// The error a `decompress` returns when a transition could not be written,
/// saying exactly what the call did to the live context.
///
/// It used to say "the context was rebuilt from the journal" unconditionally,
/// including when the FIRST append failed and `install_rebuilt` was never
/// called: the one message an operator reads while looking for what landed
/// described an effect that had not happened. There are two cases, and they are
/// named separately.
pub(crate) fn expansion_failure_receipt(failure: &str, applied: &[&str]) -> String {
    if applied.is_empty() {
        format!(
            "{failure} \u{2014} no transition reached the journal and the live context is \
             unchanged"
        )
    } else {
        format!(
            "{failure} \u{2014} the live context was rebuilt from the journal; applied before \
             the failure: {}",
            applied.join(", ")
        )
    }
}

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

/// Why a `decompress` call must be refused, or `None`: unfolding every block
/// it names would serve a context past the compaction threshold.
///
/// Nothing on this path used to consult the window, so one call naming twelve
/// 10k-token blocks served 120k tokens, the next request overflowed, and the
/// emergency compaction summarised away exactly the detail the call had just
/// brought back. The delta is measured against the SAME readout `acp_status`
/// renders (anchored estimate and threshold included), so the refusal names the
/// number the model already read; each opened block brings back what its hidden
/// rows weigh and gives up the fold line serving in their place.
///
/// The refusal names the blocks that would have to stay folded — the model can
/// then unfold by batch — and nothing is written, so the call leaves no trace.
fn inflation_refusal(
    rt: &AcpRuntime,
    session: &SessionManager,
    context: &SessionContext,
    outcomes: &[(String, BlockOutcome)],
    refs_tokens: &[(String, u64)],
) -> Option<String> {
    if rt.window == 0 {
        // No window is known: there is nothing to judge the rebuilt size
        // against, and refusing every call would be worse than serving it.
        return None;
    }
    let opening: Vec<&str> = outcomes
        .iter()
        .filter_map(|(block_id, outcome)| {
            matches!(outcome, BlockOutcome::Expand { maskable: true }).then_some(block_id.as_str())
        })
        .collect();
    if opening.is_empty() && refs_tokens.is_empty() {
        return None;
    }
    let status = context_status(rt, session, false);
    let mut running = status.estimate_tokens;
    let mut left_out: Vec<&str> = Vec::new();
    for block_id in &opening {
        // What the block gives up: the fold line it serves today (only an
        // active, anchored block is in `opening`, so the line exists).
        let line = context
            .rows
            .iter()
            .filter(|row| row.reference.is_none())
            .filter_map(|row| context.messages.get(row.message_index))
            .filter(|message| crate::context::fold_line_block_id(message) == Some(*block_id))
            .map(estimate_tokens)
            .next()
            .unwrap_or(0);
        // What it brings back: the rows it hides on this branch.
        let restored: u64 = context
            .folded
            .iter()
            .filter(|row| row.block_id == *block_id)
            .map(|row| estimate_tokens(&row.message))
            .sum();
        let grown = running.saturating_add(restored).saturating_sub(line);
        if grown > status.threshold {
            left_out.push(block_id);
        } else {
            running = grown;
        }
    }
    // Refs ride the same gate (the C3 failure, for entries): a refs-only
    // (or refs+blocks) call returns entry texts in the tool result, which
    // the next request serves on top of the rebuilt context. Gating only
    // blockIds let arbitrarily many refs re-inflate past the window. Each
    // ref adds its row's weight on top of the post-unfold running total.
    let mut left_out_refs: Vec<&str> = Vec::new();
    for (reference, tokens) in refs_tokens {
        let grown = running.saturating_add(*tokens);
        if grown > status.threshold {
            left_out_refs.push(reference.as_str());
        } else {
            running = grown;
        }
    }
    if left_out.is_empty() && left_out_refs.is_empty() {
        return None;
    }
    let mut message = format!(
        "decompress: refusing to unfold — the rebuilt context would cross the compaction \
         threshold ({} tokens; it is ~{} now). Nothing was written.",
        status.threshold, status.estimate_tokens,
    );
    if !opening.is_empty() {
        message.push_str(&format!(
            " Unfold by batch: {}. These would stay folded: {}.",
            opening
                .iter()
                .filter(|block_id| !left_out.contains(block_id))
                .copied()
                .collect::<Vec<_>>()
                .join(", "),
            left_out.join(", ")
        ));
    }
    if !left_out_refs.is_empty() {
        let fitting: Vec<&str> = refs_tokens
            .iter()
            .map(|(reference, _)| reference.as_str())
            .filter(|reference| !left_out_refs.contains(reference))
            .collect();
        message.push_str(&format!(
            " Refs that fit: {}. These refs would cross the threshold: {} — request them \
             by batch, or archive with toFile.",
            fitting.join(", "),
            left_out_refs.join(", ")
        ));
    }
    Some(message)
}

/// The block id a served `<context-fold bN …>` line names (`None` for any other
/// message).
///
/// The line is rendered by [`crate::context::fold_line`], whose header is
/// `<context-fold {block_id}>` or `<context-fold {block_id} {spans}>`; the row
/// itself only names the block's ENTRY id, which is not the block id.
/// Where a `toFile` target actually lands.
///
/// An absolute path is taken as it is; a relative one is resolved against the
/// SESSION's cwd (never the process's).
fn to_file_target(cwd: &std::path::Path, path: &str) -> std::path::PathBuf {
    let requested = std::path::Path::new(path);
    if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        cwd.join(requested)
    }
}

/// The whole-body convenience over [`write_new_file_streaming`], kept for the
/// test that pins the file's mode, its exclusivity and its cleanup: production
/// streams the archive and never holds it.
#[cfg(test)]
pub(crate) fn write_new_file(path: &std::path::Path, body: &str) -> anyhow::Result<()> {
    use std::io::Write as _;
    write_new_file_streaming(path, |out| {
        out.write_all(body.as_bytes())?;
        Ok(body.len() as u64)
    })
    .map(|_| ())
}

/// Create `path` exclusively and privately, let `emit` stream into it, and
/// return the bytes `emit` reports.
///
/// Two guarantees, both from the tool's own promise ("decompress never
/// overwrites a file"):
///
/// - the file is created with `create_new(true)` (and the house private mode),
///   so a file that appears between any earlier check and this call makes the
///   write FAIL instead of being truncated — a `Path::exists()` test followed by
///   a plain `fs::write` is a TOCTOU window onto anything that writes the same
///   path concurrently;
/// - a write that fails part-way (a full disk) removes what it created: the
///   partial file used to stay, and the next attempt on that path was refused
///   with "already exists" for bytes the failed call had written itself.
///
/// One writer for both callers, so the promises live in one place: the file is
/// created with `create_new` (a file that appeared between any check and this
/// call is never truncated) and 0600, the write is buffered, and a failure
/// REMOVES the file — a partial archive that answers "already exists" to its
/// own retry is worse than no file at all.
fn write_new_file_streaming(
    path: &std::path::Path,
    emit: impl FnOnce(&mut std::io::BufWriter<&mut std::fs::File>) -> std::io::Result<u64>,
) -> anyhow::Result<u64> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    crate::platform::perms::set_private_mode(&mut options);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            anyhow::bail!(
                "decompress: {} already exists — pass a new path (decompress never overwrites \
                 a file)",
                path.display()
            );
        }
        Err(error) => {
            anyhow::bail!("decompress: create {}: {error}", path.display());
        }
    };
    let mut out = std::io::BufWriter::new(&mut file);
    let filled = emit(&mut out).and_then(|written| out.flush().map(|()| written));
    drop(out);
    match filled {
        Ok(written) => Ok(written),
        Err(error) => {
            // The body is incomplete: nothing partial stays behind.
            drop(file);
            let _ = std::fs::remove_file(path);
            anyhow::bail!("decompress: write {}: {error}", path.display());
        }
    }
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

#[cfg(test)]
mod facp_tests {
    //! `toFile`, three reviews: the empty archive, the working directory, the
    //! cost of the write walk.
    //!
    //! Failure list (written BEFORE the code; each `xNN` names one way it can
    //! go wrong, and came from the review reports, not from this file):
    //!
    //! The empty archive (tools C9):
    //!  x1a. a block that was already expanded is asked for with `toFile`, and
    //!       the call hands back an EMPTY FILE and a success: the model believes
    //!       it archived rows that are served in the context instead;
    //!  x1b. same for a block whose coverage a rewind took off the branch (the
    //!       branch holds none of its text);
    //!  x1c. same for a retired block (audit-only, never served again);
    //!  x1d. the guard must not overreach: a call that writes ONE block and
    //!       skips another still writes the file and still names the skip.
    //!
    //! The working directory (security C4):
    //!  x2a. a relative `toFile` resolves against the PROCESS cwd, while the
    //!       `ipython` tool of the same session runs in the SESSION cwd: the
    //!       archive lands outside the project, or in another session's tree;
    //!  x2b. the receipt names the string the caller passed, so nothing tells
    //!       the model (or the operator) where the bytes actually went.
    //!
    //! The write walk (perf C8):
    //!  x3a. `Block::coverage` is a `Vec<String>` and the write walk asks
    //!       `contains` per served row per block: O(blocks x rows x coverage)
    //!       string comparisons on a branch that is never compacted;
    //!  x3b. the whole archive is composed in a `String` first, so a 30 MB
    //!       archive is 30 MB of RAM under the session lock;
    //!  x3c. whatever the shape, the bytes the receipt claims are the bytes on
    //!       disk (a streamed count that drifts from the file is worse than the
    //!       buffer it replaced).
    use super::*;
    use crate::session::manager::SessionManager;
    use uh_types::session::AgentMessage;

    const SUMMARY: &str = "The user asked for the opening rows, the assistant read them, and \
         every marker value was reported back in full.";

    fn row(text: &str) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn seed(session: &mut SessionManager, count: usize, tokens: usize) -> Vec<String> {
        for index in 0..count {
            let mut text = format!("row {index} marker-{index}");
            while text.chars().count() < tokens * 4 {
                text.push_str(" filler");
            }
            session.append_message(row(&text)).expect("append");
        }
        session
            .retained_entries()
            .iter()
            .filter_map(uh_types::session::FileEntry::ref_id)
            .collect()
    }

    fn fold(session: &mut SessionManager, range: &str, summary: &str) -> String {
        let content = format!("{range} topic\n{summary}");
        let window = crate::session_engine::compaction_arms::WindowCredit::default();
        window.open();
        let receipt = crate::tools::compress::exec::execute(session, "call-1", &content, &window)
            .expect("executor");
        assert!(receipt.applied, "{}", receipt.text);
        receipt.text
    }

    fn runtime(session: SessionManager) -> AcpRuntime {
        AcpRuntime::new(Arc::new(tokio::sync::Mutex::new(session)), 100_000, 100)
    }

    /// One block b1 over the first three of twelve rows, in a session whose cwd
    /// is `cwd` (the directory `toFile` must resolve against).
    fn folded(cwd: &std::path::Path) -> (SessionManager, Vec<String>) {
        let mut session = SessionManager::in_memory(cwd);
        let refs = seed(&mut session, 12, 700);
        fold(&mut session, &format!("{}–{}", refs[0], refs[2]), SUMMARY);
        (session, refs)
    }

    fn retire(session: &mut SessionManager, block_id: &str) {
        session
            .append_compression_block_state(&crate::context::CompressionBlockState::retired(
                block_id,
            ))
            .expect("retire");
    }

    // x1a (tools C9): an already-expanded block has nothing to write, and an
    // empty archive plus a success is the one answer a model cannot check.
    #[tokio::test]
    async fn x1a_to_file_refuses_a_block_that_is_already_expanded() {
        let dir = tempfile::TempDir::new().unwrap();
        let (session, _refs) = folded(dir.path());
        let rt = runtime(session);
        acp_decompress(&rt, &["b1".to_string()], &[], None)
            .await
            .unwrap();
        let target = dir.path().join("b1.md");
        let error = acp_decompress(&rt, &["b1".to_string()], &[], target.to_str())
            .await
            .expect_err("nothing to write is an error, not an empty file")
            .to_string();
        assert!(error.contains("already expanded"), "{error}");
        assert!(
            !target.exists(),
            "the refused call writes no file: {}",
            target.display()
        );
    }

    // x1b (tools C9): a rewind took the coverage off this branch, so the branch
    // holds none of the block's text.
    #[tokio::test]
    async fn x1b_to_file_refuses_a_block_the_branch_no_longer_covers() {
        let dir = tempfile::TempDir::new().unwrap();
        let (session, refs) = folded(dir.path());
        let rt = runtime(session);
        {
            let mut session = rt.session.lock().await;
            let inside = session
                .retained_entries()
                .iter()
                .find(|entry| entry.ref_id().as_deref() == Some(refs[0].as_str()))
                .expect("the first covered row")
                .id()
                .expect("row id")
                .to_string();
            session.branch(&inside);
        }
        let target = dir.path().join("b1.md");
        let error = acp_decompress(&rt, &["b1".to_string()], &[], target.to_str())
            .await
            .expect_err("a block the branch does not hold has nothing to write")
            .to_string();
        assert!(error.contains("no longer holds"), "{error}");
        assert!(!target.exists(), "{}", target.display());
    }

    // x1c (tools C9): a retired block never masks again, so its text is not
    // served and not archived either.
    #[tokio::test]
    async fn x1c_to_file_refuses_a_retired_block() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut session, _refs) = folded(dir.path());
        retire(&mut session, "b1");
        let rt = runtime(session);
        let target = dir.path().join("b1.md");
        let error = acp_decompress(&rt, &["b1".to_string()], &[], target.to_str())
            .await
            .expect_err("a retired block has nothing to write")
            .to_string();
        assert!(error.contains("retired"), "{error}");
        assert!(!target.exists(), "{}", target.display());
    }

    // x1d (tools C9): the guard is on an EMPTY body, not on the call: one
    // writable block still produces the archive, and the skipped block is still
    // named in the receipt.
    #[tokio::test]
    async fn x1d_a_partial_archive_still_writes_and_still_names_the_skip() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut session = SessionManager::in_memory(dir.path());
        let refs = seed(&mut session, 12, 2_000);
        fold(&mut session, &format!("{}–{}", refs[0], refs[1]), SUMMARY);
        fold(&mut session, &format!("{}–{}", refs[2], refs[3]), SUMMARY);
        let rt = runtime(session);
        acp_decompress(&rt, &["b1".to_string()], &[], None)
            .await
            .unwrap();
        let target = dir.path().join("dump.md");
        let out = acp_decompress(
            &rt,
            &["b1".to_string(), "b2".to_string()],
            &[],
            target.to_str(),
        )
        .await
        .expect("b2 is writable, so the call writes");
        assert!(out.contains("b1 NOT written"), "{out}");
        assert!(out.contains("b2 written"), "{out}");
        let written = std::fs::read_to_string(&target).unwrap();
        assert!(written.contains("marker-2"), "b2's coverage is in the file");
        assert!(!written.contains("marker-0"), "b1's coverage is not: {out}");
    }

    // x2a (security C4): a relative `toFile` belongs to the SESSION, like every
    // other path the session's tools resolve.
    #[tokio::test]
    async fn x2a_to_file_resolves_against_the_session_cwd() {
        let dir = tempfile::TempDir::new().unwrap();
        let (session, _refs) = folded(dir.path());
        let rt = runtime(session);
        let out = acp_decompress(&rt, &["b1".to_string()], &[], Some("entry.md"))
            .await
            .expect("a relative path is resolved, not refused");
        let expected = dir.path().join("entry.md");
        assert!(
            expected.exists(),
            "the archive lands in the session's own directory: {out}"
        );
        let session = rt.session.lock().await;
        // x2b: and the receipt says where, so the model can read it back with a
        // tool that has the same cwd.
        assert!(
            out.contains(&expected.display().to_string()),
            "the receipt names the absolute path: {out}"
        );
        assert_eq!(session.get_cwd(), dir.path());
    }

    // x2b (security C4): an absolute target is the caller's own choice and is
    // taken as it is — the session cwd is never prefixed onto it.
    #[tokio::test]
    async fn x2b_an_absolute_to_file_target_is_kept() {
        let dir = tempfile::TempDir::new().unwrap();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let (session, _refs) = folded(dir.path());
        let rt = runtime(session);
        let target = elsewhere.path().join("abs.md");
        let out = acp_decompress(&rt, &["b1".to_string()], &[], target.to_str())
            .await
            .unwrap();
        assert!(target.exists(), "{out}");
        assert!(
            !dir.path().join("abs.md").exists(),
            "the session cwd is not prefixed onto an absolute path: {out}"
        );
        assert!(out.contains(&target.display().to_string()), "{out}");
    }

    // x3c (perf C8): the byte count the receipt claims is the size on disk. A
    // streamed write that miscounts is worse than the buffer it replaces,
    // because the model checks the archive by the number it was given.
    #[tokio::test]
    async fn x3c_the_receipt_byte_count_is_the_file_size() {
        let dir = tempfile::TempDir::new().unwrap();
        let (session, refs) = folded(dir.path());
        let rt = runtime(session);
        let target = dir.path().join("archive.md");
        let out = acp_decompress(
            &rt,
            &["b1".to_string()],
            &[refs[1].clone()],
            target.to_str(),
        )
        .await
        .unwrap();
        let claimed: u64 = out
            .split("decompress: ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|bytes| bytes.parse().ok())
            .unwrap_or_else(|| panic!("the receipt carries a byte count: {out}"));
        let on_disk = std::fs::metadata(&target).unwrap().len();
        assert_eq!(claimed, on_disk, "{out}");
        // The rows are in branch order: b1's coverage first, then the ref, and
        // each row is introduced by its own header line. ONE heading per row:
        // this fixture asks for a ref that b1 already covers, so the row must
        // appear once — the archive used to write it twice, and an archive that
        // repeats a row is both larger than the byte count implies and harder to
        // read. The count of 3 IS the contract (corrected 2026-xx: the previous
        // expectation of 4 pinned the duplication).
        let written = std::fs::read_to_string(&target).unwrap();
        let headings: Vec<&str> = written
            .lines()
            .filter(|line| line.starts_with("# "))
            .collect();
        assert_eq!(headings.len(), 3, "{headings:?}");
        assert!(headings[0].starts_with("# b1 m"), "{headings:?}");
        assert!(headings[2].starts_with("# m"), "{headings:?}");
        assert_eq!(
            written.matches(&format!("# {}", refs[1])).count(),
            1,
            "a covered row is archived once, not twice: {headings:?}"
        );
        assert!(
            written.contains(&format!("# {}", refs[1])),
            "the ref section is headed by its own ref: {headings:?}"
        );
    }
}
