//! The `compress` executor: turn one model call into ONE journaled
//! compression block, or into a refusal that left the session untouched.
//!
//! Design from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported. What replaces the reference's proxy-side machinery is owning the
//! agent loop: the branch the model addresses is the session's own served rows
//! (`SessionContext.rows` plus the rows an active block hides,
//! `SessionContext.folded`), and the commit is one `compression_block` row the
//! next rebuild reads back. There is no side store, no second numbering and
//! nothing to renumber per request.
//!
//! The call is decided in three pure stages, in this order, and no stage
//! touches the session:
//! 1. [`super::content`] splits the model's single `content` string into a
//!    range list and the summary it wrote;
//! 2. [`super::range`] resolves the ranges over the served branch (unknown
//!    refs, the already-folded no-op, the coverage floor, the net-shrink gate);
//! 3. [`super::plan`] applies protection, tool-pair widening, media and the
//!    thresholds, and returns the exact coverage to mask.
//!
//! Only a `Fold` plan is committed, and it is committed as ONE row: a refusal
//! anywhere leaves the journal, the context and the prefix cache untouched
//! (reference list 3). The prompt-cache invariant follows from that: the
//! rendered context is a pure function of the journal, so two restarts of the
//! same journal render the same bytes.
//!
//! # Failure list (written BEFORE the code; one test per family below)
//!
//! Commit shape:
//! 1. a successful call journals exactly ONE `compression_block` row, and its
//!    payload round-trips (block id, coverage = ENTRY ids, summary,
//!    compressedTokens = the covered tokens, tier 0);
//! 2. a second call on the same ranges is the documented success no-op: no
//!    second row, and the receipt keeps `NOTHING_TO_DO`;
//! 3. a refusal of ANY gate appends no row at all (the journal is unchanged
//!    byte for byte) — reject atomicity;
//! 4. a refusal that has already mutated is impossible: the block id is
//!    allocated without writing, and nothing masks until the row lands;
//! 5. block ids come from the whole session file: two folds in one session are
//!    `b1` then `b2`, never the same id twice;
//! 6. coverage names entry ids, never refs: the block row holds the ids of the
//!    covered rows, and every covered ref resolved to a row on the branch
//!    (otherwise the batch is refused before the write).
//!
//! The receipt:
//! 7. every note the plan raised reaches the receipt (trimmed, widened,
//!    media, overlap, reversed) — nothing is decided silently;
//! 8. a refusal receipt starts with `[Compression refused` so the NEXT call
//!    reads that exchange as failed (it is then not protected metadata);
//! 9. a no-op receipt starts with `[Compression no-op` for the same reason;
//! 10. a fold receipt names the block, the covered refs, the tokens before and
//!     after and the net gain, and the `<context-fold b1 …>` line the next
//!     turn will serve.
//!
//! The served branch:
//! 11. a ref hidden by an active block stays addressable: a range naming it is
//!     refused by block name (`AlreadyFolded`), never reported as unknown;
//! 12. a range entirely covered by an active block is the success no-op;
//! 13. a failed `compress` result is not protected metadata, a succeeded one is;
//! 14. media with a re-access handle appends the handle to the stored summary
//!     and names it in the receipt; media with no handle refuses the batch.
//!
//! The forcing scale's window (D2a):
//! 15. a call outside the window a nudge opened is refused and journals
//!     nothing (the gate runs before the parser, so no stage has run);
//! 16. a fold that LANDS refreshes the window instead of spending it, so a
//!     second range right after the first is as legitimate as the first;
//! 17. a refusal for any other reason (too small, protected, straddling a
//!     block) leaves the window exactly as it was;
//! 18. the out-of-window refusal says what to do and never a percentage.

use std::collections::{HashMap, HashSet};

use uh_types::ai::{AssistantContentBlock, UserContentBlock};
use uh_types::session::AgentMessage;

use super::content::{self, Request};
use super::plan::{self, Media, Outcome, Role, ServedEntry};
use super::range::{self, NOTHING_TO_DO};
use crate::context::CompressionBlock;
use crate::session_engine::compaction_arms::WindowCredit;
use crate::session::manager::{format_iso_now, SessionManager};

