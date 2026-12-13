//! The `compress` executor: turn one model call into ONE journaled
//! compression block, or into a refusal that left the session untouched.
//!
//! Design from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported. What replaces the reference's proxy-side machinery is owning the
//! agent loop: the branch the model addresses is the session's own served rows
//! (`SessionContext.rows` plus the rows an active block hides,
//! `SessionContext.folded`), and the commit is one `compression_block` row the
//! next rebuild reads back. There is no side store, no second numbering and
//! nothing to renumber per request.
//!
//! The call is decided in three pure stages, in this order, and no stage
//! touches the session:
//! 1. [`super::content`] splits the model's single `content` string into a
//!    range list and the summary it wrote;
//! 2. [`super::range`] resolves the ranges over the served branch (unknown
//!    refs, the already-folded no-op, the coverage floor, the net-shrink gate);
//! 3. [`super::plan`] applies protection, tool-pair widening, media and the
//!    thresholds, and returns the exact coverage to mask.
//!
//! Only a `Fold` plan is committed, and it is committed as ONE row: a refusal
//! anywhere leaves the journal, the context and the prefix cache untouched
//! (reference list 3). The prompt-cache invariant follows from that: the
//! rendered context is a pure function of the journal, so two restarts of the
//! same journal render the same bytes.
//!
//! # Failure list (written BEFORE the code; one test per family below)
//!
//! Commit shape:
//! 1. a successful call journals exactly ONE `compression_block` row, and its
//!    payload round-trips (block id, coverage = ENTRY ids, summary,
//!    compressedTokens = the covered tokens, tier 0);
//! 2. a second call on the same ranges is the documented success no-op: no
//!    second row, and the receipt keeps `NOTHING_TO_DO`;
//! 3. a refusal of ANY gate appends no row at all (the journal is unchanged
//!    byte for byte) — reject atomicity;
//! 4. a refusal that has already mutated is impossible: the block id is
//!    allocated without writing, and nothing masks until the row lands;
//! 5. block ids come from the whole session file: two folds in one session are
//!    `b1` then `b2`, never the same id twice;
//! 6. coverage names entry ids, never refs: the block row holds the ids of the
//!    covered rows, and every covered ref resolved to a row on the branch
//!    (otherwise the batch is refused before the write).
//!
//! The receipt:
//! 7. every note the plan raised reaches the receipt (trimmed, widened,
//!    media, overlap, reversed) — nothing is decided silently;
//! 8. a refusal receipt starts with `[Compression refused` so the NEXT call
//!    reads that exchange as failed (it is then not protected metadata);
//! 9. a no-op receipt starts with `[Compression no-op` for the same reason;
//! 10. a fold receipt names the block, the covered refs, the tokens before and
//!     after and the net gain, and the `<context-fold b1 …>` line the next
//!     turn will serve.
//!
//! The served branch:
//! 11. a ref hidden by an active block stays addressable: a range naming it is
//!     refused by block name (`AlreadyFolded`), never reported as unknown;
//! 12. a range entirely covered by an active block is the success no-op;
//! 13. a failed `compress` result is not protected metadata, a succeeded one is;
//! 14. media with a re-access handle appends the handle to the stored summary
//!     and names it in the receipt; media with no handle refuses the batch.
//!
//! The forcing scale's window (D2a):
//! 15. a call outside the window a nudge opened is refused and journals
//!     nothing (the gate runs before the parser, so no stage has run);
//! 16. a fold that LANDS refreshes the window instead of spending it, so a
//!     second range right after the first is as legitimate as the first;
//! 17. a refusal for any other reason (too small, protected, straddling a
//!     block) leaves the window exactly as it was;
//! 18. the out-of-window refusal says what to do and never a percentage.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use super::content::{self, Request};
use super::plan::{self, Outcome, OwnedEntry, ServedEntry};
use super::range::{self, NOTHING_TO_DO};
use crate::context::{BlockJournal, CompressionBlock};
use crate::session::manager::SessionManager;
use crate::session_engine::compaction_arms::WindowCredit;

/// What one `compress` call did to the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// The text the model reads.
    pub text: String,
    /// Whether a block row was journaled (the caller must then rebuild the
    /// live loop context; a refusal or a no-op changes nothing).
    pub applied: bool,
    /// The block that landed, when one did: what a transport publishes as the
    /// session's `context_fold` event. `None` on every refusal and no-op, so a
    /// transport can never announce a fold that wrote nothing.
    pub fold: Option<FoldEvent>,
}

/// One journaled block, in the shape an observability surface needs (no
/// summary: a block's text is context, not an event).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldEvent {
    pub block_id: String,
    /// The tool call id that produced the block (the block row's `runId`):
    /// the only identity that ties a fold event to the receipt and to the
    /// journal row a later audit reads (errors C5).
    pub run_id: String,
    /// The covered rows' persisted refs, in branch order.
    pub refs: Vec<String>,
    /// The covered rows' token estimate.
    pub tokens_before: u64,
    /// The stored summary's token estimate.
    pub tokens_after: u64,
    /// `tokens_before - tokens_after`.
    pub gain: u64,
}

impl Receipt {
    /// A refusal: nothing was folded, and the exchange is not metadata.
    fn refused(text: impl std::fmt::Display) -> Self {
        let text = format!("[Compression refused: {text}]");
        // One line per refused call, with the reason the model was told. The
        // receipt is the only other copy and it lives in the conversation:
        // without this, "why did the last ten folds fold nothing" was
        // unanswerable from `logs/harness.jsonl` alone.
        tracing::info!(event = "acp_fold_refused", reason = %text);
        Self {
            text,
            applied: false,
            fold: None,
        }
    }

    /// A success no-op (a pure resubmission): nothing was folded either, and
    /// the model must not resend the same ranges.
    fn no_op(notes: &[range::Note]) -> Self {
        let mut text = format!("[Compression no-op: {NOTHING_TO_DO}]");
        for note in notes {
            text.push('\n');
            text.push_str(&note.message());
        }
        tracing::info!(event = "acp_fold_noop", notes = notes.len(), reason = %text);
        Self {
            text,
            applied: false,
            fold: None,
        }
    }
}

/// The refusal a call outside the nudge window gets: it says what makes a fold
/// legitimate and when the window reopens, and never how full the context is
/// (the band is a threshold, not a percentage of the context).
///
/// It deliberately does NOT send the model to `acp_status`. That readout lists
/// the foldable ranges WITHOUT filtering them on the window (`acp.rs::compressible_spans`
/// ignores its `rt`), so the old wording ("`acp_status` lists the ranges
/// available then") started a three-turn loop: refuse → read the same range →
/// resend it → same refusal. Only a new nudge opens the window; until then there
/// is nothing to ask a readout.
pub const NO_WINDOW_REFUSAL: &str =
    "compress is only legitimate inside the window a context nudge \
opens. Keep working on the task; the engine nudges you when folding is worth it, and only a new \
nudge opens the window again — until it does, no fold will be accepted, so do not resend the same \
range. Nothing was folded.";

