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

use std::collections::{HashMap, HashSet};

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
    ///
    /// Decoded from a **borrowed** `Value`: serde runs the same visitor
    /// machinery on `&Value` as `from_value` runs on an owned one, without
    /// deep-cloning `data` first. That clone was the journal fold's constant
    /// factor — `data` carries the summary, kilobytes per block, and the
    /// rebuild folds the whole journal on every pass.
    #[must_use]
    pub fn from_entry(entry: &FileEntry) -> Option<Self> {
        let FileEntry::Custom { payload, .. } = entry else {
            return None;
        };
        if payload.custom_type != COMPRESSION_BLOCK {
            return None;
        }
        Self::deserialize(payload.data.as_ref()?).ok()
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

/// What makes a journal unfoldable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalDefect {
    /// Two `compression_block` rows claim one id.
    DuplicateBlockId,
    /// Two active blocks of the same branch cover one entry id.
    OverlappingCoverage,
}

/// A session file whose block journal cannot be folded.
///
/// Both defects are fatal, never reconciled. A duplicate id resolves every
/// transition and every `decompress bN` to one of the two rows, and which one is
/// an implementation detail of the fold; an overlapping coverage makes the
/// rebuild serve two fold lines for one rank, so the model sees the same entry
/// claimed by two blocks and `decompress` cannot say which mask it lifted. The
/// allocator ([`next_block_id`]) and the planner are what keep both from
/// happening, so either one means a writer worked from a partial view — loud is
/// the only safe answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockJournalError {
    pub kind: JournalDefect,
    /// The block the refusal is reported against (the later of the two when
    /// two rows collide).
    pub block_id: String,
    /// The other block of an [`JournalDefect::OverlappingCoverage`].
    pub other_block_id: Option<String>,
    /// The entry id both blocks cover (overlapping coverage only).
    pub entry_id: Option<String>,
}

impl BlockJournalError {
    fn duplicate(block_id: &str) -> Self {
        Self {
            kind: JournalDefect::DuplicateBlockId,
            block_id: block_id.to_string(),
            other_block_id: None,
            entry_id: None,
        }
    }

    fn overlap(block_id: &str, other: &str, entry_id: &str) -> Self {
        Self {
            kind: JournalDefect::OverlappingCoverage,
            block_id: block_id.to_string(),
            other_block_id: Some(other.to_string()),
            entry_id: Some(entry_id.to_string()),
        }
    }
}

impl std::fmt::Display for BlockJournalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            JournalDefect::DuplicateBlockId => write!(
                formatter,
                "session journal holds two compression blocks with id {}: ids are \
                 allocated from the whole file and never reused (refusing to fold)",
                self.block_id
            ),
            JournalDefect::OverlappingCoverage => write!(
                formatter,
                "session journal holds two active compression blocks ({b} and {other}) \
                 covering the same entry {entry}: at most one active block may cover an \
                 entry, or the rebuild serves two fold lines for one rank (refusing to \
                 fold)",
                b = self.block_id,
                other = self.other_block_id.as_deref().unwrap_or("?"),
                entry = self.entry_id.as_deref().unwrap_or("?"),
            ),
        }
    }
}

