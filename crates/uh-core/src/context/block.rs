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
/// The `data` key a block row and a transition both name their block by.
const BLOCK_ID_KEY: &str = "blockId";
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

/// The block id a `compression_block` row claims, **whatever the rest of its
/// payload looks like**: a row written by a later build, or degraded to
/// `FileEntry::Unknown` on one field, still owns its id. `None` for every
/// other row.
#[must_use]
pub fn claimed_block_id(entry: &FileEntry) -> Option<&str> {
    let FileEntry::Custom { payload, .. } = entry else {
        return None;
    };
    if payload.custom_type != COMPRESSION_BLOCK {
        return None;
    }
    payload.data.as_ref()?.get(BLOCK_ID_KEY)?.as_str()
}

/// The highest block ordinal any row of `entries` claims, parsable or not.
#[must_use]
pub fn max_block_ordinal<'a>(entries: impl IntoIterator<Item = &'a FileEntry>) -> u64 {
    entries
        .into_iter()
        .filter_map(claimed_block_id)
        .filter_map(CompressionBlock::ordinal)
        .max()
        .unwrap_or(0)
}

/// The id the next block gets, allocated from a **whole session file**.
///
/// The suffix of a windowed resume is not an acceptable argument: it starts
/// after the last compaction row, so every older `compression_block` row is
/// invisible and the ordinal restarts at `b1` (see [`BlockJournal::scan`] and
/// `SessionManager::next_compression_block_id`, which folds the file in).
/// Rows whose payload no longer parses still claim their id through
/// [`claimed_block_id`], so a degraded row cannot have its id handed out a
/// second time either.
#[must_use]
pub fn next_block_id<'a>(entries: impl IntoIterator<Item = &'a FileEntry>) -> String {
    format!("b{}", max_block_ordinal(entries) + 1)
}

/// A session file whose block journal cannot be folded: two
/// `compression_block` rows claim the same id.
///
/// Duplicate ids are fatal, never reconciled: every transition and every
/// `decompress bN` would resolve to one of the two blocks, and which one is
/// an implementation detail of the fold. The allocator
/// ([`next_block_id`]) is what keeps this from happening, so a duplicate
/// means a writer allocated from a partial view — loud is the only safe
/// answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateBlockId {
    pub block_id: String,
}

impl std::fmt::Display for DuplicateBlockId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "session journal holds two compression blocks with id {}: ids are \
             allocated from the whole file and never reused (refusing to fold)",
            self.block_id
        )
    }
}

impl std::error::Error for DuplicateBlockId {}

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
    /// A block masks its coverage only while it was neither decompressed nor
    /// retired.
    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.expanded && !self.retired
    }

    /// Whether the block's **own row** sits on the branch being built.
    ///
    /// The rebuild serves the fold line in place of the coverage *at the
    /// block's position*, so a block whose row is off-branch (a rewind past
    /// it: `branch(m3)` after a block covering `m1..m3`) has no position to
    /// serve its summary at, and masking the coverage anyway would drop the
    /// summary silently. A row with no `id` anchors nowhere: an empty
    /// `entry_id` must never be treated as present.
    #[must_use]
    pub fn is_anchored_on(&self, ids: &HashSet<&str>) -> bool {
        !self.entry_id.is_empty() && ids.contains(self.entry_id.as_str())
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
    /// Block ids named by a `compression_block` row whose payload this build
    /// cannot parse. The row owns its id even when it cannot be folded into
    /// a [`Block`]: a transition naming it is *known* (and inert), not
    /// unknown, so the journal never reports a block it holds a row for as
    /// missing and never loses that transition to a warn.
    tombstones: Vec<String>,
}

impl BlockJournal {
    /// Fold a session file's rows (any order of branch) into the journal:
    /// blocks in file order, transitions applied to the block they name
    /// (a transition that arrives before its block still applies, because
    /// the fold runs in two passes).
    ///
    /// # Errors
    ///
    /// Returns [`DuplicateBlockId`] when two rows claim the same block id:
    /// the fold would then have to pick one of them for every transition and
    /// every `decompress`, and picking wrong unmasks the stale block while
    /// the new one masks forever.
    pub fn scan(entries: &[FileEntry]) -> Result<Self, DuplicateBlockId> {
        let mut blocks: Vec<Block> = Vec::new();
        let mut tombstones: Vec<String> = Vec::new();
        let mut states: Vec<CompressionBlockState> = Vec::new();
        for entry in entries {
            if let Some(block) = CompressionBlock::from_entry(entry) {
                if blocks
                    .iter()
                    .any(|known| known.block.block_id == block.block_id)
                {
                    return Err(DuplicateBlockId {
                        block_id: block.block_id,
                    });
                }
                blocks.push(Block {
                    block,
                    entry_id: entry.id().unwrap_or_default().to_string(),
                    expanded: false,
                    retired: false,
                });
            } else if let Some(block_id) = claimed_block_id(entry) {
                // A `compression_block` row this build cannot parse: keep its
                // id so a transition naming it is not reported unknown.
                tombstones.push(block_id.to_string());
            } else if let Some(state) = CompressionBlockState::from_entry(entry) {
                states.push(state);
            }
        }
        let mut journal = Self {
            blocks,
            tombstones,
        };
        for state in &states {
            journal.apply_state(state);
        }
        Ok(journal)
    }