/// Run one `compress` call against the session.
///
/// `call_id` is the tool call id of the exchange: it is stored as the block's
/// `runId` (V0 composes one block per call, so the call IS the run) and it is
/// the only identity a later audit needs.
///
/// # Errors
/// Only a journal write can fail (an I/O error): every model-facing outcome is
/// a [`Receipt`], because a refusal is an answer, not a tool crash.
pub fn execute(
    session: &mut SessionManager,
    call_id: &str,
    content: &str,
    window: &WindowCredit,
) -> anyhow::Result<Receipt> {
    // The forcing scale's one gate, and it runs first: outside the window the
    // call is refused before any stage parsed, resolved or wrote anything.
    if !window.is_open() {
        return Ok(Receipt::refused(NO_WINDOW_REFUSAL));
    }
    // The journal must be foldable BEFORE anything else claims it will be: a
    // session holding two block rows with one id makes `BlockJournal::scan`
    // refuse the whole journal, so no block masks anything and the receipt's
    // "the next turn serves one line" would be false. `decompress` refuses the
    // same journal with the same words; a fold must not write into it.
    let journal = match BlockJournal::scan(session.retained_entries()) {
        Ok(journal) => journal,
        Err(duplicate) => return Ok(Receipt::refused(duplicate)),
    };
    // ... and it must be a journal this build can SERVE (arch C6). `tier` was
    // written as 0 and read by nothing, so a row carrying `"tier": 7` (a future
    // tiered build, or a hand edit) was accepted, folded and served exactly as
    // if it were tier 0 — no error, no log. The field now has a reader on the
    // fold path: a tier this build does not implement refuses the fold by name
    // instead of silently inheriting its semantics. (Rebuilding a session that
    // already holds such a block lives in `session::`, outside this file: this
    // closes the fold side, and a reader of the format now gets the truth.)
    // §7: the depth is DERIVED (the writer computes it from the coverage) and
    // VALIDATED here (the journal recomputes it from its own shape), and it is
    // bounded. A hand-edited `tier` cannot make the header, the cut or `toFile`
    // speak in a shape the journal does not have; a depth this build does not
    // implement is refused by name rather than silently served as tier 0.
    if let Some(block) = journal
        .blocks()
        .iter()
        .find(|block| block.block.tier() > crate::context::MAX_BLOCK_TIER)
    {
        return Ok(Receipt::refused(format!(
            "this session's journal holds block {} at tier {}, and this build serves at most \
             tier {}: folding into it would hide rows behind a summary with semantics it cannot \
             serve. Nothing was folded.",
            block.block.block_id,
            block.block.tier(),
            crate::context::MAX_BLOCK_TIER
        )));
    }
    if let Some((block_id, stored, expected)) = journal.tier_mismatch() {
        return Ok(Receipt::refused(format!(
            "this session's journal holds block {block_id} at tier {stored}, but its coverage \
             makes it tier {expected}: the depth is derived from the journal, never taken from \
             the row, and folding into a journal whose hierarchy contradicts itself would serve \
             a shape nothing can verify. Nothing was folded."
        )));
    }
    // `compressed_tokens` stays in the payload: it is the covered stretch's own
    // size AT FOLD TIME, the one number the journal cannot recompute once a
    // rewind has dropped rows from the branch, and the pagoda wave reads it as
    // the cost of a subtree. Nothing reads it yet — which is why it is
    // documented here instead of removed.
    let request = match content::parse(content) {
        Ok(request) => request,
        Err(error) => return Ok(Receipt::refused(error)),
    };
    let served = session.active_context();
    let entries = branch(&served);
    // The branch domain (served rows plus the rows an active block masks) and
    // the entry id -> ref map: what the write-time header needs to name the
    // ranks a covered fold line stands in for (§2.6).
    let branch_ids = served.branch_entry_ids();
    let references = references_by_entry(&served);

    let range_branch = range::Branch::new(
        entries
            .iter()
            .map(|entry| range::BranchEntry {
                id: entry.id.clone(),
                tokens: entry.tokens,
            })
            .collect(),
        entries
            .iter()
            .filter(|entry| entry.covered_by.is_some())
            .map(|entry| entry.id.clone())
            .collect::<HashSet<_>>(),
    );
    let summary_tokens = content::tokens(&request.summary);
    let decision = match range::plan(&range_branch, &request.ranges, summary_tokens) {
        Ok(decision) => decision,
        Err(error) => return Ok(Receipt::refused(error)),
    };
    let views: Vec<ServedEntry<'_>> = entries.iter().map(OwnedEntry::view).collect();
    let plan = match plan::plan(&views, decision) {
        Ok(Outcome::Fold(plan)) => plan,
        Ok(Outcome::NothingToDo { notes }) => return Ok(Receipt::no_op(&notes)),
        Err(error) => return Ok(Receipt::refused(error)),
    };

    // Every covered ref must name a row of this branch: a coverage the rebuild
    // cannot place would mask nothing or mask the wrong entry (the one silent
    // corruption a fold can commit). Refused BEFORE the write.
    let by_ref: HashMap<&str, &OwnedEntry> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    let mut coverage: Vec<String> = Vec::with_capacity(plan.covered_ids.len());
    for reference in &plan.covered_ids {
        match by_ref.get(reference.as_str()) {
            Some(entry) => coverage.push(entry.entry_id.clone()),
            None => {
                return Ok(Receipt::refused(format!(
                    "this call's coverage names {reference}, which is not on the served branch — \
                     nothing was folded"
                )))
            }
        }
    }
    let block_id = session.next_compression_block_id();
    let summary = summary_with_handles(&request, &plan.media_handles);
    // The SERVED summary is the stored one: the media handles are appended
    // mechanically, so measuring the model's summary would report an "after"
    // smaller than the line the next turn actually pays for (and overstate the
    // gain). `stored_tokens` is therefore what both the receipt and the fold
    // event report; the net-gain GATE keeps using the model's own summary
    // (refinement F: handles never count against the batch).
    let stored_tokens = content::tokens(&summary);
    // WHAT THE NEXT TURN ACTUALLY PAYS (errors C7). The rebuild does not serve
    // the summary alone: it serves a fold LINE — the `<context-fold bN refs>`
    // header, a blank separator and the summary's own bracket — so the event
    // reports that line. Counting only the summary overstated every gain by
    // its header (a constant for one span, and one span more for every hole in
    // a torn coverage), while `acp_status` measured the whole line: two
    // surfaces of one saving disagreed by exactly that term.
    let header_refs = subtree_refs(&journal, &coverage, &branch_ids, &references);
    let served_line = crate::context::fold_line(
        &crate::context::fold_header(&block_id, &header_refs),
        &summary,
        true,
    );
    let served_tokens = u64::from(content::tokens(&served_line));
    // The only writer of a block row, and therefore the only place a depth is
    // derived instead of received: folding a served fold line puts this block one
    // level above the deepest block it covers (§7).
    let tier = journal.tier_for_coverage(&coverage);
    if tier > crate::context::MAX_BLOCK_TIER {
        return Ok(Receipt::refused(format!(
            "folding this range would put the block at tier {tier}, and this build serves at most \
             tier {}: a deeper hierarchy would hide a subtree behind a summary nobody can \
             verify. Nothing was folded. Fold a shallower range",
            crate::context::MAX_BLOCK_TIER
        )));
    }
    let block = CompressionBlock::new(
        &block_id,
        call_id,
        tier,
        &request.topic,
        &summary,
        coverage,
        u64::from(plan.covered_tokens),
    );
    // CACHE COST (reference `kernel/src/cache-report.ts:38-60`, the
    // `compRepay` term): a fold does not only remove the covered tokens, it
    // makes every SERVED byte after its first covered row a cache miss on the
    // next request. The divergence point is that first covered row; what sits
    // before it is the part of the prefix the provider can still reuse. The
    // receipt names both numbers so the model stops reading "saved" as the
    // whole story, and a fold that repaints most of the prefix is called out
    // (the reference logs `degenerate-fold` for the same shape).
    // Only rows the request actually SERVES count. A row an earlier block
    // already masks is not in the outbound bytes (its fold line is), and the
    // rows this fold covers are removed rather than re-read — counting either
    // overstated the repaint by the covered tokens plus every masked body, so
    // the number the model read grew with the session instead of with the
    // fold (review R4).
    let covered_ids: HashSet<&str> = plan.covered_ids.iter().map(String::as_str).collect();
    let served_only = |entry: &&OwnedEntry| entry.covered_by.is_none();
    let first_covered = entries.iter().position(|entry| {
        plan.covered_ids
            .iter()
            .any(|reference| *reference == entry.id)
    });
    let (cached_prefix, repaint) = first_covered.map_or((0, served_tokens), |at| {
        let prefix: u64 = entries[..at]
            .iter()
            .filter(served_only)
            .map(|entry| u64::from(entry.tokens))
            .sum();
        let after: u64 = entries[at..]
            .iter()
            .filter(served_only)
            .filter(|entry| !covered_ids.contains(entry.id.as_str()))
            .map(|entry| u64::from(entry.tokens))
            .sum();
        // What the next request re-reads: the fold line it inserts, plus every
        // served row after it.
        (prefix, after.saturating_add(served_tokens))
    });
    session.append_compression_block(&block)?;
    // The committed fold, as one line: which block, how deep, how much it
    // covered and what it cost the cache. The model's receipt carries the same
    // numbers, but a log that cannot say "which fold, when, at what gain" makes
    // a long session impossible to audit after the fact.
    tracing::info!(
        event = "acp_fold",
        session_id = %session.get_session_id(),
        block_id = %block_id,
        tier,
        refs = plan.covered_ids.len(),
        tokens_before = u64::from(plan.covered_tokens),
        tokens_after = served_tokens,
        gain = u64::from(plan.covered_tokens).saturating_sub(served_tokens),
        cached_prefix,
        repaint,
        "the fold committed",
    );
    // The fold LANDED: the window is refreshed, never spent — folding is what
    // the window asked for, so the next consumed range is as legitimate as
    // this one. (A refusal returned above leaves the credit untouched.)
    window.open();
    Ok(Receipt {
        text: fold_receipt(
            &block_id,
            &plan,
            &header_refs,
            stored_tokens,
            served_tokens,
            cached_prefix,
            repaint,
        ),
        applied: true,
        fold: Some(FoldEvent {
            block_id,
            run_id: call_id.to_string(),
            refs: plan.covered_ids.clone(),
            tokens_before: u64::from(plan.covered_tokens),
            tokens_after: served_tokens,
            // What the served bytes save: derived from the SERVED fold line,
            // so the event adds up on its own (the gate above uses the model's
            // summary, refinement F).
            gain: u64::from(plan.covered_tokens).saturating_sub(served_tokens),
        }),
    })
}

