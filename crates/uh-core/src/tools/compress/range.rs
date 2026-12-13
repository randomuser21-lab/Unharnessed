//! Pure `compress` range logic: read the model's range list, resolve it over
//! one served branch, and return a fold plan, a success no-op, or ONE typed
//! refusal for the whole batch.
//!
//! Design from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported. The range grammar and its refusals come from
//! `kernel/src/parse-compress-input.ts`; the resolution rules (reversed
//! ranges, sparse refs, overlap precedence, the no-op resubmission) from
//! `kernel/src/boundaries.ts` and `kernel/src/compress.ts`; the gate order
//! from `kernel/src/compress.ts` (no-op first, then the summary-length
//! pre-control, then the size gates).
//!
//! Deliberate differences with the reference (V0 decisions 5, 6, A, B, D):
//! - units are TOKENS, not characters: the reference's 5 000 / 50 / 20 000
//!   chars at chars/4 are [`MIN_COVERAGE_TOKENS`] / [`MIN_SUMMARY_TOKENS`] /
//!   [`MAX_SUMMARY_TOKENS`];
//! - the summary is judged on the WHOLE BATCH, floor and cap alike, so a
//!   trivial range never kills its sisters;
//! - a pure resubmission is a SUCCESS no-op ([`Decision::NothingToDo`]), not
//!   a refusal;
//! - ranges are free: any subset of the branch, disjoint or not, holes
//!   allowed. Validation never normalises a range into a different one.
//!
//! Nothing here touches a session: the caller passes the addressable branch
//! (ids and token counts) plus the ids an active block already masks, and
//! gets a plan. Applying the plan (protection, tool-pair widening, the block
//! event, the receipt) is the executor's job.
//!
//! # Failure list (written BEFORE the code; one test per family below)
//!
//! Grammar and shape, 16 families:
//! 1. empty request, whitespace-only request: refused as `EmptyRequest`;
//! 2. not a ref at all (`hello`, `foo bar`): refused, item quoted;
//! 3. wrong ref width (`m1`, `m000001`): refused, five digits expected;
//! 4. a block id (`b3`, `b0..b2`): refused as a block id, not a message ref;
//! 5. a ref with a stray character (`m12x`): refused, never salvaged;
//! 6. uppercase (`M00012`): refused — refs are lowercase by contract;
//! 7. a dangling separator (`m00012-`): refused as an open range;
//! 8. a leading separator (`-m00012`): refused, the start ref is missing;
//! 9. an unrecognised separator (`m00012 > m00019`): refused by NAME, never
//!    silently narrowed to its first ref (reference list 1, #18);
//! 10. every accepted separator (`-`, `–`, `—`, `…`, `~`, `..`, `...`,
//!     `to`, `−`, `－`) resolves the same pair;
//! 11. spaces anywhere around refs, separators and items: accepted;
//! 12. a trailing topic after the refs (`m00012–m00019 topic`): refused, the
//!     stray text is quoted (a topic belongs to the summary, not the range);
//! 13. a single ref (`m00024`): legal, a one-entry range;
//! 14. a duplicated or overlapping range: the earlier one wins, the later is
//!     skipped with a note (reference list 2, #8) — never an atomic refusal;
//! 15. a reversed range (`m00020–m00012`): swapped and noted (list 2, #2);
//! 16. 10 000 ranges in one request: parsed linearly, no lookahead blow-up.
//!
//! Resolution and gates, 8 families:
//! 17. an unknown ref rejects the WHOLE batch atomically, naming the faulty
//!     range, its ref and the nearest visible ref (list 2, #10);
//! 18. a pure resubmission is a success no-op with the explicit "do not
//!     resend" receipt (list 2, #9; refinement D);
//! 19. a mixed batch (some entries already folded) folds the fresh ones and
//!     notes what stayed;
//! 20. summary empty / under the floor / over the cap: one batch-wide
//!     refusal each, measured on the TOTAL (list 3, #14; refinement B);
//! 21. coverage under [`MIN_COVERAGE_TOKENS`]: refused (decision 6);
//! 22. net gain <= 0 (`covered_tokens - summary_tokens`): refused before any
//!     commit (decision 6, list 3, #20);
//! 23. a holey range (holes between ranges) folds exactly the refs named;
//! 24. an empty or unknown-only branch: refused with an honest hint, never a
//!     panic.

use std::collections::{HashMap, HashSet};
use std::fmt;

/// Coverage floor for one `compress` batch: 1 250 tokens (the reference's
/// 5 000 chars at chars/4, V0 decision A).
pub const MIN_COVERAGE_TOKENS: u32 = 1_250;

/// Summary floor for one batch: 12 tokens (the reference's 50 chars).
pub const MIN_SUMMARY_TOKENS: u32 = 12;

/// Summary cap for one batch: 5 000 tokens (the reference's 20 000 chars).
pub const MAX_SUMMARY_TOKENS: u32 = 5_000;

/// The exact receipt a pure resubmission returns (refinement D): a success
/// that tells the model not to send these ranges again.
pub const NOTHING_TO_DO: &str =
    "Nothing failed and nothing needed redoing — do not resend these ranges.";

/// The separators a range pair may use (reference list 1, #18). `to` is a word
/// and only binds when whitespace follows it.
const ACCEPTED_SEPARATORS: &str = "-, –, —, …, ~, .., ..., to, − (U+2212), － (fullwidth)";

// ---------------------------------------------------------------------
// The served branch
// ---------------------------------------------------------------------

/// One addressable message of the served branch, root-first, with the token
/// count the rebuild already measures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchEntry {
    /// The persisted ref, `mNNNNN` (V0 decision 3: a real, never-reused field).
    pub id: String,
    /// Approximate size of the entry, in tokens (chars/4).
    pub tokens: u32,
}

/// One served branch: its addressable entries in order, plus the ids an
/// active compression block already masks.
#[derive(Clone, Debug, Default)]
pub struct Branch {
    entries: Vec<BranchEntry>,
    position: HashMap<String, usize>,
    covered: HashSet<String>,
}