/// The receipt prefixes that mark an exchange as having applied NOTHING: the
/// next call reads them and stops protecting that exchange (objective rule 7,
/// reference #4289/#4527). A success keeps the exchange protected.
const FAILED_PREFIXES: [&str; 3] = [
    "[Compression FAILED",
    "[Compression refused",
    "[Compression no-op",
];

/// What one `compress` call did to the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    /// The text the model reads.
    pub text: String,
    /// Whether a block row was journaled (the caller must then rebuild the
    /// live loop context; a refusal or a no-op changes nothing).
    pub applied: bool,
    /// The block that landed, when one did: what a transport publishes as the
    /// session's `context_fold` event. `None` on every refusal and no-op, so a
    /// transport can never announce a fold that wrote nothing.
    pub fold: Option<FoldEvent>,
}

/// One journaled block, in the shape an observability surface needs (no
/// summary: a block's text is context, not an event).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoldEvent {
    pub block_id: String,
    /// The covered rows' persisted refs, in branch order.
    pub refs: Vec<String>,
    /// The covered rows' token estimate.
    pub tokens_before: u64,
    /// The stored summary's token estimate.
    pub tokens_after: u64,
    /// `tokens_before - tokens_after`.
    pub gain: u64,
}

impl Receipt {
    /// A refusal: nothing was folded, and the exchange is not metadata.
    fn refused(text: impl std::fmt::Display) -> Self {
        Self {
            text: format!("[Compression refused: {text}]"),
            applied: false,
            fold: None,
        }
    }

    /// A success no-op (a pure resubmission): nothing was folded either, and
    /// the model must not resend the same ranges.
    fn no_op(notes: &[range::Note]) -> Self {
        let mut text = format!("[Compression no-op: {NOTHING_TO_DO}]");
        for note in notes {
            text.push('\n');
            text.push_str(&note.message());
        }
        Self {
            text,
            applied: false,
            fold: None,
        }
    }
}

/// The refusal a call outside the nudge window gets: it says what makes a fold
/// legitimate and where the foldable ranges are, and never how full the context
/// is (the band is a threshold, not a percentage of the context).
pub const NO_WINDOW_REFUSAL: &str = "compress is only legitimate inside the window a context nudge \
opens. Keep working on the task; the engine nudges you when folding is worth it, and \
`acp_status` lists the ranges available then. Nothing was folded.";

/// One addressable row of the compression branch: the executor's copy, so the
/// [`ServedEntry`] borrows below own their data.
struct Row {
    reference: String,
    entry_id: String,
    tokens: u32,
    role: Role,
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    tool_failed: bool,
    media: Option<Media>,
    covered_by: Option<String>,
}

impl Row {
    fn view(&self) -> ServedEntry<'_> {
        ServedEntry {
            id: &self.reference,
            tokens: self.tokens,
            role: self.role,
            tool_call_id: self.tool_call_id.as_deref(),
            tool_name: self.tool_name.as_deref(),
            tool_failed: self.tool_failed,
            media: self.media.clone(),
            covered_by: self.covered_by.as_deref(),
        }
    }
}

