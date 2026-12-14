//! Session entry parsing, migration, context reconstruction, and tree.
pub mod discovery;
pub mod manager;
pub mod manager_ext;
pub mod window;
mod window_cache;

// Test-only: capture the events a lossy path logs, so a test can assert the
// loss is named and not only counted (`session/trace_capture.rs`).
#[cfg(test)]
pub(crate) mod trace_capture;

use std::collections::{HashMap, HashSet};

use uh_types::session::{
    AgentMessage, CompactionSummaryMessage, CustomMessage, CustomMessageEntry, FileEntry,
};
use uh_types::JsonMap;

/// Current on-disk session format version.
pub const CURRENT_SESSION_VERSION: u32 = 3;

/// Entry types that can represent user intent (vs. daemon bookkeeping).
pub const CONTENT_ENTRY_TYPES: [&str; 7] = [
    "message",
    "custom_message",
    "custom",
    "model_change",
    "thinking_level_change",
    "service_tier_change",
    "compaction",
];

/// The wire `type` tag of a row: the classification the append log names and
/// the content test matches on. A pure function of the shared row enum, kept
/// beside [`CONTENT_ENTRY_TYPES`] so the writer's append path does not reach
/// into the query extension that also reads it.
#[must_use]
pub(crate) fn entry_type(entry: &FileEntry) -> &'static str {
    match entry {
        FileEntry::Header { .. } => "session",
        FileEntry::Message { .. } => "message",
        FileEntry::ThinkingLevelChange { .. } => "thinking_level_change",
        FileEntry::ServiceTierChange { .. } => "service_tier_change",
        FileEntry::ModelChange { .. } => "model_change",
        FileEntry::Compaction { .. } => "compaction",
        FileEntry::Custom { .. } => "custom",
        FileEntry::CustomMessage { .. } => "custom_message",
        FileEntry::GitState { .. } => "git_state",
        FileEntry::Unknown { .. } => "unknown",
    }
}

/// ISO-8601 timestamp -> unix milliseconds (best effort, UTC assumed).
#[must_use]
pub fn timestamp_to_millis(timestamp: &str) -> u64 {
    // Accept common forms: with/without fractional seconds and Z/offset.
    timeparse(timestamp).unwrap_or(0)
}

fn timeparse(timestamp: &str) -> Option<u64> {
    // Minimal ISO-8601 parser for the formats the product writes:
    // YYYY-MM-DDTHH:MM:SS(.fff)?(Z|+HH:MM|+HHMM)?
    let bytes = timestamp.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |from: usize, to: usize| -> Option<i64> {
        std::str::from_utf8(&bytes[from..to]).ok()?.parse().ok()
    };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // days from civil epoch
    let days = civil_days(year, month, day)?;
    let mut millis = ((days * 86_400) + hour * 3_600 + minute * 60 + second) * 1_000;
    let mut rest = &timestamp[19..];
    if rest.starts_with('.') {
        let fraction_end = rest[1..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(rest.len(), |idx| idx + 1);
        let fraction = &rest[1..fraction_end];
        let millis_part: u64 = fraction
            .chars()
            .take(3)
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        millis += millis_part as i64;
        rest = &rest[fraction_end..];
    }
    if let Some(offset) = rest.strip_prefix('+') {
        let (h, m) = parse_offset(offset)?;
        millis -= h * 3_600_000 + m * 60_000;
    } else if let Some(offset) = rest.strip_prefix('-') {
        let (h, m) = parse_offset(offset)?;
        millis += h * 3_600_000 + m * 60_000;
    }
    Some(millis.max(0) as u64)
}

fn parse_offset(offset: &str) -> Option<(i64, i64)> {
    let offset = offset.trim_end_matches('Z').trim_end_matches('Z');
    let offset = offset.trim();
    if offset.is_empty() {
        return Some((0, 0));
    }
    let (h, m) = offset.split_once(':').unwrap_or((offset, "0"));
    Some((h.parse().ok()?, m.parse().ok()?))
}

fn civil_days(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// One line the load could not read as a session row.
///
/// Dropping such a line is not a cosmetic loss: the row it held is gone from
/// the tree, so its children keep a `parent_id` no entry answers and the
/// branch walk stops there (see [`BrokenParent`]). Naming the skipped line is
/// therefore the difference between a named, recoverable incident and a
/// session that silently serves less than it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedLine {
    /// 1-based line number in the file body.
    pub line: usize,
    /// The entry id the raw bytes still name, when they carry one.
    pub entry_id: Option<String>,
    /// Length of the skipped line, in bytes.
    pub bytes: usize,
}

impl SkippedLine {
    /// `line 12 (abc12345, 84 bytes)` — the one shape the load log and the
    /// repair log use, so a skipped row is always named when it can be.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "line {} ({}, {} bytes)",
            self.line,
            self.entry_id.as_deref().unwrap_or("<no id>"),
            self.bytes
        )
    }
}

/// The entry id a raw row's bytes still name, when they carry one.
///
/// A torn or zero-filled line has no JSON to parse, but its leading bytes
/// usually still hold `"id":"..."` — which is the only handle an operator has
/// on the row that just left the tree. Deliberately lenient (whitespace around
/// the value is accepted); an id never contains a quote or an escape.
#[must_use]
pub(crate) fn entry_id_in_raw_line(line: &str) -> Option<&str> {
    let mut rest = line;
    loop {
        let (_, after_key) = rest.split_once("\"id\"")?;
        let after_key = after_key.trim_start();
        let after_colon = after_key.strip_prefix(':').map(str::trim_start);
        if let Some(after_colon) = after_colon {
            if let Some(after_quote) = after_colon.strip_prefix('"') {
                let (id, _) = after_quote.split_once('"')?;
                return (!id.is_empty()).then_some(id);
            }
        }
        rest = after_key;
    }
}

/// Parse a session file body into entries, also naming every line that could
/// not be read.
///
/// The caller that loads a durable file wants the second half: a skipped line
/// is a hole in the parent chain, and the walk that follows has to be able to
/// say which row it lost instead of serving a quietly shorter context.
#[must_use]
pub fn parse_session_entries_reporting(content: &str) -> (Vec<FileEntry>, Vec<SkippedLine>) {
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    for (index, line) in content.trim().lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<FileEntry>(line) {
            Ok(entry) => entries.push(entry),
            Err(_) => skipped.push(SkippedLine {
                line: index + 1,
                entry_id: entry_id_in_raw_line(line).map(str::to_owned),
                bytes: line.len(),
            }),
        }
    }
    (entries, skipped)
}

/// Parse a session file body into entries; malformed lines are skipped.
///
/// This is [`parse_session_entries_reporting`] with the report dropped: use
/// that form wherever the skip has to be named.
#[must_use]
pub fn parse_session_entries(content: &str) -> Vec<FileEntry> {
    parse_session_entries_reporting(content).0
}

/// `customType` of the entry-ordinal watermark row (see
/// [`seq_watermark_through`] and `SessionManager::next_base`).
///
/// Design from billion-context (MIT, github.com/ranxianglei/billion-context
/// @935d3ae), extended: the ref is a persisted ordinal, so the ordinal the
/// writer already spent has to survive a crash repair that drops the rows
/// carrying it — otherwise a resumed session re-issues a ref the file (or a
/// summary quoting it) already used.
pub const SEQ_WATERMARK: &str = "seq_watermark";

/// The ordinal high-water mark a [`SEQ_WATERMARK`] row claims: every entry
/// ordinal up to and including it was handed out by a writer, whether or not
/// the row that carried that ordinal still parses after crash repair.
#[must_use]
pub fn seq_watermark_through(entry: &FileEntry) -> Option<u64> {
    let FileEntry::Custom { payload, .. } = entry else {
        return None;
    };
    if payload.custom_type != SEQ_WATERMARK {
        return None;
    }
    payload.data.as_ref()?.get("through")?.as_u64()
}

/// The longest session id this build adopts from a header. A `UUIDv7` is 36
/// bytes; the ceiling leaves room for a human-chosen id and stays far from any
/// filesystem name limit.
pub const MAX_SESSION_ID_LEN: usize = 128;

/// Refuse a session id that is not a plain directory-name component.
///
/// The id read from a session header is not just a label: it names the session
/// file on resume and, through `get_session_artifact_dir`, the directory every
/// session artifact is written into (`session-artifacts/<id>/plan.md`). An id
/// such as `../../..` therefore turns `plan.md` into a write outside the
/// artifact tree — the header is attacker-supplied whenever a session file
/// arrives from elsewhere, so the id is validated once, at adoption, exactly
/// like the format ([`validate_entry_refs`]), and the session is refused with
/// the same actionable message rather than loaded.
///
/// # Errors
///
/// Returns the human-readable refusal naming the offending id: empty, longer
/// than [`MAX_SESSION_ID_LEN`], `.`/`..`, or holding anything but ASCII
/// alphanumerics, `-`, `_` and `.` (which excludes `/`, `\\`, a NUL and every
/// path separator or traversal segment).
pub fn validate_session_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err(concat!(
            "the session header carries an empty id, which names no session directory ",
            "(fix the id in the session file's header, or delete the file and start a new ",
            "session)"
        )
        .to_string());
    }
    if id.len() > MAX_SESSION_ID_LEN {
        return Err(format!(
            "session id is {} bytes, over the {MAX_SESSION_ID_LEN}-byte limit \
             (fix the id in the session file's header, or delete the file and start a new \
             session)",
            id.len()
        ));
    }
    if id == "." || id == ".." {
        return Err(format!(
            "session id {id:?} is a path segment, not a directory name: it would write the \
             session's artifacts outside session-artifacts/ (fix the id in the session \
             file's header, or delete the file and start a new session)"
        ));
    }
    if let Some(bad) = id.chars().find(|character| {
        !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.'))
    }) {
        return Err(format!(
            "session id {id:?} holds {bad:?}, which a directory name may not: an id is \
             limited to ASCII letters, digits, '-', '_' and '.' so it can never leave \
             session-artifacts/ (fix the id in the session file's header, or delete the \
             file and start a new session)"
        ));
    }
    Ok(())
}

