//! Dynamic compaction: compression blocks and the fold line a rebuild serves
//! in place of their coverage.
//!
//! Design from billion-context (MIT, github.com/ranxianglei/billion-context
//! @935d3ae); no code is ported. Two deliberate differences come from owning
//! the agent loop: block coverage names stable entry ids (the `mNNNNN` refs
//! persisted on the rows), and the block itself is a session row, so nothing
//! has to be renumbered, migrated or restored.
//!
//! Masking is reversible by construction: the JSONL keeps every original
//! row, and a `compression_block_state` row is what stops a block from
//! masking its coverage. Decompression therefore restores nothing.
//!
//! ## One domain: "on the branch"
//!
//! Every journal event is relative to a branch, and "on the branch" means ONE
//! thing everywhere: the entry ids the branch **renders** — the rows it serves
//! plus the rows an active block masks
//! ([`crate::session::SessionContext::branch_entry_ids`]). The rebuild judges a
//! block's coverage on that set, `decompress` asks the same question of it
//! ([`Block::coverage_is_on`]), and the fold header names exactly the ranks the
//! rebuild hides ([`Block::masked_on`]). A base compaction that cuts before a
//! covered row therefore takes it out of the domain: the block stops masking
//! that row instead of hiding it for ever.
//!
//! ## Journal growth (a decision, not a mechanism)
//!
//! Nothing here bounds the journal. A fold costs ~614 B of row metadata plus
//! its summary plus ~39 B per covered entry id (UUID), and a `decompress` costs
//! a ~254 B transition row; a 30-entry fold with an 800-token summary is ~4.5 KB.
//! There is no block compaction and no rotation in V0: the session file grows
//! for as long as the session lives, and the base compaction (which rewrites the
//! served context, never the journal) is the only garbage collector. The bound
//! is therefore operational — rotate a session file at a size the operator
//! chooses — and a hierarchical block tree (a block covering blocks) is the
//! design that would make it structural. Deciding it here means a later
//! implementer reads a decision instead of re-reading the format.

mod block;

pub use block::{
    claimed_block_id, max_block_ordinal, next_block_id, Block, BlockJournal, BlockJournalError,
    CompressionBlock, CompressionBlockState, JournalDefect, COMPRESSION_BLOCK,
    COMPRESSION_BLOCK_STATE,
};

use std::collections::HashSet;

use uh_types::session::FileEntry;

/// The entry ids of one served branch, root-first.
#[must_use]
pub fn branch_ids<'a>(branch: &[&'a FileEntry]) -> HashSet<&'a str> {
    branch.iter().filter_map(|entry| entry.id()).collect()
}

/// `customType` of the inline fold row a rebuild serves in place of a
/// block's coverage. It is a rendering, never a session row: nothing on disk
/// carries this type, and the covered originals stay in the JSONL.
pub const CONTEXT_FOLD: &str = "context_fold";

/// The inline line a rebuild serves in place of a block's coverage:
/// `<context-fold b3 m00012–m00019>`.
///
/// A coverage is a list of **entry ids**, and the refs those ids carry are
/// not necessarily consecutive: a rewind leaves the block covering a sparse
/// stretch (`m00012..m00015` then `m00021..m00023`), and a tool result
/// between two covered turns owns a ref of its own. The header therefore
/// names every real span, comma separated, and never a first–last bound it
/// cannot back: a header that claims `m00012–m00023` while `m00016..` are
/// not folded is a lie the model cannot detect.
///
/// `coverage_refs` may arrive in any order (it is the journal's coverage
/// order); the spans are sorted and merged here so the same coverage always
/// renders the same header — byte-for-byte, which is the prefix-stability
/// invariant.
#[must_use]
pub fn fold_header(block_id: &str, coverage_refs: &[String]) -> String {
    let mut ordinals: Vec<u64> = coverage_refs
        .iter()
        .filter_map(|reference| reference.strip_prefix('m')?.parse().ok())
        .collect();
    if ordinals.is_empty() {
        return format!("<context-fold {block_id}>");
    }
    ordinals.sort_unstable();
    ordinals.dedup();
    let mut spans: Vec<String> = Vec::new();
    let mut start = ordinals[0];
    let mut end = ordinals[0];
    for &ordinal in &ordinals[1..] {
        if ordinal == end + 1 {
            end = ordinal;
            continue;
        }
        spans.push(span(start, end));
        start = ordinal;
        end = ordinal;
    }
    spans.push(span(start, end));
    format!("<context-fold {block_id} {}>", spans.join(","))
}

/// One `mNNNNN` (single) or `mNNNNN–mNNNNN` (span) token of a fold header.
fn span(start: u64, end: u64) -> String {
    if start == end {
        uh_types::session::entry_ref(start)
    } else {
        format!(
            "{}\u{2013}{}",
            uh_types::session::entry_ref(start),
            uh_types::session::entry_ref(end)
        )
    }
}
