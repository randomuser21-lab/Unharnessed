//! The base compaction's cut against the fold journal (`des-model` D3, "LE
//! POINT DE RUPTURE").
//!
//! The base compaction is the journal's *other* writer, in a different unit: it
//! keeps a suffix of the branch. A cut taken without consulting the blocks
//! takes an active block apart — its own row (the one carrying the summary the
//! model was given) falls before the boundary, and/or its coverage straddles it
//! — while the journal still calls it active. Nothing tells the model, and no
//! surface can un-fold it afterwards.
//!
//! This module resolves that: for the blocks the cut would strand, it moves the
//! cut back to the block's coverage head when the compaction still reaches its
//! target (the retained tail stays under the post-compaction ceiling), and
//! otherwise journals one `retired` transition per stranded block (an event,
//! never a mutation) so the journal says exactly what the cut did.
use std::collections::{HashMap, HashSet};

use uh_types::session::FileEntry;

use super::super::compaction::cut_point_at_or_before;
use super::{message_from_entry, CutPointResult};

/// What the cut will be, and which active blocks it must retire because no
/// legal earlier cut keeps them whole.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct BlockCutPlan {
    pub cut: CutPointResult,
    /// Block ids to journal as `retired` once the compaction is committed, in
    /// journal order.
    pub retired: Vec<String>,
}

/// The summarizer-visible token estimate of the rows a cut at `cut_index`
/// retains (chars/4 over the same rows `message_from_entry` yields).
fn retained_tokens(entries: &[FileEntry], cut_index: usize) -> u64 {
    entries
        .get(cut_index..)
        .unwrap_or_default()
        .iter()
        .filter_map(message_from_entry)
        .map(|message| crate::session_engine::compaction::estimate_tokens(&message))
        .sum()
}

/// Whether `entries[from..to]` holds at least one row the summarizer can read:
/// re-anchoring the cut must never leave the compaction with nothing to
/// summarize (a committed no-op).
fn has_summarizable_row(entries: &[FileEntry], from: usize, to: usize) -> bool {
    entries
        .get(from..to)
        .unwrap_or_default()
        .iter()
        .any(|entry| message_from_entry(entry).is_some())
}

/// Resolve a base compaction's cut against the active fold journal.
///
/// `ceiling` is the post-compaction ceiling the compaction exists to restore
/// (`window - reserve`): a re-anchored cut is only accepted while the retained
/// tail stays under it. The shift keeps the *smallest* possible suffix — the
/// latest legal cut point at or before the earliest stranded coverage head —
/// so it gives back as little room as the journal allows.
pub(super) fn resolve_cut_around_blocks(
    entries: &[FileEntry],
    cut: CutPointResult,
    boundary_start: usize,
    ceiling: u64,
) -> anyhow::Result<BlockCutPlan> {
    let unchanged = |cut: CutPointResult| BlockCutPlan {
        cut,
        retired: Vec::new(),
    };
    let first_kept = entries
        .get(cut.first_kept_entry_index)
        .and_then(FileEntry::id)
        .filter(|id| !id.is_empty());
    let Some(first_kept) = first_kept else {
        // A cut naming no kept row (missing or empty id): proceeding would
        // persist a boundary the rebuild reads as "drop the whole tail".
        // Refuse here, before anything is summarized or written.
        anyhow::bail!(
            "compaction cut at index {} names no first kept entry; refusing to compact",
            cut.first_kept_entry_index
        );
    };
    let stranded = crate::session::blocks_stranded_by_cut(entries, first_kept);
    if stranded.is_empty() {
        return Ok(unchanged(cut));
    }
    // An unfoldable journal masks nothing (`blocks_stranded_by_cut` says so by
    // returning nothing), so this walk cannot be reached from a broken journal;
    // `None` simply keeps the natural cut.
    let journal = match crate::context::BlockJournal::scan(entries) {
        Ok(journal) => journal,
        Err(error) => {
            // Stranded blocks are known, but the journal that would retire
            // or re-anchor them does not scan: keeping the natural cut would
            // strand them active with no fold lineserved. Refuse the run
            // (nothing persisted) instead of diverging journal and context.
            anyhow::bail!(
                "compaction cut would strand active blocks {stranded:?} but the                  block journal does not scan ({error}); refusing to compact"
            );
        }
    };
    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| Some((entry.id()?, index)))
        .collect();
    // A block's own row always follows the rows it covers (it is journaled
    // after them), so the earliest covered row is the safe re-anchor: keeping
    // from there keeps the whole coverage AND the block's own row.
    // `stranded` names the ROOTS (`blocks_stranded_by_cut`), so this is the
    // whole subtree of every block the cut would strand. The direct list is not
    // enough here: the shift must keep the ROOT whole — it is the block that
    // goes on masking — and a root can cover ranks earlier than its child's
    // first one. Missing those would re-anchor inside the root's own coverage
    // and strand it anyway.
    let file_ids: HashSet<&str> = by_id.keys().copied().collect();
    let coverage_head = stranded
        .iter()
        .filter_map(|block_id| journal.get(block_id))
        .filter_map(|block| {
            journal
                .effective_coverage(&block.block.block_id, &file_ids)
                .iter()
                .filter_map(|id| by_id.get(*id).copied())
                .min()
                .or_else(|| by_id.get(block.entry_id.as_str()).copied())
        })
        .min();
    if let Some(target) = coverage_head {
        if let Some(shifted) = cut_point_at_or_before(entries, boundary_start, target) {
            let history_end = shifted
                .turn_start_index
                .unwrap_or(shifted.first_kept_entry_index);
            let shifts_somewhere = shifted.first_kept_entry_index != cut.first_kept_entry_index;
            if shifts_somewhere
                && shifted.first_kept_entry_index > boundary_start
                && has_summarizable_row(entries, boundary_start, history_end)
                && retained_tokens(entries, shifted.first_kept_entry_index) <= ceiling
            {
                return Ok(unchanged(shifted));
            }
        }
    }
    Ok(BlockCutPlan {
        cut,
        retired: stranded,
    })
}
