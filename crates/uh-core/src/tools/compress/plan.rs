//! The pure folding decision that sits between `range.rs` (what the model
//! asked for) and the executor (what the session actually folds): protection,
//! tool-pair integrity, media, and the size gates, all decided on a snapshot
//! with no session access, no clock, no I/O.
//!
//! Design from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported. The rules come from `kernel/src/compress.ts`,
//! `kernel/src/tool-pairs.ts`, `kernel/src/protected.ts` and
//! `kernel/src/unit-projection.ts`.
//!
//! V0 decisions this module owns (objective D6, D7 and refinements A, B, E,
//! F, G, H):
//! - the recent tail is untouchable: the last [`RECENT_MESSAGES`] entries and
//!   the last [`RECENT_TOKENS`] tokens. A range that reaches into it is
//!   TRIMMED, not refused: the rest of the batch still folds;
//! - so is the session's OPENING TASK STATEMENT: the first user entry of the
//!   branch is the only copy of what the session was asked to do, so the kernel
//!   keeps it visible itself instead of asking the prompt to (`prune.ts`'s
//!   first-user pin). A range that reaches into it is trimmed the same way, and
//!   the readout never offers it;
//! - and so is the NEWEST user entry: the live instruction of the turn being
//!   answered. The reference protects it as Rule 3 of its recommended-range
//!   computation (`recommend.ts:139-155`, `protected.ts:330`); it is the one
//!   region whose loss makes the model answer the folded history instead of
//!   the current ask;
//! - a `compress` exchange is protected metadata — except the
//!   [`COMPRESS_EXCHANGE_KEEP_RECENT`] newest, which stay visible while older
//!   ones become ordinary foldable content (refinement E), and except a
//!   failed exchange, which is not metadata at all (objective rule 7).
//!   `decompress` is deliberately NOT metadata (reference `protected.ts:18`,
//!   `:146`): restored content must be foldable again at once;
//! - the exchanges of [`NEVER_PRESERVE_RECENT_TOOLS`] are exempt from the
//!   recent zone altogether, so the payload the model just asked back does not
//!   buy itself three more turns of residency (reference `protected.ts:146`);
//! - a tool call and its result are never split: pairing is by `toolCallId`
//!   over the whole branch, at a fixed point, and never by distance
//!   (refinement F);
//! - media folds only when its bytes are recoverable: a re-access handle
//!   rides the summary, locally archived inline bytes fold like text, and
//!   media with no handle is never foldable (refinement G);
//! - the thresholds are the reference's, in TOKENS (chars/4; refinement A),
//!   the summary floor/cap judge the whole batch (refinement B), and the net
//!   gain is measured before any commit.
//!
//! Deliberate difference with `range.rs`: that module's `AlreadyFolded` note
//! folds the fresh part of a partially covered range. V0's anti-double-use
//! rule is stricter — a batch that would fold part of an active block's
//! coverage is refused by name ([`Refusal::AlreadyFolded`]), because a range
//! that straddles a block is a stale-ref error, not a smaller fold. A range
//! whose content is ENTIRELY covered stays `range.rs`'s success no-op.
//!
//! # Failure list (written BEFORE the code; one test per family below)
//!
//! Tool pairs (refinement F, reference list 2 #3):
//! 1.  a call inside the range and its result outside: the range is widened
//!     and the receipt names the pair;
//! 2.  a result inside and its call outside: widened the same way;
//! 3.  interleaved pairs widen to a FIXED POINT (pulling one mate exposes
//!     another call whose mate sits further out), never one pass;
//! 4.  a `compress` CALL inside never drags its result in (the call is not
//!     pulled by, nor pulls through, the pair rule);
//! 5.  an aged `compress` RESULT inside does drag its call in — the result
//!     half carries no tool name, so it participates;
//! 6.  pairing is by id, never by distance: an unrelated result-shaped entry
//!     between the two halves is not pulled;
//! 7.  a mate at the first / last branch entry still widens (bounds);
//! 8.  block-bounded ranges are never widened — V0's `range.rs` refuses `bN`
//!     outright, so the exception is unreachable here (documented, untested);
//! 9.  a range whose mate is protected is DROPPED with a note instead of
//!     folding half a pair (reference issue2886 recent-pair integrity).
//!
//! Protection (decision D7, reference list 2 #5/#6):
//! 10. the last 3 entries are never folded, even when the range names them;
//! 11. the last 5 000 tokens are protected even when that is more than 3
//!     entries (suffix window, not a count);
//! 12. an entry older than both windows folds normally;
//! 13. protection trims the range and leaves a HOLE: the coverage lists only
//!     the entries that stay;
//! 14. a batch entirely inside the protected zone is refused by name, never
//!     reported as a success no-op;
//! 15. the newest 3 compress exchanges are protected, the 4th older one folds;
//! 16. a failed compress exchange is NOT protected (it is not metadata);
//! 17. a `decompress` exchange is never metadata: it folds like any content
//!     and does not occupy one of the three compress slots.
//! 17b. the branch's FIRST user entry is the task statement: a range that
//!      reaches into it is trimmed with a note naming it, a batch made only of
//!      it is refused by name, and `foldable_runs` never offers it. A branch
//!      with no user row has no such zone; an entry already inside the recent
//!      tail is trimmed once, by the tail's own note.
//! 17c. the NEWEST user entry is protected like the first: a range that reaches
//!      it is trimmed with the same note (reference Rule 3, `recommend.ts:139`);
//! 17d. a `decompress`/`search_context` exchange is exempt from the recent
//!      zone: it folds even when it is among the last 3 entries.
//!
//! Nested blocks (decision 5, objective rule 7):
//! 18. a range that would fold part of an active block's coverage is refused
//!     with the block id named;
//! 19. a range entirely covered by an active block is `range.rs`'s success
//!     no-op and never reaches this gate;
//! 20. a fully covered range in a mixed batch does not kill the fresh range.
//!
//! Media (refinement G, reference list 2 #7):
//! 21. media with no re-access handle inside a range: the range is dropped by
//!     name, never folded blindly;
//! 22. media with a handle folds and the handle is listed in the plan and in
//!     the receipt note;
//! 23. locally archived inline media folds as text and contributes no handle;
//! 24. two handled entries list both handles, in branch order, deduped.
//!
//! Thresholds (decision D6, refinements A and B):
//! 25. coverage under 1 250 tokens AFTER the trims is refused as too small;
//! 26. a summary as large as what is left is refused (net gain <= 0);
//! 27. a summary under the floor / over the cap is refused here too (the
//!     caller already asked `range.rs`, so this only catches a dropped
//!     coverage whose summary no longer pays for itself);
//! 28. coverage trimmed below the floor is refused, never padded.
//!
//! Integrity of the input:
//! 29. a plan id that is not on the branch is a caller bug, refused as
//!     inconsistent — never silently folded against a wrong entry;
//! 30. ranges widened into each other fold once: the earlier range keeps the
//!     entries and the later one is noted, never double-covered.
//!
//! Where a fold STOPS (decision `cache-suffixe`):
//! 31. a batch that leaves foldable rows after its last covered row is noted
//!     by name, with the tokens left behind and the ref that would reach the
//!     end. A fold is paid by what it leaves behind it — the call right after
//!     it re-writes everything past the folded range at the full input price —
//!     so stopping short is the expensive shape, not folding old content;
//! 32. that note is judged on the COVERAGE (after protection, widening and the
//!     overlap retraction), never on the requested span, and it never fires on
//!     a batch that reaches `foldable_runs_of(branch).last()`, on a branch with
//!     no advertised run, or on a pure resubmission (`Outcome::NothingToDo`).

use std::collections::{HashMap, HashSet};

use uh_types::ai::{AssistantContentBlock, UserContentBlock};
use uh_types::session::AgentMessage;

use super::range::{
    Decision, Note, Plan, MAX_SUMMARY_TOKENS, MIN_COVERAGE_TOKENS, MIN_SUMMARY_TOKENS,
};

/// The receipt prefixes that mark an exchange as having applied NOTHING: the
/// next call reads them and stops protecting that exchange (objective rule 7,
/// reference #4289/#4527). A success keeps the exchange protected.
///
/// They live next to [`OwnedEntry::from_message`], the one place that reads
/// them back, so a new refusal prefix cannot be added without the fold rules
/// seeing it.
pub const FAILED_PREFIXES: [&str; 3] = [
    "[Compression FAILED",
    "[Compression refused",
    "[Compression no-op",
];

/// How many of the NEWEST `compress` exchanges keep the metadata exemption;
/// older ones become foldable (refinement E, reference #4348).
pub const COMPRESS_EXCHANGE_KEEP_RECENT: usize = 3;

/// How many trailing entries the recent zone always protects (decision D7).
pub const RECENT_MESSAGES: usize = 3;

/// How many trailing tokens the recent zone protects (decision D7).
pub const RECENT_TOKENS: u32 = 5_000;

/// The ACP tool-pair set: the tools whose exchanges are recognised as ACP
/// exchanges at all (their failed receipts, and the `compress`-only decision
/// that a call does not drag its result — see `widen`). It is NOT the
/// protection set any more; that is [`METADATA_TOOLS`].
pub const ACP_TOOLS: [&str; 2] = ["compress", "decompress"];

/// The ACP tools whose NEWEST exchanges stay visible as metadata.
///
/// `decompress` is excluded on purpose: the reference keeps it foldable so a
/// restored block can be folded again in the same step (`protected.ts:18`,
/// `:146`, where `ALWAYS_PROTECTED_TOOLS` is `["compress", "acp_rule"]`).
/// Folding a `decompress` receipt loses nothing — the `expanded` transition row
/// is the state, and the receipt is only prose about it.
pub const METADATA_TOOLS: [&str; 1] = ["compress"];

/// The tools whose exchanges the recent zone never keeps (reference
/// `NEVER_PRESERVE_RECENT_TOOLS`, `protected.ts:146-152`): their payload is a
/// large restored body the model wants reclaimed right away.
///
/// The reference also lists `read` and `bash`. This fork has neither — its one
/// tool is `ipython`, which stays in the recent zone on purpose: it is the
/// working step, not a payload read. Both HALVES of an exempt exchange leave
/// the zone together, because this fork never splits a tool pair at fold time;
/// the reference instead carves the call back in (#2886) because it repairs
/// orphaned halves after the fact.
pub const NEVER_PRESERVE_RECENT_TOOLS: [&str; 2] = ["decompress", "search_context"];

// ---------------------------------------------------------------------
// The snapshot the planner reads
// ---------------------------------------------------------------------

/// Which half of a tool exchange an entry is, or a plain message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A plain user message.
    User,
    /// A plain assistant message.
    Assistant,
    /// The tool-call half of an exchange.
    ToolCall,
    /// The tool-result half of an exchange.
    ToolResult,
}

/// What folding an entry would do to media it carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Media {
    /// The bytes are archived locally (an inline data URL spilled to disk):
    /// folding loses nothing, this entry folds as text.
    Archived,
    /// A re-access handle (remote URL, file id): the entry folds and the
    /// handle is appended to the summary mechanically.
    Handle(String),
    /// No handle and no local archive: folding would destroy the payload.
    /// The entry is BLOCKED and the range that names it is dropped.
    Unrecoverable,
}

/// One addressable entry of the served branch, root-first.
///
/// This is the executor's view reduced to what the decision needs; the
/// `id` is the persisted `mNNNNN` ref, the same identifier `range.rs`
/// indexes and the model names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServedEntry<'a> {
    /// The persisted ref, `mNNNNN`.
    pub id: &'a str,
    /// The entry's size, in tokens (chars/4), as the rebuild measured it.
    pub tokens: u32,
    /// Which half of a tool exchange this is, or a plain message.
    pub role: Role,
    /// The exchange id shared by the call and its result.
    pub tool_call_id: Option<&'a str>,
    /// The tool name, when the entry carries one (a result half often does
    /// not).
    pub tool_name: Option<&'a str>,
    /// Set on a tool-result half whose ACP call applied ZERO ranges (the
    /// caller reads its receipt prefix). A failed exchange is not metadata:
    /// it stays foldable (objective rule 7, reference #4289).
    pub tool_failed: bool,
    /// Media the entry carries, if any.
    pub media: Option<Media>,
    /// The active compression block whose coverage already contains this
    /// entry, if any (the executor's block masks).
    pub covered_by: Option<&'a str>,
    /// True when this row is a served `<context-fold bN …>` line: its `id` is
    /// then a BLOCK id (`b3`), not a ref — a fold target (§2.4 D2a).
    pub fold_line: bool,
    /// True only for a turn the USER typed ([`AgentMessage::User`]).
    ///
    /// [`Role::User`] is wider on purpose — bash, custom and compaction rows
    /// render as user turns at the LLM boundary — so it cannot answer "which
    /// entry is the task statement".
    pub user_authored: bool,
}

impl ServedEntry<'_> {
    /// True when this is the call half of a [`METADATA_TOOLS`] exchange — the
    /// one set that buys its exchange residency.
    fn is_metadata_call(&self) -> bool {
        self.role == Role::ToolCall
            && self.tool_name.is_some_and(|name| {
                METADATA_TOOLS
                    .iter()
                    .any(|tool| tool.eq_ignore_ascii_case(name))
            })
    }
}

/// One addressable row of a served branch, OWNED: the shape both the planner
/// and the readout tools (`acp_status`) need, so the extraction below has one
/// home instead of one copy per caller.
///
/// `id` is the persisted `mNNNNN` ref, `entry_id` the journal id a block's
/// coverage names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedEntry {
    /// The persisted ref, `mNNNNN`.
    pub id: String,
    /// The session entry id the row carries.
    pub entry_id: String,
    /// The row's size, in tokens (chars/4).
    pub tokens: u32,
    /// Which half of a tool exchange this is, or a plain message.
    pub role: Role,
    /// The exchange id shared by the call and its result.
    pub tool_call_id: Option<String>,
    /// The tool name, when the row carries one.
    pub tool_name: Option<String>,
    /// The result half of an ACP exchange that applied NOTHING.
    pub tool_failed: bool,
    /// Media the row carries, if any.
    pub media: Option<Media>,
    /// The active block whose coverage already contains this row, if any.
    pub covered_by: Option<String>,
    /// True when this row is a served fold line (its `id` is then a block id).
    pub fold_line: bool,
    /// True only for a turn the USER typed ([`AgentMessage::User`]); see
    /// [`ServedEntry::user_authored`].
    pub user_authored: bool,
}