/// Refuse a session this build cannot read: an older format, or rows that
/// predate the entry-ref format.
///
/// Design from billion-context (MIT, github.com/ranxianglei/billion-context
/// @935d3ae): the ref is persisted with the row, so coverage and annotation
/// survive every rebuild. This build keeps no compatibility with the
/// pre-ref format.
///
/// Every non-header row carries a persisted `seq` (the `mNNNNN` ref a
/// compression block covers and the rebuild annotates). There is no
/// migration: a session written before the ref format, or one hand-edited
/// into missing one, is refused with the offending entry id so the operator
/// can delete it and start again — never silently loaded with invented refs.
///
/// # Errors
///
/// Returns the human-readable refusal: the format version when the file is
/// older than [`CURRENT_SESSION_VERSION`], otherwise the id of the first entry
/// without a `seq`, and the first content entry whose `seq` an earlier content row
/// already used (naming its ref). The `custom/seq_watermark` row is exempt:
/// it spends a chunk's high ordinal as bookkeeping, so a reservation retried
/// after a failed `fsync` may legitimately leave it on disk twice.
pub fn validate_entry_refs(entries: &[FileEntry]) -> Result<(), String> {
    // A file written by an older format is refused exactly like a pre-ref one:
    // this build reads one schema, and it never rewrites a session it does not
    // fully model. v1 carries no header version at all, v2 still names the
    // `hookMessage` role; both are "delete the file and start a new session".
    // No header means no claim about the format: an empty or truncated file is
    // the caller's "empty or invalid" case, not an old one.
    let header_version = entries.iter().find_map(|entry| match entry {
        FileEntry::Header { header } => Some(header.version.unwrap_or(1)),
        _ => None,
    });
    if let Some(version) = header_version.filter(|version| *version < CURRENT_SESSION_VERSION) {
        return Err(format!(
            "session format v{version}: this build writes and reads v{CURRENT_SESSION_VERSION} \
             only, and an older session is never rewritten in place (delete the session file \
             and start a new session)"
        ));
    }
    let mut seen: HashSet<u64> = HashSet::with_capacity(entries.len());
    for entry in entries {
        if matches!(entry, FileEntry::Header { .. }) {
            continue;
        }
        let Some(seq) = entry.seq() else {
            let id = entry.id().unwrap_or("<no id>");
            return Err(format!(
                "session entry {id} has no seq: this session was written before the \
                 mNNNNN entry-ref format and this build does not load older sessions \
                 (delete the session file and start a new session)"
            ));
        };
        // A crafted ordinal past the ref space would overflow the `seq + 1`
        // seeding on load and renders a ref no tool can target: refuse it
        // here, with the same delete-and-restart remedy.
        if seq > uh_types::session::MAX_ENTRY_SEQ {
            let id = entry.id().unwrap_or("<no id>");
            return Err(format!(
                "session entry {id} carries seq {seq}, past the last addressable ordinal \
                 m{:05} (delete the session file and start a new session)",
                uh_types::session::MAX_ENTRY_SEQ
            ));
        }
        // A `seq_watermark` row is bookkeeping, not content: it is not
        // addressable by a ref, and a reservation retried after a failed fsync
        // (`append_seq_reservation`) can leave the same row on disk twice.
        // Refusing it would brick a session the writer itself produced.
        if seq_watermark_through(entry).is_some() {
            continue;
        }
        if !seen.insert(seq) {
            let id = entry.id().unwrap_or("<no id>");
            return Err(format!(
                "session entry {id} repeats the entry ref {}: two content rows carry the \
                 same seq, so every ref of that ordinal is ambiguous (a decompress would \
                 serve one of them, silently). This build refuses such a session; repair \
                 the file by giving the duplicate row its own seq, or delete the session \
                 and start a new one",
                uh_types::session::entry_ref(seq)
            ));
        }
    }
    Ok(())
}

/// Reconstructed conversation state at a leaf.
#[derive(Debug, Clone)]
pub struct SessionContext {
    /// The model-visible messages, in served order.
    pub messages: Vec<AgentMessage>,
    /// The identity of every message above: `rows[i]` names the served row
    /// `messages[i]` came from. The two vectors are produced by ONE walk and
    /// always have the same length and the same order, so a ref can never
    /// drift by one row against the message it names.
    ///
    /// This is the single addressable space of the session: the `<acp>` tags,
    /// the tool-result pointers and the `compress` index space all consume it
    /// (see [`ContextRow`]). Nothing renumbers per request: `reference` is the
    /// row's persisted `seq`, so the same session state renders the same refs
    /// before and after a restart.
    pub rows: Vec<ContextRow>,
    /// The rows an ACTIVE block hides from the served view, in branch order.
    ///
    /// They are not served (so they are not in [`Self::rows`] and cannot drift
    /// its pairing), but they keep their persisted ref and they stay
    /// addressable: `compress` resolves its ranges against the served rows
    /// **plus** these, which is what lets a resubmitted range be the documented
    /// success no-op (`Nothing failed and nothing needed redoing`) and a range
    /// straddling a block be refused by block name instead of reported as an
    /// unknown ref.
    pub folded: Vec<FoldedRow>,
    /// Every entry id on the branch walk this context was built from, whatever
    /// it renders: the served rows, the masked ones, and the rows that render
    /// nothing at all (a block row, a settings change).
    ///
    /// It is [`Self::branch_entry_ids`]'s third source, and it exists for one
    /// question the two rendered lists cannot answer: does the branch HOLD a
    /// row? A covered row that renders nothing is retained by the branch but
    /// reaches neither [`Self::rows`] nor [`Self::folded`], so without it
    /// `decompress` declared a block nested under another one "off the branch"
    /// and left it unfolded with no transition to write.
    ///
    /// It is the walk of the BRANCH, not of the file: a row the load did not
    /// walk (a rewound leaf) is not here, which is what keeps a transition
    /// written on an abandoned branch from applying to this one. A context
    /// assembled by hand leaves it empty, which is the "rendered rows only"
    /// domain such a fixture describes.
    pub branch: HashSet<String>,
    pub thinking_level: String,
    pub service_tier: Option<uh_types::ai::ServiceTier>,
    pub model: Option<(String, String)>,
}

/// One row hidden from the served view by an active compression block.
#[derive(Debug, Clone)]
pub struct FoldedRow {
    /// The row's persisted ref, `mNNNNN` (same shape as [`ContextRow`]).
    pub reference: Option<String>,
    /// Entry id of the row (what a block's `coverage` names).
    pub entry_id: String,
    /// The block whose coverage hides this row.
    pub block_id: String,
    /// The message the row would serve if it were visible.
    pub message: AgentMessage,
    /// Where the row sits in the branch walk (the same ordinal a served
    /// [`ContextRow`] carries), so a caller can merge the two lists back into
    /// branch order without walking the session again.
    pub position: usize,
}
/// One served row of the model context: its stable ref, the entry id it came
/// from, and where its message sits in [`SessionContext::messages`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextRow {
    /// The persisted `seq` as `mNNNNN`, or `None` for a row that is not a
    /// session entry: the compaction boundary summary and the inline
    /// `<context-fold>` line are renderings, and folding them again would
    /// mean folding a summary into itself.
    pub reference: Option<String>,
    /// Entry id of the row (the block row's own id for a fold line).
    pub entry_id: String,
    /// Index of this row's message in [`SessionContext::messages`].
    pub message_index: usize,
    /// Ordinal of this row in the branch walk (root-first). A row hidden by an
    /// active block keeps its ordinal in [`FoldedRow::position`], so the two
    /// lists interleave back into journal order.
    pub position: usize,
}

impl SessionContext {
    /// **The** domain of "on the branch": the entry ids this branch renders —
    /// the rows it serves **plus** the rows an active block masks.
    ///
    /// Every judgement about a block's coverage is made on this set, and only
    /// on it: the rebuild decides what to mask with it, and `decompress` decides
    /// whether unmasking would change what the branch serves with it (its
    /// `branch_ids` is this same set). Two domains for one notion is what made a
    /// block straddling a base-compaction boundary permanently unfoldable: the
    /// rebuild counted rows the branch no longer serves, `decompress` did not.
    ///
    /// Three sources, because a retained row can be rendered, hidden **and**
    /// addressed, or neither:
    ///
    /// - the served rows ([`Self::rows`]);
    /// - the rows an active block hides that still render a message
    ///   ([`Self::folded`], what `compress` ranges resolve against);
    /// - the rows the branch holds that render nothing at all
    ///   ([`Self::branch`]): a covered block row, a covered settings change.
    ///   They are retained and visible to the journal, but the two lists above
    ///   drop them, so they used to fall out of the domain and a block nesting
    ///   another was told its coverage had left the branch.
    #[must_use]
    pub fn branch_entry_ids(&self) -> HashSet<&str> {
        self.rows
            .iter()
            .map(|row| row.entry_id.as_str())
            .chain(self.folded.iter().map(|row| row.entry_id.as_str()))
            .chain(self.branch.iter().map(String::as_str))
            .collect()
    }

    /// The message index of the LAST `<context-fold …>` line this branch
    /// serves (`None` when it serves no fold).
    ///
    /// The context estimate anchors on the last assistant usage; a fold line
    /// built after that anchor was measured is invisible to the anchor (the
    /// masked rows it replaced were already inside the measured prompt), so the
    /// status has to know whether the anchor precedes it.
    #[must_use]
    pub fn last_fold_message_index(&self) -> Option<usize> {
        self.rows
            .iter()
            .filter(|row| row.reference.is_none())
            .filter_map(|row| {
                let message = self.messages.get(row.message_index)?;
                matches!(
                    message,
                    AgentMessage::Custom(custom)
                        if custom.custom_type == crate::context::CONTEXT_FOLD
                )
                .then_some(row.message_index)
            })
            .max()
    }

    /// The `(ref, message)` couples of the served context, in model order:
    /// exactly what the boundary pass annotates.
    pub fn refs_and_messages(&self) -> impl Iterator<Item = (Option<&str>, &AgentMessage)> + '_ {
        self.rows
            .iter()
            .map(|row| (row.reference.as_deref(), &self.messages[row.message_index]))
    }
}

/// The masking state of one served branch: which rows an active block hides,
/// and the one inline line each active block serves at its own position.
struct BlockMasks {
    /// Covered entry id -> the block that covers it.
    covered: HashMap<String, String>,
    folds: HashMap<String, String>,
}