impl Branch {
    /// Build the index the planner resolves refs against.
    #[must_use]
    pub fn new(mut entries: Vec<BranchEntry>, covered: HashSet<String>) -> Self {
        // Root-first order is the contract; keep the caller's order but index
        // it, and resolve to positions so a hole in the ref space is handled
        // like any other missing id instead of by arithmetic.
        entries.shrink_to_fit();
        let position = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id.clone(), index))
            .collect();
        Self {
            entries,
            position,
            covered,
        }
    }

    /// Position of `id` on the branch, if it is addressable.
    #[must_use]
    pub fn position(&self, id: &str) -> Option<usize> {
        self.position.get(id).copied()
    }

    /// The highest ref the branch carries, for refusal receipts (list 2, #10).
    #[must_use]
    pub fn highest(&self) -> Option<&str> {
        self.entries.last().map(|entry| entry.id.as_str())
    }

    /// The visible ref numerically closest to `value`, for an unknown ref.
    #[must_use]
    pub fn nearest(&self, value: u32) -> Option<&str> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let distance = ref_value(&entry.id)?.abs_diff(value);
                Some((distance, entry.id.as_str()))
            })
            .min_by_key(|(distance, _)| *distance)
            .map(|(_, id)| id)
    }
}

/// The numeric value of a `mNNNNN` ref, if it has the width the parser
/// accepts (5 to 7 digits — see [`Syntax::RefWidth`]).
///
/// This gate has to move with the parser: it stayed at exactly five digits
/// while the parser learned six, so in a session past 99 999 rows (the case
/// the wider width exists for) the "nearest visible ref" hint silently
/// answered nothing and the refusal lost its suggestion.
fn ref_value(id: &str) -> Option<u32> {
    let digits = id.strip_prefix('m')?;
    if !(5..=7).contains(&digits.len()) || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

// ---------------------------------------------------------------------
// The decision
// ---------------------------------------------------------------------

/// One kept range: the refs the model named (ascending) and the FRESH entry
/// ids it folds, in branch order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRange {
    /// First ref of the range, `mNNNNN`.
    pub start_ref: String,
    /// Last ref of the range, `mNNNNN`.
    pub end_ref: String,
    /// Entry ids the block will cover (already-folded ids excluded).
    pub ids: Vec<String>,
    /// Tokens of those ids.
    pub tokens: u32,
}

/// A note attached to the receipt: the batch succeeded, with an adjustment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// The range was written descending and normalised (list 2, #2).
    Reversed {
        /// The pair as written, `m00020→m00012`.
        given: String,
        /// The pair as resolved, `m00012–m00020`.
        normalized: String,
    },
    /// The range overlaps an earlier one in the batch and was skipped.
    OverlapsEarlier {
        /// The skipped range.
        range: String,
        /// The range that kept those entries.
        earlier: String,
    },
    /// The range (or part of it) is already masked by an active block.
    AlreadyFolded {
        /// The range, ascending.
        range: String,
        /// How many entries in it are still fresh (`0` = the whole range).
        fresh: usize,
    },
}

impl Note {
    /// The model-facing line for this note.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Reversed { given, normalized } => {
                format!("note: refs were given reversed ({given}), normalized to {normalized}")
            }
            Self::OverlapsEarlier { range, earlier } => format!(
                "Skipped range ({range}) — it overlaps an earlier range in the batch ({earlier}); \
                 the earlier range takes precedence. Keep ranges disjoint."
            ),
            Self::AlreadyFolded { range, fresh: 0 } => format!(
                "Range {range} folded nothing — every message in it is already covered by an \
                 active block. Nothing failed and nothing needed redoing; do not resend this range."
            ),
            Self::AlreadyFolded { range, fresh } => format!(
                "Range {range}: {fresh} fresh message(s) fold, the rest is already covered by an \
                 active block and stays as it is."
            ),
        }
    }
}

/// One resolved fold plan. Applying it is the executor's job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// Kept ranges, in branch order, disjoint.
    pub ranges: Vec<ResolvedRange>,
    /// Every fresh id the plan covers, in branch order.
    pub covered_ids: Vec<String>,
    /// Tokens of those ids.
    pub covered_tokens: u32,
    /// The summary's size, as the caller counted it.
    pub summary_tokens: u32,
    /// `covered_tokens - summary_tokens`, always > 0 in a plan.
    pub net_gain: i64,
    /// Adjustments the receipt must mention.
    pub notes: Vec<Note>,
}

/// What one `compress` call amounts to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Fold these ranges.
    Fold(Plan),
    /// Every requested entry is already folded: a success with no work.
    NothingToDo {
        /// What stayed folded.
        notes: Vec<Note>,
    },
}

/// Why one range item could not be read. Always phrased against the item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Syntax {
    /// Not a ref: `hello`, `M00012`, `m12x`.
    NotARef {
        /// The offending token.
        found: String,
    },
    /// A `m` ref whose digit run is not five to seven digits: `m1`, `m0001`,
    /// `m00000001`. Five is the width every ref up to 99 999 prints at; a
    /// session that outgrew it keeps going (`MAX_ENTRY_SEQ` is 999 999), and a
    /// padded or truncated width is still a typo, not a target.
    RefWidth {
        /// The offending token.
        found: String,
    },
    /// A malformed fold-line id: `b`, `b-1`, `bX`. A well-formed one (`b3`) is
    /// a fold TARGET and is accepted.
    BlockRef {
        /// The offending token.
        found: String,
    },
    /// A separator with no end ref: `m00012-`.
    OpenRange {
        /// The offending item.
        found: String,
    },
    /// An end ref with no start: `-m00012`.
    MissingStart {
        /// The offending item.
        found: String,
    },
    /// A pair separator no rule accepts: `m00012 > m00019`.
    Separator {
        /// The character found instead of a separator.
        found: String,
    },
    /// A range with one message ref and one fold-line id: `b3–m00040`. Refusing
    /// is the only honest answer — the two id spaces do not order against each
    /// other, and "b3–m00040" has no single reading.
    MixedTargets {
        /// The item as written.
        found: String,
    },
    /// Text after the pair: `m00012–m00019 topic`.
    Trailing {
        /// The stray text.
        found: String,
    },
}

