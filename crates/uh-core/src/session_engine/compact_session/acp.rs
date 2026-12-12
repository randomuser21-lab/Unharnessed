//! Agent-driven dynamic compaction (billion-context style): reversible,
//! range-based context editing the model drives itself.
//!
//! The model-visible messages are annotated with `<acp tokens=".." type="..">mNNNNN</acp>`
//! tags (one per message, m00001.. in order); the agent then calls the
//! `compress` tool with a one-string block form naming the ranges to fold into
//! a summary it writes. The originals are copied into the reversible
//! [`ContextSideStore`] under `b{n}` keys, a compaction entry is appended, and
//! the live agent context is rebuilt so the range collapses to the summary.
//! `acp_status` reports the context estimate, window, threshold and the
//! compressible range. Reversible (the store keeps the bytes), range-based, and
//! prefix-cache friendly (tags are stable per request).
//!
//! Agent-driven compaction + nudge adapted from billion-context
//! (<https://github.com/ranxianglei/billion-context>, MIT).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use uh_agent::agent::Agent;
use uh_types::session::AgentMessage as SessionAgentMessage;

use super::super::compaction::{compaction_threshold, estimate_context_tokens, CompactionSettings};
use super::context_store::ContextSideStore;
use crate::session::manager::SessionManager;
use std::fmt::Write as _;

/// Build one addressable-message tag: `<acp tokens=".." type="..">mNNNNN</acp>`.
/// `index` is 1-based (m00001 is the first message); `tokens` is the
/// approximate size and `kind` the content type (`user` / `assistant` / `tool`).
#[must_use]
pub fn acp_tag(index: usize, tokens: u64, kind: &str) -> String {
    format!("<acp tokens=\"{tokens}\" type=\"{kind}\">m{index:05}</acp>")
}

/// The shared runtime the `compress` / `acp_status` tools reach: the live
/// session (for the addressable entries and the compaction append), the
/// reversible side store (originals land here), the agent (context rebuild), the
/// model window and the recent-keep budget.
pub struct AcpRuntime {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub store: ContextSideStore,
    pub agent: OnceLock<Arc<Agent>>,
    pub window: u64,
    pub keep_recent: u64,
    /// Monotonic block-key counter: `compress` hands out `b1, b2, ...` across
    /// the whole session (seeded from the store) so a second call never
    /// overwrites the first call blocks.
    block_counter: AtomicU64,
}

impl AcpRuntime {
    #[must_use]
    pub fn new(
        session: Arc<tokio::sync::Mutex<SessionManager>>,
        store: ContextSideStore,
        window: u64,
        keep_recent: u64,
    ) -> Self {
        let block_counter = AtomicU64::new(store.max_block_index());
        Self {
            session,
            store,
            agent: OnceLock::new(),
            window,
            keep_recent,
            block_counter,
        }
    }

    /// Install the agent once it is built (the context rebuild target).
    pub fn set_agent(&self, agent: Arc<Agent>) {
        let _ = self.agent.set(agent);
    }
}

/// One parsed compress block: a 1-based inclusive message range, an optional
/// topic, and the summary the model wrote for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressBlock {
    pub start: usize,
    pub end: usize,
    pub topic: Option<String>,
    pub summary: String,
}

/// Parse the lenient one-string compress content form into blocks.
///
/// Each block starts with a header line `mNNNNN-mNNNNN[ topic]` (the separator
/// may be a hyphen or an en-dash, and a single `mNNNNN` is accepted as a
/// one-message range); every following line until the next header (or the end)
/// is that block's summary. A header with no summary is kept with an empty
/// summary; a leading run of lines before the first header is ignored (there is
/// no range to attach it to). Parsing never fails: malformed input yields no
/// blocks (an empty `Vec`) or the blocks it could read.
#[must_use]
pub fn parse_compress_content(content: &str) -> Vec<CompressBlock> {
    let mut blocks: Vec<CompressBlock> = Vec::new();
    let mut current: Option<(usize, usize, Option<String>, Vec<&str>)> = None;
    for line in content.lines() {
        if let Some((start, end, topic)) = parse_header(line) {
            if let Some((s, e, t, body)) = current.take() {
                blocks.push(finish_block(s, e, t, body));
            }
            current = Some((start, end, topic, Vec::new()));
        } else if let Some((_, _, _, body)) = current.as_mut() {
            body.push(line);
        }
    }
    if let Some((s, e, t, body)) = current.take() {
        blocks.push(finish_block(s, e, t, body));
    }
    blocks
}