    /// Apply one journaled transition.
    ///
    /// Returns `false` when the file never held a block row with that id (a
    /// transition written on a cut branch, or a hand-edited file): the
    /// journal is append-only, so this is logged and ignored rather than an
    /// error. A transition naming a block whose payload does not parse is
    /// *known* (the row owns its id) and returns `true` — nothing masks
    /// there, so there is nothing to apply.
    ///
    /// The **last** row of an id wins, both here and in [`Self::get`]: the
    /// fold must never resolve an id to a stale row, because `decompress`
    /// would unmask that one and a `retired` row would stop the wrong block.
    pub fn apply_state(&mut self, state: &CompressionBlockState) -> bool {
        let Some(block) = self
            .blocks
            .iter_mut()
            .rev()
            .find(|block| block.block.block_id == state.block_id)
        else {
            if self.tombstones.contains(&state.block_id) {
                return true;
            }
            tracing::warn!(
                event = "compression_block_unknown_state",
                block_id = %state.block_id,
                "compression block transition names a block this session never journaled"
            );
            return false;
        };
        // Transitions are monotone: `decompress` sets `expanded`, and a
        // re-compress of the same id sets it back to `false`. Ignoring the
        // `false` would make the re-compress a no-op that still masks.
        if let Some(expanded) = state.expanded {
            block.expanded = expanded;
        }
        if let Some(retired) = state.retired {
            block.retired = retired;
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

    /// The last block row that carries `block_id` (see [`Self::apply_state`]
    /// for why the fold never resolves a stale one).
    #[must_use]
    pub fn get(&self, block_id: &str) -> Option<&Block> {
        self.blocks
            .iter()
            .rev()
            .find(|block| block.block.block_id == block_id)
    }

    /// The block ids a row of this journal owns but this build cannot parse.
    #[must_use]
    pub fn tombstones(&self) -> &[String] {
        &self.tombstones
    }

    /// The blocks that mask rows on the branch holding exactly `ids`: active,
    /// anchored on that branch (their own row is on it), and covering rows
    /// that are all present on that branch.
    #[must_use]
    pub fn active_on(&self, ids: &HashSet<&str>) -> Vec<&Block> {
        self.blocks
            .iter()
            .filter(|block| {
                block.is_active() && block.is_anchored_on(ids) && block.coverage_is_on(ids)
            })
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

    fn fold(entries: &[FileEntry]) -> BlockJournal {
        BlockJournal::scan(entries).expect("the fixture journals no duplicate id")
    }

    // Failure list this battery pins:
    // (a) a transition written AFTER the block row is lost (the block keeps
    //     masking what `decompress` unmasked);
    // (b) a transition naming an unknown block fails the fold;
    // (c) a block whose coverage is only partly on the branch still masks;
    // (d) a `compression_block` row with an invalid payload yields a block
    //     with invented fields;
    // (e) the next id is reused after the block that held it was expanded;
    // (f) a transition naming a block whose payload does not parse is
    //     reported unknown (S4);
    // (g) `expanded: false` is ignored, so a re-compressed block never
    //     re-masks (S4);
    // (h) two rows claim one block id and the fold silently picks the first
    //     (B2);
    // (i) allocation from a retained suffix hands `b1` out again (B2);
    // (j) a block whose own row is off the branch still masks, though the
    //     fold line has no position there (B3);
    // (k) a block row without an `id` anchors on the empty string (B3/N2).
    #[test]
    fn a_transition_after_the_block_row_is_applied() {
        let entries = vec![
            block_row("b1", &["m1", "m2"]),
            state_row(&CompressionBlockState::expanded("b1")),
        ];
        let journal = fold(&entries);
        assert!(journal.get("b1").expect("block b1").expanded);
        assert!(!journal.get("b1").expect("block b1").is_active());
    }

    #[test]
    fn a_transition_for_an_unknown_block_is_ignored() {
        let entries = vec![state_row(&CompressionBlockState::retired("b9"))];
        let mut journal = fold(&entries);
        assert!(journal.is_empty());
        assert!(!journal.apply_state(&CompressionBlockState::retired("b9")));
    }

    #[test]
    fn a_partly_covered_block_is_inactive_on_that_branch() {
        let journal = fold(&[block_row("b1", &["m1", "m2"])]);
        let block = journal.get("b1").expect("block b1");
        // The block's own row is on the branch: that is where its fold line
        // is served (B3).
        let full: HashSet<&str> = ["row-b1", "m0", "m1", "m2"].into_iter().collect();
        let partial: HashSet<&str> = ["row-b1", "m1", "m3"].into_iter().collect();
        assert!(block.coverage_is_on(&full));
        assert!(!block.coverage_is_on(&partial));
        assert_eq!(journal.active_on(&full).len(), 1);
        assert_eq!(journal.active_on(&partial).len(), 0);
        // A block covering nothing covers nothing.
        let empty = fold(&[block_row("b1", &[])]);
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
        assert!(fold(&[entry]).is_empty());
    }

    #[test]
    fn the_next_id_is_above_every_journaled_id() {
        let entries = [
            block_row("b1", &["m1"]),
            block_row("b2", &["m2"]),
            state_row(&CompressionBlockState::expanded("b2")),
            state_row(&CompressionBlockState::retired("b1")),
        ];
        assert_eq!(next_block_id(entries.iter()), "b3");
        assert_eq!(next_block_id(std::iter::empty()), "b1");
    }

    /// (f)/(g): a block row this build cannot parse still owns its id, and a
    /// `false` transition re-masks.
    #[test]
    fn transitions_of_a_degraded_block_are_kept_and_false_re_masks() {
        let degraded = FileEntry::Custom {
            payload: uh_types::session::CustomEntry {
                custom_type: COMPRESSION_BLOCK.to_string(),
                data: Some(json!({"blockId": "b7"})),
                rest: serde_json::Map::default(),
            },
            base: uh_types::session::EntryBase {
                id: Some("row-b7".to_string()),
                parent_id: None,
                timestamp: None,
                seq: Some(1),
                rest: serde_json::Map::default(),
            },
        };
        let entries = vec![
            block_row("b1", &["m1"]),
            degraded,
            state_row(&CompressionBlockState::expanded("b7")),
            state_row(&CompressionBlockState::expanded("b1")),
            state_row(&CompressionBlockState {
                block_id: "b1".to_string(),
                expanded: Some(false),
                retired: None,
            }),
        ];
        let journal = fold(&entries);
        assert_eq!(journal.tombstones(), ["b7".to_string()]);
        assert!(
            journal.get("b1").expect("block b1").is_active(),
            "a re-compressed block masks again"
        );
        // A degraded row is not a block: nothing masks there.
        assert!(journal.get("b7").is_none());
    }

    /// (h): two rows claiming one id are refused, never reconciled.
    #[test]
    fn a_duplicated_block_id_refuses_the_fold() {
        let entries = vec![block_row("b1", &["m1"]), block_row("b1", &["m2"])];
        let error = BlockJournal::scan(&entries).expect_err("a duplicate id is fatal");
        assert_eq!(error.block_id, "b1");
        assert!(error.to_string().contains("b1"));
    }

    /// (i): the allocator must see the whole file. A windowed resume keeps
    /// the rows from its last compaction row on, so a block journaled before
    /// that boundary is off-memory while the file still holds it.
    #[test]
    fn the_next_id_sees_the_rows_before_the_retained_suffix() {
        let whole = [
            block_row("b1", &["m1"]),
            state_row(&CompressionBlockState::expanded("b1")),
            block_row("b4", &["m2"]),
        ];
        let retained_suffix: &[FileEntry] = &[];
        assert_eq!(
            next_block_id(whole.iter()),
            "b5",
            "the whole file, retired and degraded rows included"
        );
        assert_eq!(
            next_block_id(retained_suffix.iter()),
            "b1",
            "the suffix alone re-issues b1: that is the collision the \
             manager's whole-file allocation avoids"
        );
    }

    /// (j)/(k): a block off-branch (a rewind past it) has no position to
    /// serve its summary at, and an id-less row anchors nowhere.
    #[test]
    fn a_block_whose_own_row_is_off_the_branch_does_not_mask() {
        let journal = fold(&[block_row("b1", &["m1", "m2"])]);
        // The coverage is intact, the block row itself was rewound past.
        let after_rewind: HashSet<&str> = ["m1", "m2", "m4"].into_iter().collect();
        assert!(
            journal
                .get("b1")
                .expect("block b1")
                .coverage_is_on(&after_rewind)
        );
        assert_eq!(journal.active_on(&after_rewind).len(), 0);
        let mut anchorless = fold(&[block_row("b1", &["m1"])]);
        anchorless.blocks[0].entry_id = String::new();
        let with_empty_id: HashSet<&str> = ["", "m1"].into_iter().collect();
        assert_eq!(anchorless.active_on(&with_empty_id).len(), 0);
    }
}
