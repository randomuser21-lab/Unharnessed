//! Compression blocks: the journaled unit of the dynamic compaction.
//!
//! Design from billion-context (MIT, github.com/ranxianglei/billion-context
//! @935d3ae); no code is ported. The original proxy held blocks in a side
//! store keyed by tool calls. Here a block is a row of the session journal
//! itself, so it survives resume, fork, compaction and every rebuild:
//!
//! ```text
//! {"type":"custom","customType":"compression_block","data":{ ... }}
//! {"type":"custom","customType":"compression_block_state","data":{"blockId":"b1","expanded":true}}
//! ```
//!
//! A block covers a list of **entry ids** (`coverage`). At rebuild the
//! coverage of an active block is replaced by one inline fold line; the
//! original rows never leave the JSONL, so decompressing is simply "stop
//! masking" — nothing to restore. Transitions are journaled rows too, never
//! mutations of the block row.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uh_types::session::FileEntry;

/// `customType` of a block row.
pub const COMPRESSION_BLOCK: &str = "compression_block";
/// `customType` of a journaled block transition (`expanded` / `retired`).
pub const COMPRESSION_BLOCK_STATE: &str = "compression_block_state";

/// One compression block: the summary that stands in for its coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressionBlock {
    /// Stable block id (`b1`, `b2`, ...): allocated from the journal, never
    /// reused, so a fold line always names one block.
    pub block_id: String,
    /// The run (agent run / turn batch) that produced the block.
    pub run_id: String,
    /// Reserved for the tiered compaction (out of V0): `0` today.
    #[serde(default)]
    pub tier: u8,
    /// Short human label for the covered stretch of conversation.
    pub topic: String,
    /// The summary the rebuild serves in place of the coverage.
    pub summary: String,
    /// Entry ids the block covers (`directMessageIds` in the source design).
    #[serde(default)]
    pub coverage: Vec<String>,
    /// Token count of the covered rows at compression time.
    #[serde(default)]
    pub compressed_tokens: u64,
    /// ISO-8601 creation timestamp, like every other session row.
    pub created_at: String,
}

/// One journaled block transition.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompressionBlockState {
    pub block_id: String,
    /// `decompress`: stop masking this block's coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    /// `retired`: the block is kept for audit and never masks again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired: Option<bool>,
}

impl CompressionBlock {
    /// The typed payload as the `data` of its `custom` row.
    ///
    /// # Errors
    ///
    /// Returns the serialization error (unreachable for this shape, kept so
    /// the writer surfaces a failure instead of writing a partial row).
    pub fn to_payload(&self) -> serde_json::Result<Value> {
        serde_json::to_value(self)
    }

    /// Parse a block out of a session row; `None` for any other row, and for
    /// a `compression_block` row whose payload does not validate.
    #[must_use]
    pub fn from_entry(entry: &FileEntry) -> Option<Self> {
        let FileEntry::Custom { payload, .. } = entry else {
            return None;
        };
        if payload.custom_type != COMPRESSION_BLOCK {
            return None;
        }
        serde_json::from_value(payload.data.clone()?).ok()
    }

    /// The ordinal encoded in a block id (`b12` -> 12).
    #[must_use]
    pub fn ordinal(block_id: &str) -> Option<u64> {
        block_id.strip_prefix('b')?.parse().ok()
    }
}

impl CompressionBlockState {
    /// A `decompress` transition: this block stops masking.
    #[must_use]
    pub fn expanded(block_id: &str) -> Self {
        Self {
            block_id: block_id.to_string(),
            expanded: Some(true),
            retired: None,
        }
    }

    /// A `retired` transition: the block is audit-only from now on.
    #[must_use]
    pub fn retired(block_id: &str) -> Self {
        Self {
            block_id: block_id.to_string(),
            expanded: None,
            retired: Some(true),
        }
    }

    /// The typed payload as the `data` of its `custom` row.
    ///
    /// # Errors
    ///
    /// Returns the serialization error (unreachable for this shape).
    pub fn to_payload(&self) -> serde_json::Result<Value> {
        serde_json::to_value(self)
    }

    /// Parse a transition out of a session row.
    #[must_use]
    pub fn from_entry(entry: &FileEntry) -> Option<Self> {
        let FileEntry::Custom { payload, .. } = entry else {
            return None;
        };
        if payload.custom_type != COMPRESSION_BLOCK_STATE {
            return None;
        }
        serde_json::from_value(payload.data.clone()?).ok()
    }
}