impl fmt::Display for Syntax {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotARef { found } => write!(
                formatter,
                "\"{found}\" is not a message ref — a range names mNNNNN refs, never a topic or a \
                 bare number"
            ),
            Self::RefWidth { found } => write!(
                formatter,
                "\"{found}\" is not a message ref — refs are exactly five digits (m00001–m99999)"
            ),
            Self::BlockRef { found } => write!(
                formatter,
                "\"{found}\" is not a fold-line id — a block target is bN (b1, b2, …), and the id \
                 comes from the <context-fold bN …> line or from acp_status"
            ),
            Self::MixedTargets { found } => write!(
                formatter,
                "\"{found}\" mixes a message ref and a fold-line id — a range is either mNNNNN–mNNNNN \
                 or bN–bM; name the message rows and the fold lines in separate ranges"
            ),
            Self::OpenRange { found } => write!(
                formatter,
                "\"{found}\" ends with a separator and no end ref — write mNNNNN–mNNNNN or a \
                 single mNNNNN"
            ),
            Self::MissingStart { found } => write!(
                formatter,
                "\"{found}\" starts with a separator and no start ref — write mNNNNN–mNNNNN or a \
                 single mNNNNN"
            ),
            Self::Separator { found } => write!(
                formatter,
                "\"{found}\" is not a range separator (accepted: {ACCEPTED_SEPARATORS}) — refusing \
                 to read the pair as its first ref only"
            ),
            Self::Trailing { found } => write!(
                formatter,
                "\"{found}\" follows the refs — a range is refs only; the topic belongs to the \
                 summary you write"
            ),
        }
    }
}

/// One named refusal. A refusal always rejects the WHOLE batch: nothing is
/// half-applied and the context stays untouched (decision 5).
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// The call carried no range at all.
    #[error(
        "the compress call carried no ranges at all — send the ranges you want folded, e.g. \
         \"m00012–m00019, m00024\""
    )]
    EmptyRequest,
    /// One range item is malformed; the batch is rejected.
    #[error("range \"{item}\": {detail}")]
    Syntax {
        /// The offending item, as written (trimmed).
        item: String,
        /// What is wrong with it.
        detail: Syntax,
    },
    /// One ref is not on the served branch; the batch is rejected.
    #[error("range \"{item}\": ref \"{ref_id}\" is not on the served branch — {hint}")]
    UnknownRef {
        /// The faulty range, ascending.
        item: String,
        /// The ref that did not resolve.
        ref_id: String,
        /// Where to look instead (nearest visible ref, highest ref).
        hint: String,
    },
    /// The summary is empty.
    #[error(
        "Summary is empty — provide a meaningful summary of the compressed range, then resend \
         the whole batch"
    )]
    SummaryEmpty,
    /// The summary is under the batch floor.
    #[error(
        "Batch summary too short ({tokens} tokens across {ranges} range(s), min {min}). The \
         summary must capture the batch's key information — expand it (do not shorten it), then \
         resend the whole batch"
    )]
    SummaryTooShort {
        /// Tokens the caller measured.
        tokens: u32,
        /// Folding ranges in the batch.
        ranges: usize,
        /// The floor that failed.
        min: u32,
    },
    /// The summary is over the batch cap.
    #[error(
        "Summary too long ({tokens} tokens, max {max}). Strip noise — keep critical paths, \
         decisions, errors and code references — then resend the whole batch"
    )]
    SummaryTooLong {
        /// Tokens the caller measured.
        tokens: u32,
        /// The cap that failed.
        max: u32,
    },
    /// The batch covers too little fresh content to be worth a summary.
    #[error(
        "Total compressible content too small ({tokens} tokens across {ranges} range(s), min \
         {min}). Combine more messages into your ranges, or continue the task without compressing"
    )]
    TooSmall {
        /// Fresh tokens the batch covers.
        tokens: u32,
        /// Folding ranges in the batch.
        ranges: usize,
        /// The floor that failed.
        min: u32,
    },
    /// The summary is not smaller than what it replaces. The text carries NO
    /// prefix: `exec::Receipt::refused` wraps every refusal in
    /// `[Compression refused: …]`, so repeating it here doubled it.
    #[error(
        "no net shrink — the summary ({summary} tokens) is not smaller than \
         the range it replaces ({covered} tokens). Nothing was folded. Supply a much shorter \
         summary, target a larger span, or continue your task without compressing"
    )]
    NoNetGain {
        /// Fresh tokens the batch covers.
        covered: u32,
        /// Tokens the caller measured.
        summary: u32,
    },
}

// ---------------------------------------------------------------------
// Planning
// ---------------------------------------------------------------------