#[allow(clippy::needless_pass_by_value)]
fn finish_block(start: usize, end: usize, topic: Option<String>, body: Vec<&str>) -> CompressBlock {
    CompressBlock {
        start,
        end,
        topic,
        summary: body.join("\n").trim().to_string(),
    }
}

/// Parse a header line `mNNNNN<sep>mNNNNN[ topic]` (or a single `mNNNNN`).
///
/// The first ref must be a STANDALONE token at the start of the line: after
/// its digits the next char is end-of-line, whitespace, `-` or an en-dash. A
/// ref glued to another token (`m00132abc`, `m00132:`) or embedded mid-line
/// (`(m00132)`, `text m00132`) is NOT a header, so a summary that quotes a
/// message ref never falsely splits a block.
fn parse_header(line: &str) -> Option<(usize, usize, Option<String>)> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix('m')?;
    let (first, tail) = split_ref(rest)?;
    let boundary = tail.is_empty()
        || tail.starts_with(' ')
        || tail.starts_with('\t')
        || tail.starts_with('-')
        || tail.starts_with('\u{2013}');
    if !boundary {
        return None;
    }
    let start = first;
    // A range separator (`-` or en-dash) followed by a second ref.
    if let Some(after) = tail
        .strip_prefix('-')
        .or_else(|| tail.strip_prefix('\u{2013}'))
    {
        let after = after.trim_start();
        if let Some(after) = after.strip_prefix('m') {
            let (second, topic) = split_ref(after)?;
            let topic = topic.trim();
            return Some((
                start,
                second,
                (!topic.is_empty()).then(|| topic.to_string()),
            ));
        }
    }
    // Single-ref form: the tail (if any) is the topic.
    let topic = tail.trim();
    Some((start, start, (!topic.is_empty()).then(|| topic.to_string())))
}

/// Split the leading digits of `s` (the 1-based ref number) from the remainder.
fn split_ref(s: &str) -> Option<(usize, &str)> {
    let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    let number: usize = digits.parse().ok()?;
    Some((number, &s[digits.len()..]))
}