/// A block plus the state the journal's transitions folded onto it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub block: CompressionBlock,
    /// Entry id of the `compression_block` row (the block's journal anchor).
    pub entry_id: String,
    pub expanded: bool,
    pub retired: bool,
}

impl Block {
    #[must_use]
    pub fn id(&self) -> &str {
        &self.block.block_id
    }

    /// A block masks its coverage only while it was neither decompressed nor
    /// retired.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.expanded && !self.retired
    }

    /// Whether `entry_id` is inside this block's coverage.
    #[must_use]
    pub fn covers(&self, entry_id: &str) -> bool {
        self.block.coverage.iter().any(|id| id == entry_id)
    }

    /// Whether the whole coverage still sits on the branch being built: a
    /// coverage that lost a row to a branch switch (or a fork cut) makes the
    /// block inactive — masking a hole would hide a row the model still
    /// needs. An empty coverage covers nothing and is never satisfied.
    #[must_use]
    pub fn coverage_is_on(&self, ids: &HashSet<&str>) -> bool {
        !self.block.coverage.is_empty()
            && self
                .block
                .coverage
                .iter()
                .all(|id| ids.contains(id.as_str()))
    }
}

/// Every block row of a session file, in creation order, with its journaled
/// state folded in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockJournal {
    blocks: Vec<Block>,
}

impl BlockJournal {
    /// Fold a session file's rows (any order of branch) into the journal:
    /// blocks in file order, transitions applied to the block they name
    /// (a transition that arrives before its block still applies, because
    /// the fold runs in two passes).
    #[must_use]
    pub fn scan(entries: &[FileEntry]) -> Self {
        let mut blocks: Vec<Block> = Vec::new();
        let mut states: Vec<CompressionBlockState> = Vec::new();
        for entry in entries {
            if let Some(block) = CompressionBlock::from_entry(entry) {
                blocks.push(Block {
                    block,
                    entry_id: entry.id().unwrap_or_default().to_string(),
                    expanded: false,
                    retired: false,
                });
            } else if let Some(state) = CompressionBlockState::from_entry(entry) {
                states.push(state);
            }
        }
        let mut journal = Self { blocks };
        for state in &states {
            journal.apply_state(state);
        }
        journal
    }

    /// Apply one journaled transition; `false` when no such block is known
    /// (a transition for a block this file never wrote is ignored, not an
    /// error: the journal is append-only and may hold rows of a cut branch).
    pub fn apply_state(&mut self, state: &CompressionBlockState) -> bool {
        let Some(block) = self
            .blocks
            .iter_mut()
            .find(|block| block.block.block_id == state.block_id)
        else {
            return false;
        };
        if state.expanded == Some(true) {
            block.expanded = true;
        }
        if state.retired == Some(true) {
            block.retired = true;
        }
        true
    }

    #[must_use]
    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    #[must_use]
    pub fn get(&self, block_id: &str) -> Option<&Block> {
        self.blocks
            .iter()
            .find(|block| block.block.block_id == block_id)
    }

    /// The id the next block gets: one above every id this session ever
    /// journaled, retired and expanded blocks included, so an id is never
    /// reused.
    #[must_use]
    pub fn next_block_id(&self) -> String {
        let next = self
            .blocks
            .iter()
            .filter_map(|block| CompressionBlock::ordinal(block.id()))
            .max()
            .map_or(1, |ordinal| ordinal + 1);
        format!("b{next}")
    }