/// The compression branch of one served context, in BRANCH order.
///
/// Both lists are already in branch order (the rebuild walks once); the rows an
/// active block hides carry the ordinal they had in that walk
/// ([`crate::session::FoldedRow::position`]), so a two-way merge restores the
/// journal order the grammar and the protection windows depend on — without
/// walking the session a second time.
pub(crate) fn branch(context: &crate::session::SessionContext) -> Vec<OwnedEntry> {
    let mut entries: Vec<OwnedEntry> = Vec::new();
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
            if let Some(entry) = entry_of(
                hidden.reference.as_deref(),
                &hidden.entry_id,
                &hidden.message,
                Some(&hidden.block_id),
            ) {
                entries.push(entry);
            }
            continue;
        }
        let Some(row) = served.next() else { break };
        let Some(message) = context.messages.get(row.message_index) else {
            continue;
        };
        if let Some(entry) = entry_of(row.reference.as_deref(), &row.entry_id, message, None) {
            entries.push(entry);
        }
    }
    entries
}

/// Entry id -> persisted ref for every row of the branch that carries one
/// (served rows and masked rows alike): the fold line and the archive both name
/// ranks, and a masked rank still has its ref.
fn references_by_entry(context: &crate::session::SessionContext) -> HashMap<&str, &str> {
    context
        .rows
        .iter()
        .filter_map(|row| Some((row.entry_id.as_str(), row.reference.as_deref()?)))
        .chain(
            context
                .folded
                .iter()
                .filter_map(|row| Some((row.entry_id.as_str(), row.reference.as_deref()?))),
        )
        .collect()
}