/// Run one `compress` call against the session.
///
/// `call_id` is the tool call id of the exchange: it is stored as the block's
/// `runId` (V0 composes one block per call, so the call IS the run) and it is
/// the only identity a later audit needs.
///
/// # Errors
/// Only a journal write can fail (an I/O error): every model-facing outcome is
/// a [`Receipt`], because a refusal is an answer, not a tool crash.
pub fn execute(
    session: &mut SessionManager,
    call_id: &str,
    content: &str,
    window: &WindowCredit,
) -> anyhow::Result<Receipt> {
    // The forcing scale's one gate, and it runs first: outside the window the
    // call is refused before any stage parsed, resolved or wrote anything.
    if !window.is_open() {
        return Ok(Receipt::refused(NO_WINDOW_REFUSAL));
    }
    let request = match content::parse(content) {
        Ok(request) => request,
        Err(error) => return Ok(Receipt::refused(error)),
    };
    let served = session.active_context();
    let entries = branch(&served);

    let range_branch = range::Branch::new(
        entries
            .iter()
            .map(|entry| range::BranchEntry {
                id: entry.reference.clone(),
                tokens: entry.tokens,
            })
            .collect(),
        entries
            .iter()
            .filter(|entry| entry.covered_by.is_some())
            .map(|entry| entry.reference.clone())
            .collect::<HashSet<_>>(),
    );
    let summary_tokens = content::tokens(&request.summary);
    let decision = match range::plan(&range_branch, &request.ranges, summary_tokens) {
        Ok(decision) => decision,
        Err(error) => return Ok(Receipt::refused(error)),
    };
    let views: Vec<ServedEntry<'_>> = entries.iter().map(Row::view).collect();
    let plan = match plan::plan(&views, decision) {
        Ok(Outcome::Fold(plan)) => plan,
        Ok(Outcome::NothingToDo { notes }) => return Ok(Receipt::no_op(&notes)),
        Err(error) => return Ok(Receipt::refused(error)),
    };

    // Every covered ref must name a row of this branch: a coverage the rebuild
    // cannot place would mask nothing or mask the wrong entry (the one silent
    // corruption a fold can commit). Refused BEFORE the write.
    let by_ref: HashMap<&str, &Row> = entries
        .iter()
        .map(|entry| (entry.reference.as_str(), entry))
        .collect();
    let mut coverage: Vec<String> = Vec::with_capacity(plan.covered_ids.len());
    for reference in &plan.covered_ids {
        match by_ref.get(reference.as_str()) {
            Some(entry) => coverage.push(entry.entry_id.clone()),
            None => {
                return Ok(Receipt::refused(format!(
                    "this call's coverage names {reference}, which is not on the served branch — \
                     nothing was folded"
                )))
            }
        }
    }
    let block_id = session.next_compression_block_id();
    let summary = summary_with_handles(&request, &plan.media_handles);
    let block = CompressionBlock {
        block_id: block_id.clone(),
        run_id: call_id.to_string(),
        // One tier in V0: no tiered compaction exists yet, so the field is
        // written as 0 and read as 0 (see `CompressionBlock`).
        tier: 0,
        topic: request.topic,
        summary,
        coverage,
        compressed_tokens: u64::from(plan.covered_tokens),
        created_at: format_iso_now(),
    };
    session.append_compression_block(&block)?;
    // The fold LANDED: the window is refreshed, never spent — folding is what
    // the window asked for, so the next consumed range is as legitimate as
    // this one. (A refusal returned above leaves the credit untouched.)
    window.open();
    Ok(Receipt {
        text: fold_receipt(&block_id, &plan),
        applied: true,
        fold: Some(FoldEvent {
            block_id,
            refs: plan.covered_ids.clone(),
            tokens_before: u64::from(plan.covered_tokens),
            tokens_after: u64::from(plan.summary_tokens),
            gain: u64::try_from(plan.net_gain).unwrap_or_default(),
        }),
    })
}

/// The compression branch of one served context, in BRANCH order.
///
/// Both lists are already in branch order (the rebuild walks once); the rows an
/// active block hides carry the ordinal they had in that walk
/// ([`crate::session::FoldedRow::position`]), so a two-way merge restores the
/// journal order the grammar and the protection windows depend on — without
/// walking the session a second time.
fn branch(context: &crate::session::SessionContext) -> Vec<Row> {
    let mut entries: Vec<Row> = Vec::new();
    let mut served = context.rows.iter().peekable();
    let mut folded = context.folded.iter().peekable();
    loop {
        let take_folded = match (served.peek(), folded.peek()) {
            (Some(row), Some(hidden)) => hidden.position <= row.position,
            (None, Some(_)) => true,
            _ => false,
        };
        if take_folded {
            let Some(hidden) = folded.next() else { break };
            if let Some(entry) = entry_of(
                hidden.reference.as_deref(),
                &hidden.entry_id,
                &hidden.message,
                Some(&hidden.block_id),
            ) {
                entries.push(entry);
            }
            continue;
        }
        let Some(row) = served.next() else { break };
        let Some(message) = context.messages.get(row.message_index) else {
            continue;
        };
        if let Some(entry) = entry_of(row.reference.as_deref(), &row.entry_id, message, None) {
            entries.push(entry);
        }
    }
    entries
}

