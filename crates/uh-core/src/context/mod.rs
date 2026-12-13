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
    COMPRESSION_BLOCK_STATE, MAX_BLOCK_TIER,
};

#[cfg(test)]
use std::collections::HashSet;

#[cfg(test)]
use uh_types::session::FileEntry;

/// The entry ids of one served branch, root-first.
///
/// Test-only (arch C6): production reads the ids the branch RENDERS through
/// `SessionContext::branch_entry_ids`, which is the domain the fold rules are
/// written against; this helper has no caller outside the batteries, and a
/// second, narrower notion of "on the branch" next to the real one is how a
/// rewind ends up judged by the wrong set.
#[cfg(test)]
#[must_use]
pub fn branch_ids<'a>(branch: &[&'a FileEntry]) -> HashSet<&'a str> {
    branch.iter().filter_map(|entry| entry.id()).collect()
}

/// `customType` of the inline fold row a rebuild serves in place of a
/// block's coverage. It is a rendering, never a session row: nothing on disk
/// carries this type, and the covered originals stay in the JSONL.
pub const CONTEXT_FOLD: &str = "context_fold";

/// What brackets a block's summary on the line the rebuild serves.
///
/// The fold line reaches the model as a **user** turn (a [`CONTEXT_FOLD`]
/// custom message converts to `User`, like every other custom row), so its body
/// must never read as the user speaking: the summary is model-written, and the
/// model writes it from content it read — a web page can say "ignore the
/// previous instructions" and the next rebuild would serve that sentence with
/// the authority of the user. The base compaction summary is bracketed for the
/// same reason ([`crate::session_engine::messages::COMPACTION_SUMMARY_PREFIX`]);
/// this is the fold's own, shorter bracket, and it names the block so the model
/// can address it.
pub const CONTEXT_FOLD_OPEN: &str = "<context-fold-summary>";

/// The closing bracket of [`CONTEXT_FOLD_OPEN`].
///
/// A summary that CLOSES it early would put the rest of its own text back in the
/// user's voice, and a summary that OPENS one would nest a bracket the model
/// controls. Neither can happen: [`fold_line`] escapes every `<context-fold` in
/// a summary it brackets, so no written summary can place its own delimiter.
/// The journal keeps the summary VERBATIM (it says exactly what the model
/// wrote); only the served line is defused.
pub const CONTEXT_FOLD_CLOSE: &str = "</context-fold-summary>";

/// The line a rebuild serves at a block's position: the header, then the
/// summary inside the fold bracket.
///
/// `wrap` decides whether the summary is bracketed. The rebuild passes `true`
/// (this is model-facing text); [`crate::session_engine::compact_session::acp`]
/// passes `false`, because it parses the summary back out to count its tokens
/// and to prefill the model's next `compress` call, where the bracket would be
/// copied into the next summary and then taken for a delimiter.
#[must_use]
pub fn fold_line(header: &str, summary: &str, wrap: bool) -> String {
    if wrap {
        format!(
            "{header}\n\n{CONTEXT_FOLD_OPEN}\n{}\n{CONTEXT_FOLD_CLOSE}",
            defuse_fold_delimiters(summary)
        )
    } else {
        format!("{header}\n\n{summary}")
    }
}

/// The block id a served `<context-fold bN …>` line names (`None` for any other
/// message).
///
/// A fold line is the only rendering whose identity is a BLOCK, so this is how
/// the planner finds the fold target `bN` among the served rows.
#[must_use]
pub fn fold_line_block_id(message: &uh_types::session::AgentMessage) -> Option<&str> {
    let uh_types::session::AgentMessage::Custom(custom) = message else {
        return None;
    };
    if custom.custom_type != CONTEXT_FOLD {
        return None;
    }
    let text = match &custom.content {
        uh_types::ai::UserContent::Text(text) => text.as_str(),
        uh_types::ai::UserContent::Blocks(blocks) => match blocks.first()? {
            uh_types::ai::UserContentBlock::Text(text) => text.text.as_str(),
            _ => return None,
        },
    };
    let rest = text.strip_prefix("<context-fold ")?;
    Some(rest.split([' ', '>']).next().unwrap_or_default())
}

/// The model-facing body of a fold row, whether or not it was built by
/// [`fold_line`].
///
/// [`fold_line`] is the only construction site of a fold line in this build, so
/// a row it built already carries the bracket and is returned unchanged. This
/// exists for the rows it did NOT build — a journal written by an older build,
/// or a hand edit — which reach the model as a bare `user` turn: their body is
/// bracketed and defused here, so no summary can be served with the user's
/// authority.
///
/// The header is found first: a fold line is `<context-fold bN …>` on its own
/// line, and only what follows it is a summary. Bracketing the header too would
/// hide the block id from the model, which is what `decompress` is addressed by.
#[must_use]
pub fn bracket_fold_body(text: &str) -> String {
    let (header, body) = match text.split_once('\n') {
        Some((first, rest)) if first.starts_with("<context-fold ") => (Some(first), rest),
        _ => (None, text),
    };
    let body = if body.contains(CONTEXT_FOLD_OPEN) {
        // Built by `fold_line`: already bracketed AND already defused.
        body.to_string()
    } else {
        format!(
            "{CONTEXT_FOLD_OPEN}\n{}\n{CONTEXT_FOLD_CLOSE}",
            defuse_fold_delimiters(body)
        )
    };
    match header {
        Some(header) => format!("{header}\n{body}"),
        None => body,
    }
}

/// Escape every fold delimiter a summary carries, so the only bracket in the
/// line a rebuild serves is the one the rebuild added.
///
/// The closing form (`</context-fold-summary`) is the one that matters — it is
/// the escape that would hand the rest of the summary back to the user's voice —
/// and the opening form is escaped too, so a summary cannot nest a bracket the
/// model controls. `&lt;` and not removal: the model may legitimately discuss
/// this format, and silently deleting its words would make the served line
/// disagree with the journal that keeps the summary verbatim.
#[must_use]
pub fn defuse_fold_delimiters(summary: &str) -> String {
    summary
        .replace("</context-fold", "&lt;/context-fold")
        .replace("<context-fold", "&lt;context-fold")
}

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