    /// The blocks that mask rows on the branch holding exactly `ids`:
    /// active, and covering rows that are all present on that branch.
    #[must_use]
    pub fn active_on(&self, ids: &HashSet<&str>) -> Vec<&Block> {
        self.blocks
            .iter()
            .filter(|block| block.is_active() && block.coverage_is_on(ids))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn block_row(id: &str, coverage: &[&str]) -> FileEntry {
        FileEntry::Custom {
            payload: uh_types::session::CustomEntry {
                custom_type: COMPRESSION_BLOCK.to_string(),
                data: Some(json!({
                    "blockId": id,
                    "runId": "r1",
                    "tier": 0,
                    "topic": "setup",
                    "summary": "what happened",
                    "coverage": coverage,
                    "compressedTokens": 6000,
                    "createdAt": "2026-01-01T00:00:00.000Z",
                })),
                rest: serde_json::Map::default(),
            },
            base: uh_types::session::EntryBase {
                id: Some(format!("row-{id}")),
                parent_id: None,
                timestamp: Some("2026-01-01T00:00:00.000Z".to_string()),
                seq: Some(1),
                rest: serde_json::Map::default(),
            },
        }
    }

    fn state_row(state: &CompressionBlockState) -> FileEntry {
        FileEntry::Custom {
            payload: uh_types::session::CustomEntry {
                custom_type: COMPRESSION_BLOCK_STATE.to_string(),
                data: Some(json!({
                    "blockId": state.block_id,
                    "expanded": state.expanded,
                    "retired": state.retired,
                })),
                rest: serde_json::Map::default(),
            },
            base: uh_types::session::EntryBase {
                id: Some("state".to_string()),
                parent_id: None,
                timestamp: Some("2026-01-01T00:00:00.000Z".to_string()),
                seq: Some(2),
                rest: serde_json::Map::default(),
            },
        }
    }

    // Failure list this battery pins:
    // (a) a transition written AFTER the block row is lost (the block keeps
    //     masking what `decompress` unmasked);
    // (b) a transition naming an unknown block fails the fold;
    // (c) a block whose coverage is only partly on the branch still masks;
    // (d) a `compression_block` row with an invalid payload yields a block
    //     with invented fields;
    // (e) the next id is reused after the block that held it was expanded.
    #[test]
    fn a_transition_after_the_block_row_is_applied() {
        let entries = vec![
            block_row("b1", &["m1", "m2"]),
            state_row(&CompressionBlockState::expanded("b1")),
        ];
        let journal = BlockJournal::scan(&entries);
        assert!(journal.get("b1").expect("block b1").expanded);
        assert!(!journal.get("b1").expect("block b1").is_active());
    }

    #[test]
    fn a_transition_for_an_unknown_block_is_ignored() {
        let entries = vec![state_row(&CompressionBlockState::retired("b9"))];
        let journal = BlockJournal::scan(&entries);
        assert!(journal.is_empty());
        let mut journal = journal;
        assert!(!journal.apply_state(&CompressionBlockState::retired("b9")));
    }

    #[test]
    fn a_partly_covered_block_is_inactive_on_that_branch() {
        let journal = BlockJournal::scan(&[block_row("b1", &["m1", "m2"])]);
        let block = journal.get("b1").expect("block b1");
        let full: HashSet<&str> = ["m0", "m1", "m2"].into_iter().collect();
        let partial: HashSet<&str> = ["m1", "m3"].into_iter().collect();
        assert!(block.coverage_is_on(&full));
        assert!(!block.coverage_is_on(&partial));
        assert_eq!(journal.active_on(&full).len(), 1);
        assert_eq!(journal.active_on(&partial).len(), 0);
        // A block covering nothing covers nothing.
        let empty = BlockJournal::scan(&[block_row("b1", &[])]);
        assert_eq!(empty.active_on(&full).len(), 0);
    }

    #[test]
    fn an_invalid_block_payload_is_not_a_block() {
        let entry = FileEntry::Custom {
            payload: uh_types::session::CustomEntry {
                custom_type: COMPRESSION_BLOCK.to_string(),
                data: Some(json!({"blockId": "b1"})),
                rest: serde_json::Map::default(),
            },
            base: uh_types::session::EntryBase {
                id: Some("row".to_string()),
                parent_id: None,
                timestamp: None,
                seq: Some(1),
                rest: serde_json::Map::default(),
            },
        };
        assert!(CompressionBlock::from_entry(&entry).is_none());
        assert!(BlockJournal::scan(&[entry]).is_empty());
    }

    #[test]
    fn the_next_id_is_above_every_journaled_id() {
        let journal = BlockJournal::scan(&[
            block_row("b1", &["m1"]),
            block_row("b2", &["m2"]),
            state_row(&CompressionBlockState::expanded("b2")),
            state_row(&CompressionBlockState::retired("b1")),
        ]);
        assert_eq!(journal.next_block_id(), "b3");
        assert_eq!(BlockJournal::default().next_block_id(), "b1");
    }
}
