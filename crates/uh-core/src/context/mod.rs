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

mod block;

pub use block::{
    claimed_block_id, max_block_ordinal, next_block_id, Block, BlockJournal, CompressionBlock,
    CompressionBlockState, DuplicateBlockId, COMPRESSION_BLOCK, COMPRESSION_BLOCK_STATE,
};

use std::collections::HashSet;

use uh_types::session::FileEntry;

/// The entry ids of one served branch, root-first.
#[must_use]
pub fn branch_ids(branch: &[FileEntry]) -> HashSet<&str> {
    branch
        .iter()
        .filter_map(FileEntry::id)
        .collect::<HashSet<_>>()
}

/// The inline line a rebuild serves in place of a block's coverage:
/// `<context-fold b3 m00012–m00019>` when the coverage is one contiguous
/// stretch of refs, `<context-fold b3 4 entries>` otherwise.
#[must_use]
pub fn fold_header(block: &CompressionBlock, coverage_refs: &[String]) -> String {
    if let (Some(first), Some(last)) = (coverage_refs.first(), coverage_refs.last()) {
        if coverage_refs.len() > 1 {
            return format!(
                "<context-fold {} {first}–{last}> ({} entries)",
                block.block_id,
                coverage_refs.len()
            );
        }
        return format!("<context-fold {} {first}>", block.block_id);
    }
    format!("<context-fold {}>", block.block_id)
}