impl OwnedEntry {
    /// Extract one addressable row from the message it serves.
    ///
    /// Every field is decided on CONTENT (the tool name, the receipt prefix,
    /// the media blocks) or on the caller's own walk (`tokens`, `covered_by`),
    /// never on a position: the fold must not depend on where a row sits.
    #[must_use]
    pub fn from_message(
        id: &str,
        entry_id: &str,
        tokens: u32,
        message: &AgentMessage,
        covered_by: Option<&str>,
    ) -> Self {
        let (role, tool_call_id, tool_name) = exchange_of(message);
        Self {
            id: id.to_string(),
            entry_id: entry_id.to_string(),
            tokens,
            role,
            tool_call_id: tool_call_id.map(str::to_string),
            tool_name: tool_name.map(str::to_string),
            tool_failed: acp_exchange_failed(message),
            media: media_of(message),
            covered_by: covered_by.map(str::to_string),
            // Read from the row itself: a fold line is the only rendering whose
            // identity is a block, and every caller that builds a branch gets
            // that identity without having to remember to pass it in.
            fold_line: crate::context::fold_line_block_id(message).is_some(),
            user_authored: matches!(message, AgentMessage::User(_)),
        }
    }

    /// The borrowed view the planner reads.
    #[must_use]
    pub fn view(&self) -> ServedEntry<'_> {
        ServedEntry {
            id: &self.id,
            tokens: self.tokens,
            role: self.role,
            tool_call_id: self.tool_call_id.as_deref(),
            tool_name: self.tool_name.as_deref(),
            tool_failed: self.tool_failed,
            media: self.media.clone(),
            covered_by: self.covered_by.as_deref(),
            fold_line: self.fold_line,
            user_authored: self.user_authored,
        }
    }
}

/// One maximal run of a served branch that `compress` can actually fold: the
/// refs of its first and last row, its row count and its summed tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldableRun {
    /// The run's first row, `mNNNNN`.
    pub start_ref: String,
    /// The run's last row, `mNNNNN`.
    pub end_ref: String,
    /// How many rows the run holds.
    pub msgs: usize,
    /// Their summed token estimate.
    pub tokens: u64,
}

/// The foldable runs of a served branch: THE protection contract, applied
/// once.
///
/// `acp_status` (and the nudge that reads it) used to build its own
/// "foldable" spans from a keep-recent token budget alone, so it recommended
/// ranges the planner then refused (`FullyProtected`, `TooSmall`, a straddled
/// block). This function applies exactly what [`plan`] applies, in the same
/// order: the recent tail ([`RECENT_MESSAGES`] rows and [`RECENT_TOKENS`]
/// tokens), the session's opening task statement ([`protected_intent`]), the
/// [`COMPRESS_EXCHANGE_KEEP_RECENT`] newest live ACP exchanges, rows an active
/// block already masks, media with no re-access handle, and — because a range
/// that splits a tool pair is refused — a run is trimmed at any edge whose
/// exchange mate it cannot contain.
///
/// The coverage floor is applied where [`plan`] applies it — to the **sum of
/// the runs one call sends**, never to a run on its own. Two runs of 700
/// tokens are foldable together while neither is foldable alone, so dropping
/// each one under [`MIN_COVERAGE_TOKENS`] here made the readout say "nothing to
/// fold" about a batch `compress` accepts. When the runs together stay under
/// the floor, none of them is recommended: that is the batch the model would
/// send, and `compress` refuses it.
///
/// The result names persisted refs in branch order and is a pure function of
/// the branch, so two callers never disagree.
#[must_use]
pub fn foldable_runs(branch: &[OwnedEntry]) -> Vec<FoldableRun> {
    let views: Vec<ServedEntry<'_>> = branch.iter().map(OwnedEntry::view).collect();
    foldable_runs_of(&views)
}