impl std::error::Error for BlockJournalError {}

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

    /// Parse a transition out of a session row (borrowed, like
    /// [`CompressionBlock::from_entry`]).
    #[must_use]
    pub fn from_entry(entry: &FileEntry) -> Option<Self> {
        let FileEntry::Custom { payload, .. } = entry else {
            return None;
        };
        if payload.custom_type != COMPRESSION_BLOCK_STATE {
            return None;
        }
        Self::deserialize(payload.data.as_ref()?).ok()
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

    /// The block masks a coverage only while it is neither decompressed nor
    /// retired, and its own row sits on the branch: that is where the fold
    /// line is served.
    ///
    /// « On the branch » is ONE domain, supplied by the caller: the entry ids
    /// the branch *renders* — the rows it serves **plus** the rows an active
    /// block masks (see `crate::session::SessionContext::branch_entry_ids`).
    /// The block's **own row** must be in it: the rebuild serves the fold line
    /// at the block's position, so a block whose row is off-branch (a rewind
    /// past it: `branch(m3)` after a block covering `m1..m3`) has no position
    /// to serve its summary at, and masking the coverage anyway would drop the
    /// summary silently. A row with no `id` anchors nowhere: an empty
    /// `entry_id` must never be treated as present.
    #[must_use]
    pub fn is_anchored_on(&self, ids: &HashSet<&str>) -> bool {
        !self.entry_id.is_empty() && ids.contains(self.entry_id.as_str())
    }

    /// The block is served on the branch holding `ids`: active, and anchored
    /// there. Its one fold line takes the block row's position.
    #[must_use]
    pub fn is_served_on(&self, ids: &HashSet<&str>) -> bool {
        self.is_active() && self.is_anchored_on(ids)
    }

    /// The covered entry ids this block actually hides on the branch holding
    /// `ids`, in the block's coverage order.
    ///
    /// A block hides what the branch still holds and never claims the rest: a
    /// coverage that lost a row to a branch switch, a fork cut or a crash
    /// repair keeps masking the survivors (their summary is the only survivor
    /// of the lost range), and the fold header names exactly this set so the
    /// model is never told a rank is folded when it is not. An empty coverage
    /// covers nothing.
    pub fn masked_on<'a>(
        &'a self,
        ids: &'a HashSet<&str>,
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.block
            .coverage
            .iter()
            .map(String::as_str)
            .filter(move |id| ids.contains(id))
    }

    /// Whether unmasking this block would change what the branch holding `ids`
    /// serves: it is served there (its own row is on the branch) and at least
    /// one covered entry is still on it.
    ///
    /// This is THE predicate `decompress` asks, and the rebuild agrees with it
    /// by construction: [`Self::masked_on`] hides exactly the covered entries of
    /// that same domain. The two used to disagree — the rebuild judged the full
    /// parent chain, `decompress` judged served ∪ masked — which is what made a
    /// block straddling a base-compaction boundary unmaskable for ever.
    #[must_use]
    pub fn coverage_is_on(&self, ids: &HashSet<&str>) -> bool {
        self.is_anchored_on(ids) && self.masked_on(ids).next().is_some()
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
    /// This is the **file-wide** fold: it is what the allocator, the status
    /// display and the tool layer need ("which ids exist, what does each block
    /// say"). It applies every transition the file holds, whichever branch
    /// wrote it, because it is not answering for one branch. The rebuild never
    /// uses it — see [`Self::scan_on_branch`].
    ///
    /// # Errors
    ///
    /// Returns [`BlockJournalError`] when two rows claim the same block id: the
    /// fold would then have to pick one of them for every transition and every
    /// `decompress`, and picking wrong unmasks the stale block while the new
    /// one masks forever.
    pub fn scan(entries: &[FileEntry]) -> Result<Self, BlockJournalError> {
        Self::fold(entries, None)
    }

    /// Fold the journal of the branch that renders `served`: the ids of the
    /// rows it serves plus the rows an active block masks.
    ///
    /// Two things change relative to [`Self::scan`], and both are the same
    /// rule — every journal event is relative to a branch:
    ///
    /// - a **transition** applies only when its own row is on this branch. An
    ///   `expanded` row parented to an abandoned branch used to remove the fold
    ///   line of the branch the model is served, which breaks per-branch prefix
    ///   stability.
    /// - two active blocks of this branch covering one entry id are refused
    ///   ([`JournalDefect::OverlappingCoverage`]). The check is branch-scoped on
    ///   purpose: a rewind that re-compresses the same stretch on a new branch is
    ///   legitimate, and only the branch that carries both blocks would serve two
    ///   fold lines for one rank.
    ///
    /// # Errors
    ///
    /// Same as [`Self::scan`], plus the branch-scoped overlap refusal.
    pub fn scan_on_branch(
        entries: &[FileEntry],
        served: &HashSet<&str>,
    ) -> Result<Self, BlockJournalError> {
        Self::fold(entries, Some(served))
    }

    fn fold(
        entries: &[FileEntry],
        served: Option<&HashSet<&str>>,
    ) -> Result<Self, BlockJournalError> {
        let mut blocks: Vec<Block> = Vec::new();
        let mut tombstones: Vec<String> = Vec::new();
        // Block id -> its one row in `blocks`, built in the same pass as the
        // duplicate check: the fold used to compare every new id against every
        // known one (O(b²) string compares) and then look the id up again, by
        // scanning `blocks` backwards, once per transition.
        let mut block_index: HashMap<String, usize> = HashMap::new();
        // A transition carries its own row's entry id so the branch-scoped
        // fold can tell which branch wrote it (borrowed: the row is right here).
        let mut states: Vec<(Option<&str>, CompressionBlockState)> = Vec::new();
        for entry in entries {
            if let Some(block) = CompressionBlock::from_entry(entry) {
                if block_index.contains_key(block.block_id.as_str()) {
                    return Err(BlockJournalError::duplicate(&block.block_id));
                }
                block_index.insert(block.block_id.clone(), blocks.len());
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
                states.push((entry.id(), state));
            }
        }
        let mut journal = Self {
            blocks,
            tombstones,
        };
        for (row_id, state) in &states {
            if let Some(served) = served {
                // A transition belongs to the branch its own row is on. A
                // transition row without an id cannot be placed on any branch:
                // it is ignored rather than applied to every branch.
                let Some(row_id) = row_id else {
                    tracing::warn!(
                        event = "compression_block_unscoped_state",
                        block_id = %state.block_id,
                        "compression block transition has no entry id: it belongs to no \
                         branch and applies to none"
                    );
                    continue;
                };
                if !served.contains(row_id) {
                    continue;
                }
            }
            journal.apply_state_at(state, block_index.get(state.block_id.as_str()).copied());
        }
        if let Some(served) = served {
            journal.refuse_overlapping_coverage(served)?;
        }
        Ok(journal)
    }

    /// No two active blocks of one branch may cover the same entry (the design
    /// invariant I3): the rebuild would serve two fold lines for that rank, and
    /// `decompress` could not say which mask it lifted.
    fn refuse_overlapping_coverage(
        &self,
        served: &HashSet<&str>,
    ) -> Result<(), BlockJournalError> {
        let mut covered: HashMap<&str, &str> = HashMap::new();
        for block in self
            .blocks
            .iter()
            .filter(|block| block.is_served_on(served))
        {
            for entry_id in block.masked_on(served) {
                if let Some(other) = covered.insert(entry_id, &block.block.block_id) {
                    return Err(BlockJournalError::overlap(
                        &block.block.block_id,
                        other,
                        entry_id,
                    ));
                }
            }
        }
        Ok(())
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
    /// The caller decides *whether* this transition is about its branch: the
    /// rebuild only applies the ones whose own row is on the served branch
    /// ([`Self::scan_on_branch`]), the file-wide fold applies all.
    ///
    /// The **last** row of an id wins, both here and in [`Self::get`]: the
    /// fold must never resolve an id to a stale row, because `decompress`
    /// would unmask that one and a `retired` row would stop the wrong block.
    /// (The fold itself refuses a duplicated id before any transition runs, so
    /// a journal this module produced never needs the last-wins rule: it
    /// resolves each id through the index it built while loading.)
    pub fn apply_state(&mut self, state: &CompressionBlockState) -> bool {
        // The file-wide fold looks its row up through the index it built while
        // loading ([`Self::fold`]); a caller that appends rows to a journal
        // itself still gets the linear "last row of an id wins" resolution.
        let at = self
            .blocks
            .iter()
            .rposition(|block| block.block.block_id == state.block_id);
        self.apply_state_at(state, at)
    }

    /// [`Self::apply_state`] against an already resolved row (the fold's index
    /// names it directly, so the transition pass never rescans the journal).
    fn apply_state_at(&mut self, state: &CompressionBlockState, at: Option<usize>) -> bool {
        let Some(block) = at.and_then(|at| self.blocks.get_mut(at)) else {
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
        // `expanded` and `retired` are read as written so an edited or
        // older journal is interpreted exactly as it says. A re-compress always
        // allocates a NEW block id, so no route writes `expanded:false` back;
        // `retired:true` IS written, by
        // `compact_session::block_cut::resolve_cut_around_blocks` when a base
        // compaction's cut would strand an active block
        // (`Session::append_compression_block_state` commits it). The other two
        // directions stay honoured — they are states of the format, not routes
        // of this build — and a hand-edited `false`/`retired:false` re-masks.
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

    /// Whether this journal holds ANY row for `block_id`: a parseable block or
    /// a tombstone (a `compression_block` row this build cannot read).
    ///
    /// This is the "does the session know it" question, which the FILE-wide
    /// journal answers; [`Self::get`] is the "what does this branch fold"
    /// question, which only a branch-scoped journal can answer.
    #[must_use]
    pub fn contains(&self, block_id: &str) -> bool {
        self.get(block_id).is_some() || self.tombstones.iter().any(|id| id == block_id)
    }

    /// The block ids a row of this journal owns but this build cannot parse.
    #[must_use]
    pub fn tombstones(&self) -> &[String] {
        &self.tombstones
    }

    /// The blocks the branch holding `ids` serves: active and anchored there,
    /// each one serving its single fold line at the block row's position.
    ///
    /// There is no "whole coverage" gate: a block that lost a covered row (a
    /// rewind, a fork cut, a crash repair) still serves its summary and masks
    /// the covered rows the branch holds ([`Block::masked_on`]), with a header
    /// that names only those. The old gate made such a block inert — nothing
    /// masked AND the summary was not served — which silently dropped the only
    /// survivor of the lost range.
    #[must_use]
    pub fn serving_on(&self, ids: &HashSet<&str>) -> Vec<&Block> {
        self.blocks
            .iter()
            .filter(|block| block.is_served_on(ids))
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
        state_row_with_id("state", state)
    }

    fn state_row_with_id(entry_id: &str, state: &CompressionBlockState) -> FileEntry {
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
                id: Some(entry_id.to_string()),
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
    // (c) a block whose coverage is only partly on the branch hides the rows it
    //     does cover while claiming the ones it does not (W17: it used to go
    //     fully inert, dropping its summary with nothing journaled);
    // (c2) an `expanded` row parented to an abandoned branch unmasks the served
    //     branch (W17 J4: a transition only applies on its own branch);
    // (c3) two active blocks of one branch cover the same entry and the rebuild
    //     serves two fold lines for one rank (W17 J5);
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
    //
    // W17 replaced the "whole coverage on the branch" gate: `coverage_is_on`
    // now means "unmasking would change what this branch serves" (served here,
    // and at least one covered row here), which is the same question the rebuild
    // asks through `serving_on` + `masked_on`.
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
    fn a_partly_covered_block_serves_and_names_only_what_it_hides() {
        let journal = fold(&[block_row("b1", &["m1", "m2"])]);
        let block = journal.get("b1").expect("block b1");
        // The block's own row is on the branch: that is where its fold line
        // is served (B3).
        let full: HashSet<&str> = ["row-b1", "m0", "m1", "m2"].into_iter().collect();
        let partial: HashSet<&str> = ["row-b1", "m1", "m3"].into_iter().collect();
        assert!(block.coverage_is_on(&full));
        assert_eq!(journal.serving_on(&full).len(), 1);
        // (c) A coverage that lost `m2` keeps serving the block and hides
        // exactly the row the branch still holds: the summary is the only
        // survivor of the lost range, so dropping it would lose both.
        assert!(block.coverage_is_on(&partial));
        assert_eq!(journal.serving_on(&partial).len(), 1);
        assert_eq!(
            block.masked_on(&partial).collect::<Vec<_>>(),
            ["m1"],
            "the header may name only the ranks that are really masked"
        );
        // A block covering nothing masks nothing, and `decompress` has nothing
        // to bring back.
        let empty = fold(&[block_row("b1", &[])]);
        assert_eq!(empty.serving_on(&full).len(), 1);
        assert!(!empty.get("b1").expect("block b1").coverage_is_on(&full));
    }

    /// (c2) A transition is relative to the branch that wrote it: the file-wide
    /// fold applies it, the branch-scoped fold does not.
    #[test]
    fn a_transition_applies_only_on_its_own_branch() {
        let mut entries = vec![block_row("b1", &["m1", "m2"])];
        entries.push(state_row_with_id(
            "abandoned-branch-row",
            &CompressionBlockState::expanded("b1"),
        ));
        let served: HashSet<&str> = ["row-b1", "m1", "m2"].into_iter().collect();
        let file_wide = fold(&entries);
        assert!(
            file_wide.get("b1").expect("block b1").expanded,
            "the file-wide fold reads every row it holds"
        );
        let branch = BlockJournal::scan_on_branch(&entries, &served).expect("foldable journal");
        assert!(
            branch.get("b1").expect("block b1").is_active(),
            "an `expanded` row parented to an abandoned branch must not unmask the \
             branch the model is served"
        );
        // The same row, once it is on the branch, applies.
        let on_branch: HashSet<&str> = ["row-b1", "m1", "m2", "abandoned-branch-row"]
            .into_iter()
            .collect();
        let applied = BlockJournal::scan_on_branch(&entries, &on_branch).expect("foldable");
        assert!(!applied.get("b1").expect("block b1").is_active());
    }

    /// (c3) Two active blocks covering one entry id are refused on the branch
    /// that carries both, and accepted when each rides its own branch.
    #[test]
    fn two_active_blocks_may_not_cover_one_entry() {
        let entries = vec![
            block_row("b1", &["m1", "m2"]),
            block_row("b2", &["m2", "m3"]),
        ];
        let served: HashSet<&str> = ["row-b1", "row-b2", "m1", "m2", "m3"]
            .into_iter()
            .collect();
        let error = BlockJournal::scan_on_branch(&entries, &served)
            .expect_err("two fold lines for one rank are fatal");
        assert_eq!(error.kind, JournalDefect::OverlappingCoverage);
        assert_eq!(error.entry_id.as_deref(), Some("m2"));
        let message = error.to_string();
        assert!(message.contains("b2") && message.contains("b1"), "{message}");
        assert!(message.contains("m2"), "{message}");
        // Each block anchored on its OWN branch is legitimate: a rewind that
        // re-compresses the same stretch allocates a new id, and the two never
        // meet in one served context.
        let only_first: HashSet<&str> =
            ["row-b1", "m1", "m2", "m3"].into_iter().collect();
        assert!(BlockJournal::scan_on_branch(&entries, &only_first).is_ok());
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
        // The coverage is intact, the block row itself was rewound past: the
        // block is not served there, and unmasking it would change nothing.
        let after_rewind: HashSet<&str> = ["m1", "m2", "m4"].into_iter().collect();
        assert!(
            !journal
                .get("b1")
                .expect("block b1")
                .coverage_is_on(&after_rewind)
        );
        assert_eq!(journal.serving_on(&after_rewind).len(), 0);
        let mut anchorless = fold(&[block_row("b1", &["m1"])]);
        anchorless.blocks[0].entry_id = String::new();
        let with_empty_id: HashSet<&str> = ["", "m1"].into_iter().collect();
        assert_eq!(anchorless.serving_on(&with_empty_id).len(), 0);
    }
}