impl BlockMasks {
    /// No masking: no block journal, or a journal this build refuses to fold.
    fn none() -> Self {
        Self {
            covered: HashMap::new(),
            folds: HashMap::new(),
        }
    }

    /// Fold the journal of `entries` onto the branch that renders `served`
    /// (the entry ids of its served rows plus the rows a block masks).
    ///
    /// A block is served — one fold line at its own row's position — as soon as
    /// it is active and anchored on the branch, and it masks exactly the covered
    /// rows the branch holds ([`Block::masked_on`]). The header names those and
    /// nothing else, so a block that lost a covered row to a rewind, a fork cut
    /// or a crash repair keeps serving its summary instead of going inert.
    ///
    /// A journal the fold refuses (duplicated block id, two active blocks of the
    /// branch covering one entry) is not folded at all: the rebuild then serves
    /// the **unmasked** context (every original visible, a louder but never
    /// lossy rendering) and logs the refusal, because a served context is by
    /// contract infallible.
    fn for_branch(
        entries: &[FileEntry],
        served: &HashSet<&str>,
        by_id: &HashMap<&str, usize>,
    ) -> Self {
        let journal = match crate::context::BlockJournal::scan_on_branch(entries, served) {
            Ok(journal) => journal,
            Err(error) => {
                tracing::error!(
                    event = "session_block_journal_invalid",
                    block_id = %error.block_id,
                    "{error}: serving the context unmasked"
                );
                return Self::none();
            }
        };
        if journal.is_empty() {
            return Self::none();
        }
        // The rebuild's own id index (entry id -> row) is the one this pass
        // resolves coverage with; it used to build a second, identical map.
        let mut masks = Self::none();
        // Every CLAIMING block, not only the served ones: a block whose own
        // line another block covers still owns the ranks it covers — they must
        // stay masked (the parent's summary stands in for them, §2.6) and they
        // are attributed to the block whose fold line the model can see, so no
        // refusal ever names a block with no line on the branch.
        let claiming: Vec<&crate::context::Block> = journal
            .blocks()
            .iter()
            .filter(|block| block.claims_on(served))
            .collect();
        for block in claiming {
            // One walk of the SUBTREE, not two: the ranks a covered child
            // stands in for have to be masked AND named by the header (§2.6).
            // A header built from `masked_on` alone named only the parent's own
            // ranks, so a rank the child hides looked unfolded to the model —
            // the one omission that leaves `decompress` with no way back (the
            // `refs` escape reads a rank the header never placed in the block).
            let mut masked: Vec<&str> = Vec::new();
            // The ranks the rebuild actually hides: covered rows the branch
            // holds AND that it would otherwise serve. A covered row that
            // renders nothing (a settings change, a block row) is not named —
            // the header promises exactly what disappears from the transcript.
            let mut coverage_refs: Vec<String> = Vec::new();
            for id in journal.effective_coverage(&block.block.block_id, served) {
                let Some(&index) = by_id.get(id) else {
                    continue;
                };
                let entry = &entries[index];
                // Only the QUESTION "does this row render a message" is asked
                // here: `served_message` builds (and used to clone) the whole
                // message to answer it, kilobytes per covered row and thrown
                // away immediately.
                if renders_message(entry) {
                    if let Some(seq) = entry.seq() {
                        coverage_refs.push(uh_types::session::entry_ref(seq));
                    }
                }
                masked.push(id);
            }
            // One fold line per rank set: only a block whose own row the branch
            // still serves gets one, at that row's position.
            if journal.is_served_on(&block.block.block_id, served) {
                let header = crate::context::fold_header(&block.block.block_id, &coverage_refs);
                masks.folds.insert(
                    block.entry_id.clone(),
                    crate::context::fold_line(&header, &block.block.summary, true),
                );
            }
            let root = journal
                .root_block(&block.block.block_id, served)
                .to_string();
            for id in masked {
                masks.covered.insert(id.to_string(), root.clone());
            }
        }
        masks
    }
}

/// The index positions of `path` a rebuild renders, in served order.
///
/// With no compaction on the path that is every row. With one, it is the
/// retained suffix the boundary names (`firstKeptEntryId`: the rows from there
/// up to the boundary, when the boundary still names one of them), the boundary
/// row itself, then every row after it. Those — and only those — are the rows
/// the branch renders, so they are the domain every block's coverage is judged
/// on.
fn rendered_path(entries: &[FileEntry], path: &[usize], compaction: Option<usize>) -> Vec<usize> {
    let Some(compaction_index) = compaction else {
        return path.to_vec();
    };
    let before_boundary = path.partition_point(|&index| index < compaction_index);
    let after_boundary = path.partition_point(|&index| index <= compaction_index);
    let first_kept_id = match &entries[compaction_index] {
        FileEntry::Compaction { payload, .. } => payload.first_kept_entry_id.as_str(),
        _ => unreachable!("a compaction index names a compaction row"),
    };
    let mut rendered: Vec<usize> = Vec::with_capacity(path.len());
    let mut found_first_kept = false;
    for &index in &path[..before_boundary] {
        if entries[index].id() == Some(first_kept_id) {
            found_first_kept = true;
        }
        if found_first_kept {
            rendered.push(index);
        }
    }
    rendered.push(compaction_index);
    rendered.extend_from_slice(&path[after_boundary..]);
    rendered
}

/// A hole in the branch walk: an entry's `parent_id` names no entry on disk.
///
/// The missing row is the one the crash repair dropped (or the one whose write
/// never landed — the torn tail the next append re-terminated in place, see
/// `window_cache::append_cached`). Everything above the hole — every turn, every
/// settings change — is absent from the rebuilt context, which is why the walk
/// names it instead of breaking quietly: a served context that is shorter than
/// the journal has to be attributable to a named row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenParent {
    /// Id of the row whose `parent_id` could not be resolved.
    pub child_id: String,
    /// The `parent_id` no entry on disk carries.
    pub missing_parent_id: String,
}

/// Walk the parent chain from the leaf, reconstructing the model context
/// (summary-first when a compaction is on the path).
///
/// A hole in the chain ([`BrokenParent`]) truncates the walk, and the warning
/// names the hole: the served context is then visibly shorter than the file,
/// never silently so. Callers that must act on it use
/// [`build_session_context_reporting`].
#[must_use]
pub fn build_session_context(entries: &[FileEntry], leaf_id: Option<&str>) -> SessionContext {
    let (context, broken) = build_session_context_reporting(entries, leaf_id);
    if let Some(broken) = &broken {
        tracing::warn!(
            event = "session_branch_broken",
            child_id = %broken.child_id,
            missing_parent_id = %broken.missing_parent_id,
            "session branch walk stopped at a dead parent_id: every row above it is missing \
             from the served context (the repair/load log names the row that carried it)"
        );
    }
    context
}

/// [`build_session_context`], also reporting a hole in the branch walk.
///
/// Same rebuild, same serving; the hole comes back as data instead of only as
/// a log line, so a caller (or a test) can tell a session that is short from a
/// session that lost rows.
#[must_use]
pub fn build_session_context_reporting(
    entries: &[FileEntry],
    leaf_id: Option<&str>,
) -> (SessionContext, Option<BrokenParent>) {
    // Borrowed keys: the rebuild used to clone every entry id (a `String` per
    // row, ~36 B and one allocation each) only to hash it, and then build a
    // SECOND id index inside [`BlockMasks::for_branch`]. One index, no copies:
    // the mask pass reads the file by index through this map.
    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| entry.id().map(|id| (id, index)))
        .collect();

    let leaf_index: Option<usize> = match leaf_id {
        Some("") | None => entries.len().checked_sub(1),
        Some(id) => by_id.get(id).copied(),
    };
    let Some(leaf_index) = leaf_index else {
        return (empty_context(), None);
    };

    // Path from root to leaf. A corrupt file can hold a parent cycle;
    // the walk must terminate anyway.
    let mut path: Vec<usize> = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut broken: Option<BrokenParent> = None;
    let mut current = Some(leaf_index);
    while let Some(index) = current {
        if !visited.insert(index) {
            break;
        }
        path.push(index);
        let Some(parent_id) = entries[index].parent_id() else {
            break;
        };
        if let Some(parent_index) = by_id.get(parent_id).copied() {
            current = Some(parent_index);
        } else {
            // Not a root (it names a parent) and not a resolvable one: the row
            // it names is gone. Stop, but say which link is missing — a bare
            // `break` here is the P1 this reports (a context truncated above a
            // dropped row, served as if it were whole).
            broken = Some(BrokenParent {
                child_id: entries[index].id().unwrap_or("<no id>").to_string(),
                missing_parent_id: parent_id.to_string(),
            });
            current = None;
        }
    }
    path.reverse();

    let mut thinking_level = "off".to_string();
    let mut service_tier = None;
    let mut model: Option<(String, String)> = None;
    let mut compaction: Option<usize> = None;
    for &index in &path {
        match &entries[index] {
            FileEntry::ThinkingLevelChange { payload, .. } => {
                thinking_level.clone_from(&payload.thinking_level);
            }
            FileEntry::ServiceTierChange { payload, .. } => {
                service_tier = payload.service_tier;
            }
            FileEntry::ModelChange { payload, .. } => {
                model = Some((payload.provider.clone(), payload.model_id.clone()));
            }
            FileEntry::Message {
                message: AgentMessage::Assistant(assistant),
                ..
            } => {
                model = Some((assistant.provider.clone(), assistant.model.clone()));
            }
            FileEntry::Compaction { .. } => compaction = Some(index),
            _ => {}
        }
    }

    // The rows this rebuild renders, in branch-walk order. They are THE domain a
    // block's coverage is judged on: a row a base compaction cut away is not
    // part of the branch any more, so a block covering it stops claiming it.
    let rendered = rendered_path(entries, &path, compaction);
    let served: std::collections::HashSet<&str> = rendered
        .iter()
        .filter_map(|&index| entries[index].id())
        .collect();
    let masks = BlockMasks::for_branch(entries, &served, &by_id);
    let mut messages: Vec<AgentMessage> = Vec::new();
    let mut rows: Vec<ContextRow> = Vec::new();
    let mut folded: Vec<FoldedRow> = Vec::new();
    let mut walk = 0usize;

    let boundary = compaction.and_then(|index| rendered.iter().position(|&row| row == index));
    if let Some(boundary) = boundary {
        let compaction_index = rendered[boundary];
        let payload = match &entries[compaction_index] {
            FileEntry::Compaction { payload, .. } => payload.clone(),
            _ => unreachable!("a compaction index names a compaction row"),
        };
        // Walk order is the branch's: the retained rows come first (they take
        // the lowest positions), then the boundary row, then the rest.
        let mut retained_messages: Vec<AgentMessage> = Vec::new();
        let mut retained_rows: Vec<ContextRow> = Vec::new();
        for &index in &rendered[..boundary] {
            push_context_row(
                &entries[index],
                &masks,
                &mut retained_messages,
                &mut retained_rows,
                &mut folded,
                &mut walk,
            );
        }
        // The boundary summary is a rendering of the compaction row: it
        // carries no ref, so it can never be folded into itself. It is SERVED
        // first (that is what a summary means to the model) at the walk
        // position of its own row.
        messages.push(AgentMessage::CompactionSummary(CompactionSummaryMessage {
            summary: payload.summary,
            tokens_before: payload.tokens_before,
            retained_message_count: Some(retained_messages.len() as u64),
            custom_instructions: payload.custom_instructions,
            harness_digest: None,
            harness_state_fingerprint: None,
            timestamp: timestamp_to_millis(entries[compaction_index].timestamp()),
        }));
        rows.push(ContextRow {
            reference: None,
            entry_id: entries[compaction_index]
                .id()
                .unwrap_or_default()
                .to_string(),
            message_index: messages.len() - 1,
            position: walk,
        });
        walk += 1;
        let retained_offset = messages.len();
        messages.extend(retained_messages);
        rows.extend(retained_rows.into_iter().map(|mut row| {
            row.message_index += retained_offset;
            row
        }));
        for &index in &rendered[boundary + 1..] {
            push_context_row(
                &entries[index],
                &masks,
                &mut messages,
                &mut rows,
                &mut folded,
                &mut walk,
            );
        }
    } else {
        for &index in &rendered {
            push_context_row(
                &entries[index],
                &masks,
                &mut messages,
                &mut rows,
                &mut folded,
                &mut walk,
            );
        }
    }

    debug_assert_eq!(rows.len(), messages.len());
    debug_assert!(rows
        .iter()
        .enumerate()
        .all(|(index, row)| row.message_index == index));
    (
        SessionContext {
            messages,
            rows,
            folded,
            branch: rendered
                .iter()
                .filter_map(|&index| entries[index].id().map(str::to_string))
                .collect(),
            thinking_level,
            service_tier,
            model,
        },
        broken,
    )
}