/// [`foldable_runs`] over borrowed views (the planner's own shape).
#[must_use]
fn foldable_runs_of(branch: &[ServedEntry<'_>]) -> Vec<FoldableRun> {
    let tail = protected_tail(branch);
    let exchanges = protected_exchanges(branch);
    let intent = protected_intent(branch);
    // One index per call: the mate map depends on the branch only, while
    // `push_run` used to rebuild it for every run (perf C9: r x O(n) hashing
    // for one answer).
    let mates = mates_by_exchange(branch);
    let mut runs: Vec<FoldableRun> = Vec::new();
    let mut run: Option<(usize, usize)> = None;
    for at in 0..branch.len() {
        let entry = &branch[at];
        let foldable = entry.covered_by.is_none()
            && !tail.contains(&at)
            && !exchanges.contains(&at)
            && !intent.contains(&at)
            && !matches!(entry.media, Some(Media::Unrecoverable));
        if foldable {
            run = Some(match run {
                Some((start, _)) => (start, at),
                None => (at, at),
            });
            continue;
        }
        if let Some((start, end)) = run.take() {
            push_run(branch, start, end, &mates, &mut runs);
        }
    }
    if let Some((start, end)) = run {
        push_run(branch, start, end, &mates, &mut runs);
    }
    // The floor on the batch (C5): the runs are advertised as one call.
    let total: u64 = runs.iter().map(|run| run.tokens).sum();
    if total < u64::from(MIN_COVERAGE_TOKENS) {
        return Vec::new();
    }
    runs
}

/// Trim one candidate run at any edge whose tool-pair mate it cannot hold,
/// then keep it. The coverage floor is NOT applied here (C5): it belongs to the
/// batch, see [`foldable_runs_of`].
fn push_run(
    branch: &[ServedEntry<'_>],
    start: usize,
    end: usize,
    mates: &HashMap<&str, Vec<usize>>,
    runs: &mut Vec<FoldableRun>,
) {
    // A segment is trimmed at both EDGES, then SPLIT at any interior row whose
    // mate lies outside it. Trimming the edges alone was not enough: the
    // planner refuses a range that splits a pair at ANY row
    // ([`super::plan`]'s `PairStraddlesProtection`), so an interior half-pair
    // made the readout advertise a range `compress` then refused — the one
    // disagreement rule C5 exists to forbid. Splitting keeps both sides, and
    // the model can fold them as two ranges in one call.
    //
    // A worklist, not recursion: a branch of interleaved pairs nests as deep as
    // it has pairs.
    let mut pending: std::collections::VecDeque<(usize, usize)> = std::collections::VecDeque::new();
    pending.push_back((start, end));
    while let Some((mut start, mut end)) = pending.pop_front() {
        loop {
            if start > end {
                break;
            }
            if mates
                .get(branch[start].tool_call_id.unwrap_or_default())
                .is_some_and(|positions| positions.iter().any(|at| *at < start || *at > end))
            {
                start += 1;
                continue;
            }
            if mates
                .get(branch[end].tool_call_id.unwrap_or_default())
                .is_some_and(|positions| positions.iter().any(|at| *at < start || *at > end))
            {
                end -= 1;
                continue;
            }
            break;
        }
        if start > end {
            continue;
        }
        let interior = (start..=end).find(|at| {
            mates
                .get(branch[*at].tool_call_id.unwrap_or_default())
                .is_some_and(|positions| positions.iter().any(|mate| *mate < start || *mate > end))
        });
        if let Some(at) = interior {
            if at > start {
                pending.push_back((start, at - 1));
            }
            if at < end {
                pending.push_back((at + 1, end));
            }
            continue;
        }
        let tokens: u64 = branch[start..=end]
            .iter()
            .map(|entry| u64::from(entry.tokens))
            .sum();
        runs.push(FoldableRun {
            start_ref: branch[start].id.to_string(),
            end_ref: branch[end].id.to_string(),
            msgs: end - start + 1,
            tokens,
        });
    }
}

/// How many times [`mates_by_exchange`] ran on this thread, so a test can pin
/// that the index is built once per call and not once per run (perf C9). One
/// counter per thread keeps the proof clean when the suite runs tests in
/// parallel.
#[cfg(test)]
thread_local! {
    pub(crate) static MATES_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Every row index grouped by the exchange id it belongs to.
fn mates_by_exchange<'a>(branch: &'a [ServedEntry<'_>]) -> HashMap<&'a str, Vec<usize>> {
    #[cfg(test)]
    MATES_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
    let mut mates: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, entry) in branch.iter().enumerate() {
        if let Some(id) = entry.tool_call_id {
            mates.entry(id).or_default().push(at);
        }
    }
    mates
}

/// The role of a row in a tool exchange, plus the exchange id and tool name.
fn exchange_of(message: &AgentMessage) -> (Role, Option<&str>, Option<&str>) {
    match message {
        AgentMessage::Assistant(assistant) => {
            // The call half carries the exchange id: a range naming an
            // assistant turn that called a tool must be widened to the result.
            if let Some(call) = assistant.content.iter().find_map(|block| match block {
                AssistantContentBlock::ToolCall(call) => Some(call),
                _ => None,
            }) {
                return (
                    Role::ToolCall,
                    Some(call.id.as_str()),
                    Some(call.name.as_str()),
                );
            }
            (Role::Assistant, None, None)
        }
        AgentMessage::ToolResult(result) => (
            Role::ToolResult,
            Some(result.tool_call_id.as_str()),
            (!result.tool_name.is_empty()).then_some(result.tool_name.as_str()),
        ),
        // Bash, custom and compaction rows render as user turns at the LLM
        // boundary, so a fold treats them as user content.
        _ => (Role::User, None, None),
    }
}

/// Whether this is the result half of a `compress`/`decompress` exchange that
/// applied NOTHING. Read from the receipt's own prefix (content only, never
/// position): a failed exchange is not metadata and stays foldable.
fn acp_exchange_failed(message: &AgentMessage) -> bool {
    let AgentMessage::ToolResult(result) = message else {
        return false;
    };
    if !ACP_TOOLS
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
    FAILED_PREFIXES
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

/// Media carried by a row, decided on CONTENT only (refinement G): a re-access
/// handle makes it foldable, bytes still on disk make it plain text, and
/// anything else must stay visible.
fn media_of(message: &AgentMessage) -> Option<Media> {
    let blocks: &[UserContentBlock] = match message {
        AgentMessage::User(user) => match &user.content {
            uh_types::ai::UserContent::Blocks(blocks) => blocks,
            uh_types::ai::UserContent::Text(_) => return None,
        },
        AgentMessage::Custom(custom) => match &custom.content {
            uh_types::ai::UserContent::Blocks(blocks) => blocks,
            uh_types::ai::UserContent::Text(_) => return None,
        },
        AgentMessage::ToolResult(result) => &result.content,
        _ => return None,
    };
    let mut handles: Vec<String> = Vec::new();
    let mut archived = false;
    let mut unrecoverable = false;
    for block in blocks {
        let UserContentBlock::Image(image) = block else {
            continue;
        };
        if let Some(handle) = image_handle(&image.rest) {
            handles.push(handle);
        } else if image_path(&image.rest).is_some_and(|path| std::path::Path::new(&path).exists()) {
            // The bytes are still on disk: folding loses nothing, and the row
            // folds like text.
            archived = true;
        } else {
            unrecoverable = true;
        }
    }
    if unrecoverable {
        return Some(Media::Unrecoverable);
    }
    if !handles.is_empty() {
        return Some(Media::Handle(handles.join(", ")));
    }
    archived.then_some(Media::Archived)
}

/// The re-access handle an image block carries, if any (a remote URL, a Files
/// API id, a Google file uri).
fn image_handle(rest: &uh_types::JsonMap) -> Option<String> {
    ["url", "fileId", "file_id", "fileUri", "file_uri"]
        .iter()
        .find_map(|key| {
            rest.get(*key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
}

/// A local path an image block names, if it names one.
fn image_path(rest: &uh_types::JsonMap) -> Option<String> {
    ["path", "filePath", "file_path"].iter().find_map(|key| {
        rest.get(*key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

// ---------------------------------------------------------------------
// The plan
// ---------------------------------------------------------------------

/// One resolved coverage: the fresh entries one block will mask, in branch
/// order. Their refs need not be contiguous (protection leaves holes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coverage {
    /// First ref of the requested range, `mNNNNN`.
    pub start_ref: String,
    /// Last ref of the requested range, `mNNNNN`.
    pub end_ref: String,
    /// The entries this block covers, in branch order, holes allowed.
    pub ids: Vec<String>,
    /// Tokens of those entries.
    pub tokens: u32,
}

/// One media handle the executor must append to the stored summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaHandle {
    /// The entry the handle belongs to, `mNNNNN`.
    pub reference: String,
    /// The handle itself (URL, file id), verbatim.
    pub handle: String,
}

/// Why a range was adjusted, and how the receipt says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Adjustment {
    /// The refs were written descending and `range.rs` normalised them
    /// (list 2, #2).
    Reversed {
        /// The pair as written, `m00020→m00012`.
        given: String,
        /// The pair as resolved, `m00012–m00020`.
        normalized: String,
    },
    /// The range had to grow to keep a tool call and its result together.
    Widened {
        /// The range as requested.
        range: String,
        /// The range as it will fold.
        widened: String,
        /// The exchange ids that forced the widening.
        tool_calls: Vec<String>,
    },
    /// Entries were removed because the requested range reached into the
    /// protected tail.
    TrimmedRecent {
        /// The range as requested.
        range: String,
        /// The protected entries that stay visible.
        references: Vec<String>,
    },
    /// Entries were removed because they are the session's opening task
    /// statement (fidelity C7).
    TrimmedIntent {
        /// The range as requested.
        range: String,
        /// The protected entries that stay visible.
        references: Vec<String>,
    },
    /// Entries were removed because they belong to a live ACP exchange.
    TrimmedExchange {
        /// The range as requested.
        range: String,
        /// The protected entries that stay visible.
        references: Vec<String>,
    },
    /// The range was dropped: half of a tool pair is protected, and folding
    /// the visible half would split the pair.
    PairStraddlesProtection {
        /// The range as requested.
        range: String,
        /// The visible half that would have been folded.
        reference: String,
    },
    /// The range was dropped: it names media whose bytes no handle can
    /// restore.
    MediaBlocked {
        /// The range as requested.
        range: String,
        /// The blocked entries.
        references: Vec<String>,
    },
    /// The range folds handled media; these handles ride the summary.
    MediaHandles {
        /// The range as requested.
        range: String,
        /// The handles the executor appends.
        handles: Vec<MediaHandle>,
    },
    /// The range folded nothing because every entry in it is already covered
    /// by an active block (`range.rs`'s success no-op, carried through).
    FoldedNothing {
        /// The range as requested.
        range: String,
    },
    /// A widened range reached into an earlier one; the earlier one keeps
    /// those entries.
    OverlapsEarlier {
        /// The later range as it would fold.
        range: String,
        /// The earlier range that keeps the shared entries.
        earlier: String,
    },
    /// The batch stops before the newest foldable row, so the call right after
    /// the fold re-writes what it left behind (decision `cache-suffixe`).
    LeavesFoldableAfter {
        /// The last range as it folds.
        range: String,
        /// Foldable tokens the fold leaves behind it.
        tokens: u64,
        /// The newest foldable row: what a fold has to reach.
        newest: String,
    },
}

impl Adjustment {
    /// Carry a note `range.rs` already decided (reversed refs, overlap
    /// precedence, a fully covered range).
    fn from_range_note(note: &Note) -> Self {
        match note {
            Note::Reversed { given, normalized } => Self::Reversed {
                given: given.clone(),
                normalized: normalized.clone(),
            },
            Note::OverlapsEarlier { range, earlier } => Self::OverlapsEarlier {
                range: range.clone(),
                earlier: earlier.clone(),
            },
            Note::AlreadyFolded { range, .. } => Self::FoldedNothing {
                range: range.clone(),
            },
        }
    }

    /// The model-facing line for this adjustment.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Reversed { given, normalized } => {
                format!("note: refs were given reversed ({given}), normalized to {normalized}")
            }
            Self::Widened {
                range,
                widened,
                tool_calls,
            } => format!(
                "Range {range} was widened to {widened} so no tool call is separated from its \
                 result ({}).",
                quoted(tool_calls)
            ),
            Self::TrimmedRecent { range, references } => format!(
                "Range {range}: {} stays visible outside the block (the last {RECENT_MESSAGES} \
                 messages and {RECENT_TOKENS} tokens are never folded). Do not target them again.",
                quoted(references)
            ),
            Self::TrimmedIntent { range, references } => format!(
                "Range {range}: {} stays visible outside the block (the session's first user \
                 message is the task statement, and its NEWEST one is the request the current \
                 turn answers; neither is ever folded). Do not target them again.",
                quoted(references)
            ),
            Self::TrimmedExchange { range, references } => format!(
                "Range {range}: {} stays visible outside the block (a compress exchange is \
                 load-bearing metadata while it is recent). Do not target it again.",
                quoted(references)
            ),
            Self::PairStraddlesProtection { range, reference } => format!(
                "Range {range} folds nothing: its tool pair straddles the protected zone at \
                 {reference}, and half a tool exchange is never folded. Target older ranges."
            ),
            Self::MediaBlocked { range, references } => format!(
                "Range {range} folds nothing: {} carries media with no re-access handle, so \
                 folding it would destroy the payload. Keep it visible, or re-attach it by URL or \
                 file id first.",
                quoted(references)
            ),
            Self::MediaHandles { range, handles } => format!(
                "Range {range}: the media re-access handles were appended to the summary ({}).",
                quoted(
                    &handles
                        .iter()
                        .map(|handle| format!("{} → {}", handle.reference, handle.handle))
                        .collect::<Vec<_>>()
                )
            ),
            Self::FoldedNothing { range } => format!(
                "Range {range} folded nothing — every message in it is already covered by an \
                 active block. Nothing failed and nothing needed redoing; do not resend this range."
            ),
            Self::OverlapsEarlier { range, earlier } => format!(
                "Skipped range ({range}) — widening it overlapped an earlier range in the batch \
                 ({earlier}); the earlier range takes precedence. Keep ranges disjoint."
            ),
            Self::LeavesFoldableAfter {
                range,
                tokens,
                newest,
            } => format!(
                "Range {range} stops short: {tokens} foldable tokens stay after it, up to {newest}. \
                 The call right after a fold re-writes everything past the folded range at the \
                 full input price, so a fold that leaves foldable content behind pays that price \
                 for nothing. Next call, fold up to {newest} — one call, every range you keep."
            ),
        }
    }
}

/// One executable fold: what to mask, what it costs, what to append.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldPlan {
    /// Coverage per block, in branch order, disjoint.
    pub coverage: Vec<Coverage>,
    /// Every covered entry id, in branch order.
    pub covered_ids: Vec<String>,
    /// Tokens of those entries.
    pub covered_tokens: u32,
    /// The summary's size, as the caller counted it.
    pub summary_tokens: u32,
    /// `covered_tokens - summary_tokens`, always > 0 in a plan.
    pub net_gain: i64,
    /// Adjustments the receipt must mention, in the order they happened.
    pub adjustments: Vec<Adjustment>,
    /// Handles the executor appends to the summary verbatim.
    pub media_handles: Vec<MediaHandle>,
}

/// What one `compress` call amounts to after protection and widening.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Fold this plan.
    Fold(FoldPlan),
    /// Every requested entry is already folded: the caller's success no-op,
    /// passed through untouched.
    NothingToDo {
        /// What stayed folded.
        notes: Vec<Note>,
    },
}

/// One named refusal. Like `range.rs`, a refusal rejects the WHOLE batch:
/// nothing is half-applied and the context stays untouched (decision 5).
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// A range would fold part of an active block's coverage.
    #[error(
        "Range {range} spans messages already covered by active block {block} ({reference}) — a \
         range that straddles a block is a stale-ref error, and folding it would double-use that \
         coverage. Nothing was folded. Target only messages outside every block, or decompress \
         {block} first"
    )]
    AlreadyFolded {
        /// The requested range.
        range: String,
        /// The first entry inside an active block.
        reference: String,
        /// The block covering it.
        block: String,
    },
    /// A range would fold a fold line it never named, because completing a tool
    /// exchange widened it.
    #[error(
        "Range {range} would fold the fold line {block}, which it never named — the range only \
         reaches it because it was widened to complete a tool exchange. Folding it would hide a \
         whole subtree behind a summary nobody asked for. Nothing was folded. Name it          (\"compress bN–bN\" for that subtree alone) or split the range around it"
    )]
    StraddlesFoldLine {
        /// The requested range.
        range: String,
        /// The fold line's block id.
        block: String,
    },
    /// Protection left nothing to fold.
    #[error(
        "Nothing foldable in this call — every requested message is protected or already folded: \
         the session's first user message (the task statement) and its newest one (the live \
         request), the last {RECENT_MESSAGES} messages and {RECENT_TOKENS} tokens stay visible, \
         and a compress exchange stays visible while it is recent. Nothing was folded. Target \
         older content, or continue your task without compressing"
    )]
    FullyProtected,
    /// Blocked media left nothing to fold.
    #[error(
        "Nothing foldable in this call — {refs} carries media with no re-access handle, and \
         folding it would destroy the payload permanently. Nothing was folded. Keep it visible, \
         or re-attach it by URL or file id first"
    )]
    AllMediaBlocked {
        /// The blocked entries, named.
        refs: String,
    },
    /// The summary is empty.
    #[error(
        "Summary is empty — provide a meaningful summary of the compressed range, then resend \
         the whole batch"
    )]
    SummaryEmpty,
    /// The summary is under the batch floor.
    #[error(
        "Batch summary too short ({tokens} tokens, min {min}). Expand it — do not shorten it — \
         then resend the whole batch"
    )]
    SummaryTooShort {
        /// Tokens the caller measured.
        tokens: u32,
        /// The floor that failed.
        min: u32,
    },
    /// The summary is over the batch cap.
    #[error("Summary too long ({tokens} tokens, max {max}). Strip noise, then resend the batch")]
    SummaryTooLong {
        /// Tokens the caller measured.
        tokens: u32,
        /// The cap that failed.
        max: u32,
    },
    /// What is left after the trims is too small to pay for a summary.
    #[error(
        "Total compressible content too small after protection ({tokens} tokens across \
         {ranges} range(s), min {min}). Nothing was folded. Combine more messages, or continue \
         your task without compressing"
    )]
    TooSmall {
        /// Fresh tokens the batch covers.
        tokens: u32,
        /// Folding ranges in the batch.
        ranges: usize,
        /// The floor that failed.
        min: u32,
    },
    /// The summary is not smaller than what is left to replace. No prefix
    /// here either: the receipt wrapper already says `[Compression refused`.
    #[error(
        "no net shrink — the summary ({summary} tokens) is not smaller than \
         the range it replaces ({covered} tokens). Nothing was folded. Supply a much shorter \
         summary or target a larger span"
    )]
    NoNetGain {
        /// Fresh tokens the batch covers.
        covered: u32,
        /// Tokens the caller measured.
        summary: u32,
    },
    /// The caller's plan does not match the branch it says it resolved.
    #[error(
        "the compress plan does not match the served branch: {detail} — refusing to fold a \
             coverage this planner cannot place"
    )]
    Inconsistent {
        /// What does not line up.
        detail: String,
    },
}

// ---------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------