/// Plan one `compress` call against one served branch.
///
/// `summary_tokens` is the size of the summary the model wrote, in tokens;
/// the caller counts it (chars/4), because the net-shrink gate is decided
/// before any commit (decision 6) and the planner stays tokenizer-free.
///
/// The gates run in the reference's order (list 3): the pure resubmission
/// no-op first (nothing to rewrite), then the summary-length pre-control over
/// the whole batch, then coverage, then net shrink. Each failure rejects the
/// entire batch.
///
/// # Errors
/// [`PlanError`] — one named refusal covering every range of the call.
pub fn plan(branch: &Branch, request: &str, summary_tokens: u32) -> Result<Decision, PlanError> {
    let parsed = parse_request(request)?;
    let mut notes = Vec::new();
    let mut resolved = Vec::with_capacity(parsed.len());
    for range in &parsed {
        if range.start.key() > range.end.key() {
            notes.push(Note::Reversed {
                given: format!("{}→{}", range.start.id(), range.end.id()),
                normalized: format!("{}–{}", range.end.id(), range.start.id()),
            });
        }
        resolved.push(resolve(branch, *range)?);
    }

    // Earlier start wins (reference list 2, #8): stable sort keeps the model's
    // own order between two ranges that begin at the same entry.
    resolved.sort_by_key(|(start, _)| *start);
    let mut kept: Vec<(usize, usize)> = Vec::with_capacity(resolved.len());
    for (start, end) in resolved {
        if let Some((_, previous_end)) = kept.last().copied() {
            if start <= previous_end {
                let earlier = range_label(branch, kept[kept.len() - 1].0, previous_end);
                notes.push(Note::OverlapsEarlier {
                    range: range_label(branch, start, end),
                    earlier,
                });
                continue;
            }
        }
        kept.push((start, end));
    }

    let mut ranges = Vec::with_capacity(kept.len());
    let mut covered_ids: Vec<String> = Vec::new();
    let mut covered_tokens = 0u32;
    for (start, end) in kept {
        let label = range_label(branch, start, end);
        let mut ids = Vec::with_capacity(end - start + 1);
        let mut tokens = 0u32;
        for entry in &branch.entries[start..=end] {
            if branch.covered.contains(&entry.id) {
                continue;
            }
            tokens = tokens.saturating_add(entry.tokens);
            ids.push(entry.id.clone());
        }
        if ids.is_empty() {
            notes.push(Note::AlreadyFolded {
                range: label,
                fresh: 0,
            });
            continue;
        }
        if ids.len() < end - start + 1 {
            notes.push(Note::AlreadyFolded {
                range: label,
                fresh: ids.len(),
            });
        }
        covered_tokens = covered_tokens.saturating_add(tokens);
        covered_ids.extend(ids.iter().cloned());
        ranges.push(ResolvedRange {
            start_ref: branch.entries[start].id.clone(),
            end_ref: branch.entries[end].id.clone(),
            ids,
            tokens,
        });
    }

    if ranges.is_empty() {
        // Every requested entry is already masked: a success, not a refusal
        // (refinement D, reference list 2, #9).
        return Ok(Decision::NothingToDo { notes });
    }

    check_summary(summary_tokens, ranges.len())?;
    if covered_tokens < MIN_COVERAGE_TOKENS {
        return Err(PlanError::TooSmall {
            tokens: covered_tokens,
            ranges: ranges.len(),
            min: MIN_COVERAGE_TOKENS,
        });
    }
    let net_gain = i64::from(covered_tokens) - i64::from(summary_tokens);
    if net_gain <= 0 {
        return Err(PlanError::NoNetGain {
            covered: covered_tokens,
            summary: summary_tokens,
        });
    }

    Ok(Decision::Fold(Plan {
        ranges,
        covered_ids,
        covered_tokens,
        summary_tokens,
        net_gain,
        notes,
    }))
}

/// The batch-wide summary-length pre-control (list 3, #14): empty, under the
/// floor, over the cap. Measured on the TOTAL of the folding ranges, so one
/// trivial range cannot fail the batch on its own (refinement B).
fn check_summary(tokens: u32, ranges: usize) -> Result<(), PlanError> {
    if tokens == 0 {
        return Err(PlanError::SummaryEmpty);
    }
    if tokens < MIN_SUMMARY_TOKENS {
        return Err(PlanError::SummaryTooShort {
            tokens,
            ranges,
            min: MIN_SUMMARY_TOKENS,
        });
    }
    if tokens > MAX_SUMMARY_TOKENS {
        return Err(PlanError::SummaryTooLong {
            tokens,
            max: MAX_SUMMARY_TOKENS,
        });
    }
    Ok(())
}

/// Resolve one parsed pair to branch positions.
fn resolve(branch: &Branch, range: ParsedRange) -> Result<(usize, usize), PlanError> {
    let item = format!("{}–{}", range.start.id(), range.end.id());
    let start = resolve_ref(branch, &item, range.start)?;
    let end = resolve_ref(branch, &item, range.end)?;
    Ok((start.min(end), start.max(end)))
}

/// Resolve one target, naming the range, the id and where to look instead.
fn resolve_ref(branch: &Branch, item: &str, wanted: Target) -> Result<usize, PlanError> {
    if let Some(position) = branch.position(&wanted.id()) {
        return Ok(position);
    }
    let hint = match wanted {
        Target::Msg(value) => match (branch.nearest(value.0), branch.highest()) {
            (Some(nearest), Some(highest)) => format!(
                "refs are minted in order and never reused, and the ref space is sparse, so a \
                 number at or below the highest visible ref ({highest}) is not necessarily \
                 present. Nearest visible ref: {nearest}. Run acp_status and re-target only the \
                 refs it reports"
            ),
            _ => "this branch carries no addressable ref at all — nothing can be folded".to_string(),
        },
        // A fold line this branch does not serve: either the block was already
        // unfolded, or its own line is inside another block (then `decompress`
        // is the call, not `compress`) — both are refused by name, never
        // guessed at.
        Target::Block(_) => "no fold line with that id is served on this branch: a block whose own \
                            line another block covers has no line here (decompress its root first), \
                            and an expanded or retired block serves none either. Run acp_status \
                            and re-target the blocks it reports"
            .to_string(),
    };
    Err(PlanError::UnknownRef {
        item: item.to_string(),
        ref_id: wanted.id(),
        hint,
    })
}

/// `m00012–m00019` for the receipt and the notes.
fn range_label(branch: &Branch, start: usize, end: usize) -> String {
    format!("{}–{}", branch.entries[start].id, branch.entries[end].id)
}

// ---------------------------------------------------------------------
// The grammar
// ---------------------------------------------------------------------

/// One syntactic pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedRange {
    start: Target,
    end: Target,
}

/// One message ref: `m` plus exactly five digits (V0 decision 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MsgRef(u32);

impl fmt::Display for MsgRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "m{:05}", self.0)
    }
}

/// What a range names: a message row, or a served fold LINE (`bN`).
///
/// A fold line is a target of `compress` like any other served row (§2.4 D2a):
/// folding it means folding the whole subtree it stands in for. It is never a
/// message ref, so the two id spaces never order against each other — a pair
/// that mixes them is refused, not guessed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Msg(MsgRef),
    Block(BlockRef),
}

impl Target {
    /// The written id (`m00012`, `b3`).
    fn id(self) -> String {
        match self {
            Self::Msg(value) => value.to_string(),
            Self::Block(value) => value.to_string(),
        }
    }