/// The active blocks a base compaction cutting at `first_kept_entry_id` would
/// strand, named by block id, in journal order.
///
/// The invariant this exists for: **a base compaction may not cut through an
/// active block's coverage.** The base compaction is the other writer of this
/// journal, with a different unit (it keeps a *suffix of the branch*), and a cut
/// taken without consulting the blocks silently takes a block apart: its own row
/// may fall before the boundary (the summary the model was given is never served
/// again) and its coverage may straddle it (the rows before the boundary leave
/// the branch for good). Nothing tells the model; the journal still calls the
/// block active.
///
/// A cut point that calls this must, for every id it returns, either journal a
/// `retired` transition (`SessionManager::append_compression_block_state`) or
/// re-anchor the block after the boundary — never cut silently. The cut points
/// live in `session_engine`, so this is the predicate they call, not a rewrite of
/// them.
#[must_use]
pub fn blocks_stranded_by_cut(entries: &[FileEntry], first_kept_entry_id: &str) -> Vec<String> {
    let Ok(journal) = crate::context::BlockJournal::scan(entries) else {
        // An unfoldable journal masks nothing, so there is no active coverage
        // for a cut to strand.
        return Vec::new();
    };
    let cut = entries
        .iter()
        .position(|entry| entry.id() == Some(first_kept_entry_id));
    let Some(cut) = cut else {
        // The boundary names no row of this file: every row is retained, nothing
        // is cut away, nothing is stranded.
        return Vec::new();
    };
    let by_id: HashMap<&str, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| Some((entry.id()?, index)))
        .collect();
    // The cut is a FILE question (the base compaction keeps a suffix of the
    // branch), so the domain a coverage is judged on is every row of the file.
    let file_ids: HashSet<&str> = by_id.keys().copied().collect();
    let mut named: Vec<String> = Vec::new();
    for block in journal.blocks().iter().filter(|block| block.is_active()) {
        // The block's own row falls before the cut: its fold line stops being
        // served.
        let anchored_before = by_id
            .get(block.entry_id.as_str())
            .is_some_and(|&index| index < cut);
        // The SUBTREE straddles the cut: rows before it leave the branch while
        // the block still claims them. Judged on the closure — a cut in the
        // middle of a covered child's ranks is a cut through this block's
        // coverage too, and the direct list never shows it.
        let mut before = false;
        let mut after = false;
        for id in journal.effective_coverage(&block.block.block_id, &file_ids) {
            match by_id.get(id).map(|&index| index < cut) {
                Some(true) => before = true,
                Some(false) => after = true,
                None => {}
            }
        }
        if !(anchored_before || (before && after)) {
            continue;
        }
        // The ROOT comes first (§6): it is the block whose fold line the model
        // reads, so it is the summary that has to leave for the base summary to
        // stand in for that pan of history.
        let root = journal
            .root_block(&block.block.block_id, &file_ids)
            .to_string();
        if !named.contains(&root) {
            named.push(root);
        }
        // ... and a straddling block is named too, even when its root is
        // already in the list: retiring the root UNMASKS the child, and a child
        // whose own coverage straddles the cut is stranded the moment it is
        // served again — one pass of transitions has to leave the journal with
        // nothing stranded, because that is the invariant the caller asserts
        // after committing the compaction.
        let own = block.block.block_id.clone();
        if !named.contains(&own) {
            named.push(own);
        }
    }
    named
}

/// Serve one branch row into the context: masked rows are dropped, an active
/// block's own row becomes the single inline fold line, and every other row
/// appends its message plus the row's identity.
fn push_context_row(
    entry: &FileEntry,
    masks: &BlockMasks,
    messages: &mut Vec<AgentMessage>,
    rows: &mut Vec<ContextRow>,
    folded: &mut Vec<FoldedRow>,
    walk: &mut usize,
) {
    let position = *walk;
    *walk += 1;
    let entry_id = entry.id().unwrap_or_default();
    if let Some(fold) = masks.folds.get(entry_id) {
        messages.push(AgentMessage::Custom(CustomMessage {
            custom_type: crate::context::CONTEXT_FOLD.to_string(),
            content: uh_types::ai::UserContent::Text(fold.clone()),
            display: false,
            details: None,
            timestamp: timestamp_to_millis(entry.timestamp()),
            rest: JsonMap::new(),
        }));
        rows.push(ContextRow {
            reference: None,
            entry_id: entry_id.to_string(),
            message_index: messages.len() - 1,
            position,
        });
        return;
    }
    if let Some(block_id) = masks.covered.get(entry_id) {
        // Hidden, not gone: the row stays addressable so a `compress` range
        // that names it is answered by block name (`AlreadyFolded`) or as the
        // documented success no-op, never as an unknown ref.
        if let Some(message) = served_message(entry) {
            folded.push(FoldedRow {
                reference: entry.ref_id(),
                entry_id: entry_id.to_string(),
                block_id: block_id.clone(),
                message,
                position,
            });
        }
        return;
    }
    let Some(message) = served_message(entry) else {
        return;
    };
    messages.push(message);
    rows.push(ContextRow {
        reference: entry.ref_id(),
        entry_id: entry_id.to_string(),
        message_index: messages.len() - 1,
        position,
    });
}

pub(crate) fn create_custom_message(
    payload: &CustomMessageEntry,
    entry: &FileEntry,
) -> CustomMessage {
    CustomMessage {
        custom_type: payload.custom_type.clone(),
        content: payload.content.clone(),
        display: payload.display,
        details: payload.details.clone(),
        timestamp: timestamp_to_millis(entry.timestamp()),
        rest: JsonMap::new(),
    }
}

/// Whether a row renders a message at all — the two arms of
/// [`served_message`], without building the message.
///
/// The mask pass asks this of every covered row and discards the answer's
/// payload; going through `served_message` cloned a message body per row.
fn renders_message(entry: &FileEntry) -> bool {
    matches!(
        entry,
        FileEntry::Message { .. } | FileEntry::CustomMessage { .. }
    )
}

/// The session message one row serves, or `None` for a row that is not a
/// message (a settings change, a block row, ...).
fn served_message(entry: &FileEntry) -> Option<AgentMessage> {
    match entry {
        FileEntry::Message { message, .. } => Some(message.clone()),
        FileEntry::CustomMessage { payload, .. } => {
            Some(AgentMessage::Custom(create_custom_message(payload, entry)))
        }
        _ => None,
    }
}

fn empty_context() -> SessionContext {
    SessionContext {
        messages: Vec::new(),
        rows: Vec::new(),
        folded: Vec::new(),
        branch: HashSet::new(),
        thinking_level: "off".to_string(),
        service_tier: None,
        model: None,
    }
}

#[cfg(test)]
mod context_tests {
    use super::{
        build_session_context, build_session_context_reporting, parse_session_entries,
        trace_capture,
    };
    use uh_types::session::AgentMessage;