/// One row as the planner sees it, or `None` for a row that is not addressable
/// (no persisted ref: the compaction summary and a fold line itself).
fn entry_of(
    reference: Option<&str>,
    entry_id: &str,
    message: &AgentMessage,
    covered_by: Option<&str>,
) -> Option<Row> {
    let reference = reference?;
    let (role, tool_call_id, tool_name) = exchange_of(message);
    Some(Row {
        reference: reference.to_string(),
        entry_id: entry_id.to_string(),
        tokens: u32::try_from(crate::session_engine::compaction::estimate_tokens(message))
            .unwrap_or(u32::MAX),
        role,
        tool_call_id: tool_call_id.map(str::to_string),
        tool_name: tool_name.map(str::to_string),
        tool_failed: acp_exchange_failed(message),
        media: media_of(message),
        covered_by: covered_by.map(str::to_string),
    })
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
                return (Role::ToolCall, Some(call.id.as_str()), Some(call.name.as_str()));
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
    if !plan::ACP_TOOLS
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
        } else if image_path(&image.rest).is_some_and(|path| std::path::Path::new(&path).exists())
        {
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

/// The stored summary: what the model wrote, plus the media re-access handles
/// appended MECHANICALLY (never left to the model's discretion, refinement G).
fn summary_with_handles(request: &Request, handles: &[plan::MediaHandle]) -> String {
    if handles.is_empty() {
        return request.summary.clone();
    }
    let mut summary = request.summary.clone();
    summary.push_str("\n\nMedia re-access handles:\n");
    for handle in handles {
        summary.push_str("- ");
        summary.push_str(&handle.reference);
        summary.push_str(" → ");
        summary.push_str(&handle.handle);
        summary.push('\n');
    }
    summary.trim_end().to_string()
}

/// The success receipt: the block, the tokens on both sides, the net gain, the
/// fold line the next turn serves, and every note the plan raised.
fn fold_receipt(block_id: &str, plan: &plan::FoldPlan) -> String {
    let refs: Vec<String> = plan.covered_ids.clone();
    let header = crate::context::fold_header(block_id, &refs);
    let entries = refs.len();
    let mut text = format!(
        "Compressed {entries} message(s) into {block_id} ({header}): {} tokens → {} tokens, \
         {} saved.",
        plan.covered_tokens, plan.summary_tokens, plan.net_gain
    );
    for adjustment in &plan.adjustments {
        text.push('\n');
        text.push_str(&adjustment.message());
    }
    text.push_str("\nThe next turn serves one line in their place. `decompress({\"blockIds\": [\"");
    text.push_str(block_id);
    text.push_str("\"]})` puts the originals back.");
    text
}

#[cfg(test)]
mod tests {
    use super::{execute, Receipt, FAILED_PREFIXES, NO_WINDOW_REFUSAL};
    use crate::session_engine::compaction_arms::window::WINDOW_TURNS;
    use crate::session_engine::compaction_arms::WindowCredit;
    use crate::context::{BlockJournal, CompressionBlock};
    use crate::session::manager::SessionManager;
    use uh_types::session::AgentMessage;

    fn new_session() -> SessionManager {
        SessionManager::in_memory(std::path::Path::new("/tmp/uh-compress-exec"))
    }

    fn user(text: &str) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn assistant_call(call_id: &str) -> AgentMessage {
        AgentMessage::Assistant(uh_types::ai::AssistantMessage {
            content: vec![uh_types::ai::AssistantContentBlock::ToolCall(
                uh_types::ai::ToolCall {
                    id: call_id.to_string(),
                    name: "compress".to_string(),
                    arguments: serde_json::Map::default(),
                    thought_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: "openai-completions".to_string(),
            provider: "test".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: uh_types::ai::Usage::default(),
            stop_reason: uh_types::ai::StopReason::ToolUse,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn tool_result(call_id: &str, text: &str) -> AgentMessage {
        AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
            tool_call_id: call_id.to_string(),
            tool_name: "compress".to_string(),
            content: vec![uh_types::ai::UserContentBlock::Text(
                uh_types::ai::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            details: None,
            is_error: false,
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    fn image(rest: serde_json::Map<String, serde_json::Value>) -> AgentMessage {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Blocks(vec![
                uh_types::ai::UserContentBlock::Image(uh_types::ai::ImageContent {
                    data: String::new(),
                    mime_type: "image/png".to_string(),
                    rest,
                }),
            ]),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    }

    /// `count` message rows of `tokens` tokens each (chars/4); returns every
    /// ref the file minted, in branch order.
    fn seed(session: &mut SessionManager, count: usize, tokens: usize) -> Vec<String> {
        let text = "x".repeat(tokens * 4);
        for _ in 0..count {
            session.append_message(user(&text)).expect("append");
        }
        refs(session)
    }

    fn refs(session: &SessionManager) -> Vec<String> {
        session
            .retained_entries()
            .iter()
            .filter_map(uh_types::session::FileEntry::ref_id)
            .collect()
    }

    fn blocks(session: &SessionManager) -> Vec<CompressionBlock> {
        BlockJournal::scan(session.retained_entries())
            .expect("journal")
            .blocks()
            .iter()
            .map(|block| block.block.clone())
            .collect()
    }

    fn block_rows(session: &SessionManager) -> usize {
        session
            .retained_entries()
            .iter()
            .filter(|entry| CompressionBlock::from_entry(entry).is_some())
            .count()
    }

    /// An open window: the state every foldable test needs (the gate itself is
    /// covered by the 15–18 battery below).
    fn open_window() -> WindowCredit {
        let window = WindowCredit::default();
        window.open();
        window
    }

    fn fold(session: &mut SessionManager, call: &str, ranges: &str, summary: &str) -> Receipt {
        let content = format!("{ranges} folded\n{summary}");
        execute(session, call, &content, &open_window()).expect("executor")
    }

    /// The shape every foldable test uses: 12 rows of 700 tokens, so the recent
    /// tail (5 000 tokens) stops after `refs[2]` and `refs[0..3]` fold.
    fn foldable() -> (SessionManager, Vec<String>) {
        let mut session = new_session();
        let refs = seed(&mut session, 12, 700);
        (session, refs)
    }

    // 1: one row, its payload round-trips, coverage holds ENTRY ids.
    #[test]
    fn e01_one_row_with_the_expected_payload() {
        let (mut session, refs) = foldable();
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[1]),
            "the first two messages, summarised",
        );
        assert!(receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.starts_with("Compressed 2 message(s) into b1"),
            "{}",
            receipt.text
        );
        let blocks = blocks(&session);
        assert_eq!(blocks.len(), 1);
        let block = &blocks[0];
        assert_eq!(block.block_id, "b1");
        assert_eq!(block.run_id, "call-1");
        assert_eq!(block.tier, 0);
        assert_eq!(block.coverage.len(), 2);
        assert!(
            block.coverage.iter().all(|id| !id.starts_with('m')),
            "entry ids, not refs: {:?}",
            block.coverage
        );
        assert_eq!(block.compressed_tokens, 1_400);
        assert_eq!(block.topic, "folded");
    }

    // 2: a resubmission is the documented no-op with no second row.
    #[test]
    fn e02_resubmission_is_a_no_op() {
        let (mut session, refs) = foldable();
        let ranges = format!("{}–{}", refs[0], refs[1]);
        assert!(fold(&mut session, "call-1", &ranges, "first summary of the two").applied);
        let again = fold(&mut session, "call-2", &ranges, "first summary of the two");
        assert!(!again.applied);
        assert!(again.text.starts_with("[Compression no-op:"), "{}", again.text);
        assert!(
            again.text.contains("do not resend these ranges"),
            "{}",
            again.text
        );
        assert_eq!(block_rows(&session), 1);
    }

    // 3: a refusal writes nothing at all.
    #[test]
    fn e03_a_refusal_appends_no_row() {
        let mut session = new_session();
        let refs = seed(&mut session, 12, 600);
        let before = session.retained_entries().len();
        // One row is 600 tokens: under the 1 250-token coverage floor.
        let receipt = fold(
            &mut session,
            "call-1",
            refs[0].as_str(),
            "a summary that says nothing useful",
        );
        assert!(!receipt.applied);
        assert!(
            receipt.text.starts_with("[Compression refused:"),
            "{}",
            receipt.text
        );
        assert!(receipt.text.contains("too small"), "{}", receipt.text);
        assert_eq!(session.retained_entries().len(), before);
        assert_eq!(block_rows(&session), 0);
    }

    // 4: a refusal leaves the served context untouched, and allocates no id.
    #[test]
    fn e04_a_refusal_leaves_the_context_untouched() {
        let (mut session, refs) = foldable();
        let before = refs_of(&session);
        let receipt = fold(&mut session, "call-1", refs[0].as_str(), "no");
        assert!(!receipt.applied);
        assert_eq!(before, refs_of(&session));
        assert_eq!(session.next_compression_block_id(), "b1");
    }

    fn refs_of(session: &SessionManager) -> Vec<String> {
        session
            .active_context()
            .rows
            .iter()
            .filter_map(|row| row.reference.clone())
            .collect()
    }

    // 5: two folds get two ids, never the same one twice.
    #[test]
    fn e05_block_ids_never_repeat() {
        let mut session = new_session();
        let refs = seed(&mut session, 16, 600);
        let first = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[2]),
            "the first three messages",
        );
        assert!(first.text.contains("into b1"), "{}", first.text);
        let second = fold(
            &mut session,
            "call-2",
            &format!("{}–{}", refs[3], refs[5]),
            "the second three messages",
        );
        assert!(second.text.contains("into b2"), "{}", second.text);
        assert_eq!(block_rows(&session), 2);
    }

    // 6: every covered ref resolves to a branch row (the coverage is exactly
    // the ids the rebuild can place).
    #[test]
    fn e06_coverage_is_the_branch_rows() {
        let (mut session, refs) = foldable();
        let ids: Vec<String> = session
            .retained_entries()
            .iter()
            .filter(|entry| entry.ref_id().is_some())
            .filter_map(|entry| entry.id().map(str::to_string))
            .collect();
        fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[2]),
            "three messages summarised here",
        );
        let block = blocks(&session).remove(0);
        assert_eq!(block.coverage, ids[..3].to_vec());
    }

    // 7 + 10: the receipt carries every note, the block, the refs and the gain.
    #[test]
    fn e07_receipt_keeps_every_note_and_the_fold_line() {
        let (mut session, refs) = foldable();
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[2], refs[0]),
            "the first three messages",
        );
        assert!(receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.contains("were given reversed"),
            "{}",
            receipt.text
        );
        assert!(receipt.text.contains("<context-fold b1 "), "{}", receipt.text);
        assert!(receipt.text.contains("2100 tokens → "), "{}", receipt.text);
        assert!(receipt.text.contains("b1"), "{}", receipt.text);
    }

    // 8 + 9: the prefixes the next call reads are the documented ones.
    #[test]
    fn e08_receipt_prefixes_are_machine_readable() {
        let (mut session, refs) = foldable();
        let refused = fold(&mut session, "call-1", "m99999", "whatever summary");
        assert!(
            refused.text.starts_with(FAILED_PREFIXES[1]),
            "{}",
            refused.text
        );
        let ranges = format!("{}–{}", refs[0], refs[1]);
        assert!(fold(&mut session, "call-2", &ranges, "the first two messages here").applied);
        let no_op = fold(&mut session, "call-3", &ranges, "the first two messages here");
        assert!(no_op.text.starts_with(FAILED_PREFIXES[2]), "{}", no_op.text);
    }

    // 11: a ref hidden by an active block is refused BY BLOCK NAME.
    #[test]
    fn e11_hidden_ref_is_refused_by_block_name() {
        let (mut session, refs) = foldable();
        assert!(fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[1]),
            "the first two messages here"
        )
        .applied);
        // One covered ref inside a range whose fresh part is big enough to
        // pass the coverage floor, so the STRADDLE gate is what refuses it.
        let receipt = fold(
            &mut session,
            "call-2",
            &format!("{}–{}", refs[1], refs[3]),
            "a summary spanning the block",
        );
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(receipt.text.contains("b1"), "{}", receipt.text);
        assert!(
            receipt.text.contains("already covered"),
            "{}",
            receipt.text
        );
        assert_eq!(block_rows(&session), 1);
    }

    // 12: a range entirely inside an active block is a success no-op.
    #[test]
    fn e12_fully_covered_range_is_a_no_op() {
        let (mut session, refs) = foldable();
        let ranges = format!("{}–{}", refs[0], refs[1]);
        assert!(fold(&mut session, "call-1", &ranges, "the first two messages here").applied);
        let again = fold(&mut session, "call-2", &ranges, "the first two messages here");
        assert!(!again.applied);
        assert!(again.text.starts_with("[Compression no-op:"), "{}", again.text);
    }

    // 13: a FAILED compress exchange is foldable, a succeeded one is not.
    #[test]
    fn e13_failed_exchange_is_not_protected() {
        let (mut session, _refs) = foldable();
        for (index, text) in [
            "[Compression refused: nothing foldable]",
            "Compressed 2 message(s) into b9",
        ]
        .into_iter()
        .enumerate()
        {
            let call = format!("c{index}");
            session.append_message(assistant_call(&call)).expect("assistant");
            session.append_message(tool_result(&call, text)).expect("result");
        }
        let entries = super::branch(&session.active_context());
        let failed = entries
            .iter()
            .find(|entry| {
                entry.role == crate::tools::compress::plan::Role::ToolResult
                    && entry.tool_call_id.as_deref() == Some("c0")
            })
            .expect("the failed exchange");
        assert!(failed.tool_failed, "the refusal is not metadata");
        let succeeded = entries
            .iter()
            .find(|entry| {
                entry.role == crate::tools::compress::plan::Role::ToolResult
                    && entry.tool_call_id.as_deref() == Some("c1")
            })
            .expect("the succeeded exchange");
        assert!(!succeeded.tool_failed, "a fold stays protected");
    }

    // 15: outside the window the call is refused and journals nothing, even
    // when its ranges would fold cleanly in one.
    #[test]
    fn e15_outside_the_window_refuses_and_writes_nothing() {
        let (mut session, refs) = foldable();
        let closed = WindowCredit::default();
        let before = session.retained_entries().len();
        let ranges = format!("{}–{}", refs[0], refs[1]);
        let receipt = execute(
            &mut session,
            "call-1",
            &format!("{ranges} folded\nthe first two messages here"),
            &closed,
        )
        .expect("executor");
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.starts_with("[Compression refused:"),
            "{}",
            receipt.text
        );
        assert_eq!(receipt.fold, None, "no fold event for a refusal");
        assert_eq!(session.retained_entries().len(), before);
        assert_eq!(block_rows(&session), 0);
        assert_eq!(session.next_compression_block_id(), "b1");
    }

    // 16: a fold that lands refreshes the window instead of spending it.
    #[test]
    fn e16_a_landed_fold_refreshes_the_window() {
        // 20 rows of 700 tokens: the recent tail keeps the last 7, so two
        // disjoint multi-row ranges stay above the 1 250-token floor.
        let mut session = new_session();
        let refs = seed(&mut session, 20, 700);
        let window = open_window();
        // Spend 3 turns of the 20-turn credit, then fold.
        for _ in 0..3 {
            window.tick();
        }
        assert_eq!(window.turns_left(), WINDOW_TURNS - 3);
        let receipt = execute(
            &mut session,
            "call-1",
            &format!(
                "{}–{} folded\n## Summary\nThe first four messages, summarised in enough words to \
                 pass the summary floor.",
                refs[0], refs[3]
            ),
            &window,
        )
        .expect("executor");
        assert!(receipt.applied, "{}", receipt.text);
        assert_eq!(window.turns_left(), WINDOW_TURNS, "refreshed, not spent");
        assert!(window.is_open());
        // …and the very next fold is legitimate too.
        let second = execute(
            &mut session,
            "call-2",
            &format!(
                "{}–{} folded\n## Summary\nThe three messages after the first block, summarised \
                 in enough words to pass the summary floor.",
                refs[4], refs[6]
            ),
            &window,
        )
        .expect("executor");
        assert!(second.applied, "{}", second.text);
        assert_eq!(block_count(&session), 2, "two blocks, two folds");
    }

    fn block_count(session: &SessionManager) -> usize {
        blocks(session).len()
    }

    // 17: a refusal for another reason leaves the credit exactly as it was,
    // and a closed window is never opened by a refusal.
    #[test]
    fn e17_other_refusals_do_not_spend_the_credit() {
        let mut session = new_session();
        let refs = seed(&mut session, 12, 600);
        let window = open_window();
        window.tick();
        let left = window.turns_left();
        // Under the coverage floor: a refusal, not a fold.
        let receipt = execute(
            &mut session,
            "call-1",
            &format!("{} folded\na summary that says nothing useful", refs[0]),
            &window,
        )
        .expect("executor");
        assert!(!receipt.applied, "{}", receipt.text);
        assert_eq!(window.turns_left(), left, "a refusal spends nothing");

        // The same call with the window closed writes nothing and opens nothing.
        let closed = WindowCredit::default();
        let receipt = execute(
            &mut session,
            "call-2",
            &format!("{} folded\na summary that says nothing useful", refs[0]),
            &closed,
        )
        .expect("executor");
        assert!(!receipt.applied);
        assert!(!closed.is_open());
    }

    // 18: the out-of-window refusal says what to do and leaks no percentage.
    #[test]
    fn e18_the_window_refusal_is_actionable_and_percentage_free() {
        assert!(NO_WINDOW_REFUSAL.contains("nudge"));
        assert!(NO_WINDOW_REFUSAL.contains("acp_status"));
        assert!(!NO_WINDOW_REFUSAL.contains('%'));
        assert!(!NO_WINDOW_REFUSAL.contains("window of "));
    }

    // 14: a media handle rides the stored summary and the receipt; media with
    // no handle refuses the batch.
    #[test]
    fn e14_media_handles_are_appended_and_unhandled_media_refuses() {
        let mut handled = serde_json::Map::new();
        handled.insert(
            "url".to_string(),
            serde_json::Value::String("https://example.test/a.png".to_string()),
        );
        let mut session = new_session();
        session.append_message(image(handled)).expect("image");
        let refs = seed(&mut session, 12, 700);
        let receipt = fold(
            &mut session,
            "call-1",
            &format!("{}–{}", refs[0], refs[2]),
            "several messages including one handled image",
        );
        assert!(receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.contains("https://example.test/a.png"),
            "{}",
            receipt.text
        );
        let block = blocks(&session).remove(0);
        assert!(
            block.summary.contains("https://example.test/a.png"),
            "{}",
            block.summary
        );

        // No handle: the bytes cannot be restored, so the batch is refused.
        let mut session = new_session();
        session
            .append_message(image(serde_json::Map::new()))
            .expect("image");
        let refs = seed(&mut session, 12, 700);
        let receipt = fold(
            &mut session,
            "call-2",
            &format!("{}–{}", refs[0], refs[2]),
            "several messages including one bare image",
        );
        assert!(!receipt.applied, "{}", receipt.text);
        assert!(
            receipt.text.contains("no re-access handle"),
            "{}",
            receipt.text
        );
    }
}