    /// The (kind, ordinal) key the planner orders a pair by. Blocks and refs are
    /// never compared: [`parse_item`] refuses a mixed pair first.
    fn key(self) -> (u8, u32) {
        match self {
            Self::Msg(value) => (0, value.0),
            Self::Block(value) => (1, value.0),
        }
    }
}

/// One fold-line id: `b` plus its ordinal (`b1`, `b2`, …).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct BlockRef(u32);

impl fmt::Display for BlockRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "b{}", self.0)
    }
}

/// Read the whole request into ascending pairs, or refuse it.
fn parse_request(request: &str) -> Result<Vec<ParsedRange>, PlanError> {
    let trimmed = request.trim();
    if trimmed.is_empty() {
        return Err(PlanError::EmptyRequest);
    }
    let mut ranges = Vec::new();
    for item in trimmed.split([',', ';', '\n', '\r']) {
        if item.trim().is_empty() {
            // A trailing or doubled comma is not a range: ignore it rather
            // than refuse a batch that names nothing extra.
            continue;
        }
        ranges.push(parse_item(item)?);
    }
    if ranges.is_empty() {
        return Err(PlanError::EmptyRequest);
    }
    Ok(ranges)
}

/// Read one item: `mNNNNN`, or two refs around one accepted separator.
fn parse_item(raw: &str) -> Result<ParsedRange, PlanError> {
    let item = raw.trim();
    let syntax = |detail: Syntax| PlanError::Syntax {
        item: item.to_string(),
        detail,
    };
    let (start, rest) = read_ref(item).map_err(syntax)?;
    let rest = rest.trim_start();
    if rest.is_empty() {
        return Ok(ParsedRange { start, end: start });
    }
    let after = strip_separator(rest).ok_or_else(|| {
        syntax(Syntax::Separator {
            found: rest.chars().next().map_or_else(String::new, String::from),
        })
    })?;
    let after = after.trim_start();
    if after.is_empty() {
        return Err(syntax(Syntax::OpenRange {
            found: item.to_string(),
        }));
    }
    let (end, tail) = read_ref(after).map_err(syntax)?;
    if std::mem::discriminant(&start) != std::mem::discriminant(&end) {
        return Err(syntax(Syntax::MixedTargets {
            found: item.to_string(),
        }));
    }
    let tail = tail.trim();
    if !tail.is_empty() {
        return Err(syntax(Syntax::Trailing {
            found: tail.to_string(),
        }));
    }
    // The written direction is kept here: the planner swaps and notes it, so
    // the receipt can quote what the model actually wrote (list 2, #2).
    Ok(ParsedRange { start, end })
}

/// Read one ref and return it with the unconsumed tail.
fn read_ref(text: &str) -> Result<(Target, &str), Syntax> {
    let first = text.chars().next();
    match first {
        None => {
            return Err(Syntax::MissingStart {
                found: text.to_string(),
            })
        }
        Some(ch) if is_separator_start(ch) => {
            return Err(Syntax::MissingStart {
                found: text.to_string(),
            })
        }
        Some('b') => return read_block_ref(text),
        Some('m') => {}
        Some(_) => {
            return Err(Syntax::NotARef {
                found: token(text).to_string(),
            })
        }
    }
    let digits = token(text).get(1..).unwrap_or_default();
    let tail = &text[1 + digits.len()..];
    if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        let found = if digits.is_empty() {
            text.chars()
                .next()
                .map_or_else(|| text.to_string(), String::from)
        } else {
            token(text).to_string()
        };
        return Err(Syntax::NotARef { found });
    }
    if !(5..=7).contains(&digits.len()) {
        return Err(Syntax::RefWidth {
            found: token(text).to_string(),
        });
    }
    let value = digits.parse().map_err(|_| Syntax::RefWidth {
        found: token(text).to_string(),
    })?;
    Ok((Target::Msg(MsgRef(value)), tail))
}

/// `b` plus the block's ordinal, and the unconsumed tail.
///
/// The id comes from the served `<context-fold bN …>` line, so the width is not
/// fixed (`b1`, `b12`); what IS fixed is that the digits are plain ASCII and the
/// ordinal is not zero (no block is `b0`).
fn read_block_ref(text: &str) -> Result<(Target, &str), Syntax> {
    let token = token(text);
    let digits = token.strip_prefix('b').unwrap_or_default();
    let malformed = || Syntax::BlockRef {
        found: token.to_string(),
    };
    if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(malformed());
    }
    let value: u32 = digits.parse().map_err(|_| malformed())?;
    if value == 0 {
        return Err(malformed());
    }
    let tail = &text[token.len()..];
    Ok((Target::Block(BlockRef(value)), tail))
}

/// The leading alphanumeric run (the offending token for a receipt).
fn token(text: &str) -> &str {
    let end = text
        .find(|ch: char| !ch.is_ascii_alphanumeric())
        .unwrap_or(text.len());
    &text[..end]
}

/// Whether a character can open a separator (used to spot a missing ref).
fn is_separator_start(ch: char) -> bool {
    matches!(ch, '-' | '–' | '—' | '…' | '~' | '−' | '－' | '.')
}