    fn assistant_json(id: &str, parent: &str, model: &str, usage_in: u64) -> String {
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": if parent == "null" { serde_json::Value::Null } else { serde_json::json!(parent) },
            "timestamp": "2024-01-01T00:00:00.000Z",
            "message": {
                "role": "assistant",
                "content": [],
                "api": "openai-completions",
                "provider": "openai",
                "model": model,
                "usage": {
                    "input": usage_in,
                    "output": 1,
                    "cacheRead": 0,
                    "cacheWrite": 0,
                    "totalTokens": usage_in,
                    "cost": { "input": usage_in, "output": 1, "cacheRead": 0, "cacheWrite": 0, "total": usage_in }
                },
                "stopReason": "stop",
                "timestamp": 0
            }
        })
        .to_string()
    }

    #[test]
    fn context_walks_parent_chain() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"hi"}}],"timestamp":0}}}}
{assistant_json}
{{"type":"thinking_level_change","id":"t1","parentId":"a1","timestamp":"2024-01-01T00:00:03.000Z","thinkingLevel":"high"}}
{{"type":"model_change","id":"m1","parentId":"t1","timestamp":"2024-01-01T00:00:04.000Z","provider":"openai","modelId":"gpt-x"}}
"#,
            assistant_json = assistant_json("a1", "u1", "claude-x", 10),
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        assert_eq!(session_context.thinking_level, "high");
        assert_eq!(
            session_context.model,
            Some(("openai".to_string(), "gpt-x".to_string()))
        );
        assert_eq!(session_context.messages.len(), 2);
        assert!(matches!(session_context.messages[0], AgentMessage::User(_)));
        assert!(matches!(
            session_context.messages[1],
            AgentMessage::Assistant(_)
        ));
    }

    #[test]
    fn compaction_rebuilds_summary_first() {
        let content = String::from(
            r#"
{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}
{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{"role":"user","content":"old","timestamp":0}}
{"type":"message","id":"u2","parentId":"u1","timestamp":"2024-01-01T00:00:02.000Z","message":{"role":"user","content":"kept","timestamp":0}}
{"type":"compaction","id":"c1","parentId":"u2","timestamp":"2024-01-01T00:00:03.000Z","summary":"the story so far","firstKeptEntryId":"u2","tokensBefore":1234}
{"type":"message","id":"u3","parentId":"c1","timestamp":"2024-01-01T00:00:04.000Z","message":{"role":"user","content":"after","timestamp":0}}
"#,
        );
        let entries = parse_session_entries(&content);
        let session_context = build_session_context(&entries, None);
        // Summary message, then kept message, then post-compaction message.
        assert_eq!(session_context.messages.len(), 3);
        match &session_context.messages[0] {
            AgentMessage::CompactionSummary(summary) => {
                assert_eq!(summary.summary, "the story so far");
                assert_eq!(summary.tokens_before, 1234);
                assert_eq!(summary.retained_message_count, Some(1));
            }
            _ => panic!("expected compaction summary first"),
        }
        match &session_context.messages[2] {
            AgentMessage::User(user) => {
                assert_eq!(user.content.text(), "after");
            }
            _ => panic!("expected final user message"),
        }
        // The retained pre-compaction message follows the summary.
        match &session_context.messages[1] {
            AgentMessage::User(user) => assert_eq!(user.content.text(), "kept"),
            _ => panic!("expected retained user message"),
        }
    }

    /// P1-A: one row the crash repair dropped (or that never landed) leaves
    /// its child's `parent_id` dangling. The walk cannot invent the row, so the
    /// served context keeps only the orphan tail — but the hole is now named by
    /// the walk (`BrokenParent`) and logged, instead of breaking quietly.
    #[test]
    fn a_dead_parent_is_named_instead_of_truncating_the_context_silently() {
        let content = r#"
{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}
{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"the first turn"}],"timestamp":0}}
{"type":"message","id":"u2","parentId":"a1","timestamp":"2024-01-01T00:00:03.000Z","message":{"role":"user","content":[{"type":"text","text":"the second turn"}],"timestamp":0}}
"#;
        // `a1` is the torn row: on disk every row that still parses is kept,
        // so `u2` keeps naming a parent no entry carries.
        let entries = parse_session_entries(content);
        let (session_context, broken) = build_session_context_reporting(&entries, None);
        // The loss is real and unchanged: only the orphan tail is served.
        assert_eq!(
            session_context.messages.len(),
            1,
            "the walk stops at the hole: one orphan row is all that is served"
        );
        assert!(
            matches!(
                &session_context.messages[0],
                AgentMessage::User(user) if user.content.text() == "the second turn"
            ),
            "the served row is the orphan tail"
        );
        // The loss is now attributable: the walk names the link it could not
        // resolve instead of breaking.
        let broken = broken.expect("a dead parent_id is reported, never swallowed");
        assert_eq!(broken.child_id, "u2", "the row that names the dead parent");
        assert_eq!(
            broken.missing_parent_id, "a1",
            "the parent id no entry on disk carries"
        );
        // And it is visible in the log, by name.
        let (served, events) = trace_capture::capture(|| build_session_context(&entries, None));
        assert_eq!(served.messages.len(), 1);
        assert!(
            events
                .iter()
                .any(|event| event.contains("session_branch_broken")
                    && event.contains("child_id=u2")
                    && event.contains("missing_parent_id=a1")),
            "the broken branch is logged with both ids: {events:?}"
        );
    }

    /// The served context of a whole chain reports nothing: the new signal
    /// fires on a hole, not on every rebuild.
    #[test]
    fn an_intact_branch_reports_no_broken_parent() {
        let content = format!(
            r#"
{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}}
{{"type":"message","id":"u1","parentId":null,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"hi"}}],"timestamp":0}}}}
{assistant_json}
"#,
            assistant_json = assistant_json("a1", "u1", "m", 1),
        );
        let entries = parse_session_entries(&content);
        let (session_context, broken) = build_session_context_reporting(&entries, None);
        assert_eq!(session_context.messages.len(), 2);
        assert_eq!(broken, None);
    }
}

#[cfg(test)]
mod rebuild_tests {
    //! The C3/C6 battery: one rebuild, masking, stable refs.
    //!
    //! Failure list these cases come from (written before the implementation):
    //!
    //! (1) covered rows are still served (masking not applied) — context grows
    //!     instead of shrinking;
    //! (2) the fold line is served once per covered row, or at the wrong
    //!     position, instead of once at the block's own row;
    //! (3) an inactive block (expanded / retired) still masks;
    //! (4) a block whose own row is off the branch (a rewind past it) masks
    //!     anyway — the summary would vanish with no position to sit at;
    //! (5) a partly-covered block masks the surviving rows and hides the hole;
    //! (6) a sparse coverage claims a contiguous `mNNNNN–mNNNNN` span it
    //!     cannot back;
    //! (7) the summary / fold line gets a ref, so the model can fold its own
    //!     summary;
    //! (8) two restarts (two parses of the same file) renumber a ref;
    //! (9) the same session state renders different bytes on a second build;
    //! (10) a duplicated block id is silently resolved to one of the two rows.
    use super::{build_session_context, parse_session_entries, SessionContext};
    use serde_json::Value;
    use uh_types::session::AgentMessage;

    const HEADER: &str = r#"{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w","version":3}"#;

    fn file(rows: &[Value]) -> Vec<uh_types::session::FileEntry> {
        let mut body = String::from(HEADER);
        for row in rows {
            body.push('\n');
            body.push_str(&row.to_string());
        }
        parse_session_entries(&body)
    }

    fn row(id: &str, parent: Option<&str>, seq: u64, rest: &Value) -> Value {
        let mut value = serde_json::json!({
            "id": id,
            "parentId": parent,
            "timestamp": "2024-01-01T00:00:00.000Z",
            "seq": seq,
        });
        let object = value.as_object_mut().expect("object");
        for (key, value) in rest.as_object().expect("object") {
            object.insert(key.clone(), value.clone());
        }
        value
    }