/// The REFS this call's line will name on the next rebuild: every covered rank,
/// descending through a covered fold line.
///
/// The write-time header used to be built from `plan.covered_ids` alone, so a
/// call that folded a fold line announced `<context-fold b2 m00004>` while the
/// next rebuild — which folds the closure (§2.6) — served
/// `<context-fold b2 m00002–m00004>`. Two surfaces of ONE block disagreeing is
/// worse than either being vague: the model reads a header, then a different
/// one, for the same call.
fn subtree_refs<'a>(
    journal: &BlockJournal,
    coverage: &'a [String],
    ids: &HashSet<&str>,
    references: &HashMap<&'a str, &'a str>,
) -> Vec<String> {
    let mut refs: Vec<String> = Vec::new();
    for entry_id in coverage {
        let subtree: Vec<&str> = match journal
            .blocks()
            .iter()
            .find(|block| &block.entry_id == entry_id)
            .filter(|block| block.is_active())
        {
            Some(child) => journal.effective_coverage(&child.block.block_id, ids),
            None => vec![entry_id.as_str()],
        };
        for id in subtree {
            if let Some(reference) = references.get(id) {
                refs.push((*reference).to_string());
            }
        }
    }
    refs
}

/// One row as the planner sees it, or `None` for a row that is not addressable.
///
/// Two kinds of row are addressable: a persisted ref (`mNNNNN`) and a served
/// FOLD LINE, whose id is the block it stands for (`b3`) — folding it folds the
/// whole subtree (§2.4 D2a). Only the compaction summary is neither.
fn entry_of(
    reference: Option<&str>,
    entry_id: &str,
    message: &uh_types::session::AgentMessage,
    covered_by: Option<&str>,
) -> Option<OwnedEntry> {
    let reference = match reference {
        Some(reference) => reference,
        None => crate::context::fold_line_block_id(message)?,
    };
    let tokens = u32::try_from(crate::session_engine::compaction::estimate_tokens(message))
        .unwrap_or(u32::MAX);
    Some(OwnedEntry::from_message(
        reference, entry_id, tokens, message, covered_by,
    ))
}

/// The stored summary: what the model wrote, plus the media re-access handles
/// appended MECHANICALLY (never left to the model's discretion, refinement G).
fn summary_with_handles(request: &Request, handles: &[plan::MediaHandle]) -> String {
    if handles.is_empty() {
        return request.summary.clone();
    }
    let mut summary = request.summary.clone();
    summary.push_str("\n\nMedia re-access handles:\n");
    for handle in handles {
        summary.push_str("- ");
        summary.push_str(&handle.reference);
        summary.push_str(" → ");
        summary.push_str(&handle.handle);
        summary.push('\n');
    }
    summary.trim_end().to_string()
}

/// How many of a stored summary's tokens come from the mechanically appended
/// media handles (0 when there are none).
fn handle_tokens(plan: &plan::FoldPlan, stored_tokens: u32) -> u32 {
    if plan.media_handles.is_empty() {
        0
    } else {
        stored_tokens.saturating_sub(plan.summary_tokens)
    }
}