/// Plan one `compress` call over one served branch.
///
/// `request` is what `range.rs` decided for the same branch (same order, same
/// ids): a pure resubmission passes straight through as
/// [`Outcome::NothingToDo`]. Everything else is decided here: protection,
/// tool-pair widening, media, and the size gates, in that order.
///
/// The function is pure: no session, no clock, no I/O. Applying a
/// [`FoldPlan`] is the executor's job.
///
/// # Errors
/// [`Refusal`] — one named refusal covering every range of the call.
pub fn plan(branch: &[ServedEntry<'_>], request: Decision) -> Result<Outcome, Refusal> {
    let plan = match request {
        Decision::Fold(plan) => plan,
        Decision::NothingToDo { notes } => return Ok(Outcome::NothingToDo { notes }),
    };
    let index = index_branch(branch)?;
    check_plan_fits(&plan, &index)?;

    let tail = protected_tail(branch);
    let exchanges = protected_exchanges(branch);
    let intent = protected_intent(branch);
    let mut protected = tail.clone();
    protected.extend(exchanges.iter().copied());
    protected.extend(intent.iter().copied());

    let mut adjustments: Vec<Adjustment> =
        plan.notes.iter().map(Adjustment::from_range_note).collect();
    let mut coverage: Vec<Coverage> = Vec::new();
    let mut covered_ids: Vec<String> = Vec::new();
    let mut covered_tokens = 0u32;
    let mut media_handles: Vec<MediaHandle> = Vec::new();
    let mut claimed: HashSet<usize> = HashSet::new();
    let mut dropped_for_media: Vec<String> = Vec::new();

    for range in &plan.ranges {
        let requested = span(range.start_ref.as_str(), range.end_ref.as_str());
        if range.ids.is_empty() {
            // `range.rs` reports a fully covered range as a note and leaves it
            // out of the plan; the note is already in `adjustments`.
            continue;
        }
        let start = index[range.start_ref.as_str()];
        let end = index[range.end_ref.as_str()];
        let widened = widen(branch, start, end);

        // §2.4 D2b/D2c: the model's own bounds may span a fold line — a range
        // takes everything between them — but a fold line reached only by the
        // tool-pair WIDENING was never named. Folding it would swallow a whole
        // subtree the model did not ask for, and its summary would silently
        // replace rows the call never mentioned.
        if let Some(at) = (widened.start..=widened.end)
            .filter(|at| *at < start || *at > end)
            .find(|at| branch[*at].fold_line)
        {
            return Err(Refusal::StraddlesFoldLine {
                range: requested,
                block: branch[at].id.to_string(),
            });
        }

        // Protection: trim the tail, then the live ACP exchanges. A trim can
        // only remove entries, so one pass per zone is enough.
        let mut kept: Vec<usize> = (widened.start..=widened.end).collect();
        let (trimmed_recent, trimmed_exchange, trimmed_intent) =
            take_protected(&mut kept, &tail, &exchanges, &intent);
        if !trimmed_recent.is_empty() {
            adjustments.push(Adjustment::TrimmedRecent {
                range: requested.clone(),
                references: refs(branch, &trimmed_recent),
            });
        }
        if !trimmed_intent.is_empty() {
            adjustments.push(Adjustment::TrimmedIntent {
                range: requested.clone(),
                references: refs(branch, &trimmed_intent),
            });
        }
        if !trimmed_exchange.is_empty() {
            adjustments.push(Adjustment::TrimmedExchange {
                range: requested.clone(),
                references: refs(branch, &trimmed_exchange),
            });
        }
        if kept.is_empty() {
            // Nothing left in this range: the trims above already said why.
            continue;
        }

        // Anti-double-use: a range that straddles an active block is a
        // stale-ref error (decision 5, objective rule 7).
        if let Some(at) = kept.iter().find(|at| branch[**at].covered_by.is_some()) {
            let entry = &branch[*at];
            return Err(Refusal::AlreadyFolded {
                range: requested,
                reference: entry.id.to_string(),
                block: entry.covered_by.unwrap_or_default().to_string(),
            });
        }

        // Recent-pair integrity: folding the visible half of a pair whose
        // other half is protected would split the exchange.
        if let Some(reference) = split_by_protection(branch, &kept, &protected) {
            adjustments.push(Adjustment::PairStraddlesProtection {
                range: requested,
                reference,
            });
            continue;
        }

        // Media: an entry whose bytes no handle can restore never folds.
        let blocked: Vec<usize> = kept
            .iter()
            .copied()
            .filter(|at| matches!(branch[*at].media, Some(Media::Unrecoverable)))
            .collect();
        if !blocked.is_empty() {
            let references = refs(branch, &blocked);
            dropped_for_media.extend(references.iter().cloned());
            adjustments.push(Adjustment::MediaBlocked {
                range: requested,
                references,
            });
            continue;
        }

        // Widening can reach into an earlier range; the earlier one wins.
        let before = kept.len();
        kept.retain(|at| !claimed.contains(at));
        if kept.is_empty() {
            adjustments.push(Adjustment::OverlapsEarlier {
                range: requested,
                earlier: coverage.last().map_or_else(String::new, |kept| {
                    span(kept.start_ref.as_str(), kept.end_ref.as_str())
                }),
            });
            continue;
        }
        if kept.len() < before {
            let earlier = coverage.last().map_or_else(String::new, |kept| {
                span(kept.start_ref.as_str(), kept.end_ref.as_str())
            });
            adjustments.push(Adjustment::OverlapsEarlier {
                range: requested.clone(),
                earlier,
            });
        }

        if widened.start != start || widened.end != end {
            let widened_label = span(branch[widened.start].id, branch[widened.end].id);
            adjustments.push(Adjustment::Widened {
                range: requested.clone(),
                widened: widened_label,
                tool_calls: widened.tool_calls.clone(),
            });
        }

        let handles = media_handles_of(branch, &kept);
        if !handles.is_empty() {
            adjustments.push(Adjustment::MediaHandles {
                range: requested,
                handles: handles.clone(),
            });
            media_handles.extend(handles);
        }

        let mut tokens = 0u32;
        let mut ids = Vec::with_capacity(kept.len());
        for at in &kept {
            claimed.insert(*at);
            tokens = tokens.saturating_add(branch[*at].tokens);
            ids.push(branch[*at].id.to_string());
        }
        covered_tokens = covered_tokens.saturating_add(tokens);
        covered_ids.extend(ids.iter().cloned());
        coverage.push(Coverage {
            start_ref: branch[widened.start].id.to_string(),
            end_ref: branch[widened.end].id.to_string(),
            ids,
            tokens,
        });
    }

    if coverage.is_empty() {
        if dropped_for_media.is_empty() {
            return Err(Refusal::FullyProtected);
        }
        return Err(Refusal::AllMediaBlocked {
            refs: quoted(&dropped_for_media),
        });
    }

    check_summary(plan.summary_tokens)?;
    if covered_tokens < MIN_COVERAGE_TOKENS {
        return Err(Refusal::TooSmall {
            tokens: covered_tokens,
            ranges: coverage.len(),
            min: MIN_COVERAGE_TOKENS,
        });
    }
    let net_gain = i64::from(covered_tokens) - i64::from(plan.summary_tokens);
    if net_gain <= 0 {
        return Err(Refusal::NoNetGain {
            covered: covered_tokens,
            summary: plan.summary_tokens,
        });
    }

    if let Some((tokens, newest)) = leaves_foldable_after(branch, &index, &claimed) {
        adjustments.push(Adjustment::LeavesFoldableAfter {
            range: coverage.last().map_or_else(String::new, |kept| {
                span(kept.start_ref.as_str(), kept.end_ref.as_str())
            }),
            tokens,
            newest,
        });
    }

    let mut seen_handles: HashSet<(String, String)> = HashSet::new();
    media_handles
        .retain(|handle| seen_handles.insert((handle.reference.clone(), handle.handle.clone())));
    Ok(Outcome::Fold(FoldPlan {
        coverage,
        covered_ids,
        covered_tokens,
        summary_tokens: plan.summary_tokens,
        net_gain,
        adjustments,
        media_handles,
    }))
}

/// The foldable tokens a plan leaves AFTER its last covered row, with the ref of
/// the newest foldable row.
///
/// A fold is paid by what it leaves behind it (decision `cache-suffixe`): the
/// call right after the fold re-writes everything past the folded range at the
/// full input price, while those tokens were nearly free as cache reads. The
/// cost variable is therefore `U` (the tokens after the fold), not where the
/// fold starts: the only shape that pays for itself is a fold that is a suffix
/// of the unfoldable region, i.e. one that reaches the newest foldable row.
///
/// The runs are the SAME ones the readout advertises to the model
/// ([`foldable_runs_of`], one truth — rule C5), so `newest` is exactly the row
/// the prompt asks a fold to reach. A run trimmed at an edge by the pair rule
/// reports its trimmed end, never the untrimmed one.
///
/// `None` when the batch already reaches that row, when no run is advertised
/// (nothing clears the batch floor), and when `covered` is empty.
fn leaves_foldable_after(
    branch: &[ServedEntry<'_>],
    index: &HashMap<&str, usize>,
    covered: &HashSet<usize>,
) -> Option<(u64, String)> {
    let runs = foldable_runs_of(branch);
    // The defensive case: a branch with nothing foldable has nothing to leave
    // behind. `plan` cannot reach it with a non-empty coverage (the coverage
    // floor would have refused first), so this is a contract, not a path.
    // The newest run that ends on a row the planner would actually fold: an
    // exempt `decompress`/`search_context` body is now foldable but is not
    // what the note should ASK for (folding it costs a summary plus a re-bill
    // of the suffix — the price the note exists to avoid).
    let newest = runs
        .iter()
        .rev()
        .find(|run| {
            !branch.iter().any(|entry| {
                entry.id == run.end_ref
                    && entry.tool_call_id.is_some_and(|id| {
                        branch.iter().any(|other| {
                            other.tool_call_id == Some(id)
                                && other.tool_name.is_some_and(|name| {
                                    NEVER_PRESERVE_RECENT_TOOLS
                                        .iter()
                                        .any(|tool| tool.eq_ignore_ascii_case(name))
                                })
                        })
                    })
            })
        })?
        .end_ref
        .clone();
    let last = covered.iter().copied().max()?;
    let mut tokens = 0u64;
    for run in &runs {
        let (Some(&start), Some(&end)) = (
            index.get(run.start_ref.as_str()),
            index.get(run.end_ref.as_str()),
        ) else {
            continue;
        };
        // Only the rows the fold does NOT cover are left behind: a run the
        // fold stops in the middle of counts its tail, never its whole size.
        let from = if start > last { start } else { last + 1 };
        if from > end {
            continue;
        }
        for entry in &branch[from..=end] {
            tokens = tokens.saturating_add(u64::from(entry.tokens));
        }
    }
    (tokens > 0).then_some((tokens, newest))
}

/// The batch-wide summary pre-control, restated here so a plan trimmed below
/// its own summary is refused by the same names as in `range.rs` (list 3
/// #14; refinement B).
fn check_summary(tokens: u32) -> Result<(), Refusal> {
    if tokens == 0 {
        return Err(Refusal::SummaryEmpty);
    }
    if tokens < MIN_SUMMARY_TOKENS {
        return Err(Refusal::SummaryTooShort {
            tokens,
            min: MIN_SUMMARY_TOKENS,
        });
    }
    if tokens > MAX_SUMMARY_TOKENS {
        return Err(Refusal::SummaryTooLong {
            tokens,
            max: MAX_SUMMARY_TOKENS,
        });
    }
    Ok(())
}

/// Branch id -> position, refusing duplicates (the rebuild serves each ref
/// once; a duplicate means the caller handed over a different view).
fn index_branch<'a>(branch: &[ServedEntry<'a>]) -> Result<HashMap<&'a str, usize>, Refusal> {
    let mut index = HashMap::with_capacity(branch.len());
    for (at, entry) in branch.iter().enumerate() {
        if index.insert(entry.id, at).is_some() {
            return Err(Refusal::Inconsistent {
                detail: format!("entry {} appears twice on the branch", entry.id),
            });
        }
    }
    Ok(index)
}