/// The 1-based message index a `mNNNNN` ref names, or `None` when malformed.
#[must_use]
pub fn ref_index(reference: &str) -> Option<usize> {
    let trimmed = reference.trim();
    let digits = trimmed.strip_prefix('m')?;
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The text of a session message (concatenated text blocks), for the store copy.
fn message_text(message: &SessionAgentMessage) -> String {
    use uh_types::ai::{AssistantContentBlock, UserContentBlock};
    match message {
        SessionAgentMessage::User(user) => user.content.text(),
        SessionAgentMessage::Custom(custom) => custom.content.text(),
        SessionAgentMessage::Assistant(assistant) => assistant
            .content
            .iter()
            .map(|block| match block {
                AssistantContentBlock::Text(text) => text.text.clone(),
                AssistantContentBlock::Thinking(thinking) => thinking.thinking.clone(),
                AssistantContentBlock::ToolCall(call) => format!(
                    "{}({})",
                    call.name,
                    serde_json::to_string(&call.arguments).unwrap_or_default()
                ),
                // Un-modeled block: its verbatim JSON is the text content.
                AssistantContentBlock::Raw(value) => {
                    serde_json::to_string(value).unwrap_or_default()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        SessionAgentMessage::ToolResult(result) => result
            .content
            .iter()
            .filter_map(|block| match block {
                UserContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        SessionAgentMessage::BashExecution(bash) => {
            format!("$ {}\n{}", bash.command, bash.output)
        }
        SessionAgentMessage::CompactionSummary(summary) => summary.summary.clone(),
    }
}

/// The active path addressable messages paired with their entry ids, in the
/// POST-conversion order the `mNNNNN` tags name.
///
/// This MUST mirror the index space `annotate` numbers: `annotate` runs on the
/// wire messages produced by `engine_convert_to_llm`, which drops bookkeeping
/// custom rows and excluded bash (see `messages::is_context_message`) and
/// synthesizes the compaction summary. So we rebuild `build_session_context`
/// message production WITH entry ids (compaction summary included) and then
/// apply the SAME drop predicate, keeping the two index spaces aligned.
fn addressable(session: &SessionManager) -> Vec<(String, SessionAgentMessage)> {
    use uh_types::session::{CompactionSummaryMessage, FileEntry};
    let entries = session.retained_entries();
    let path = super::branch_entries(entries, session.get_leaf_id());
    let id_of = |entry: &FileEntry| entry.id().unwrap_or_default().to_string();
    let push = |entry: &FileEntry, out: &mut Vec<(String, SessionAgentMessage)>| match entry {
        FileEntry::Message { message, .. } => out.push((id_of(entry), message.clone())),
        FileEntry::CustomMessage { payload, .. } => out.push((
            id_of(entry),
            SessionAgentMessage::Custom(crate::session::create_custom_message(payload, entry)),
        )),
        _ => {}
    };
    let mut pre: Vec<(String, SessionAgentMessage)> = Vec::new();
    // Mirror build_session_context: the LAST compaction on the path is the
    // active boundary; its summary leads, then the retained tail, then the
    // rows after it.
    let compaction = path
        .iter()
        .rposition(|e| matches!(e, FileEntry::Compaction { .. }));
    if let Some(ci) = compaction {
        let payload = match &path[ci] {
            FileEntry::Compaction { payload, .. } => payload.clone(),
            _ => unreachable!("compaction index checked above"),
        };
        let first_kept_id = payload.first_kept_entry_id.clone();
        let mut retained: Vec<(String, SessionAgentMessage)> = Vec::new();
        let mut found_first_kept = false;
        for entry in &path[..ci] {
            if id_of(entry) == first_kept_id {
                found_first_kept = true;
            }
            if found_first_kept {
                push(entry, &mut retained);
            }
        }
        pre.push((
            id_of(&path[ci]),
            SessionAgentMessage::CompactionSummary(CompactionSummaryMessage {
                summary: payload.summary,
                tokens_before: payload.tokens_before,
                retained_message_count: Some(retained.len() as u64),
                custom_instructions: payload.custom_instructions,
                harness_digest: None,
                harness_state_fingerprint: None,
                timestamp: crate::session::timestamp_to_millis(path[ci].timestamp()),
            }),
        ));
        pre.extend(retained);
        for entry in &path[ci + 1..] {
            push(entry, &mut pre);
        }
    } else {
        for entry in &path {
            push(entry, &mut pre);
        }
    }
    // Apply the SAME drop rules the provider conversion applies, so the
    // surviving (id, message) list is exactly what annotate numbers.
    pre.retain(|(_, message)| super::super::messages::is_context_message(message));
    pre
}

/// Run a `compress` call: fold each parsed range into the reversible store, then
/// append one compaction entry whose summary replaces everything up to the last
/// range's end, and rebuild the live agent context.
///
/// # Errors
///
/// Returns an error when the content parses to no blocks, a range is out of
/// bounds, the store write fails, the compaction append fails, or the agent has
/// not been installed yet.
pub async fn acp_compress(rt: &AcpRuntime, content: &str) -> anyhow::Result<String> {
    let blocks = parse_compress_content(content);
    if blocks.is_empty() {
        anyhow::bail!("compress: no valid mNNNNN-mNNNNN range found in content");
    }
    let mut session = rt.session.lock().await;
    let items = addressable(&session);
    let total = items.len();
    // Validate every range first, so a bad range aborts before any write.
    for block in &blocks {
        if block.start == 0 || block.end < block.start || block.end > total {
            anyhow::bail!(
                "compress: range m{:05}-m{:05} out of bounds (1..={total})",
                block.start,
                block.end
            );
        }
    }
    // Full-prefix coverage: the blocks must TILE 1..=last_end with no gap or
    // overlap. The compaction collapses everything up to last_end into the
    // summary, so an un-stored gap would be lost for good (data loss).
    let last_end = blocks.iter().map(|block| block.end).max().unwrap_or(0);
    let mut ordered: Vec<(usize, usize)> = blocks.iter().map(|b| (b.start, b.end)).collect();
    ordered.sort_by_key(|&(start, _)| start);
    let mut next = 1usize;
    for &(start, end) in &ordered {
        if start != next || end < start {
            anyhow::bail!(
                "compress: ranges must cover the full prefix 1..={last_end} with no gaps or overlaps (got m{start:05}-m{end:05}, expected m{next:05} next)",
            );
        }
        next = end + 1;
    }
    // Copy originals to the store under globally-unique monotonic keys
    // (b1, b2, ... across the whole session) so a later call never overwrites
    // an earlier call's blocks.
    let mut summary_parts: Vec<String> = Vec::new();
    for block in &blocks {
        let n = rt.block_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let key = format!("b{n}");
        let originals = items[block.start - 1..block.end]
            .iter()
            .map(|(_, message)| message_text(message))
            .collect::<Vec<_>>()
            .join("\n\n");
        rt.store.compress(&key, &originals)?;
        let header = match &block.topic {
            Some(topic) if !topic.is_empty() => {
                format!("m{:05}-m{:05} {topic}", block.start, block.end)
            }
            _ => format!("m{:05}-m{:05}", block.start, block.end),
        };
        summary_parts.push(format!("{header}\n{}", block.summary));
    }
    let summary = summary_parts.join("\n\n");
    // The compaction replaces up to the last range's end; the first kept entry
    // is the message right after it (empty when the range reaches the end).
    let first_kept_entry_id = items
        .get(last_end)
        .map(|(id, _)| id.clone())
        .unwrap_or_default();
    let tokens_before =
        estimate_context_tokens(&items.iter().map(|(_, m)| m.clone()).collect::<Vec<_>>()).tokens;
    session.append_compaction(uh_types::session::CompactionEntry {
        summary,
        first_kept_entry_id,
        tokens_before,
        details: None,
        from_hook: None,
        custom_instructions: None,
        usage: None,
        harness_digest: None,
        harness_state_fingerprint: None,
    })?;
    let rebuilt = super::rebuilt_context_after_compaction(&session);
    drop(session);
    if let Some(agent) = rt.agent.get() {
        let loop_messages = super::super::compaction_arms::rebuilt_loop_messages_typed(rebuilt);
        agent.set_messages(loop_messages).await;
    }
    Ok(format!(
        "compressed {} block(s) into the reversible store",
        blocks.len()
    ))
}

/// One compressible span: 1-based inclusive message range, the message count,
/// and the summed token estimate. The index space is the `mNNNNN` tags name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressibleSpan {
    pub start: usize,
    pub end: usize,
    pub msgs: usize,
    pub tokens: u64,
}

/// The compressible spans of the live context: everything outside the recent-keep
/// tail (by token budget). The single source of truth the `acp_status` readout
/// and the agent-driven nudge both build their `mNNNNN-mNNNNN` ranges from.
#[must_use]
pub fn compressible_spans(rt: &AcpRuntime, session: &SessionManager) -> Vec<CompressibleSpan> {
    let items = addressable(session);
    let messages: Vec<SessionAgentMessage> = items.iter().map(|(_, m)| m.clone()).collect();
    // The recent-keep tail (by token budget) is not compressible.
    let mut kept_tokens = 0u64;
    let mut keep_from = messages.len();
    for (index, message) in messages.iter().enumerate().rev() {
        let tokens = super::super::compaction::estimate_tokens(message);
        if kept_tokens + tokens > rt.keep_recent {
            break;
        }
        kept_tokens += tokens;
        keep_from = index;
    }
    // messages [0, keep_from) are compressible; one span over that head.
    if keep_from == 0 {
        return Vec::new();
    }
    let tokens: u64 = messages[..keep_from]
        .iter()
        .map(super::super::compaction::estimate_tokens)
        .sum();
    vec![CompressibleSpan {
        start: 1,
        end: keep_from,
        msgs: keep_from,
        tokens,
    }]
}

/// The live context estimate and the compressible spans, the inputs the
/// agent-driven adoption nudge builds its ranges from (see
/// [`super::nudge`]).
#[must_use]
pub fn nudge_inputs(rt: &AcpRuntime, session: &SessionManager) -> (u64, Vec<CompressibleSpan>) {
    let items = addressable(session);
    let messages: Vec<SessionAgentMessage> = items.iter().map(|(_, m)| m.clone()).collect();
    let estimate = estimate_context_tokens(&messages).tokens;
    (estimate, compressible_spans(rt, session))
}

/// Report the context estimate, window, compaction threshold, and the
/// compressible range (everything outside the recent-keep tail).
#[must_use]
pub fn acp_status(rt: &AcpRuntime, session: &SessionManager) -> String {
    let items = addressable(session);
    let messages: Vec<SessionAgentMessage> = items.iter().map(|(_, m)| m.clone()).collect();
    let estimate = estimate_context_tokens(&messages);
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: super::super::compaction::DEFAULT_RESERVE_TOKENS,
        keep_recent_tokens: rt.keep_recent,
    };
    let threshold = compaction_threshold(rt.window, 0, &settings);
    let range = match compressible_spans(rt, session).first() {
        Some(span) => format!("m{:05}-m{:05}", span.start, span.end),
        None => "(none)".to_string(),
    };
    format!(
        "context: ~{} tokens / window {} (threshold {})\nmessages: {} (compressible: {})",
        estimate.tokens,
        rt.window,
        threshold,
        messages.len(),
        range
    )
}

/// Annotate the model-visible wire messages with `<acp>` tags: a clone with the
/// tag prepended to each message's first text block (m00001.. in order). Pure
/// and per-request: the input is never mutated.
#[must_use]
pub fn annotate(messages: &[uh_types::ai::Message]) -> Vec<uh_types::ai::Message> {
    use uh_types::ai::{
        AssistantContentBlock, Message, TextContent, UserContent, UserContentBlock,
    };
    let text_block = |text: String| {
        UserContentBlock::Text(TextContent {
            text,
            text_signature: None,
            rest: serde_json::Map::default(),
        })
    };
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let position = index + 1;
            match message {
                Message::User(user) => {
                    let tag = acp_tag(position, wire_tokens(message), "user");
                    let mut content = match &user.content {
                        UserContent::Text(text) => vec![text_block(text.clone())],
                        UserContent::Blocks(blocks) => blocks.clone(),
                    };
                    prepend_tag(&mut content, &tag, &text_block);
                    Message::User(uh_types::ai::UserMessage {
                        content: UserContent::Blocks(content),
                        ..user.clone()
                    })
                }
                // Un-modeled row: carried verbatim - no ACP role tag applies
                // to an unknown role (the tag vocabulary is user/assistant/
                // tool:<name>), and the raw row survives the round-trip.
                Message::Raw(value) => Message::Raw(value.clone()),
                Message::Assistant(assistant) => {
                    let tag = acp_tag(position, wire_tokens(message), "assistant");
                    let mut content = assistant.content.clone();
                    if let Some(first) = content.iter_mut().find_map(|block| match block {
                        AssistantContentBlock::Text(text) => Some(text),
                        _ => None,
                    }) {
                        first.text = format!("{tag}{}", first.text);
                    } else {
                        content.insert(
                            0,
                            AssistantContentBlock::Text(TextContent {
                                text: tag,
                                text_signature: None,
                                rest: serde_json::Map::default(),
                            }),
                        );
                    }
                    Message::Assistant(uh_types::ai::AssistantMessage {
                        content,
                        ..assistant.clone()
                    })
                }
                Message::ToolResult(result) => {
                    let kind = if result.tool_name.is_empty() {
                        "tool".to_string()
                    } else {
                        format!("tool:{}", result.tool_name)
                    };
                    let tag = acp_tag(position, wire_tokens(message), &kind);
                    let mut content = result.content.clone();
                    prepend_tag(&mut content, &tag, &text_block);
                    Message::ToolResult(uh_types::ai::ToolResultMessage {
                        content,
                        ..result.clone()
                    })
                }
            }
        })
        .collect()
}

fn prepend_tag(
    content: &mut Vec<uh_types::ai::UserContentBlock>,
    tag: &str,
    text_block: &impl Fn(String) -> uh_types::ai::UserContentBlock,
) {
    if let Some(first) = content.iter_mut().find_map(|block| match block {
        uh_types::ai::UserContentBlock::Text(text) => Some(text),
        _ => None,
    }) {
        first.text = format!("{tag}{}", first.text);
    } else {
        content.insert(0, text_block(tag.to_string()));
    }
}

/// Chars/4 token estimate of a wire message's text content.
fn wire_tokens(message: &uh_types::ai::Message) -> u64 {
    use uh_types::ai::{AssistantContentBlock, Message, UserContent, UserContentBlock};
    let chars = |text: &str| text.chars().count() as u64;
    let total = match message {
        Message::User(user) => match &user.content {
            UserContent::Text(text) => chars(text),
            UserContent::Blocks(blocks) => blocks
                .iter()
                .map(|block| match block {
                    UserContentBlock::Text(text) => chars(&text.text),
                    UserContentBlock::Image(_) => 4_800,
                    UserContentBlock::Raw(_) => 0,
                })
                .sum(),
        },
        Message::Assistant(assistant) => assistant
            .content
            .iter()
            .map(|block| match block {
                AssistantContentBlock::Text(text) => chars(&text.text),
                AssistantContentBlock::Thinking(thinking) => chars(&thinking.thinking),
                AssistantContentBlock::ToolCall(call) => {
                    chars(&call.name)
                        + serde_json::to_string(&call.arguments).map_or(0, |json| chars(&json))
                }
                // Un-modeled block: counted as zero, matching the
                // UserContentBlock::Raw convention in the user arm above.
                AssistantContentBlock::Raw(_) => 0,
            })
            .sum(),
        Message::ToolResult(result) => result
            .content
            .iter()
            .map(|block| match block {
                UserContentBlock::Text(text) => chars(&text.text),
                UserContentBlock::Image(_) => 4_800,
                UserContentBlock::Raw(_) => 0,
            })
            .sum(),
        // Un-modeled row: no role-specific accounting, zero tokens.
        Message::Raw(_) => 0,
    };
    total.div_ceil(4)
}

/// Run a `search_context` call: grep every stored block summary for `query`
/// (case-insensitive) and return up to `limit` hits (default 5), each a key, a
/// size, and a snippet around the first match. Use this BEFORE `decompress` to
/// find the right block. An empty query matches nothing.
#[must_use]
pub fn acp_search(rt: &AcpRuntime, query: &str, limit: Option<usize>) -> String {
    let limit = limit.unwrap_or(5);
    let hits = match rt.store.search(query) {
        Ok(hits) => hits,
        Err(error) => return format!("search_context: {error}"),
    };
    if hits.is_empty() {
        return if query.trim().is_empty() {
            "search_context: empty query matches nothing".to_string()
        } else {
            format!("search_context: no stored block matches {query:?}")
        };
    }
    let shown = hits.iter().take(limit).collect::<Vec<_>>();
    let mut out = format!(
        "search_context: {} match(es) for {:?}{} (showing {})",
        hits.len(),
        query,
        if hits.len() > shown.len() {
            format!(", {} more", hits.len() - shown.len())
        } else {
            String::new()
        },
        shown.len()
    );
    for hit in shown {
        let _ = write!(
            out,
            "\n- {} ({} chars): {}",
            hit.key, hit.chars, hit.snippet
        );
    }
    out
}

/// Run a `decompress` call: restore the block stored under `blockId` (e.g.
/// `b5`). With `toFile`, the content is written to that path and a short note
/// is returned instead of inflating the context; otherwise the stored content
/// is returned verbatim. `full` is accepted for the billion-context contract
/// (restore all the way to original messages); the reversible store keeps only
/// one tier, so the originals are returned either way.
///
/// # Errors
///
/// Returns an error when the store read fails or the `toFile` write fails.
#[allow(clippy::unused_async)]
pub async fn acp_decompress(
    rt: &AcpRuntime,
    block_id: &str,
    to_file: Option<&str>,
    _full: bool,
) -> anyhow::Result<String> {
    let block_id = block_id.trim();
    if block_id.is_empty() {
        anyhow::bail!("decompress: blockId must be a non-empty string (e.g. b5)");
    }
    let record = rt.store.decompress(block_id)?;
    let Some(record) = record else {
        return Ok(format!("decompress: no block stored under {block_id:?}"));
    };
    if let Some(path) = to_file {
        let path = path.trim();
        if path.is_empty() {
            anyhow::bail!("decompress: toFile must be a non-empty path");
        }
        std::fs::write(path, &record.content)
            .map_err(|error| anyhow::anyhow!("decompress: write {path}: {error}"))?;
        return Ok(format!(
            "decompress: {} chars from {} written to {}",
            record.chars, record.key, path
        ));
    }
    Ok(record.content)
}