    fn user(id: &str, parent: Option<&str>, seq: u64, text: &str) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "message",
                "message": {"role": "user", "content": text, "timestamp": 0},
            }),
        )
    }

    fn assistant(id: &str, parent: Option<&str>, seq: u64, text: &str) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": text}],
                    "api": "openai-completions",
                    "provider": "openai",
                    "model": "m",
                    "usage": {
                        "input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0,
                        "totalTokens": 2,
                        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                    },
                    "stopReason": "stop",
                    "timestamp": 0
                },
            }),
        )
    }

    fn block(
        id: &str,
        parent: Option<&str>,
        seq: u64,
        block_id: &str,
        coverage: &[&str],
        summary: &str,
    ) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "custom",
                "customType": "compression_block",
                "data": {
                    "blockId": block_id,
                    "runId": "r1",
                    "tier": 0,
                    "topic": "setup",
                    "summary": summary,
                    "coverage": coverage,
                    "compressedTokens": 6000,
                    "createdAt": "2026-01-01T00:00:00.000Z",
                },
            }),
        )
    }

    fn compaction(id: &str, parent: Option<&str>, seq: u64, first_kept_entry_id: &str) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "compaction",
                "summary": "the story so far",
                "firstKeptEntryId": first_kept_entry_id,
                "tokensBefore": 1234,
            }),
        )
    }

    fn state(id: &str, parent: Option<&str>, seq: u64, block_id: &str, expanded: bool) -> Value {
        row(
            id,
            parent,
            seq,
            &serde_json::json!({
                "type": "custom",
                "customType": "compression_block_state",
                "data": {"blockId": block_id, "expanded": expanded},
            }),
        )
    }

    /// The text of every served message, in order.
    fn served(context: &SessionContext) -> Vec<String> {
        context
            .messages
            .iter()
            .map(|message| serde_json::to_string(message).expect("message serializes"))
            .collect()
    }

    fn text_of(message: &AgentMessage) -> String {
        match message {
            AgentMessage::User(user) => user.content.text(),
            AgentMessage::Custom(custom) => custom.content.text(),
            AgentMessage::Assistant(assistant) => assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    uh_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
            other => serde_json::to_string(other).expect("message serializes"),
        }
    }

    /// (1)(2)(7): one active block replaces its whole coverage with ONE inline
    /// line at its own position, carries no ref, and leaves the originals in
    /// the file.
    #[test]
    fn an_active_block_serves_exactly_one_fold_line() {
        let rows = vec![
            user("u1", None, 1, "please look at the logs"),
            assistant("a1", Some("u1"), 2, "reading them now"),
            user("u2", Some("a1"), 3, "and the second file"),
            block(
                "b1row",
                Some("u2"),
                4,
                "b1",
                &["u1", "a1"],
                "The user asked for the logs; the assistant read them.",
            ),
            user("u3", Some("b1row"), 5, "after the fold"),
        ];
        let entries = file(&rows);
        let context = build_session_context(&entries, None);

        let folds: Vec<&AgentMessage> = context
            .messages
            .iter()
            .filter(|message| matches!(message, AgentMessage::Custom(custom) if custom.custom_type == crate::context::CONTEXT_FOLD))
            .collect();
        assert_eq!(folds.len(), 1, "exactly one fold line");
        let fold = text_of(folds[0]);
        assert!(
            fold.starts_with("<context-fold b1 m00001\u{2013}m00002>\n\n"),
            "header names the covered span: {fold}"
        );
        assert!(
            fold.contains("The user asked for the logs"),
            "the summary is served: {fold}"
        );
        // The covered bodies are masked ...
        let all = served(&context).join("\n");
        assert!(!all.contains("please look at the logs"), "{all}");
        assert!(!all.contains("reading them now"), "{all}");
        // ... the rows after the block are not.
        assert!(all.contains("and the second file"), "{all}");
        assert!(all.contains("after the fold"), "{all}");
        // The fold row and the covered rows are not addressable; the surviving
        // rows keep their persisted refs.
        let refs: Vec<Option<&str>> = context
            .refs_and_messages()
            .map(|(reference, _)| reference)
            .collect();
        // u2 sits between the covered span and the block row; the fold takes
        // the block row's own position, right after it.
        assert_eq!(refs, vec![Some("m00003"), None, Some("m00005")]);
        // Nothing was removed from the input (masking is a rendering).
        assert_eq!(entries.len(), 6);
    }

    /// (3): an expanded block stops masking, and re-compressing it re-masks.
    #[test]
    fn an_expanded_block_stops_masking() {
        let rows = vec![
            user("u1", None, 1, "covered body"),
            block("b1row", Some("u1"), 2, "b1", &["u1"], "summary one"),
            state("s1", Some("b1row"), 3, "b1", true),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(all.contains("covered body"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");

        let mut remasked = rows;
        remasked.push(state("s2", Some("s1"), 4, "b1", false));
        let context = build_session_context(&file(&remasked), None);
        let all = served(&context).join("\n");
        assert!(!all.contains("covered body"), "{all}");
        assert!(all.contains("<context-fold b1 m00001>"), "{all}");
    }

    /// (4)(5): a rewind past the block row leaves the coverage visible — the
    /// fold line has no position on that branch, so masking would drop the
    /// summary silently.
    ///
    /// W17 replaced the "whole coverage on the branch" gate: a block that lost a
    /// covered row still serves its summary and masks the rows the branch holds,
    /// with a header that names only those. Going fully inert used to hide the
    /// hole AND drop the summary, leaving the journal describing a block that
    /// masks.
    #[test]
    fn a_block_off_the_branch_does_not_mask_and_a_hole_only_narrows_it() {
        let rows = vec![
            user("u1", None, 1, "first body"),
            user("u2", Some("u1"), 2, "second body"),
            block("b1row", Some("u2"), 3, "b1", &["u1", "u2"], "summary"),
        ];
        // Rewound to u1: the block row (and u2) are off the branch.
        let context = build_session_context(&file(&rows), Some("u1"));
        let all = served(&context).join("\n");
        assert!(all.contains("first body"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");
        // Coverage intact but the block row itself off-branch: a sibling
        // appended after the rewind is the served leaf.
        let mut extended = rows;
        extended.push(user("u3", Some("u1"), 4, "third body"));
        let context = build_session_context(&file(&extended), Some("u3"));
        let all = served(&context).join("\n");
        assert!(!all.contains("<context-fold"), "{all}");
        assert!(all.contains("third body"), "{all}");
        // A coverage with one row on another branch is a hole: the block still
        // masks the row the branch holds and names exactly that rank. Nothing is
        // hidden behind the summary that the model cannot reach, and the summary
        // of the lost range survives.
        let holed = vec![
            user("u1", None, 1, "first body"),
            user("side", Some("u1"), 2, "side branch body"),
            block("b1row", Some("u1"), 3, "b1", &["u1", "side"], "summary"),
        ];
        let context = build_session_context(&file(&holed), Some("b1row"));
        let all = served(&context).join("\n");
        assert!(
            all.contains("<context-fold b1 m00001>"),
            "the header names the only rank really masked: {all}"
        );
        assert!(!all.contains("side branch body"), "{all}");
        assert!(
            !all.contains("first body"),
            "the covered row is masked: {all}"
        );
        // `decompress` asks the same question of the same domain: unmasking
        // would change what this branch serves.
        let ids = context.branch_entry_ids();
        assert!(ids.contains("b1row") && ids.contains("u1"));
        assert!(!ids.contains("side"), "the hole is off the branch: {ids:?}");
    }

    /// J2 — THE BREAKING POINT. A block straddling a base-compaction boundary
    /// used to be masked by the rebuild (which judged the whole parent chain)
    /// while `decompress` judged served ∪ masked and answered "nothing to bring
    /// back": the rows after the boundary stayed masked for ever, with no
    /// transition and no way to reach them.
    ///
    /// One domain fixes both ends: the rows the branch renders are the rows the
    /// coverage is judged on, so the covered rows the compaction cut away are
    /// simply not masked, and the ones it kept are — with both predicates
    /// agreeing.
    #[test]
    fn a_block_that_straddles_a_compaction_boundary_masks_only_what_is_served() {
        let rows = vec![
            user("u1", None, 1, "before the boundary one"),
            user("u2", Some("u1"), 2, "before the boundary two"),
            user("u3", Some("u2"), 3, "kept one"),
            user("u4", Some("u3"), 4, "kept two"),
            block(
                "b1row",
                Some("u4"),
                5,
                "b1",
                &["u1", "u2", "u3", "u4"],
                "summary",
            ),
            compaction("c1", Some("b1row"), 6, "u3"),
            user("u5", Some("c1"), 7, "after the boundary"),
        ];
        let entries = file(&rows);
        let context = build_session_context(&entries, None);
        let all = served(&context).join("\n");
        // The fold line is served (the block is anchored), and it names the
        // ranks the rebuild really hides: the compaction kept m00003–m00004.
        assert!(
            all.contains("<context-fold b1 m00003\u{2013}m00004>"),
            "the header names the served ranks only: {all}"
        );
        assert!(!all.contains("kept one"), "{all}");
        assert!(!all.contains("kept two"), "{all}");
        // The rows before the boundary are not part of the branch at all, so
        // they are not in the domain and the block cannot claim them.
        let domain = context.branch_entry_ids();
        assert!(
            !domain.contains("u1") && !domain.contains("u2"),
            "{domain:?}"
        );
        assert!(domain.contains("u3") && domain.contains("u4"), "{domain:?}");
        assert!(all.contains("after the boundary"), "{all}");
        // And `decompress` gets the SAME answer on that SAME domain: unmasking
        // changes what the branch serves, so a transition can be written.
        let journal = crate::context::BlockJournal::scan_on_branch(entries.as_slice(), &domain)
            .expect("foldable journal");
        assert!(
            journal.get("b1").expect("block b1").coverage_is_on(&domain),
            "the two predicates must agree, or the mask becomes permanent"
        );
    }

    /// J3 — a covered row that disappears (the crash repair drops a torn line)
    /// used to leave the block permanently inert: nothing masked AND the summary
    /// was not served, while the journal still called the block active. The fold
    /// line is now served as soon as the block is anchored, and the header names
    /// only the ranks that really disappear.
    #[test]
    fn a_block_that_lost_a_covered_row_still_serves_its_summary() {
        let rows = vec![
            user("u1", None, 1, "the survivor"),
            // `gone` is named by the coverage but no row of the file carries it
            // any more (the repair dropped it).
            block("b1row", Some("u1"), 2, "b1", &["u1", "gone"], "the summary"),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(
            all.contains("<context-fold b1 m00001>"),
            "the header names the only rank really masked: {all}"
        );
        assert!(all.contains("the summary"), "the summary is served: {all}");
        assert!(
            !all.contains("the survivor"),
            "the survivor is masked: {all}"
        );
        assert_eq!(context.folded.len(), 1, "the masked row stays addressable");
    }

    /// J4 — a transition written on an abandoned branch must not change the
    /// rendering of the served branch (prefix stability is per branch).
    #[test]
    fn a_transition_on_an_abandoned_branch_does_not_unfold_the_served_one() {
        let rows = vec![
            user("u1", None, 1, "covered body"),
            // The branch the model is served.
            block("b1row", Some("u1"), 2, "b1", &["u1"], "summary"),
            // The abandoned branch: the block row is not on it, so neither is
            // the transition.
            state("s1", Some("u1"), 3, "b1", true),
        ];
        let context = build_session_context(&file(&rows), Some("b1row"));
        let all = served(&context).join("\n");
        assert!(
            all.contains("<context-fold b1 m00001>"),
            "the off-branch `expanded` row must not unfold the served branch: {all}"
        );
        assert!(!all.contains("covered body"), "{all}");
        // On the branch that wrote it, the same row applies.
        let unfolded = build_session_context(&file(&rows), Some("s1"));
        let all = served(&unfolded).join("\n");
        assert!(all.contains("covered body"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");
    }

    /// J5 — two active blocks covering one entry id would serve two fold lines
    /// for one rank. The journal refuses it, and the rebuild then serves the
    /// unmasked context: loud, and never lossy.
    #[test]
    fn two_active_blocks_covering_one_entry_serve_no_fold_line() {
        let rows = vec![
            user("u1", None, 1, "body one"),
            user("u2", Some("u1"), 2, "body two"),
            block("b1row", Some("u2"), 3, "b1", &["u1"], "first summary"),
            block(
                "b2row",
                Some("b1row"),
                4,
                "b2",
                &["u1", "u2"],
                "second summary",
            ),
        ];
        let base = file(&rows);
        let journal = crate::context::BlockJournal::scan_on_branch(
            base.as_slice(),
            &crate::context::branch_ids(&base.iter().collect::<Vec<_>>()),
        );
        assert!(
            journal.is_err(),
            "two active blocks covering one entry must be refused"
        );
        let context = build_session_context(&base, None);
        let all = served(&context).join("\n");
        assert!(
            all.contains("body one") && all.contains("body two"),
            "{all}"
        );
        assert!(!all.contains("<context-fold"), "{all}");
        assert!(context.folded.is_empty(), "{all}");
    }

    /// J6 — the predicate the base-compaction cut point must call: a cut that
    /// would strand an active coverage is named, a cut that misses them is not.
    #[test]
    fn a_cut_through_an_active_coverage_is_named() {
        use super::blocks_stranded_by_cut;
        let rows = vec![
            user("u1", None, 1, "covered one"),
            user("u2", Some("u1"), 2, "covered two"),
            block("b1row", Some("u2"), 3, "b1", &["u1", "u2"], "summary"),
            user("u3", Some("b1row"), 4, "the tail"),
        ];
        let entries = file(&rows);
        // A cut at u3 keeps everything from u3 on: the block row and its whole
        // coverage fall before it, so the summary stops being served.
        assert_eq!(blocks_stranded_by_cut(&entries, "u3"), ["b1"]);
        // A cut at u1 keeps the whole coverage: nothing is stranded.
        assert_eq!(blocks_stranded_by_cut(&entries, "u1"), Vec::<String>::new());
        assert_eq!(
            blocks_stranded_by_cut(&entries, "missing-row"),
            Vec::<String>::new()
        );
        // An expanded block is not active: a cut may cross its coverage.
        let mut unfolded = rows;
        unfolded.push(state("s1", Some("u3"), 5, "b1", true));
        let entries = file(&unfolded);
        assert_eq!(blocks_stranded_by_cut(&entries, "u3"), Vec::<String>::new());
        // A coverage that straddles the cut is stranded even when the block row
        // itself would survive it: the rows before the boundary leave the
        // branch while the block still claims them.
        let straddling = vec![
            user("u1", None, 1, "before the cut"),
            user("u2", Some("u1"), 2, "kept"),
            block("b2row", Some("u2"), 3, "b2", &["u1", "u2"], "summary"),
        ];
        let entries = file(&straddling);
        assert_eq!(blocks_stranded_by_cut(&entries, "u2"), ["b2"]);
    }

    /// (6): a coverage whose refs are not consecutive names every real span
    /// and never a first–last bound it cannot back.
    #[test]
    fn a_sparse_coverage_lists_its_real_spans() {
        let rows = vec![
            user("u1", None, 1, "one"),
            user("u2", Some("u1"), 2, "two"),
            // seq 3 is the tool result the block does not cover.
            user("u3", Some("u2"), 3, "three"),
            user("u4", Some("u3"), 4, "four"),
            block("b1row", Some("u4"), 5, "b7", &["u1", "u2", "u4"], "summary"),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(
            all.contains("<context-fold b7 m00001\u{2013}m00002,m00004>"),
            "the hole is named, not papered over: {all}"
        );
        assert!(!all.contains("one"), "covered body masked: {all}");
        assert!(all.contains("three"), "the hole stays visible: {all}");
        assert!(!all.contains("four"), "covered body masked: {all}");
    }

    /// (8)(9): the same session file renders the same bytes, refs included,
    /// on every rebuild — and a second parse of the same bytes (a restart) is
    /// that same rebuild.
    #[test]
    fn a_rebuild_is_byte_identical_across_restarts() {
        let rows = vec![
            user("u1", None, 1, "first"),
            assistant("a1", Some("u1"), 2, "answer"),
            block(
                "b1row",
                Some("a1"),
                3,
                "b1",
                &["u1"],
                "summary of the first",
            ),
            user("u2", Some("b1row"), 4, "second"),
        ];
        let first = build_session_context(&file(&rows), None);
        let second = build_session_context(&file(&rows), None);
        assert_eq!(served(&first), served(&second));
        let refs = |context: &SessionContext| {
            context
                .refs_and_messages()
                .map(|(reference, _)| reference.map(str::to_string))
                .collect::<Vec<_>>()
        };
        assert_eq!(refs(&first), refs(&second));
        assert_eq!(
            refs(&first),
            vec![Some("m00002".to_string()), None, Some("m00004".to_string())]
        );
    }

    /// (10): two rows claiming one block id are refused, and the rebuild then
    /// serves every original instead of guessing one of the two.
    #[test]
    fn a_duplicated_block_id_never_masks() {
        let rows = vec![
            user("u1", None, 1, "body one"),
            user("u2", Some("u1"), 2, "body two"),
            block("b1row", Some("u2"), 3, "b1", &["u1"], "first summary"),
            block("b1row-2", Some("b1row"), 4, "b1", &["u2"], "second summary"),
        ];
        let context = build_session_context(&file(&rows), None);
        let all = served(&context).join("\n");
        assert!(all.contains("body one"), "{all}");
        assert!(all.contains("body two"), "{all}");
        assert!(!all.contains("<context-fold"), "{all}");
    }

    /// ONE LINE PER SERVED RANK: a block whose own row another active block
    /// covers has no position on the branch any more — its fold line would sit
    /// inside the parent's coverage, and the parent's header does not name it
    /// (that header names ranks, and the child's summary is not a rank).
    ///
    /// Failure list (written before the fix):
    /// (a) both blocks serve a fold line, so the served context carries two
    ///     summaries for one rank set and the child's sits at a position the
    ///     branch no longer renders — the `folds`-before-`covered` precedence;
    /// (b) the ranks the child covers stay masked but are attributed to the
    ///     child, so every surface that echoes `covered_by`
    ///     (`AlreadyFolded`, `search_context`) names a block the model can see
    ///     no line for.
    #[test]
    fn a_block_whose_own_line_is_covered_serves_no_fold_line() {
        let rows = vec![
            user("u1", None, 1, "child covered body"),
            block("b1row", Some("u1"), 2, "b1", &["u1"], "child summary"),
            user("u2", Some("b1row"), 3, "sibling body"),
            block(
                "b2row",
                Some("u2"),
                4,
                "b2",
                &["b1row", "u2"],
                "parent summary",
            ),
        ];
        let context = build_session_context(&file(&rows), None);

        let folds: Vec<String> = context
            .messages
            .iter()
            .filter(|message| {
                matches!(message, AgentMessage::Custom(custom) if custom.custom_type == crate::context::CONTEXT_FOLD)
            })
            .map(text_of)
            .collect();
        assert_eq!(
            folds.len(),
            1,
            "one fold line for the rank set the branch serves: {folds:?}"
        );
        assert!(
            folds[0].contains("parent summary"),
            "the served line is the outermost block's: {folds:?}"
        );
        let all = served(&context).join("\n");
        assert!(!all.contains("child summary"), "(a) {all}");
        assert!(!all.contains("child covered body"), "{all}");
        assert!(!all.contains("sibling body"), "{all}");
        // (b) The child's ranks are the parent's now: the only block the model
        // can address is the one whose line it can see.
        let owners: std::collections::HashSet<&str> = context
            .folded
            .iter()
            .map(|hidden| hidden.block_id.as_str())
            .collect();
        assert_eq!(
            owners,
            std::collections::HashSet::from(["b2"]),
            "covered ranks are attributed to the outermost block"
        );
    }

    /// D3.1 (§2.6): the header of a parent names the WHOLE SUBTREE.
    ///
    /// Failure list (written before the fix): the header is built from the
    /// parent's direct coverage, so the ranks a covered child hides are absent
    /// — the model reads a rank as unfolded, finds no block that names it, and
    /// the `refs` escape out of a refused `decompress b1` has nothing to aim
    /// at.
    #[test]
    fn the_fold_header_of_a_parent_names_its_childrens_ranks() {
        let rows = vec![
            user("u1", None, 1, "child covered body"),
            block("b1row", Some("u1"), 2, "b1", &["u1"], "child summary"),
            user("u2", Some("b1row"), 3, "parent body"),
            block(
                "b2row",
                Some("u2"),
                4,
                "b2",
                &["b1row", "u2"],
                "parent summary",
            ),
        ];
        let context = build_session_context(&file(&rows), None);
        let folds: Vec<String> = context
            .messages
            .iter()
            .filter(|message| {
                matches!(message, AgentMessage::Custom(custom) if custom.custom_type == crate::context::CONTEXT_FOLD)
            })
            .map(text_of)
            .collect();
        assert_eq!(folds.len(), 1, "{folds:?}");
        assert!(
            folds[0].starts_with("<context-fold b2 m00001,m00003>"),
            "the header names the child's first rank too (the block row itself is no rank, \
             so the two spans are not contiguous): {folds:?}"
        );
        // ... and the equality the header promises: every rank it names is
        // masked, and every masked rank is named.
        let masked: Vec<String> = context
            .folded
            .iter()
            .filter_map(|hidden| hidden.reference.clone())
            .collect();
        assert_eq!(
            masked,
            vec!["m00001".to_string(), "m00003".to_string()],
            "the ranks the header names are exactly the ranks that disappear"
        );
    }

    /// D3.3 (§6): the block a cut names is the ROOT of the subtree it strands,
    /// and retiring that root is the only transition that frees anything.
    ///
    /// Failure list (written before the fix): the stranded block is the covered
    /// CHILD, so the caller journals `retired b1`, b2 goes on masking b1's
    /// ranks and its own, and two summaries stay in the journal for one stretch
    /// of history while the cut has already taken the rows apart.
    #[test]
    fn a_cut_through_a_covered_coverage_names_the_root() {
        use super::blocks_stranded_by_cut;
        let rows = vec![
            user("u1", None, 1, "child one"),
            user("u2", Some("u1"), 2, "child two"),
            block("b1row", Some("u2"), 3, "b1", &["u1", "u2"], "child summary"),
            user("u3", Some("b1row"), 4, "parent body"),
            block(
                "b2row",
                Some("u3"),
                5,
                "b2",
                &["b1row", "u3"],
                "parent summary",
            ),
        ];
        let entries = file(&rows);
        // The cut lands between u1 and u2: inside b1's coverage, while both of
        // b2's direct rows (b1row, u3) sit after it. The ROOT comes first — it
        // is the summary the model reads — and the straddling child follows,
        // because retiring the root alone serves that child again.
        assert_eq!(blocks_stranded_by_cut(&entries, "u2"), ["b2", "b1"]);
        // Retiring the root alone is NOT enough: b1 is served again with a
        // coverage the cut sliced, so it is still stranded.
        let mut root_only_rows = rows;
        root_only_rows.push(serde_json::json!({
            "id": "s1", "parentId": "b2row", "timestamp": "2024-01-01T00:00:00.000Z",
            "seq": 6, "type": "custom", "customType": "compression_block_state",
            "data": {"blockId": "b2", "retired": true},
        }));
        assert_eq!(blocks_stranded_by_cut(&file(&root_only_rows), "u2"), ["b1"]);
        // Both transitions in one pass leave nothing stranded.
        let mut retired_rows = root_only_rows;
        retired_rows.push(serde_json::json!({
            "id": "s2", "parentId": "s1", "timestamp": "2024-01-01T00:00:00.000Z",
            "seq": 7, "type": "custom", "customType": "compression_block_state",
            "data": {"blockId": "b1", "retired": true},
        }));
        assert_eq!(
            blocks_stranded_by_cut(&file(&retired_rows), "u2"),
            Vec::<String>::new()
        );
    }

    /// A fold line is a rendering: it never enters the served rows' ref space,
    /// so the model's own summary cannot be folded into itself, and the rows
    /// after it keep the refs the file gave them.
    #[test]
    fn a_fold_line_is_never_addressable() {
        let rows = vec![
            user("u1", None, 1, "covered"),
            block("b1row", Some("u1"), 2, "b1", &["u1"], "summary"),
            user("u2", Some("b1row"), 3, "after"),
        ];
        let entries = file(&rows);
        let context = build_session_context(&entries, None);
        let fold_row = context
            .rows
            .iter()
            .find(|row| row.entry_id == "b1row")
            .expect("the block row serves a fold line");
        assert!(fold_row.reference.is_none(), "a fold line carries no ref");
        assert!(
            matches!(
                &context.messages[fold_row.message_index],
                AgentMessage::Custom(custom) if custom.custom_type == crate::context::CONTEXT_FOLD
            ),
            "the block row serves the fold rendering"
        );
        assert_eq!(
            context.rows.last().expect("last row").reference.as_deref(),
            Some("m00003")
        );
    }
}

#[cfg(test)]
mod version_refusal_tests {
    //! A session file this build does not model is refused, never rewritten.
    //!
    //! Failure list:
    //! (1) a v2 file (the `hookMessage` role) is loaded anyway and a
    //!     `hookMessage` row silently disappears from the transcript;
    //! (2) a v1 file (no `version` field at all) is accepted as if current;
    //! (3) the refusal does not say which format it found, so the operator
    //!     cannot tell an old file from a corrupt one.
    use super::{parse_session_entries, validate_entry_refs};

    fn load(header_version: &str) -> Result<(), String> {
        let body = format!(
            r#"{{"type":"session","id":"s","timestamp":"2024-01-01T00:00:00.000Z","cwd":"/w"{header_version}}}
{{"type":"message","id":"m1","parentId":null,"seq":1,"timestamp":"2024-01-01T00:00:01.000Z","message":{{"role":"custom","customType":"hookMessage","content":"x"}}}}"#
        );
        let entries = parse_session_entries(&body);
        validate_entry_refs(&entries)
    }

    #[test]
    fn an_older_format_is_refused_by_version() {
        let v2 = load(r#","version":2"#).expect_err("a v2 file must be refused");
        assert!(v2.contains("format v2"), "{v2}");
        assert!(v2.contains("start a new session"), "{v2}");
        let v1 = load("").expect_err("a v1 file must be refused");
        assert!(v1.contains("format v1"), "{v1}");
    }

    #[test]
    fn the_current_format_still_loads() {
        load(r#","version":3"#).expect("a v3 file is the one this build reads");
    }
}

#[cfg(test)]
mod session_id_tests {
    //! The header id gate: an id names a directory under
    //! `session-artifacts/`, so only a plain directory component passes.
    //!
    //! Failure list:
    //! (1) `../../evil` resolves the artifact path outside the artifact tree
    //!     (`plan.md` written wherever the traversal lands);
    //! (2) an absolute path (`/tmp/evil`) replaces the root instead of joining
    //!     it, with the same effect;
    //! (3) `.` and `..` name the root itself or its parent;
    //! (4) an empty id names the root, so every session shares one artifact
    //!     directory;
    //! (5) an unbounded id can overflow a path component and is not a name;
    //! (6) a real id (`UUIDv7`, or a human `sess-1`) must keep loading.
    use super::{validate_session_id, MAX_SESSION_ID_LEN};

    #[test]
    fn a_plain_directory_component_is_accepted() {
        for id in [
            "01948f5c-1f6b-7f0a-9a4e-2fbe0e3d7d10",
            "sess-1",
            "a",
            "team_notes.v2",
            &"x".repeat(MAX_SESSION_ID_LEN),
        ] {
            validate_session_id(id).unwrap_or_else(|error| panic!("{id:?} must pass: {error}"));
        }
    }

    #[test]
    fn a_traversal_id_is_refused_by_name() {
        for id in [
            "../../evil",
            "..",
            ".",
            "/tmp/evil",
            "a/b",
            "..\\evil",
            "",
            "two words",
            "nul\u{0}",
        ] {
            let error = validate_session_id(id).expect_err("a non-name id is refused");
            assert!(
                error.contains("session file's header") && error.contains("start a new session"),
                "the refusal is actionable ({id:?}): {error}"
            );
            if !id.is_empty() {
                assert!(
                    error.contains(&format!("{id:?}")),
                    "the refusal names the offending id ({id:?}): {error}"
                );
            }
        }
    }

    #[test]
    fn an_over_long_id_is_refused() {
        let id = "x".repeat(MAX_SESSION_ID_LEN + 1);
        let error = validate_session_id(&id).expect_err("an unbounded id is refused");
        assert!(error.contains("over the"), "{error}");
    }
}
// ---------------------------------------------------------------------------
// `validate_entry_refs`: the failure list this battery pins, written before the
// uniqueness check existed.
//
// (a) two CONTENT rows share one ordinal -> load refused, naming `mNNNNN`;
// (b) a `seq_watermark` row repeats (a reservation retried after a failed
//     `fsync`) -> load ACCEPTED: the row is not addressable, and refusing it
//     would brick a session the writer itself produced;
// (c) a chunked session (watermark rows above content rows, gaps allowed)
//     loads;
// (d) an un-modeled row carrying a `seq` is content for this check: a foreign
//     writer's duplicate must not slip through because the row parses as
//     `Unknown`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod validate_refs_tests {
    use super::*;

    fn row(json: &str) -> FileEntry {
        serde_json::from_str(json).expect("deserialize entry")
    }

    fn message(id: &str, seq: u64) -> FileEntry {
        row(&format!(
            "{{\"type\":\"message\",\"id\":\"{id}\",\"parentId\":null,\
             \"timestamp\":\"2024-01-01T00:00:00.000Z\",\"seq\":{seq},\
             \"message\":{{\"role\":\"user\",\"content\":\"{id}\",\"timestamp\":0}}}}"
        ))
    }

    fn watermark(id: &str, through: u64) -> FileEntry {
        row(&format!(
            "{{\"type\":\"custom\",\"customType\":\"{SEQ_WATERMARK}\",\
             \"data\":{{\"through\":{through}}},\"id\":\"{id}\",\
             \"parentId\":null,\"timestamp\":\"2024-01-01T00:00:00.000Z\",\
             \"seq\":{through}}}"
        ))
    }

    fn header() -> FileEntry {
        row(
            "{\"type\":\"session\",\"version\":3,\"id\":\"s\",\"cwd\":\"/tmp\",\
             \"timestamp\":\"2024-01-01T00:00:00.000Z\"}",
        )
    }

    #[test]
    fn a_duplicated_content_seq_is_refused_and_named() {
        let entries = vec![
            header(),
            watermark("w1", 106),
            message("a1", 43),
            message("a2", 44),
            message("a3", 43),
        ];
        let error = validate_entry_refs(&entries).expect_err("two rows, one ref");
        assert!(
            error.contains("m00043"),
            "the refusal names the ambiguous ref: {error}"
        );
        assert!(
            error.contains("a3"),
            "the refusal names the offending row: {error}"
        );
        assert!(
            error.contains("repair the file"),
            "the refusal says what the operator can do: {error}"
        );
    }

    #[test]
    fn a_repeated_watermark_row_is_exempt() {
        // The retried-reservation state: the same row on disk twice, same id
        // and same `through`. It is not content and no ref addresses it.
        let entries = vec![
            header(),
            watermark("w1", 64),
            message("a1", 1),
            watermark("w1", 64),
            message("a2", 2),
        ];
        assert_eq!(validate_entry_refs(&entries), Ok(()));
    }

    #[test]
    fn a_chunked_session_loads() {
        // Two reservation boundaries: the watermark rows sit above the content
        // rows and the ordinals they claim are never handed out as content.
        let entries = vec![
            header(),
            watermark("w1", 64),
            message("a1", 1),
            message("a2", 2),
            watermark("w2", 128),
            message("a3", 65),
            message("a4", 66),
        ];
        assert_eq!(validate_entry_refs(&entries), Ok(()));
    }

    #[test]
    fn an_unmodeled_row_carrying_a_seq_is_counted() {
        let foreign = row(
            "{\"type\":\"some_future_kind\",\"id\":\"f1\",\"parentId\":null,\
             \"timestamp\":\"2024-01-01T00:00:00.000Z\",\"seq\":7}",
        );
        assert!(validate_entry_refs(&[header(), message("a1", 7), foreign]).is_err());
    }

    #[test]
    fn a_row_past_the_ref_space_is_refused() {
        let error = validate_entry_refs(&[
            header(),
            message("a1", uh_types::session::MAX_ENTRY_SEQ + 1),
        ])
        .expect_err("an ordinal past the ref space is refused");
        assert!(error.contains("a1"), "names the row: {error}");
    }

    #[test]
    fn a_row_without_a_seq_is_still_refused() {
        let bare = row("{\"type\":\"message\",\"id\":\"e1\",\"parentId\":null,\
             \"timestamp\":\"2024-01-01T00:00:00.000Z\",\
             \"message\":{\"role\":\"user\",\"content\":\"hi\",\"timestamp\":0}}");
        let error = validate_entry_refs(&[header(), bare]).expect_err("no seq");
        assert!(error.contains("entry e1 has no seq"), "{error}");
    }
}