/// Strip one accepted separator, longest first (so `...` never reads as `.`).
fn strip_separator(text: &str) -> Option<&str> {
    for separator in ["...", "..", "…", "–", "—", "−", "－", "-", "~"] {
        if let Some(rest) = text.strip_prefix(separator) {
            return Some(rest);
        }
    }
    // `to` is a word: it only binds when whitespace follows it.
    text.strip_prefix("to")
        .filter(|rest| rest.starts_with(char::is_whitespace))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unreadable_literal)]
    // Every case below is a line of the failure list in this module's doc
    // comment, not a case read off the implementation.

    use super::*;

    /// A branch of `m00001..` entries, all `tokens` big, plus covered ids.
    /// A message target, for the grammar cases: the ids here are all refs.
    fn msg(value: u32) -> Target {
        Target::Msg(MsgRef(value))
    }

    fn branch(count: u32, tokens: u32, covered: &[u32]) -> Branch {
        let entries = (1..=count)
            .map(|value| BranchEntry {
                id: format!("m{value:05}"),
                tokens,
            })
            .collect();
        let covered = covered.iter().map(|value| format!("m{value:05}")).collect();
        Branch::new(entries, covered)
    }

    /// A branch whose served rows include two FOLD LINES (`b1`, `b2`), each
    /// costing what a real fold line costs (`1 400` tokens), so a single one
    /// clears the coverage floor the way a folded subtree does.
    fn branch_with_fold_lines(count: u32, tokens: u32) -> Branch {
        let mut entries: Vec<BranchEntry> = (1..=count)
            .map(|value| BranchEntry {
                id: format!("m{value:05}"),
                tokens,
            })
            .collect();
        entries.insert(
            3,
            BranchEntry {
                id: "b1".to_string(),
                tokens: 1_400,
            },
        );
        entries.insert(
            9,
            BranchEntry {
                id: "b2".to_string(),
                tokens: 1_400,
            },
        );
        Branch::new(entries, HashSet::new())
    }

    fn fold(decision: Decision) -> Plan {
        match decision {
            Decision::Fold(plan) => plan,
            Decision::NothingToDo { notes } => panic!("expected a fold, got a no-op: {notes:?}"),
        }
    }

    // 1: empty and whitespace-only requests are refused, never panicked on.
    #[test]
    fn f01_empty_request() {
        let branch = branch(10, 100, &[]);
        for request in ["", "   ", "\n\t \r\n"] {
            assert_eq!(
                plan(&branch, request, 20),
                Err(PlanError::EmptyRequest),
                "request {request:?}"
            );
        }
    }

    // 2: anything that is not a ref is refused, quoted.
    #[test]
    fn f02_not_a_ref() {
        let branch = branch(10, 100, &[]);
        for (request, found) in [("hello", "hello"), ("foo bar", "foo")] {
            assert_eq!(
                plan(&branch, request, 20),
                Err(PlanError::Syntax {
                    item: request.to_string(),
                    detail: Syntax::NotARef {
                        found: found.to_string()
                    },
                })
            );
        }
    }

    // 3: a ref is exactly five digits; `m1` and `m000001` are refused.
    #[test]
    fn f03_ref_width() {
        let branch = branch(10, 100, &[]);
        for request in ["m1", "m0001", "m12345678"] {
            assert_eq!(
                plan(&branch, request, 20),
                Err(PlanError::Syntax {
                    item: request.to_string(),
                    detail: Syntax::RefWidth {
                        found: request.to_string()
                    },
                }),
                "request {request:?}"
            );
        }
    }

    // 4: `bN` is a fold TARGET (§2.4 D2a). It used to be refused as a message
    // ref; the refusal is now only for a MALFORMED id and for a pair that mixes
    // the two id spaces (which has no single reading).
    #[test]
    fn f04_block_id_is_a_fold_target() {
        let branch = branch_with_fold_lines(20, 200);
        // A served fold line is addressable by its block id, like any ref.
        let folded = fold(plan(&branch, "b1", 20).expect("a fold line is a target"));
        assert_eq!(folded.covered_ids, vec!["b1"]);
        assert_eq!(folded.ranges[0].start_ref, "b1");
        assert_eq!(folded.ranges[0].end_ref, "b1");
        // A pair of fold lines takes everything between them, the message rows
        // included (D2b), in branch order.
        let pair = fold(plan(&branch, "b1–b2", 20).expect("a pair of fold lines plans"));
        assert_eq!(pair.ranges.len(), 1);
        assert_eq!(pair.ranges[0].start_ref, "b1");
        assert_eq!(pair.ranges[0].end_ref, "b2");
        assert!(pair.covered_ids.contains(&"b1".to_string()));
        assert!(pair.covered_ids.contains(&"b2".to_string()));
        assert!(
            pair.covered_ids.len() > 2,
            "the message rows between the two lines fold too: {:?}",
            pair.covered_ids
        );
        // Written descending: normalised and noted, never refused.
        let reversed = fold(plan(&branch, "b2–b1", 20).expect("normalised"));
        assert_eq!(reversed.ranges[0].start_ref, "b1");
        assert_eq!(reversed.ranges[0].end_ref, "b2");
        assert!(matches!(reversed.notes[0], Note::Reversed { .. }));
        // Mixing the two id spaces has no reading.
        assert_eq!(
            plan(&branch, "b1–m00012", 20),
            Err(PlanError::Syntax {
                item: "b1–m00012".to_string(),
                detail: Syntax::MixedTargets {
                    found: "b1–m00012".to_string()
                },
            })
        );
        // A malformed fold-line id is still a syntax error, quoted.
        for bad in ["b", "b0", "bX", "b-1"] {
            assert_eq!(
                plan(&branch, bad, 20),
                Err(PlanError::Syntax {
                    item: bad.to_string(),
                    detail: Syntax::BlockRef {
                        found: bad
                            .split(['\u{2013}', '-'])
                            .next()
                            .unwrap_or(bad)
                            .to_string()
                    },
                }),
                "request {bad:?}"
            );
        }
        // A well-formed id this branch does not serve is an UNKNOWN target
        // naming itself (a covered block's line, an expanded one, a typo).
        let error = plan(&branch, "b7", 20).expect_err("not on this branch");
        match error {
            PlanError::UnknownRef { ref_id, hint, .. } => {
                assert_eq!(ref_id, "b7");
                assert!(hint.contains("acp_status"), "{hint}");
            }
            other => panic!("expected an unknown-target refusal, got {other:?}"),
        }
    }

    // 5: a stray character inside a ref is never salvaged.
    #[test]
    fn f05_stray_character_in_ref() {
        let branch = branch(10, 100, &[]);
        assert_eq!(
            plan(&branch, "m12x", 20),
            Err(PlanError::Syntax {
                item: "m12x".to_string(),
                detail: Syntax::NotARef {
                    found: "m12x".to_string()
                },
            })
        );
    }

    // 6: refs are lowercase by contract.
    #[test]
    fn f06_uppercase_ref() {
        let branch = branch(10, 100, &[]);
        assert_eq!(
            plan(&branch, "M00012", 20),
            Err(PlanError::Syntax {
                item: "M00012".to_string(),
                detail: Syntax::NotARef {
                    found: "M00012".to_string()
                },
            })
        );
    }

    // 7: a dangling separator is an open range.
    #[test]
    fn f07_open_range() {
        let branch = branch(10, 100, &[]);
        assert_eq!(
            plan(&branch, "m00012-", 20),
            Err(PlanError::Syntax {
                item: "m00012-".to_string(),
                detail: Syntax::OpenRange {
                    found: "m00012-".to_string()
                },
            })
        );
    }

    // 8: a leading separator means the start ref is missing.
    #[test]
    fn f08_missing_start() {
        let branch = branch(10, 100, &[]);
        assert_eq!(
            plan(&branch, "-m00012", 20),
            Err(PlanError::Syntax {
                item: "-m00012".to_string(),
                detail: Syntax::MissingStart {
                    found: "-m00012".to_string()
                },
            })
        );
    }

    // 9: an unrecognised separator is refused by name, never narrowed to the
    // first ref (reference list 1, #18).
    #[test]
    fn f09_unrecognised_separator() {
        let branch = branch(30, 100, &[]);
        let error = plan(&branch, "m00012 > m00019", 20).expect_err("refused");
        match error {
            PlanError::Syntax {
                item,
                detail: Syntax::Separator { found },
            } => {
                assert_eq!(item, "m00012 > m00019");
                assert_eq!(found, ">");
            }
            other => panic!("expected a separator refusal, got {other:?}"),
        }
        // `to` only binds as a word: glued on, the token is not a ref pair
        // and is refused — never read as the single ref m00012.
        assert!(matches!(
            plan(&branch, "m00012tom00019", 20),
            Err(PlanError::Syntax { .. })
        ));
    }

    // 10: every accepted separator resolves the same pair.
    #[test]
    fn f10_accepted_separators() {
        for separator in ["-", "–", "—", "…", "~", "..", "...", "−", "－"] {
            let request = format!("m00012{separator}m00019");
            let parsed = parse_request(&request).expect("accepted");
            assert_eq!(parsed.len(), 1, "separator {separator:?}");
            assert_eq!(
                parsed[0],
                ParsedRange {
                    start: msg(12),
                    end: msg(19),
                }
            );
        }
        let parsed = parse_request("m00012 to m00019").expect("to is a word");
        assert_eq!(parsed[0].start, msg(12));
        assert_eq!(parsed[0].end, msg(19));
    }

    // 11: spaces around refs, separators and items are irrelevant.
    #[test]
    fn f11_spaces_are_ignored() {
        let parsed = parse_request("  m00012  –  m00019 ,  m00024  ").expect("accepted");
        assert_eq!(parsed.len(), 2);
        assert_eq!(
            parsed[0],
            ParsedRange {
                start: msg(12),
                end: msg(19),
            }
        );
        assert_eq!(
            parsed[1],
            ParsedRange {
                start: msg(24),
                end: msg(24),
            }
        );
    }

    // 12: a topic after the refs is stray text, not part of the range.
    #[test]
    fn f12_trailing_topic() {
        let branch = branch(30, 100, &[]);
        assert_eq!(
            plan(&branch, "m00012–m00019 topic", 20),
            Err(PlanError::Syntax {
                item: "m00012–m00019 topic".to_string(),
                detail: Syntax::Trailing {
                    found: "topic".to_string()
                },
            })
        );
    }

    // 13: a single ref is a legal one-entry range.
    #[test]
    fn f13_single_ref_range() {
        let parsed = parse_request("m00024").expect("accepted");
        assert_eq!(
            parsed,
            vec![ParsedRange {
                start: msg(24),
                end: msg(24),
            }]
        );
    }

    // 14: an overlapping range is skipped with a note; the earlier one wins
    // (reference list 2, #8).
    #[test]
    fn f14_overlap_earlier_wins() {
        let branch = branch(40, 200, &[]);
        let plan = fold(plan(&branch, "m00012–m00020, m00015–m00030", 100).expect("planned"));
        assert_eq!(plan.covered_ids.first().map(String::as_str), Some("m00012"));
        assert_eq!(plan.covered_ids.last().map(String::as_str), Some("m00020"));
        assert_eq!(plan.ranges.len(), 1);
        assert!(plan.notes.iter().any(|note| *note
            == Note::OverlapsEarlier {
                range: "m00015–m00030".to_string(),
                earlier: "m00012–m00020".to_string(),
            }));
    }

    // 15: a reversed range is swapped and noted, never refused (list 2, #2).
    #[test]
    fn f15_reversed_range() {
        let branch = branch(40, 200, &[]);
        let plan = fold(plan(&branch, "m00020–m00012", 100).expect("planned"));
        assert_eq!(plan.covered_ids.first().map(String::as_str), Some("m00012"));
        assert_eq!(plan.covered_ids.last().map(String::as_str), Some("m00020"));
        assert_eq!(plan.ranges[0].start_ref, "m00012");
        assert_eq!(plan.ranges[0].end_ref, "m00020");
        assert_eq!(
            plan.notes[0],
            Note::Reversed {
                given: "m00020→m00012".to_string(),
                normalized: "m00012–m00020".to_string(),
            }
        );
        assert_eq!(
            plan.notes[0].message(),
            "note: refs were given reversed (m00020→m00012), normalized to m00012–m00020"
        );
    }

    // 16: 10 000 ranges parse linearly, no lookahead blow-up.
    #[test]
    fn f16_ten_thousand_ranges() {
        use std::fmt::Write as _;
        let mut request = String::with_capacity(10_000 * 12);
        for index in 0..10_000u32 {
            if index > 0 {
                request.push(',');
            }
            write!(request, "m{:05}–m{:05}", index + 1, index + 1).expect("write");
        }
        let parsed = parse_request(&request).expect("accepted");
        assert_eq!(parsed.len(), 10_000);
    }

    // 17: one unknown ref rejects the WHOLE batch, naming range and ref.
    #[test]
    fn f17_unknown_ref_rejects_the_batch() {
        let branch = branch(20, 200, &[]);
        let error = plan(&branch, "m00012–m00019, m00015–m00090", 100).expect_err("refused");
        match &error {
            PlanError::UnknownRef { item, ref_id, hint } => {
                assert_eq!(item, "m00015–m00090");
                assert_eq!(ref_id, "m00090");
                assert!(hint.contains("m00020"), "highest ref named: {hint}");
                assert!(hint.contains("Nearest visible ref: m00020"), "{hint}");
            }
            other => panic!("expected an unknown-ref refusal, got {other:?}"),
        }
        // Nothing was planned: the refusal is the whole answer. A ref past
        // this branch's refs (six digits, m000100) is WELL FORMED — a session
        // may outgrow 99 999 rows — so it is refused as unknown, and an
        // eight-digit width is the malformed one.
        assert!(matches!(
            plan(&branch, "m00001–m000100", 100),
            Err(PlanError::UnknownRef { .. })
        ));
        assert!(matches!(
            plan(&branch, "m00001–m12345678", 100),
            Err(PlanError::Syntax {
                detail: Syntax::RefWidth { .. },
                ..
            })
        ));
        assert_eq!(
            plan(&branch, "m00001–m00099", 100),
            Err(PlanError::UnknownRef {
                item: "m00001–m00099".to_string(),
                ref_id: "m00099".to_string(),
                hint: "refs are minted in order and never reused, and the ref space is sparse, so \
                       a number at or below the highest visible ref (m00020) is not necessarily \
                       present. Nearest visible ref: m00020. Run acp_status and re-target only \
                       the refs it reports"
                    .to_string(),
            })
        );
    }

    // 18: a pure resubmission is a success no-op with the "do not resend"
    // receipt (list 2, #9; refinement D).
    #[test]
    fn f18_pure_resubmission_is_a_noop() {
        let covered: Vec<u32> = (12..=19).collect();
        let branch = branch(40, 200, &covered);
        let notes = match plan(&branch, "m00012–m00019", 100).expect("no-op is a success") {
            Decision::NothingToDo { notes } => notes,
            Decision::Fold(folded) => panic!("expected a no-op, got {folded:?}"),
        };
        assert_eq!(
            notes,
            vec![Note::AlreadyFolded {
                range: "m00012–m00019".to_string(),
                fresh: 0,
            }]
        );
        assert_eq!(
            notes[0].message(),
            "Range m00012–m00019 folded nothing — every message in it is already covered by an \
             active block. Nothing failed and nothing needed redoing; do not resend this range."
        );
        assert!(NOTHING_TO_DO.contains("do not resend these ranges"));
    }

    // 19: a mixed batch folds the fresh part and notes what stayed.
    #[test]
    fn f19_mixed_batch_folds_the_fresh_part() {
        let branch = branch(40, 200, &[14]);
        let plan = fold(plan(&branch, "m00012–m00019", 100).expect("planned"));
        assert_eq!(plan.covered_ids.len(), 7);
        assert!(!plan.covered_ids.iter().any(|id| id == "m00014"));
        assert_eq!(plan.ranges[0].tokens, 1400);
        assert!(plan.notes.contains(&Note::AlreadyFolded {
            range: "m00012–m00019".to_string(),
            fresh: 7,
        }));
    }

    // 20: the summary floor and cap judge the TOTAL of the batch
    // (list 3, #14; refinement B).
    #[test]
    fn f20_summary_gates_judge_the_batch_total() {
        let branch = branch(40, 200, &[]);
        assert_eq!(
            plan(&branch, "m00012–m00019", 0),
            Err(PlanError::SummaryEmpty)
        );
        assert_eq!(
            plan(&branch, "m00012–m00019", 5),
            Err(PlanError::SummaryTooShort {
                tokens: 5,
                ranges: 1,
                min: 12,
            })
        );
        assert_eq!(
            plan(&branch, "m00012–m00019", 5_001),
            Err(PlanError::SummaryTooLong {
                tokens: 5_001,
                max: 5_000,
            })
        );
        // A trivial range beside a large one does not kill the batch: the
        // floor sees the total summary, not one range's share.
        let plan =
            fold(plan(&branch, "m00012–m00019, m00024", MIN_SUMMARY_TOKENS).expect("planned"));
        assert_eq!(plan.ranges.len(), 2);
        assert_eq!(plan.summary_tokens, MIN_SUMMARY_TOKENS);
    }

    // 21: coverage under the floor is refused.
    #[test]
    fn f21_coverage_floor() {
        let branch = branch(40, 100, &[]);
        assert_eq!(
            plan(&branch, "m00012–m00019", 20),
            Err(PlanError::TooSmall {
                tokens: 800,
                ranges: 1,
                min: MIN_COVERAGE_TOKENS,
            })
        );
    }

    // 22: no net shrink is refused before any commit (decision 6).
    #[test]
    fn f22_no_net_gain() {
        let branch = branch(40, 200, &[]);
        assert_eq!(
            plan(&branch, "m00012–m00019", 1_600),
            Err(PlanError::NoNetGain {
                covered: 1_600,
                summary: 1_600,
            })
        );
        assert_eq!(
            plan(&branch, "m00012–m00019", 1_700),
            Err(PlanError::NoNetGain {
                covered: 1_600,
                summary: 1_700,
            })
        );
    }

    // 23: holes between ranges fold exactly the refs named.
    #[test]
    fn f23_holes_are_free() {
        let branch = branch(40, 200, &[]);
        let plan =
            fold(plan(&branch, "m00012–m00014, m00020–m00022, m00030", 100).expect("planned"));
        assert_eq!(
            plan.covered_ids,
            vec!["m00012", "m00013", "m00014", "m00020", "m00021", "m00022", "m00030"]
        );
        assert_eq!(plan.ranges.len(), 3);
        assert_eq!(plan.covered_tokens, 1_400);
    }

    // 24: an empty branch refuses honestly, never panics.
    #[test]
    fn f24_empty_branch() {
        let branch = branch(0, 0, &[]);
        assert_eq!(
            plan(&branch, "m00001", 20),
            Err(PlanError::UnknownRef {
                item: "m00001–m00001".to_string(),
                ref_id: "m00001".to_string(),
                hint: "this branch carries no addressable ref at all — nothing can be folded"
                    .to_string(),
            })
        );
    }
}