/// The success receipt: the block, the tokens on both sides, the net gain, the
/// fold line the next turn serves, and every note the plan raised.
///
/// `stored_tokens` is the size of the summary as STORED (media handles
/// included), not the size of the text the model wrote: the fold line the next
/// turn pays for carries the handles, so reporting the model's summary would
/// name an "after" smaller than what is served.
fn fold_receipt(
    block_id: &str,
    plan: &plan::FoldPlan,
    refs: &[String],
    stored_tokens: u32,
    served_tokens: u64,
    cached_prefix: u64,
    repaint: u64,
) -> String {
    let refs: Vec<String> = refs.to_vec();
    let header = crate::context::fold_header(block_id, &refs);
    let entries = refs.len();
    let handles = handle_tokens(plan, stored_tokens);
    let saved = u64::from(plan.covered_tokens).saturating_sub(served_tokens);
    let mut text = format!(
        "Compressed {entries} message(s) into {block_id} ({header}): {} tokens → {served_tokens} \
         tokens served (the fold line, its header included), {saved} saved.",
        plan.covered_tokens
    );
    if handles > 0 {
        let _ = write!(
            text,
            " The stored summary is {} tokens of your text plus ~{handles} of media re-access \
             handles; the handles are excluded from the gain.",
            plan.summary_tokens
        );
    }
    for adjustment in &plan.adjustments {
        text.push('\n');
        text.push_str(&adjustment.message());
    }
    text.push_str("\nThe next turn serves one line in their place. `decompress({\"blockIds\": [\"");
    text.push_str(block_id);
    text.push_str("\"]})` puts the originals back.");
    // The number a fold is judged by is not `saved` alone: everything the
    // provider had cached after this point is re-sent at write price once.
    let _ = write!(
        text,
        "\nCache: ~{cached_prefix} token(s) before the fold stay cached; ~{repaint} token(s) after \
         it (the fold line included) are re-read at write price on the next request."
    );
    // Degenerate = the fold sits near the HEAD, so almost nothing of the
    // prefix survives it. The ratio is prefix-vs-repaint (what the reference's
    // `degenerate-fold` warning measures); comparing repaint to the fold's own
    // savings instead fired on healthy tail folds, where the repaint is small
    // but the saving is smaller.
    if repaint > cached_prefix.saturating_mul(4) {
        text.push_str(
            " This fold repaints most of the prefix (a degenerate fold): folding a range nearer \
             the tail keeps far more of the cache — prefer the newest foldable run.",
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::plan::FAILED_PREFIXES;
    use super::{execute, Receipt, NO_WINDOW_REFUSAL};
    use crate::context::{BlockJournal, CompressionBlock};
    use crate::session::manager::SessionManager;
    use crate::session_engine::compaction_arms::window::WINDOW_TURNS;
    use crate::session_engine::compaction_arms::WindowCredit;
    use uh_types::session::AgentMessage;

    fn new_session() -> SessionManager {
        SessionManager::in_memory(std::path::Path::new("/tmp/uh-compress-exec"))
    }

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn assistant_call(call_id: &str) -> AgentMessage {
        AgentMessage::Assistant(uh_types::ai::AssistantMessage {
            content: vec![uh_types::ai::AssistantContentBlock::ToolCall(
                uh_types::ai::ToolCall {
                    id: call_id.to_string(),
                    name: "compress".to_string(),
                    arguments: serde_json::Map::default(),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: uh_types::ai::Usage::default(),
            stop_reason: uh_types::ai::StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn tool_result(call_id: &str, text: &str) -> AgentMessage {
        AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
            tool_call_id: call_id.to_string(),
            tool_name: "compress".to_string(),
            content: vec![uh_types::ai::UserContentBlock::Text(
                uh_types::ai::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            details: None,
            is_error: false,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn image(rest: serde_json::Map<String, serde_json::Value>) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Blocks(vec![
                uh_types::ai::UserContentBlock::Image(uh_types::ai::ImageContent {
                    data: String::new(),
                    mime_type: "image/png".to_string(),
                    rest,
                }),
            ]),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    /// `count` message rows of `tokens` tokens each (chars/4); returns every
    /// ref the file minted, in branch order.
    fn seed(session: &mut SessionManager, count: usize, tokens: usize) -> Vec<String> {
        let text = "x".repeat(tokens * 4);
        for _ in 0..count {
            session.append_message(user(&text)).expect("append");
        }
        refs(session)
    }

    fn refs(session: &SessionManager) -> Vec<String> {
        session
            .retained_entries()
            .iter()
            .filter_map(uh_types::session::FileEntry::ref_id)
            .collect()
    }

    fn blocks(session: &SessionManager) -> Vec<CompressionBlock> {
        BlockJournal::scan(session.retained_entries())
            .expect("journal")
            .blocks()
            .iter()
            .map(|block| block.block.clone())
            .collect()
    }

    fn block_rows(session: &SessionManager) -> usize {
        session
            .retained_entries()
            .iter()
            .filter(|entry| CompressionBlock::from_entry(entry).is_some())
            .count()
    }

    /// An open window: the state every foldable test needs (the gate itself is
    /// covered by the 15–18 battery below).
    fn open_window() -> WindowCredit {
        let window = WindowCredit::default();
        window.open();
        window
    }

    fn fold(session: &mut SessionManager, call: &str, ranges: &str, summary: &str) -> Receipt {
        let content = format!("{ranges} folded\n{summary}");
        execute(session, call, &content, &open_window()).expect("executor")
    }

    /// The shape every foldable test uses: the session's task statement (the
    /// first user row, which the planner never folds — fidelity C7) followed by
    /// 12 rows of 700 tokens, so the recent tail (5 000 tokens) stops after
    /// `refs[2]` and `refs[0..3]` fold.
    fn foldable() -> (SessionManager, Vec<String>) {
        let mut session = new_session();
        let all = seed(&mut session, 13, 700);
        (session, all[1..].to_vec())
    }

    // 12b (review R4): the receipt prices the cache cost of the fold, and a
    // fold near the head is called out while a fold near the tail is not.
    #[test]
    fn e12b_the_receipt_prices_the_cache_and_flags_a_degenerate_fold() {
        let (mut session, refs) = foldable();
        let head = fold(
            &mut session,
            "call-head",
            &format!("{}–{}", refs[0], refs[1]),
            "the opening rows, summarised",
        );
        assert!(head.applied, "{}", head.text);
        assert!(
            head.text
                .contains("Cache: ~700 token(s) before the fold stay cached"),
            "{}",
            head.text
        );
        assert!(
            head.text.contains("degenerate fold"),
            "a fold at the head repaints the whole prefix: {}",
            head.text
        );

        // The same arithmetic on a fold that leaves most of the prefix cached.
        let mut session = new_session();
        let all = seed(&mut session, 20, 2_000);
        let tail = fold(
            &mut session,
            "call-tail",
            &format!("{}–{}", all[12], all[13]),
            "two rows near the middle, summarised",
        );
        assert!(tail.applied, "{}", tail.text);
        assert!(
            tail.text
                .contains("Cache: ~24000 token(s) before the fold stay cached"),
            "{}",
            tail.text
        );
        assert!(
            !tail.text.contains("degenerate fold"),
            "most of the prefix survives this fold: {}",
            tail.text
        );
    }

    // 1: one row, its payload round-trips, coverage holds ENTRY ids.
    #[test]
    fn e01_one_row_with_the_expected_payload() {
        let (mut session, refs) = foldable();
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[1]),
            "the first two messages, summarised",
        );
        assert!(receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.starts_with("Compressed 2 message(s) into b1"),
            "{}",
            receipt.text
        );
        let blocks = blocks(&session);
        assert_eq!(blocks.len(), 1);
        let block = &blocks[0];
        assert_eq!(block.block_id, "b1");
        assert_eq!(block.run_id, "call-1");
        assert_eq!(block.tier(), 0);
        assert_eq!(block.direct_coverage().len(), 2);
        assert!(
            block
                .direct_coverage()
                .iter()
                .all(|id| !id.starts_with('m')),
            "entry ids, not refs: {:?}",
            block.direct_coverage()
        );
        assert_eq!(block.compressed_tokens, 1_400);
        assert_eq!(block.topic, "folded");
    }

    // 2: a resubmission is the documented no-op with no second row.
    #[test]
    fn e02_resubmission_is_a_no_op() {
        let (mut session, refs) = foldable();
        let ranges = format!("{}–{}", refs[0], refs[1]);
        assert!(fold(&mut session, "call-1", &ranges, "first summary of the two").applied);
        let again = fold(&mut session, "call-2", &ranges, "first summary of the two");
        assert!(!again.applied);
        assert!(
            again.text.starts_with("[Compression no-op:"),
            "{}",
            again.text
        );
        assert!(
            again.text.contains("do not resend these ranges"),
            "{}",
            again.text
        );
        assert_eq!(block_rows(&session), 1);
    }

    // 3: a refusal writes nothing at all.
    #[test]
    fn e03_a_refusal_appends_no_row() {
        let mut session = new_session();
        let refs = seed(&mut session, 12, 600);
        let before = session.retained_entries().len();
        // One row is 600 tokens: under the 1 250-token coverage floor. `refs[0]`
        // is the task statement, so the row asked for is `refs[1]`.
        let receipt = fold(
            &mut session,
            "call-1",
            refs[1].as_str(),
            "a summary that says nothing useful",
        );
        assert!(!receipt.applied);
        assert!(
            receipt.text.starts_with("[Compression refused:"),
            "{}",
            receipt.text
        );
        assert!(receipt.text.contains("too small"), "{}", receipt.text);
        assert_eq!(session.retained_entries().len(), before);
        assert_eq!(block_rows(&session), 0);
    }

    // 4: a refusal leaves the served context untouched, and allocates no id.
    #[test]
    fn e04_a_refusal_leaves_the_context_untouched() {
        let (mut session, refs) = foldable();
        let before = refs_of(&session);
        let receipt = fold(&mut session, "call-1", refs[1].as_str(), "no");
        assert!(!receipt.applied);
        assert_eq!(before, refs_of(&session));
        assert_eq!(session.next_compression_block_id(), "b1");
    }

    fn refs_of(session: &SessionManager) -> Vec<String> {
        session
            .active_context()
            .rows
            .iter()
            .filter_map(|row| row.reference.clone())
            .collect()
    }

    // 5: two folds get two ids, never the same one twice.
    #[test]
    fn e05_block_ids_never_repeat() {
        let mut session = new_session();
        let refs = seed(&mut session, 16, 600);
        let first = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[1], refs[3]),
            "the first three messages",
        );
        assert!(first.text.contains("into b1"), "{}", first.text);
        let second = fold(
            &mut session,
            "call-2",
            &format!("{}–{}", refs[4], refs[6]),
            "the second three messages",
        );
        assert!(second.text.contains("into b2"), "{}", second.text);
        assert_eq!(block_rows(&session), 2);
    }

    // 6: every covered ref resolves to a branch row (the coverage is exactly
    // the ids the rebuild can place).
    #[test]
    fn e06_coverage_is_the_branch_rows() {
        let (mut session, refs) = foldable();
        let ids: Vec<String> = session
            .retained_entries()
            .iter()
            .filter(|entry| entry.ref_id().is_some())
            .filter_map(|entry| entry.id().map(str::to_string))
            .collect();
        fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[2]),
            "three messages summarised here",
        );
        let block = blocks(&session).remove(0);
        // `ids[0]` is the task statement: the planner keeps it out of the block
        // (fidelity C7), so the coverage is the three rows below it.
        assert_eq!(block.direct_coverage(), ids[1..4].to_vec());
    }

    // 7 + 10: the receipt carries every note, the block, the refs and the gain.
    #[test]
    fn e07_receipt_keeps_every_note_and_the_fold_line() {
        let (mut session, refs) = foldable();
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[2], refs[0]),
            "the first three messages",
        );
        assert!(receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.contains("were given reversed"),
            "{}",
            receipt.text
        );
        assert!(
            receipt.text.contains("<context-fold b1 "),
            "{}",
            receipt.text
        );
        assert!(receipt.text.contains("2100 tokens → "), "{}", receipt.text);
        assert!(receipt.text.contains("b1"), "{}", receipt.text);
    }

    // 8 + 9: the prefixes the next call reads are the documented ones.
    #[test]
    fn e08_receipt_prefixes_are_machine_readable() {
        let (mut session, refs) = foldable();
        let refused = fold(&mut session, "call-1", "m99999", "whatever summary");
        assert!(
            refused.text.starts_with(FAILED_PREFIXES[1]),
            "{}",
            refused.text
        );
        let ranges = format!("{}–{}", refs[0], refs[1]);
        assert!(
            fold(
                &mut session,
                "call-2",
                &ranges,
                "the first two messages here"
            )
            .applied
        );
        let no_op = fold(
            &mut session,
            "call-3",
            &ranges,
            "the first two messages here",
        );
        assert!(no_op.text.starts_with(FAILED_PREFIXES[2]), "{}", no_op.text);
    }

    // 11: a ref hidden by an active block is refused BY BLOCK NAME.
    #[test]
    fn e11_hidden_ref_is_refused_by_block_name() {
        let (mut session, refs) = foldable();
        assert!(
            fold(
                &mut session,
                "call-1",
                &format!("{}–{}", refs[0], refs[1]),
                "the first two messages here"
            )
            .applied
        );
        // One covered ref inside a range whose fresh part is big enough to
        // pass the coverage floor, so the STRADDLE gate is what refuses it.
        let receipt = fold(
            &mut session,
            "call-2",
            &format!("{}–{}", refs[1], refs[3]),
            "a summary spanning the block",
        );
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(receipt.text.contains("b1"), "{}", receipt.text);
        assert!(receipt.text.contains("already covered"), "{}", receipt.text);
        assert_eq!(block_rows(&session), 1);
    }

    // 12: a range entirely inside an active block is a success no-op.
    #[test]
    fn e12_fully_covered_range_is_a_no_op() {
        let (mut session, refs) = foldable();
        let ranges = format!("{}–{}", refs[0], refs[1]);
        assert!(
            fold(
                &mut session,
                "call-1",
                &ranges,
                "the first two messages here"
            )
            .applied
        );
        let again = fold(
            &mut session,
            "call-2",
            &ranges,
            "the first two messages here",
        );
        assert!(!again.applied);
        assert!(
            again.text.starts_with("[Compression no-op:"),
            "{}",
            again.text
        );
    }

    // 13: a FAILED compress exchange is foldable, a succeeded one is not.
    #[test]
    fn e13_failed_exchange_is_not_protected() {
        let (mut session, _refs) = foldable();
        for (index, text) in [
            "[Compression refused: nothing foldable]",
            "Compressed 2 message(s) into b9",
        ]
        .into_iter()
        .enumerate()
        {
            let call = format!("c{index}");
            session
                .append_message(assistant_call(&call))
                .expect("assistant");
            session
                .append_message(tool_result(&call, text))
                .expect("result");
        }
        let entries = super::branch(&session.active_context());
        let failed = entries
            .iter()
            .find(|entry| {
                entry.role == crate::tools::compress::plan::Role::ToolResult
                    && entry.tool_call_id.as_deref() == Some("c0")
            })
            .expect("the failed exchange");
        assert!(failed.tool_failed, "the refusal is not metadata");
        let succeeded = entries
            .iter()
            .find(|entry| {
                entry.role == crate::tools::compress::plan::Role::ToolResult
                    && entry.tool_call_id.as_deref() == Some("c1")
            })
            .expect("the succeeded exchange");
        assert!(!succeeded.tool_failed, "a fold stays protected");
    }

    // 15: outside the window the call is refused and journals nothing, even
    // when its ranges would fold cleanly in one.
    #[test]
    fn e15_outside_the_window_refuses_and_writes_nothing() {
        let (mut session, refs) = foldable();
        let closed = WindowCredit::default();
        let before = session.retained_entries().len();
        let ranges = format!("{}–{}", refs[0], refs[1]);
        let receipt = execute(
            &mut session,
            "call-1",
            &format!("{ranges} folded\nthe first two messages here"),
            &closed,
        )
        .expect("executor");
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.starts_with("[Compression refused:"),
            "{}",
            receipt.text
        );
        assert_eq!(receipt.fold, None, "no fold event for a refusal");
        assert_eq!(session.retained_entries().len(), before);
        assert_eq!(block_rows(&session), 0);
        assert_eq!(session.next_compression_block_id(), "b1");
    }

    // 16: a fold that lands refreshes the window instead of spending it.
    #[test]
    fn e16_a_landed_fold_refreshes_the_window() {
        // The task statement, then 20 rows of 700 tokens: the recent tail keeps
        // the last 7, so two disjoint multi-row ranges stay above the
        // 1 250-token floor.
        let mut session = new_session();
        let refs = seed(&mut session, 21, 700);
        let window = open_window();
        // Spend 3 turns of the 20-turn credit, then fold.
        for _ in 0..3 {
            window.tick();
        }
        assert_eq!(window.turns_left(), WINDOW_TURNS - 3);
        let receipt = execute(
            &mut session,
            "call-1",
            &format!(
                "{}–{} folded\n## Summary\nThe first four foldable messages, summarised in \
                 enough words to pass the summary floor.",
                refs[1], refs[4]
            ),
            &window,
        )
        .expect("executor");
        assert!(receipt.applied, "{}", receipt.text);
        assert_eq!(window.turns_left(), WINDOW_TURNS, "refreshed, not spent");
        assert!(window.is_open());
        // …and the very next fold is legitimate too.
        let second = execute(
            &mut session,
            "call-2",
            &format!(
                "{}–{} folded\n## Summary\nThe three messages after the first block, summarised \
                 in enough words to pass the summary floor.",
                refs[5], refs[7]
            ),
            &window,
        )
        .expect("executor");
        assert!(second.applied, "{}", second.text);
        assert_eq!(block_count(&session), 2, "two blocks, two folds");
    }

    fn block_count(session: &SessionManager) -> usize {
        blocks(session).len()
    }

    // 17: a refusal for another reason leaves the credit exactly as it was,
    // and a closed window is never opened by a refusal.
    #[test]
    fn e17_other_refusals_do_not_spend_the_credit() {
        let mut session = new_session();
        let refs = seed(&mut session, 12, 600);
        let window = open_window();
        window.tick();
        let left = window.turns_left();
        // Under the coverage floor: a refusal, not a fold.
        let receipt = execute(
            &mut session,
            "call-1",
            &format!("{} folded\na summary that says nothing useful", refs[1]),
            &window,
        )
        .expect("executor");
        assert!(!receipt.applied, "{}", receipt.text);
        assert_eq!(window.turns_left(), left, "a refusal spends nothing");

        // The same call with the window closed writes nothing and opens nothing.
        let closed = WindowCredit::default();
        let receipt = execute(
            &mut session,
            "call-2",
            &format!("{} folded\na summary that says nothing useful", refs[1]),
            &closed,
        )
        .expect("executor");
        assert!(!receipt.applied);
        assert!(!closed.is_open());
    }

    // 18: the out-of-window refusal says what to do and leaks no percentage.
    //
    // This test used to assert `contains("acp_status")`, i.e. it pinned the
    // DEFECT: `acp_status` does not filter its "foldable" list on the window,
    // so sending the model there re-taught it the exact range the refusal had
    // just refused (refuse → read → resend → refuse). The refusal now says what
    // actually reopens the window. Failure list:
    //  a. the refusal stops naming why it refused (`nudge`);
    //  b. it sends the model back to a readout that cannot answer (`acp_status`);
    //  c. it stops telling the model not to resend the same range;
    //  d. it leaks a percentage of the context (the band is a threshold).
    #[test]
    fn e18_the_window_refusal_is_actionable_and_percentage_free() {
        assert!(
            NO_WINDOW_REFUSAL.contains("nudge"),
            "case a: {NO_WINDOW_REFUSAL}"
        );
        assert!(
            !NO_WINDOW_REFUSAL.contains("acp_status"),
            "case b: a readout that lists ranges without filtering them on the window \
             cannot be the way out of the refusal: {NO_WINDOW_REFUSAL}"
        );
        assert!(
            NO_WINDOW_REFUSAL.contains("only a new nudge opens the window"),
            "case c: the refusal must say what reopens the window: {NO_WINDOW_REFUSAL}"
        );
        assert!(
            NO_WINDOW_REFUSAL.contains("do not resend the same range"),
            "case c: {NO_WINDOW_REFUSAL}"
        );
        assert!(!NO_WINDOW_REFUSAL.contains('%'));
        assert!(!NO_WINDOW_REFUSAL.contains("window of "));
    }

    // 14: a media handle rides the stored summary and the receipt; media with
    // no handle refuses the batch.
    #[test]
    fn e14_media_handles_are_appended_and_unhandled_media_refuses() {
        let mut handled = serde_json::Map::new();
        handled.insert(
            "url".to_string(),
            serde_json::Value::String("https://example.test/a.png".to_string()),
        );
        let mut session = new_session();
        // The task statement is the first user row and never folds (fidelity
        // C7): the image and the ranges sit below it.
        session
            .append_message(user("the task statement"))
            .expect("task");
        session.append_message(image(handled)).expect("image");
        let refs = seed(&mut session, 12, 700);
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[1], refs[3]),
            "several messages including one handled image",
        );
        assert!(receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.contains("https://example.test/a.png"),
            "{}",
            receipt.text
        );
        let block = blocks(&session).remove(0);
        assert!(
            block.summary.contains("https://example.test/a.png"),
            "{}",
            block.summary
        );

        // No handle: the bytes cannot be restored, so the batch is refused.
        let mut session = new_session();
        session
            .append_message(user("the task statement"))
            .expect("task");
        session
            .append_message(image(serde_json::Map::new()))
            .expect("image");
        let refs = seed(&mut session, 12, 700);
        let receipt = fold(
            &mut session,
            "call-2",
            &format!("{}–{}", refs[1], refs[3]),
            "several messages including one bare image",
        );
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.contains("no re-access handle"),
            "{}",
            receipt.text
        );
    }

    // 19 (T5, and errors C7): the receipt and the fold event count what the
    // next turn actually SERVES — the stored summary including its media
    // handles, on the fold line its header and bracket make — and the handles
    // are named instead of silently inflating the gain.
    //
    // Failure list for the C7 half (before the code):
    //  a. the event reports the bare summary, so it overstates the gain by the
    //     header (`<context-fold b1 m00001–m00003>`, one span per hole in a
    //     torn coverage) plus the summary bracket — the state at HEAD;
    //  b. the event counts the header but not the bracket, leaving a residual
    //     constant offset against `acp_status`, which measures the whole line;
    //  c. the event's own arithmetic breaks (`tokensBefore - tokensAfter !=
    //     gain`);
    //  d. the receipt and the event disagree, so one saving has two numbers.
    #[test]
    fn e19_the_receipt_counts_the_stored_summary_with_handles() {
        let mut handled = serde_json::Map::new();
        handled.insert(
            "url".to_string(),
            serde_json::Value::String("https://example.test/a.png".to_string()),
        );
        let mut session = new_session();
        session
            .append_message(user("the task statement"))
            .expect("task");
        session.append_message(image(handled)).expect("image");
        let refs = seed(&mut session, 12, 700);
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[1], refs[3]),
            "several messages including one handled image",
        );
        assert!(receipt.applied, "{}", receipt.text);
        let event = receipt
            .fold
            .clone()
            .expect("a landed fold publishes its event");
        let stored = blocks(&session).remove(0).summary;
        let stored_tokens = u64::from(crate::tools::compress::content::tokens(&stored));
        assert!(
            stored_tokens > event.tokens_before / 100,
            "the fixture must produce a summary of a plausible size"
        );
        // (a) to (d): the served fold LINE — stored summary and handles
        // included — is the "after", so `acp_status` (which measures the whole
        // line) and the event agree on one saving.
        let served_line = crate::context::fold_line(
            &crate::context::fold_header(&event.block_id, &event.refs),
            &stored,
            true,
        );
        let served_tokens = u64::from(crate::tools::compress::content::tokens(&served_line));
        assert!(
            served_tokens > stored_tokens,
            "the fixture must exercise the header term: {served_tokens} vs {stored_tokens}"
        );
        assert_eq!(
            event.tokens_after, served_tokens,
            "the event must count the SERVED fold line (header and bracket included), not the bare summary"
        );
        assert_eq!(
            event.gain,
            event.tokens_before - event.tokens_after,
            "the event must add up on its own"
        );
        assert!(
            receipt
                .text
                .contains(&format!("→ {served_tokens} tokens served")),
            "{}",
            receipt.text
        );
        assert!(
            receipt.text.contains("media re-access handles"),
            "the receipt must name the handle part: {}",
            receipt.text
        );
    }

    // 20 (T6): a journal this session cannot fold is refused BEFORE the write.
    // The fold used to claim "the next turn serves one line" while the journal's
    // duplicate id made the rebuild refuse the whole journal (nothing masked).
    #[test]
    fn e20_a_duplicate_block_id_refuses_the_fold() {
        let (mut session, refs) = foldable();
        for _ in 0..2 {
            session
                .append_compression_block(&CompressionBlock::new(
                    "b1",
                    "run",
                    0,
                    "t",
                    "s",
                    Vec::new(),
                    0,
                ))
                .expect("append the duplicate block row");
        }
        let before = block_rows(&session);
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[1]),
            "the first two messages, summarised",
        );
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.starts_with("[Compression refused:"),
            "{}",
            receipt.text
        );
        assert!(
            receipt.text.contains("two compression blocks with id b1"),
            "the refusal must be the journal's own message: {}",
            receipt.text
        );
        assert_eq!(
            block_rows(&session),
            before,
            "nothing was written into a journal that cannot be folded"
        );
        assert_eq!(receipt.fold, None);
    }

    // 23 (arch C6): a journal block at a tier this build does not implement
    // refuses the fold by name, instead of being served as if it were tier 0.
    //
    // Failure list (before the code):
    //  1. a `"tier": 7` journal folds anyway and its block is served exactly
    //     like a tier-0 one — no error, no log (the state at HEAD);
    //  2. the refusal writes a block row before it decides;
    //  3. it does not name the block or the tier, so an operator cannot find
    //     what wrote an unimplemented tier;
    //  4. it over-refuses: a tier-0 journal is refused too.
    #[test]
    fn e23_an_unimplemented_tier_refuses_the_fold() {
        let (mut session, refs) = foldable();
        session
            .append_compression_block(&CompressionBlock::new(
                "b1",
                "run-from-a-later-build",
                7,
                "future",
                "a summary this build must not pretend to understand",
                Vec::new(),
                0,
            ))
            .expect("append the tier-7 row");
        let before = block_rows(&session);
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[1]),
            "the first two messages, summarised",
        );
        // 1 and 4: refused, and the refusal is about the tier.
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.starts_with("[Compression refused:"),
            "{}",
            receipt.text
        );
        // 3: it names the block and the tier.
        assert!(
            receipt.text.contains("block b1 at tier 7"),
            "the refusal names what it cannot serve: {}",
            receipt.text
        );
        // 2: nothing was written.
        assert_eq!(
            block_rows(&session),
            before,
            "a fold into an unservable journal writes nothing"
        );
        assert_eq!(receipt.fold, None);
    }

    // 21 (T7): the ONE foldability predicate recommends exactly what `compress`
    // accepts — the readout can no longer hand the model a range the tool
    // refuses.
    #[test]
    fn e21_the_foldable_runs_are_what_compress_accepts() {
        let mut session = new_session();
        // `refs[0]` is the task statement: the planner never recommends it
        // (fidelity C7), so the readout battery starts one row below.
        let refs = seed(&mut session, 15, 700);
        let window = open_window();
        let first = fold_session(&mut session, "call-1", &refs[1], &refs[3], &window);
        assert!(first.applied, "{}", first.text);

        let branch = super::branch(&session.active_context());
        let runs = crate::foldable_runs(&branch);
        assert!(!runs.is_empty(), "a foldable range must remain");
        // The block's coverage is masked, so it is never recommended again.
        for run in &runs {
            assert!(
                run.start_ref != refs[1] && run.end_ref != refs[1],
                "the predicate recommended a covered row: {run:?}"
            );
            assert!(
                run.start_ref != refs[0] && run.end_ref != refs[0],
                "the predicate recommended the task statement: {run:?}"
            );
            let receipt = fold_session(
                &mut session,
                "call-next",
                &run.start_ref,
                &run.end_ref,
                &window,
            );
            assert!(
                receipt.applied,
                "the readout recommends {}–{} but compress refused it: {}",
                run.start_ref, run.end_ref, receipt.text
            );
        }
        // …and the protected tail is never part of a recommendation.
        let last = refs.last().expect("the branch has rows");
        assert!(
            !runs.iter().any(|run| &run.end_ref == last),
            "the recent tail is protected"
        );
    }

    // 22 (T4): the receipt of a refusal carries the wrapper's prefix ONCE. The
    // planner used to repeat "Compression refused:" inside its own message, so
    // the model read "[Compression refused: Compression refused: no net shrink…]".
    #[test]
    fn e22_a_refusal_is_prefixed_once() {
        let (mut session, refs) = foldable();
        // 2 rows of 700 tokens covered, and a summary LONGER than they are:
        // the only gate left is the net-shrink one.
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[1]),
            &"summary ".repeat(760),
        );
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(receipt.text.contains("no net shrink"), "{}", receipt.text);
        assert_eq!(
            receipt.text.matches("Compression refused").count(),
            1,
            "the refusal must be prefixed exactly once: {}",
            receipt.text
        );
    }

    fn fold_session(
        session: &mut SessionManager,
        call_id: &str,
        start: &str,
        end: &str,
        window: &WindowCredit,
    ) -> Receipt {
        execute(
            session,
            call_id,
            &format!("{start}–{end} folded\n## Summary\n{}", "s".repeat(200)),
            window,
        )
        .expect("executor")
    }
}