/// Every id the caller's plan names must be placeable on the branch, in
/// branch order, and still fresh.
fn check_plan_fits(plan: &Plan, index: &HashMap<&str, usize>) -> Result<(), Refusal> {
    let mut last = 0usize;
    for range in &plan.ranges {
        let start = index
            .get(range.start_ref.as_str())
            .copied()
            .ok_or_else(|| Refusal::Inconsistent {
                detail: format!("range start {} is not on the branch", range.start_ref),
            })?;
        let end =
            index
                .get(range.end_ref.as_str())
                .copied()
                .ok_or_else(|| Refusal::Inconsistent {
                    detail: format!("range end {} is not on the branch", range.end_ref),
                })?;
        if start > end {
            return Err(Refusal::Inconsistent {
                detail: format!("range {} descends", span(&range.start_ref, &range.end_ref)),
            });
        }
        if start < last {
            return Err(Refusal::Inconsistent {
                detail: format!(
                    "range {} is out of branch order",
                    span(&range.start_ref, &range.end_ref)
                ),
            });
        }
        last = start;
        let mut previous: Option<usize> = None;
        for id in &range.ids {
            let at = index
                .get(id.as_str())
                .copied()
                .ok_or_else(|| Refusal::Inconsistent {
                    detail: format!("covered id {id} is not on the branch"),
                })?;
            if at < start || at > end {
                return Err(Refusal::Inconsistent {
                    detail: format!("covered id {id} sits outside its range"),
                });
            }
            if previous.is_some_and(|was| was >= at) {
                return Err(Refusal::Inconsistent {
                    detail: format!("covered ids are not ascending at {id}"),
                });
            }
            // A covered id here means the caller built `range.rs`'s branch
            // without the block masks; the in-loop check below then refuses
            // the batch by block name (`AlreadyFolded`) instead of folding a
            // double-claimed entry.
            previous = Some(at);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Protection
// ---------------------------------------------------------------------

/// The tail that is never folded: the last [`RECENT_MESSAGES`] entries plus
/// every entry that leaves fewer than [`RECENT_TOKENS`] tokens behind it.
///
/// The windows count only the rows the zone is allowed to KEEP: the exchanges
/// of [`NEVER_PRESERVE_RECENT_TOOLS`] are filtered out first (reference
/// `recommend.ts:100-137` builds its `visible` list the same way), so a big
/// restored body neither spends a slot nor its tokens.
fn protected_tail(branch: &[ServedEntry<'_>]) -> HashSet<usize> {
    let exempt = never_preserved_exchanges(branch);
    let kept: Vec<usize> = (0..branch.len())
        .filter(|at| {
            !branch[*at]
                .tool_call_id
                .is_some_and(|id| exempt.contains(id))
        })
        .collect();
    let mut tail = HashSet::new();
    for at in kept.iter().skip(kept.len().saturating_sub(RECENT_MESSAGES)) {
        tail.insert(*at);
    }
    let mut suffix = 0u32;
    for at in kept.iter().rev() {
        if suffix < RECENT_TOKENS {
            tail.insert(*at);
        }
        suffix = suffix.saturating_add(branch[*at].tokens);
    }
    tail
}

/// The exchange ids of [`NEVER_PRESERVE_RECENT_TOOLS`].
///
/// Both halves are read, not just the call: in this fork a tool-result row
/// ALWAYS carries its `tool_name` (the product writes it, and
/// [`acp_exchange_failed`] already reads it), and an assistant row that issues
/// several parallel calls records only the FIRST call's id in [`ServedEntry`].
/// Keying off call halves alone therefore missed (a) every parallel
/// `decompress`/`search_context` issued as the 2nd+ call of a batch and (b) an
/// orphan result whose call row left the branch — the two shapes the exemption
/// exists for.
fn never_preserved_exchanges<'a>(branch: &[ServedEntry<'a>]) -> HashSet<&'a str> {
    branch
        .iter()
        .filter(|entry| {
            entry.tool_name.is_some_and(|name| {
                NEVER_PRESERVE_RECENT_TOOLS
                    .iter()
                    .any(|tool| tool.eq_ignore_ascii_case(name))
            })
        })
        .filter_map(|entry| entry.tool_call_id)
        .collect()
}

/// The session's intent zones: its FIRST user entry (the task statement) and
/// its NEWEST one (the live ask), wherever they sit on the branch.
///
/// The kernel enforces both floors itself instead of leaving the rule to the
/// prompt: the first user message is the only copy of what the session was
/// asked to do (`prune.ts`'s first-user pin), and the newest one is the
/// instruction the current turn must answer (reference Rule 3,
/// `recommend.ts:139-155`, `protected.ts:330` — the reference added it after
/// folding the live request became a reported failure, #5109). A fold loses
/// both into a summary plus a `decompress` the model does not spontaneously
/// reach for. A branch with no user row (a resumed or synthetic context) has
/// no intent zone at all; a branch with exactly one user row gets one entry,
/// not two.
fn protected_intent(branch: &[ServedEntry<'_>]) -> HashSet<usize> {
    let mut intent = HashSet::new();
    // The reference's `lastUserAnchor` skips a message an active block already
    // covers (`protected.ts:339`): pinning a covered row protects nothing (the
    // foldable predicate rejects it anyway) while hiding the newest VISIBLE ask
    // from the zone that should hold it.
    let positions: Vec<usize> = branch
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.user_authored && entry.covered_by.is_none())
        .map(|(at, _)| at)
        .collect();
    if let (Some(first), Some(last)) = (positions.first(), positions.last()) {
        intent.insert(*first);
        intent.insert(*last);
    }
    intent
}

/// Entries of the [`COMPRESS_EXCHANGE_KEEP_RECENT`] newest live
/// [`METADATA_TOOLS`] exchanges. A failed exchange is never protected (it is a
/// refusal, not metadata), whichever of its halves is asked about.
fn protected_exchanges(branch: &[ServedEntry<'_>]) -> HashSet<usize> {
    let mut order: Vec<&str> = Vec::new();
    let mut failed: HashSet<&str> = HashSet::new();
    for entry in branch {
        if let Some(id) = entry.tool_call_id {
            if entry.tool_failed {
                failed.insert(id);
            }
        }
    }
    for entry in branch {
        if !entry.is_metadata_call() {
            continue;
        }
        let Some(id) = entry.tool_call_id else {
            continue;
        };
        if failed.contains(id) {
            continue;
        }
        if !order.contains(&id) {
            order.push(id);
        }
    }
    let recent: HashSet<&str> = order
        .iter()
        .rev()
        .take(COMPRESS_EXCHANGE_KEEP_RECENT)
        .copied()
        .collect();
    let mut protected = HashSet::new();
    if recent.is_empty() {
        return protected;
    }
    for (at, entry) in branch.iter().enumerate() {
        let Some(id) = entry.tool_call_id else {
            continue;
        };
        if recent.contains(id) {
            protected.insert(at);
        }
    }
    protected
}

/// Remove every protected entry from `kept`, returning what was removed from
/// each zone (branch order), for the receipt.
fn take_protected(
    kept: &mut Vec<usize>,
    tail: &HashSet<usize>,
    exchanges: &HashSet<usize>,
    intent: &HashSet<usize>,
) -> (Vec<usize>, Vec<usize>, Vec<usize>) {
    let mut recent = Vec::new();
    let mut exchange = Vec::new();
    let mut statement = Vec::new();
    kept.retain(|at| {
        let is_recent = tail.contains(at);
        let is_exchange = exchanges.contains(at);
        let is_intent = intent.contains(at);
        if is_recent {
            recent.push(*at);
        }
        if is_exchange && !is_recent {
            exchange.push(*at);
        }
        if is_intent && !is_recent && !is_exchange {
            statement.push(*at);
        }
        !is_recent && !is_exchange && !is_intent
    });
    (recent, exchange, statement)
}

/// The reference of the first kept entry whose tool mate exists on the branch
/// but is protected: folding it alone would split the exchange.
fn split_by_protection(
    branch: &[ServedEntry<'_>],
    kept: &[usize],
    protected: &HashSet<usize>,
) -> Option<String> {
    let inside: HashSet<usize> = kept.iter().copied().collect();
    let mut mates: HashMap<&str, Vec<usize>> = HashMap::new();
    for (at, entry) in branch.iter().enumerate() {
        if let Some(id) = entry.tool_call_id {
            mates.entry(id).or_default().push(at);
        }
    }
    for at in kept {
        let Some(id) = branch[*at].tool_call_id else {
            continue;
        };
        if let Some(positions) = mates.get(id) {
            if positions
                .iter()
                .any(|mate| !inside.contains(mate) && protected.contains(mate))
            {
                return Some(branch[*at].id.to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------
// Tool pairs
// ---------------------------------------------------------------------

/// A widened span, plus the exchange ids that forced it.
struct Widened {
    start: usize,
    end: usize,
    tool_calls: Vec<String>,
}

/// Grow a range until every tool exchange it touches is whole (reference
/// `adjustBoundariesForToolPairs`): pairing is by `toolCallId` over the WHOLE
/// branch, at a fixed point, never by distance. A `compress`/`decompress` CALL
/// is never pulled by the pair rule (decision F); an aged result half has no
/// tool name and does seed, which is how a spent exchange gets foldable.
fn widen(branch: &[ServedEntry<'_>], start: usize, end: usize) -> Widened {
    let extremes = pair_extremes(branch);
    let mut start = start;
    let mut end = end;
    let mut settled: HashSet<&str> = HashSet::new();
    let mut tool_calls: Vec<String> = Vec::new();
    let mut changed = true;
    while changed {
        changed = false;
        let mut at = start;
        while at <= end && at < branch.len() {
            let entry = &branch[at];
            if let Some(id) = entry.tool_call_id {
                if entry.is_metadata_call() {
                    // Decision F: a `compress` CALL never drags its own result
                    // into a range (the receipt the model just wrote is not
                    // content). A `decompress`/`search_context` call now WIDENS
                    // like any other tool: since (c) it is no longer protected,
                    // so leaving decision F in place would let a call fold
                    // alone and strand its `tool_result` — this fork repairs no
                    // orphan after the fact (reference #2886 does).
                    settled.insert(id);
                } else if !settled.contains(id) {
                    settled.insert(id);
                    if let Some((low, high)) = extremes.get(id).copied() {
                        if low < start {
                            start = low;
                            changed = true;
                        }
                        if high > end {
                            end = high;
                            changed = true;
                        }
                        if low < at || high > at {
                            tool_calls.push(id.to_string());
                        }
                    }
                }
            }
            at += 1;
        }
    }
    tool_calls.sort_unstable();
    tool_calls.dedup();
    Widened {
        start,
        end,
        tool_calls,
    }
}

/// Per `toolCallId`, the [lowest, highest] position over the whole branch.
/// Indexing EVERY message that carries the id widens to both extremes, so a
/// host that echoes a result twice cannot leave one copy behind a boundary.
fn pair_extremes<'a>(branch: &[ServedEntry<'a>]) -> HashMap<&'a str, (usize, usize)> {
    let mut extremes: HashMap<&str, (usize, usize)> = HashMap::new();
    for (at, entry) in branch.iter().enumerate() {
        let Some(id) = entry.tool_call_id else {
            continue;
        };
        extremes
            .entry(id)
            .and_modify(|(low, high)| {
                *low = (*low).min(at);
                *high = (*high).max(at);
            })
            .or_insert((at, at));
    }
    extremes
}

// ---------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------

/// The handles of the kept entries carrying recoverable media, in branch
/// order.
fn media_handles_of(branch: &[ServedEntry<'_>], kept: &[usize]) -> Vec<MediaHandle> {
    kept.iter()
        .filter_map(|at| match &branch[*at].media {
            Some(Media::Handle(handle)) => Some(MediaHandle {
                reference: branch[*at].id.to_string(),
                handle: handle.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// `m00012–m00019`.
fn span(start: &str, end: &str) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}–{end}")
    }
}

/// The refs of these positions, in branch order.
fn refs(branch: &[ServedEntry<'_>], at: &[usize]) -> Vec<String> {
    at.iter().map(|at| branch[*at].id.to_string()).collect()
}

/// A comma-separated, quoted list for a receipt line.
fn quoted(items: &[String]) -> String {
    items
        .iter()
        .map(|item| format!("\"{item}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::{
        plan, Adjustment, FoldPlan, Media, MediaHandle, Outcome, Refusal, Role, ServedEntry,
    };
    use crate::tools::compress::range;

    /// One entry of a fake branch, before it is borrowed into a `ServedEntry`.
    #[derive(Clone)]
    struct Spec {
        id: String,
        tokens: u32,
        role: Role,
        call: Option<String>,
        name: Option<&'static str>,
        failed: bool,
        media: Option<Media>,
        covered: Option<String>,
        fold_line: bool,
        user_authored: bool,
    }

    impl Spec {
        fn new(id: impl Into<String>, tokens: u32) -> Self {
            Self {
                id: id.into(),
                tokens,
                role: Role::Assistant,
                call: None,
                name: None,
                failed: false,
                media: None,
                covered: None,
                fold_line: false,
                user_authored: false,
            }
        }

        fn call(mut self, call_id: &str, name: &'static str) -> Self {
            self.role = Role::ToolCall;
            self.call = Some(call_id.to_string());
            self.name = Some(name);
            self
        }

        fn result(mut self, call_id: &str) -> Self {
            self.role = Role::ToolResult;
            self.call = Some(call_id.to_string());
            self
        }

        /// A result half that names its tool: the shape this fork always
        /// writes, and the one the never-preserve exemption has to read.
        fn named_result(mut self, call_id: &str, name: &'static str) -> Self {
            self.role = Role::ToolResult;
            self.call = Some(call_id.to_string());
            self.name = Some(name);
            self
        }

        fn failed(mut self) -> Self {
            self.failed = true;
            self
        }

        fn user(mut self) -> Self {
            self.role = Role::User;
            self.user_authored = true;
            self
        }

        fn media(mut self, media: Media) -> Self {
            self.media = Some(media);
            self
        }

        fn covered(mut self, block: &str) -> Self {
            self.covered = Some(block.to_string());
            self
        }

        /// A served fold line: its `id` is a block id, not a ref.
        fn fold_line(mut self) -> Self {
            self.fold_line = true;
            self
        }
    }

    /// `count` plain entries, one per ref, `tokens` each.
    fn plain(count: usize, tokens: u32) -> Vec<Spec> {
        (1..=count)
            .map(|number| Spec::new(format!("m{number:05}"), tokens))
            .collect()
    }

    /// Four ACP compress exchanges: the calls sit at 2/10/12/14 and their
    /// results at 30/32/34/36. Only the oldest call (index 2) is aged, so the
    /// newest three are protected and the oldest is foldable, whatever the
    /// tail does.
    fn aged_compresses() -> Vec<Spec> {
        let mut specs = plain(60, 300);
        for (call_at, name) in [
            (2, "compress"),
            (10, "compress"),
            (12, "compress"),
            (14, "compress"),
        ] {
            let id = format!("c{call_at}");
            specs[call_at] = Spec::new(specs[call_at].id.clone(), 300).call(&id, name);
        }
        for (result_at, call_at) in [(30, 2), (32, 10), (34, 12), (36, 14)] {
            let id = format!("c{call_at}");
            specs[result_at] = Spec::new(specs[result_at].id.clone(), 300).result(&id);
        }
        specs
    }

    fn view(specs: &[Spec]) -> Vec<ServedEntry<'_>> {
        specs
            .iter()
            .map(|spec| ServedEntry {
                id: &spec.id,
                tokens: spec.tokens,
                role: spec.role,
                tool_call_id: spec.call.as_deref(),
                tool_name: spec.name,
                tool_failed: spec.failed,
                media: spec.media.clone(),
                covered_by: spec.covered.as_deref(),
                fold_line: spec.fold_line,
                user_authored: spec.user_authored,
            })
            .collect()
    }

    /// What `range.rs` decides for the same branch (the executor's first
    /// stage), or `None` when it refuses the batch.
    fn ranges(specs: &[Spec], request: &str, summary: u32) -> Option<range::Decision> {
        let entries = specs
            .iter()
            .map(|spec| range::BranchEntry {
                id: spec.id.clone(),
                tokens: spec.tokens,
            })
            .collect();
        // `range.rs` masks by ENTRY id, while `Spec::covered` names the block
        // that owns the entry.
        let masked = specs
            .iter()
            .filter(|spec| spec.covered.is_some())
            .map(|spec| spec.id.clone())
            .collect();
        let branch = range::Branch::new(entries, masked);
        range::plan(&branch, request, summary).ok()
    }

    /// §2.4 D2c — a fold line the call never named, reached only by completing a
    /// tool exchange.
    ///
    /// Failure list (written before the code):
    ///  - widening pulls the fold line at position 2 into a range whose bounds
    ///    stop before it, so `compress` folds a whole subtree the model never
    ///    named and its summary silently replaces rows the call never mentioned;
    ///  - the refusal is not atomic, so the rest of the batch is applied;
    ///  - a range whose OWN bounds span a fold line is refused too — D2b says a
    ///    range takes everything between its bounds, and over-refusing makes a
    ///    fold line an impassable wall.
    #[test]
    fn w31_widening_onto_a_fold_line_is_refused() {
        let mut specs = plain(10, 2_000);
        // A tool exchange whose halves sit around a fold line: the call at 1
        // and the result at 4, the fold line at 2.
        specs[1] = Spec::new(specs[1].id.clone(), 2_000).call("c1", "bash");
        specs[2] = Spec::new("b1", 900).fold_line();
        specs[4] = Spec::new(specs[4].id.clone(), 2_000).result("c1");
        // The range names the call half only: widening pulls the result, and
        // the fold line comes with it.
        let error = decide(&specs, "m00002", 100).expect_err("the fold line is in the way");
        match error {
            Refusal::StraddlesFoldLine { range, block } => {
                assert_eq!(block, "b1", "the fold line is named");
                assert!(range.contains("m00002"), "{range}");
            }
            other => panic!("expected a fold-line straddle, got {other:?}"),
        }
        // A range whose own bounds span the fold line is NOT refused (D2b).
        let decision = decide(&specs, "m00002–m00005", 100).expect("named bounds take the line");
        let Outcome::Fold(plan) = decision else {
            panic!("expected a fold");
        };
        assert!(
            plan.covered_ids.iter().any(|id| id == "b1"),
            "{:?}",
            plan.covered_ids
        );
    }

    fn decide(specs: &[Spec], request: &str, summary: u32) -> Result<Outcome, Refusal> {
        let decision = ranges(specs, request, summary).expect("range.rs accepts the batch");
        plan(&view(specs), decision)
    }

    fn fold(specs: &[Spec], request: &str, summary: u32) -> FoldPlan {
        match decide(specs, request, summary) {
            Ok(Outcome::Fold(plan)) => plan,
            other => panic!("expected a fold plan, got {other:?}"),
        }
    }

    fn ids(plan: &FoldPlan) -> Vec<&str> {
        plan.covered_ids.iter().map(String::as_str).collect()
    }

    // 1: a call inside the range and its result outside widens the range.
    #[test]
    fn f01_call_inside_result_outside_widens() {
        let mut specs = plain(60, 300);
        specs[4] = Spec::new("m00005", 300).call("c1", "bash");
        specs[9] = Spec::new("m00010", 300).result("c1");
        let plan = fold(&specs, "m00005–m00009", 20);
        assert_eq!(
            ids(&plan),
            vec!["m00005", "m00006", "m00007", "m00008", "m00009", "m00010"]
        );
        assert_eq!(plan.covered_tokens, 1_800);
        assert_eq!(
            plan.adjustments[0],
            Adjustment::Widened {
                range: "m00005–m00009".to_string(),
                widened: "m00005–m00010".to_string(),
                tool_calls: vec!["c1".to_string()],
            }
        );
        assert!(plan.adjustments[0]
            .message()
            .contains("widened to m00005–m00010"));
    }

    // 2: a result inside and its call outside widens the same way.
    #[test]
    fn f02_result_inside_call_outside_widens() {
        let mut specs = plain(60, 300);
        specs[9] = Spec::new("m00010", 300).call("c1", "bash");
        specs[4] = Spec::new("m00005", 300).result("c1");
        let plan = fold(&specs, "m00005–m00009", 20);
        assert_eq!(plan.coverage[0].start_ref, "m00005");
        assert_eq!(plan.coverage[0].end_ref, "m00010");
        assert_eq!(ids(&plan).len(), 6);
    }

    // 3: interleaved pairs widen to a fixed point, not one pass.
    #[test]
    fn f03_fixed_point_widening() {
        let mut specs = plain(60, 300);
        specs[4] = Spec::new("m00005", 300).call("c1", "bash");
        specs[6] = Spec::new("m00007", 300).call("c2", "bash");
        specs[8] = Spec::new("m00009", 300).result("c1");
        specs[12] = Spec::new("m00013", 300).result("c2");
        let plan = fold(&specs, "m00005–m00009", 20);
        assert_eq!(plan.coverage[0].end_ref, "m00013");
        assert_eq!(ids(&plan).len(), 9);
        assert_eq!(
            plan.adjustments[0],
            Adjustment::Widened {
                range: "m00005–m00009".to_string(),
                widened: "m00005–m00013".to_string(),
                tool_calls: vec!["c1".to_string(), "c2".to_string()],
            }
        );
    }

    // 4: a compress CALL inside never drags its own result in.
    #[test]
    fn f04_compress_call_never_pulled() {
        let mut specs = aged_compresses();
        // The oldest exchange's result moves outside the protected tail so
        // the only thing at stake is the pair rule.
        specs[30] = Spec::new("m00031", 300).result("c2");
        let plan = fold(&specs, "m00003–m00007", 20);
        assert_eq!(
            ids(&plan),
            vec!["m00003", "m00004", "m00005", "m00006", "m00007"]
        );
        assert!(
            !plan
                .adjustments
                .iter()
                .any(|adjustment| matches!(adjustment, Adjustment::Widened { .. })),
            "a compress call is never pulled: {:?}",
            plan.adjustments
        );
    }

    // 5: an aged compress RESULT inside does drag its call in (the result half
    // carries no tool name, so it seeds the pairing).
    #[test]
    fn f05_aged_compress_result_pulls_its_call() {
        let specs = aged_compresses();
        let plan = fold(&specs, "m00029–m00033", 20);
        assert_eq!(plan.coverage[0].start_ref, "m00003");
        assert!(ids(&plan).contains(&"m00003"), "the call was pulled in");
        assert!(
            plan.adjustments.iter().any(|adjustment| matches!(
                adjustment,
                Adjustment::Widened { widened, .. } if widened == "m00003–m00033"
            )),
            "{:?}",
            plan.adjustments
        );
        // The three newest exchanges stay protected, so their halves are gone.
        for gone in ["m00011", "m00013", "m00015", "m00033"] {
            assert!(!ids(&plan).contains(&gone), "{gone} stays protected");
        }
    }

    // 6: pairing is by id, never by distance — a result-SHAPED entry with no
    // toolCallId between the halves is not pulled.
    #[test]
    fn f06_never_pair_by_distance() {
        let mut specs = plain(60, 300);
        specs[4] = Spec::new("m00005", 300).call("c1", "bash");
        specs[6] = Spec::new("m00007", 300);
        specs[6].role = Role::ToolResult;
        specs[9] = Spec::new("m00010", 300).result("c1");
        let plan = fold(&specs, "m00005–m00009", 20);
        assert_eq!(plan.coverage[0].end_ref, "m00010");
        assert_eq!(ids(&plan).len(), 6);
    }

    // 7: a mate at the first branch entry still widens (bounds).
    #[test]
    fn f07_widening_reaches_branch_bounds() {
        let mut specs = plain(60, 300);
        specs[0] = Spec::new("m00001", 300).call("c1", "bash");
        specs[22] = Spec::new("m00023", 300).result("c1");
        let plan = fold(&specs, "m00001–m00005", 20);
        assert_eq!(plan.coverage[0].start_ref, "m00001");
        assert_eq!(plan.coverage[0].end_ref, "m00023");
        assert_eq!(plan.covered_tokens, 23 * 300);
    }

    // 8: block-bounded ranges are never widened — unreachable in V0 because
    // `range.rs` refuses `bN` outright (see parse family 4 of `range.rs`).

    // 9: folding half a pair whose mate is protected is refused instead of
    // splitting the exchange.
    #[test]
    fn f09_protected_mate_drops_the_range() {
        let mut specs = plain(60, 300);
        specs[20] = Spec::new("m00021", 300).call("c1", "bash");
        specs[50] = Spec::new("m00051", 300).result("c1");
        let plan = fold(&specs, "m00019–m00024, m00001–m00005", 20);
        assert_eq!(plan.coverage.len(), 1);
        assert_eq!(
            ids(&plan),
            vec!["m00001", "m00002", "m00003", "m00004", "m00005"]
        );
        assert!(
            plan.adjustments.iter().any(|adjustment| matches!(
                adjustment,
                Adjustment::PairStraddlesProtection { range, reference }
                    if range == "m00019–m00024" && reference == "m00021"
            )),
            "{:?}",
            plan.adjustments
        );
    }

    // 10: the last three MESSAGES are protected even when the token window is
    // already satisfied by them alone.
    #[test]
    fn f10_last_three_messages_are_protected() {
        let mut specs = plain(40, 200);
        for spec in &mut specs[37..40] {
            spec.tokens = 5_000;
        }
        let plan = fold(&specs, "m00029–m00040", 20);
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::TrimmedRecent { references, .. } => Some(references.clone()),
                    _ => None,
                }),
            Some(vec![
                "m00038".to_string(),
                "m00039".to_string(),
                "m00040".to_string()
            ])
        );
        assert_eq!(ids(&plan).last().copied(), Some("m00037"));
    }

    // 11: the last 5 000 tokens are protected by SIZE, not by count.
    #[test]
    fn f11_token_window_protects_more_than_three() {
        let specs = plain(40, 1_000);
        let plan = fold(&specs, "m00015–m00040", 20);
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::TrimmedRecent { references, .. } => Some(references.clone()),
                    _ => None,
                }),
            Some(vec![
                "m00036".to_string(),
                "m00037".to_string(),
                "m00038".to_string(),
                "m00039".to_string(),
                "m00040".to_string()
            ])
        );
        assert_eq!(plan.covered_tokens, 21_000);
    }

    // 12: an entry older than both windows folds normally, with no note.
    #[test]
    fn f12_old_entry_folds_without_note() {
        // `plain(23, 300)`: the protected tail starts at m00007, so m00006 is
        // the newest foldable row and the batch below is complete (cache-suffixe:
        // a batch that stops short is noted, and this test asserts no note).
        let specs = plain(23, 300);
        let plan = fold(&specs, "m00002–m00006", 20);
        assert_eq!(
            ids(&plan),
            vec!["m00002", "m00003", "m00004", "m00005", "m00006"]
        );
        assert!(plan.adjustments.is_empty(), "{:?}", plan.adjustments);
    }

    // 13: protection leaves a HOLE: coverage lists only what stays.
    #[test]
    fn f13_protection_leaves_a_hole() {
        let specs = aged_compresses();
        let plan = fold(&specs, "m00009–m00017", 20);
        assert_eq!(
            ids(&plan),
            vec!["m00009", "m00010", "m00012", "m00014", "m00016", "m00017"]
        );
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::TrimmedExchange { references, .. } => Some(references.clone()),
                    _ => None,
                }),
            Some(vec![
                "m00011".to_string(),
                "m00013".to_string(),
                "m00015".to_string()
            ])
        );
    }

    // 14: a batch entirely inside the protected zone is refused by name, never
    // reported as a success no-op.
    #[test]
    fn f14_fully_protected_is_a_refusal() {
        let specs = plain(40, 1_000);
        assert_eq!(
            decide(&specs, "m00038–m00040", 20),
            Err(Refusal::FullyProtected)
        );
    }

    // 15: the newest three compress exchanges stay protected, an older one
    // folds.
    #[test]
    fn f15_only_the_newest_three_exchanges_are_protected() {
        let specs = aged_compresses();
        let plan = fold(&specs, "m00003–m00017", 20);
        assert!(ids(&plan).contains(&"m00003"), "the aged call folds");
        for gone in ["m00011", "m00013", "m00015"] {
            assert!(!ids(&plan).contains(&gone), "{gone} stays protected");
        }
    }

    // 16: a failed compress exchange is refuse, not metadata: it folds.
    #[test]
    fn f16_failed_exchange_is_not_protected() {
        // `plain(27, 300)`: the protected tail starts at m00011, so m00010 is
        // the newest foldable row and the batch below is complete.
        let mut specs = plain(27, 300);
        specs[4] = Spec::new("m00005", 300).call("cX", "compress");
        specs[9] = Spec::new("m00010", 300).result("cX").failed();
        let plan = fold(&specs, "m00003–m00010", 20);
        assert_eq!(ids(&plan).len(), 8);
        assert!(plan.adjustments.is_empty(), "{:?}", plan.adjustments);
    }

    // 17: a decompress exchange is NOT metadata: it folds like content and
    // holds none of the three compress slots (reference protected.ts:18, :146).
    #[test]
    fn f17_decompress_is_not_metadata() {
        let mut specs = plain(60, 300);
        specs[2] = Spec::new("m00003", 300).call("d1", "decompress");
        specs[10] = Spec::new("m00011", 300).call("c2", "compress");
        specs[12] = Spec::new("m00013", 300).call("c3", "compress");
        specs[30] = Spec::new("m00031", 300).result("d1");
        specs[32] = Spec::new("m00033", 300).result("c2");
        specs[34] = Spec::new("m00035", 300).result("c3");
        let plan = fold(&specs, "m00003–m00013", 20);
        assert!(
            ids(&plan).contains(&"m00003"),
            "a decompress call is foldable content: {:?}",
            ids(&plan)
        );
        assert!(
            !ids(&plan).contains(&"m00011"),
            "the recent compress calls keep their slot: {:?}",
            ids(&plan)
        );
    }

    // 17c: the NEWEST user entry is protected, not only the opening one
    // (reference Rule 3, recommend.ts:139-155).
    #[test]
    fn f17c_newest_user_entry_is_protected() {
        let mut specs = plain(30, 3_000);
        specs[0] = Spec::new("m00001", 200).user();
        specs[20] = Spec::new("m00021", 200).user();
        let plan = fold(&specs, "m00018–m00024", 100);
        let folded = ids(&plan);
        assert!(
            !folded.contains(&"m00021"),
            "the live ask stays visible: {folded:?}"
        );
        assert!(folded.contains(&"m00019"), "{folded:?}");
    }

    // 17d: a decompress exchange is exempt from the recent zone, both halves
    // (reference NEVER_PRESERVE_RECENT_TOOLS, protected.ts:146-152).
    #[test]
    fn f17d_decompress_exchange_is_exempt_from_the_recent_zone() {
        let mut specs = plain(12, 3_000);
        // m00011 / m00012 sit in the last-3 window AND in the 5000-token
        // suffix; without the exemption neither half could fold.
        specs[9] = Spec::new("m00010", 3_000).call("d1", "decompress");
        specs[10] = Spec::new("m00011", 3_000).result("d1");
        let plan = fold(&specs, "m00010–m00012", 100);
        let folded = ids(&plan);
        assert!(
            folded.contains(&"m00010") && folded.contains(&"m00011"),
            "both halves leave the zone together: {folded:?}"
        );
        assert!(
            !folded.contains(&"m00012"),
            "a plain tail row keeps its slot: {folded:?}"
        );
    }

    // 17e (review R3-F1): the readout never advertises a run the planner
    // refuses. `push_run` trimmed a candidate only at its EDGES, so an
    // INTERIOR row whose pair mate sat outside the run was advertised and then
    // refused by `plan` (`PairStraddlesProtection`) — the readout and the tool
    // disagreeing, which is the one thing `foldable_runs` exists to prevent
    // (rule C5). Every run it now reports must fold.
    #[test]
    fn f17e_interior_half_pair_splits_the_advertised_run() {
        let mut specs = plain(40, 300);
        // A pair whose halves are far apart, with a self-contained pair in the
        // middle: the candidate run spans both.
        specs[5] = Spec::new("m00006", 300).call("c1", "ipython");
        specs[20] = Spec::new("m00021", 300).result("c1");
        specs[8] = Spec::new("m00009", 300).call("c2", "ipython");
        specs[9] = Spec::new("m00010", 300).result("c2");
        // One of the two ends is inside the recent tail, so the run cannot
        // contain the pair: the readout has to split instead of offering it.
        let runs = runs_of(&specs);
        assert!(!runs.is_empty(), "something is still foldable");
        for (start, end, _) in &runs {
            let request = format!("{start}\u{2013}{end}");
            let plan = fold(&specs, &request, 100);
            assert!(
                !plan.covered_ids.is_empty(),
                "the readout advertised {request}, which folds nothing"
            );
        }
    }

    // 17f (review R3-F2): the never-preserve exemption reads the RESULT half.
    // Keying off call halves only missed every parallel `decompress` issued as
    // the 2nd+ call of a batch (one assistant row records only the first call
    // id) and every orphan result whose call row left the branch.
    #[test]
    fn f17f_never_preserve_reads_the_result_half() {
        let mut specs = plain(14, 3_000);
        // An ORPHAN result: its call row left the branch (a resumed or trimmed
        // slice), so only the result half can answer "which tool is this". It
        // is the LAST row, i.e. inside the recent zone unless the exemption
        // reads its own tool name — which is the whole point.
        specs[13] = Spec::new("m00014", 3_000).named_result("d1", "decompress");
        let plan = fold(&specs, "m00011\u{2013}m00014", 100);
        let folded = ids(&plan);
        assert!(
            folded.contains(&"m00014"),
            "an exempt result folds even as the newest row: {folded:?}"
        );
    }

    // 17g (review R3-F5): a `decompress` call widens to its result. Decision F
    // ("an ACP call never drags its result") stays for `compress`, whose result
    // is a receipt about a fold; for `decompress` it folded the call alone and
    // stranded a `tool_result` with no `tool_call`, which this fork has no
    // repair pass for.
    #[test]
    fn f17g_decompress_call_widens_to_its_result() {
        let mut specs = plain(30, 3_000);
        specs[5] = Spec::new("m00006", 3_000).call("d1", "decompress");
        specs[12] = Spec::new("m00013", 3_000).result("d1");
        let plan = fold(&specs, "m00006", 400);
        let folded = ids(&plan);
        assert!(
            folded.contains(&"m00006") && folded.contains(&"m00013"),
            "the pair folds whole, never half: {folded:?}"
        );
    }

    // 18: a range that straddles an active block is refused with the block id.
    #[test]
    fn f18_already_folded_refusal_names_the_block() {
        let mut specs = plain(40, 300);
        specs[5] = Spec::new("m00006", 300).covered("b2");
        assert_eq!(
            decide(&specs, "m00004–m00012", 20),
            Err(Refusal::AlreadyFolded {
                range: "m00004–m00012".to_string(),
                reference: "m00006".to_string(),
                block: "b2".to_string(),
            })
        );
    }

    // 19: a fully covered batch is range.rs's no-op, passed through.
    #[test]
    fn f19_fully_covered_batch_passes_through() {
        let mut specs = plain(40, 300);
        for (offset, spec) in specs[2..=4].iter_mut().enumerate() {
            *spec = Spec::new(format!("m{:05}", offset + 3), 300).covered("b1");
        }
        match decide(&specs, "m00003–m00005", 20) {
            Ok(Outcome::NothingToDo { notes }) => {
                assert!(!notes.is_empty(), "range.rs's note is carried through");
            }
            other => panic!("expected the no-op pass-through, got {other:?}"),
        }
    }

    // 20: a fully covered range in a mixed batch does not kill the fresh one.
    #[test]
    fn f20_mixed_batch_keeps_the_fresh_range() {
        let mut specs = plain(40, 300);
        for (offset, spec) in specs[2..=4].iter_mut().enumerate() {
            *spec = Spec::new(format!("m{:05}", offset + 3), 300).covered("b1");
        }
        let plan = fold(&specs, "m00003–m00005, m00016–m00020", 20);
        assert_eq!(plan.coverage.len(), 1);
        assert_eq!(
            ids(&plan),
            vec!["m00016", "m00017", "m00018", "m00019", "m00020"]
        );
        assert!(plan.adjustments.contains(&Adjustment::FoldedNothing {
            range: "m00003–m00005".to_string()
        }));
    }

    // 21: media with no re-access handle drops its range by name.
    #[test]
    fn f21_unrecoverable_media_drops_the_range() {
        let mut specs = plain(40, 300);
        specs[5] = Spec::new("m00006", 300).media(Media::Unrecoverable);
        let plan = fold(&specs, "m00004–m00008, m00016–m00020", 20);
        assert_eq!(plan.coverage.len(), 1);
        assert_eq!(
            ids(&plan),
            vec!["m00016", "m00017", "m00018", "m00019", "m00020"]
        );
        assert!(plan.adjustments.contains(&Adjustment::MediaBlocked {
            range: "m00004–m00008".to_string(),
            references: vec!["m00006".to_string()],
        }));
        assert_eq!(plan.media_handles, Vec::<MediaHandle>::new());
    }

    // 22: media with a handle folds and the handle is named in plan and note.
    #[test]
    fn f22_handled_media_folds_and_names_its_handle() {
        let mut specs = plain(40, 300);
        specs[5] =
            Spec::new("m00006", 300).media(Media::Handle("https://example.test/a.png".to_string()));
        let plan = fold(&specs, "m00004–m00008", 20);
        assert!(ids(&plan).contains(&"m00006"));
        assert_eq!(
            plan.media_handles,
            vec![MediaHandle {
                reference: "m00006".to_string(),
                handle: "https://example.test/a.png".to_string(),
            }]
        );
        assert!(plan.adjustments.contains(&Adjustment::MediaHandles {
            range: "m00004–m00008".to_string(),
            handles: plan.media_handles.clone(),
        }));
        assert!(plan.adjustments.iter().any(|adjustment| adjustment
            .message()
            .contains("m00006 → https://example.test/a.png")));
    }

    // 23: locally archived inline media folds as text and carries no handle.
    #[test]
    fn f23_archived_media_folds_as_text() {
        let mut specs = plain(40, 300);
        specs[5] = Spec::new("m00006", 300).media(Media::Archived);
        let plan = fold(&specs, "m00004–m00008", 20);
        assert!(ids(&plan).contains(&"m00006"));
        assert_eq!(plan.media_handles, Vec::<MediaHandle>::new());
        assert!(!plan
            .adjustments
            .iter()
            .any(|adjustment| matches!(adjustment, Adjustment::MediaHandles { .. })));
    }

    // 24: two handled entries list both handles, in branch order, deduped.
    #[test]
    fn f24_handles_are_ordered_and_deduped() {
        let mut specs = plain(40, 300);
        specs[5] = Spec::new("m00006", 300).media(Media::Handle("u1".to_string()));
        specs[7] = Spec::new("m00008", 300).media(Media::Handle("u2".to_string()));
        specs[6] = Spec::new("m00007", 300).media(Media::Handle("u1".to_string()));
        let plan = fold(&specs, "m00004–m00010", 20);
        assert_eq!(
            plan.media_handles
                .iter()
                .map(|handle| (handle.reference.as_str(), handle.handle.as_str()))
                .collect::<Vec<_>>(),
            vec![("m00006", "u1"), ("m00007", "u1"), ("m00008", "u2")]
        );
        // Same reference + same handle never repeats.
        assert_eq!(
            plan.media_handles
                .iter()
                .filter(|handle| handle.reference == "m00006")
                .count(),
            1
        );
    }

    // 25: coverage trimmed under the floor is refused, never padded.
    #[test]
    fn f25_too_small_after_trim() {
        let specs = plain(40, 300);
        assert_eq!(
            decide(&specs, "m00022–m00030", 20),
            Err(Refusal::TooSmall {
                tokens: 600,
                ranges: 1,
                min: 1_250,
            })
        );
    }

    // 26: a summary as large as what is LEFT after the trims is refused.
    #[test]
    fn f26_no_net_gain_after_trim() {
        let specs = plain(40, 300);
        assert_eq!(
            decide(&specs, "m00019–m00025", 1_600),
            Err(Refusal::NoNetGain {
                covered: 1_500,
                summary: 1_600,
            })
        );
    }

    // 27: the summary cap is re-checked here, for a caller-built plan.
    #[test]
    fn f27_summary_cap() {
        let specs = plain(40, 300);
        let decision = built_plan(&specs, 3, 9, &["m00004", "m00005"], 6_000);
        assert_eq!(
            plan(&view(&specs), decision),
            Err(Refusal::SummaryTooLong {
                tokens: 6_000,
                max: 5_000,
            })
        );
    }

    // 28: an id the branch does not carry is a caller bug, never a wrong fold.
    #[test]
    fn f28_inconsistent_plan_is_refused() {
        let specs = plain(40, 300);
        let decision = built_plan(&specs, 3, 9, &["m00099"], 20);
        match plan(&view(&specs), decision) {
            Err(Refusal::Inconsistent { detail }) => {
                assert!(detail.contains("m00099"), "{detail}");
            }
            other => panic!("expected an inconsistency refusal, got {other:?}"),
        }
    }

    // 29: ranges widened into each other fold once; the earlier keeps them.
    #[test]
    fn f29_widened_overlap_folds_once() {
        let mut specs = plain(60, 300);
        specs[4] = Spec::new("m00005", 300).call("c1", "bash");
        specs[10] = Spec::new("m00011", 300).result("c1");
        let plan = fold(&specs, "m00005–m00009, m00010–m00014", 20);
        assert_eq!(plan.coverage.len(), 2);
        assert_eq!(plan.coverage[0].end_ref, "m00011");
        assert_eq!(
            ids(&plan),
            vec![
                "m00005", "m00006", "m00007", "m00008", "m00009", "m00010", "m00011", "m00012",
                "m00013", "m00014"
            ]
        );
        assert!(plan.adjustments.contains(&Adjustment::OverlapsEarlier {
            range: "m00010–m00014".to_string(),
            earlier: "m00005–m00011".to_string(),
        }));
    }

    // 30: a coverage emptied by its trims is noted, and the rest still folds.
    #[test]
    fn f30_emptied_range_does_not_kill_the_batch() {
        let mut specs = plain(60, 300);
        specs[4] = Spec::new("m00005", 300).call("c1", "bash");
        specs[50] = Spec::new("m00051", 300).result("c1");
        let plan = fold(&specs, "m00019–m00024, m00001–m00005", 20);
        assert_eq!(plan.coverage.len(), 1);
        assert!(ids(&plan).len() >= 5);
    }

    /// Two runs of ~700 tokens separated by one unfoldable media row, then a
    /// recent tail large enough that neither run falls into it.
    fn two_small_runs() -> Vec<Spec> {
        let mut specs = plain(8, 350);
        specs[2] = Spec::new("m00003", 100).media(Media::Unrecoverable);
        for at in 5..8 {
            specs[at] = Spec::new(specs[at].id.clone(), 2_000);
        }
        specs
    }

    fn runs_of(specs: &[Spec]) -> Vec<(String, String, u64)> {
        super::foldable_runs_of(&view(specs))
            .into_iter()
            .map(|run| (run.start_ref, run.end_ref, run.tokens))
            .collect()
    }

    // 31 (arch C5): the coverage floor is the BATCH's, not each run's. Two runs
    // of 700 tokens are foldable together while neither is alone, so a per-run
    // floor made the readout say "nothing to fold" about a batch `compress`
    // accepts. Failure list: (a) two 700-token runs dropped separately, (b) the
    // batch of both refused, (c) one 700-token run advertised alone, (d) three
    // 500-token runs summing above the floor.
    #[test]
    fn f31_the_coverage_floor_is_the_batchs_not_each_runs() {
        let specs = two_small_runs();
        // (a) both runs are advertised…
        assert_eq!(
            runs_of(&specs),
            vec![
                ("m00001".to_string(), "m00002".to_string(), 700),
                ("m00004".to_string(), "m00005".to_string(), 700),
            ]
        );
        // …they are under the floor SEPARATELY…
        for request in ["m00001–m00002", "m00004–m00005"] {
            assert!(
                ranges(&specs, request, 20).is_none(),
                "a 700-token run alone must stay refused: {request}"
            );
        }
        // …and the batch of both is exactly what the tool accepts.
        let plan = fold(&specs, "m00001–m00002, m00004–m00005", 20);
        assert_eq!(plan.covered_tokens, 1_400);

        // (c) one 700-token run alone, total under the floor: nothing is
        // advertised, because the batch IS that run and `compress` refuses it.
        let lone = vec![
            Spec::new("m00001", 350),
            Spec::new("m00002", 350),
            Spec::new("m00003", 100).media(Media::Unrecoverable),
            Spec::new("m00004", 2_000),
            Spec::new("m00005", 2_000),
            Spec::new("m00006", 2_000),
        ];
        assert_eq!(runs_of(&lone), Vec::new(), "one small run is not foldable");
        assert!(ranges(&lone, "m00001–m00002", 20).is_none());

        // (d) three 500-token runs: 1 500 together, 500 each.
        let three = vec![
            Spec::new("m00001", 500),
            Spec::new("m00002", 100).media(Media::Unrecoverable),
            Spec::new("m00003", 500),
            Spec::new("m00004", 100).media(Media::Unrecoverable),
            Spec::new("m00005", 500),
            Spec::new("m00006", 2_000),
            Spec::new("m00007", 2_000),
            Spec::new("m00008", 2_000),
        ];
        assert_eq!(
            runs_of(&three)
                .iter()
                .map(|(start, _, tokens)| (start.as_str(), *tokens))
                .collect::<Vec<_>>(),
            vec![("m00001", 500), ("m00003", 500), ("m00005", 500)]
        );
        for request in ["m00001", "m00003", "m00005"] {
            assert!(
                ranges(&three, request, 20).is_none(),
                "{request} is under the floor"
            );
        }
        assert_eq!(
            fold(&three, "m00001, m00003, m00005", 20).covered_tokens,
            1_500
        );
    }

    // 33 (fidelity C7): the session's FIRST user message is the task
    // statement. The paper's kernel enforces that floor itself
    // (`kernel/src/protected.ts`, §3.3), rather than asking the model to leave
    // it out of the range. The range is TRIMMED and the receipt names the
    // entry, like the recent tail. Failure cases: (a) the intent is folded,
    // (b) the intent is folded under a TrimmedRecent/TrimmedExchange label
    // that does not say why, (c) a batch made only of the intent is a success
    // no-op instead of a named refusal, (d) the readout advertises a run that
    // covers the intent, (e) a branch without any user row changes behaviour,
    // (f) an intent inside the recent tail is trimmed twice, (g) the loss is
    // paid with a bigger summary instead of the floor: the trim still leaves
    // the token floor to judge the batch, (h) the SECOND user message folds.
    #[test]
    fn f33_the_first_user_message_is_never_folded() {
        let mut specs = plain(60, 300);
        // (a)+(b)+(h): the first user row is the intent, a later one is an
        // ordinary turn.
        // Big enough that `range.rs` accepts it as a batch on its own (the
        // floor there is a token count too).
        specs[0] = Spec::new("m00001", 2_000).user();
        specs[30] = Spec::new("m00031", 300).user();
        let plan = fold(&specs, "m00001\u{2013}m00010", 400);
        assert_eq!(
            ids(&plan),
            vec![
                "m00002", "m00003", "m00004", "m00005", "m00006", "m00007", "m00008", "m00009",
                "m00010"
            ]
        );
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::TrimmedIntent { references, .. } => Some(references.clone()),
                    _ => None,
                }),
            Some(vec!["m00001".to_string()])
        );
        // (h) a MIDDLE user turn is not an intent zone: it folds. Only the
        // session's first and its NEWEST user row are pinned (the reference's
        // Rule 3, `recommend.ts:139-155`), so the branch grows a later ask.
        // The new row sits at index 40, OUTSIDE the 5 000-token tail (which
        // reaches back to index 43 here): inside the tail the assertion would
        // hold for the tail's reason and prove nothing about the intent zone.
        specs[40] = Spec::new("m00041", 300).user();
        assert!(ids(&fold(&specs, "m00031\u{2013}m00040", 400)).contains(&"m00031"));
        let newest = fold(&specs, "m00035\u{2013}m00042", 400);
        let folded = ids(&newest);
        assert!(
            !folded.contains(&"m00041"),
            "the newest ask stays outside the tail and outside the fold: {folded:?}"
        );

        // (c) the batch IS the intent: refused by name, never a no-op.
        assert_eq!(decide(&specs, "m00001", 20), Err(Refusal::FullyProtected));

        // (d) the readout never advertises a run covering the intent, and the
        // first run it does advertise is the one `compress` accepts.
        let runs = runs_of(&specs);
        assert_eq!(
            runs.first().map(|run| run.0.as_str()),
            Some("m00002"),
            "{runs:?}"
        );
        let (start, end, _) = runs[0].clone();
        assert!(ids(&fold(&specs, &format!("{start}\u{2013}{end}"), 400)).contains(&"m00002"));

        // (e) a branch with no user row: unchanged, the head still folds.
        let all_assistant = plain(60, 300);
        assert_eq!(runs_of(&all_assistant)[0].0, "m00001");
        assert!(ids(&fold(&all_assistant, "m00001\u{2013}m00010", 400)).contains(&"m00001"));
    }

    // 33b: an intent already inside the recent tail is trimmed ONCE, under the
    // label that already covers it (f), and a range trimmed under the token
    // floor is refused as too small, never padded (g).
    #[test]
    fn f34_the_intent_zone_does_not_double_count_or_pad() {
        // (f) a branch short enough that its whole content is inside the
        // 5 000-token tail is refused as protected — the tail is unchanged by
        // the intent zone, and nothing is trimmed twice.
        let mut small = plain(4, 500);
        small[0] = Spec::new("m00001", 500).user();
        assert_eq!(
            decide(&small, "m00001\u{2013}m00004", 20),
            Err(Refusal::FullyProtected)
        );

        // (g) the floor stays in TOKENS on what the trim leaves: 300 + 3 x 350
        // clears 1 250 before the trim and falls under it after.
        let mut specs = plain(40, 300);
        specs[0] = Spec::new("m00001", 300).user();
        for spec in specs.iter_mut().take(4).skip(1) {
            spec.tokens = 350;
        }
        assert!(matches!(
            decide(&specs, "m00001\u{2013}m00004", 20),
            Err(Refusal::TooSmall { .. })
        ));
    }

    // 33c: the intent is the first USER-AUTHORED row, not the first row the
    // LLM boundary renders as a user turn. `Role::User` covers bash, custom and
    // compaction rows too, so reading the intent off the role would protect a
    // tool echo forever and leave the real task statement foldable.
    #[test]
    fn f35_a_rendered_user_row_is_not_the_task_statement() {
        let mut specs = plain(60, 300);
        // A row that renders as a user turn but that the user never typed.
        specs[0].role = Role::User;
        // The session's real first user turn, a few rows later.
        specs[2] = Spec::new("m00003", 300).user();
        let plan = fold(&specs, "m00001\u{2013}m00010", 400);
        assert!(
            ids(&plan).contains(&"m00001"),
            "a bash/custom row folds like any other: {:?}",
            ids(&plan)
        );
        assert!(
            !ids(&plan).contains(&"m00003"),
            "the task statement stays visible: {:?}",
            ids(&plan)
        );
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::TrimmedIntent { references, .. } => Some(references.clone()),
                    _ => None,
                }),
            Some(vec!["m00003".to_string()])
        );
    }

    // 36-41 (cache-suffixe): a fold is paid by what it LEAVES behind it. The
    // call right after a fold re-writes everything past the folded range at the
    // full input price, while those tokens were nearly free as cache reads, so
    // stopping short of the newest foldable row pays that price for nothing.
    // Failure list (written before the code):
    //  a. an old batch that leaves foldable rows after it gets no note — the
    //     expensive shape is silent (it is `f04`'s shape);
    //  b. a batch that reaches the newest foldable row gets a note anyway;
    //  c. a branch with nothing foldable has nothing to note, and the empty run
    //     list does not panic;
    //  d. the note judges the REQUESTED span instead of the coverage, so a
    //     range trimmed by the protected tail reports pre-trim numbers, or
    //     fires when the trim already reaches the end;
    //  e. a pure resubmission (`NothingToDo`) grows a note nobody asked for;
    //  f. a batch of several runs ending on the newest foldable row is noted
    //     (off-by-one on the last run);
    //  g. the note counts the whole run it stops in instead of the rows that
    //     stay after the fold.
    #[test]
    fn f36_a_fold_that_stops_short_is_noted() {
        let specs = plain(60, 300);
        // (a) + (g): `m00003–m00007` folds 5 rows and leaves 36 foldable rows
        // (10 800 tokens) behind it — the shape the old "oldest ranges" invited.
        let plan = fold(&specs, "m00003–m00007", 20);
        assert_eq!(
            ids(&plan),
            vec!["m00003", "m00004", "m00005", "m00006", "m00007"],
            "the fold still lands: the note is a signal, not a gate"
        );
        let note = plan
            .adjustments
            .iter()
            .find(|adjustment| matches!(adjustment, Adjustment::LeavesFoldableAfter { .. }));
        assert_eq!(
            note,
            Some(&Adjustment::LeavesFoldableAfter {
                range: "m00003–m00007".to_string(),
                tokens: 36 * 300,
                newest: "m00043".to_string(),
            }),
            "the note names the last covered range, the tokens left and the ref to reach: {:?}",
            plan.adjustments
        );
        let message = note.expect("the note").message();
        assert!(
            message.contains("10800 foldable tokens") && message.contains("m00043"),
            "(g) the tokens are the rows AFTER the fold, never the whole run: {message}"
        );
    }

    // (b): the batch that reaches the newest foldable row has nothing to leave
    // behind, so the receipt stays silent.
    #[test]
    fn f37_a_fold_that_reaches_the_newest_foldable_gets_no_note() {
        let specs = plain(60, 300);
        let plan = fold(&specs, "m00003–m00043", 20);
        assert_eq!(plan.coverage[0].end_ref, "m00043");
        assert!(
            !plan
                .adjustments
                .iter()
                .any(|adjustment| matches!(adjustment, Adjustment::LeavesFoldableAfter { .. })),
            "{:?}",
            plan.adjustments
        );
    }

    // (c): a branch whose foldable runs do not clear the batch floor advertises
    // nothing, so there is no "newest" to reach and nothing to leave behind —
    // and the empty run list is not a panic.
    #[test]
    fn f38_nothing_foldable_has_nothing_to_leave_behind() {
        let lone = vec![
            Spec::new("m00001", 350),
            Spec::new("m00002", 350),
            Spec::new("m00003", 100).media(Media::Unrecoverable),
            Spec::new("m00004", 2_000),
            Spec::new("m00005", 2_000),
            Spec::new("m00006", 2_000),
        ];
        let views = view(&lone);
        assert!(super::foldable_runs_of(&views).is_empty());
        let index = super::index_branch(&views).expect("index");
        assert_eq!(
            super::leaves_foldable_after(&views, &index, &std::collections::HashSet::from([0])),
            None
        );
    }

    // (d): the note measures the COVERAGE, after the tail trim — never the
    // span the call asked for.
    #[test]
    fn f39_the_note_judges_the_coverage_not_the_request() {
        // plain(30, 300): the protected tail starts at m00014, so m00013 is the
        // newest foldable row.
        let specs = plain(30, 300);
        // The request reaches into the tail and is trimmed onto that row: there
        // is nothing left to note.
        let plan = fold(&specs, "m00008–m00020", 20);
        assert_eq!(ids(&plan).last().copied(), Some("m00013"));
        assert!(
            !plan
                .adjustments
                .iter()
                .any(|adjustment| matches!(adjustment, Adjustment::LeavesFoldableAfter { .. })),
            "the trim already reaches the end: {:?}",
            plan.adjustments
        );
        // The same shape stopping in the middle: the numbers are the rows left
        // AFTER the coverage (m00009–m00013, 5 x 300), never the requested
        // span's.
        let plan = fold(&specs, "m00005–m00009", 20);
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::LeavesFoldableAfter { tokens, newest, .. } =>
                        Some((*tokens, newest.clone())),
                    _ => None,
                }),
            Some((4 * 300, "m00013".to_string()))
        );
    }

    // (e): a pure resubmission is `range.rs`'s success no-op — it decided
    // nothing, so it leaves nothing to note.
    #[test]
    fn f40_a_resubmission_never_gets_the_note() {
        let mut specs = plain(40, 300);
        for (offset, spec) in specs[2..=4].iter_mut().enumerate() {
            *spec = Spec::new(format!("m{:05}", offset + 3), 300).covered("b1");
        }
        match decide(&specs, "m00003–m00005", 20) {
            Ok(Outcome::NothingToDo { notes }) => assert!(!notes.is_empty()),
            other => panic!("expected the no-op pass-through, got {other:?}"),
        }
    }

    // (f): several runs in one batch, ending on the newest foldable row: no
    // note. The batch that stops at the first run leaves the second one behind
    // and says so.
    #[test]
    fn f41_a_batch_of_runs_ending_on_the_last_one_is_not_noted() {
        let specs = two_small_runs();
        assert_eq!(
            runs_of(&specs).last().map(|run| run.1.as_str()),
            Some("m00005")
        );
        let plan = fold(&specs, "m00001–m00002, m00004–m00005", 20);
        assert!(
            !plan
                .adjustments
                .iter()
                .any(|adjustment| matches!(adjustment, Adjustment::LeavesFoldableAfter { .. })),
            "{:?}",
            plan.adjustments
        );
        // Two runs split by an UNFOLDABLE row (media with no handle): the batch
        // cannot reach across it, so stopping at the first run is the only
        // shape, and the note names the second run it leaves behind.
        let mut split = plain(30, 300);
        split[10] = Spec::new("m00011", 100).media(Media::Unrecoverable);
        assert_eq!(
            runs_of(&split)
                .iter()
                .map(|run| (run.0.as_str(), run.1.as_str()))
                .collect::<Vec<_>>(),
            vec![("m00001", "m00010"), ("m00012", "m00013")]
        );
        let plan = fold(&split, "m00001–m00010", 20);
        assert_eq!(
            plan.adjustments
                .iter()
                .find_map(|adjustment| match adjustment {
                    Adjustment::LeavesFoldableAfter { tokens, newest, .. } =>
                        Some((*tokens, newest.clone())),
                    _ => None,
                }),
            Some((2 * 300, "m00013".to_string()))
        );
    }

    // 32 (perf C9): the tool-pair index depends on the branch only, so it is
    // built ONCE per call, not once per run. Failure: a fixture with 50 runs
    // paying 50 rebuilds (measured through the counter, not by timing).
    #[test]
    fn f32_the_mate_index_is_built_once_per_call() {
        // 50 runs, each separated by an unfoldable media row, so `push_run`
        // runs 50 times; plus a 6 000-token tail that keeps the runs out of the
        // recent zone. Each run is 1 500 tokens so the OLD per-run floor kept
        // all 50 and the counter (not the run count) is what the test measures.
        let mut specs: Vec<Spec> = Vec::new();
        for at in 0..50 {
            specs.push(Spec::new(format!("m{:05}", 2 * at + 1), 1_500));
            specs.push(Spec::new(format!("m{:05}", 2 * at + 2), 100).media(Media::Unrecoverable));
        }
        for at in 0..3 {
            specs.push(Spec::new(format!("m{:05}", 200 + at), 2_000));
        }
        let views = view(&specs);
        super::MATES_BUILDS.with(|count| count.set(0));
        let runs = super::foldable_runs_of(&views);
        assert_eq!(runs.len(), 50, "the fixture must produce 50 runs");
        assert_eq!(
            super::MATES_BUILDS.with(std::cell::Cell::get),
            1,
            "the mate index is rebuilt once per run"
        );
    }

    /// A hand-built `range.rs` plan, for the defensive checks the real parser
    /// cannot reach.
    fn built_plan(
        specs: &[Spec],
        start: usize,
        end: usize,
        ids: &[&str],
        summary: u32,
    ) -> range::Decision {
        let tokens = ids
            .iter()
            .map(|id| {
                specs
                    .iter()
                    .find(|spec| spec.id == *id)
                    .map_or(0, |spec| spec.tokens)
            })
            .sum();
        range::Decision::Fold(range::Plan {
            ranges: vec![range::ResolvedRange {
                start_ref: specs[start].id.clone(),
                end_ref: specs[end].id.clone(),
                ids: ids.iter().map(|id| (*id).to_string()).collect(),
                tokens,
            }],
            covered_ids: ids.iter().map(|id| (*id).to_string()).collect(),
            covered_tokens: tokens,
            summary_tokens: summary,
            net_gain: i64::from(tokens) - i64::from(summary),
            notes: Vec::new(),
        })
    }
}
