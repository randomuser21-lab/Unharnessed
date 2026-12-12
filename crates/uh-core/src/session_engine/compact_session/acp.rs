//! Agent-driven dynamic compaction (billion-context style): reversible,
//! range-based context editing the model drives itself.
//!
//! The model-visible messages are annotated with `<acp tokens=".." type="..">mNNNNN</acp>`
//! tags whose refs are the rows' PERSISTED `seq` (see
//! `session_engine::messages::loop_convert_to_llm_ai_with_context`); the agent
//! then calls the `compress` tool with a one-string block form naming the
//! ranges to fold, plus the summary it writes. The executor
//! ([`crate::tools::compress::exec`]) journals ONE `compression_block` row and
//! the live loop context is rebuilt, so the next turn serves a single
//! `<context-fold bN …>` line where the coverage used to be. Nothing is copied
//! to a side store, nothing is renumbered: the originals stay in the JSONL and
//! `decompress` simply stops masking them (that tool's block-journal wiring is
//! the next change; today it still reads the side store).
//! `acp_status` reports the context estimate, window, threshold and the
//! compressible range.
//!
//! Agent-driven compaction + nudge adapted from billion-context
//! (<https://github.com/ranxianglei/billion-context>, MIT).

use std::sync::{Arc, OnceLock};

use uh_agent::agent::Agent;
use uh_types::session::AgentMessage as SessionAgentMessage;

use super::super::compaction::{compaction_threshold, estimate_context_tokens, CompactionSettings};
use super::context_store::ContextSideStore;
use crate::session::manager::SessionManager;
use std::fmt::Write as _;

/// The shared runtime the ACP tools reach: the live session (the served branch
/// and the block append), the side store (`search_context`/`decompress` still
/// read it; `compress` never writes it any more), the agent (context rebuild),
/// the model window and the recent-keep budget.
pub struct AcpRuntime {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub store: ContextSideStore,
    pub agent: OnceLock<Arc<Agent>>,
    pub window: u64,
    pub keep_recent: u64,
}

impl AcpRuntime {
    #[must_use]
    pub fn new(
        session: Arc<tokio::sync::Mutex<SessionManager>>,
        store: ContextSideStore,
        window: u64,
        keep_recent: u64,
    ) -> Self {
        Self {
            session,
            store,
            agent: OnceLock::new(),
            window,
            keep_recent,
        }
    }

    /// Install the agent once it is built (the context rebuild target).
    pub fn set_agent(&self, agent: Arc<Agent>) {
        let _ = self.agent.set(agent);
    }
}

/// The served context's addressable messages paired with their entry ids, in
/// model order.
///
/// ONE walk, and it is the served one: [`SessionManager::active_context`] is
/// the single rebuild (`SessionContext.rows`) that the `<acp>` tags and the
/// large-result pointers also read. This used to be a private second walk from
/// the DURABLE leaf, while the served context walks from the SERVED leaf (a
/// retained row whose disk write failed is served but not durable) — one row
/// apart, which made every index in this space off by one, silently once refs
/// replaced positions.
///
/// The drop predicate is the one the provider conversion applies
/// (`messages::is_context_message`), so the surviving list is exactly the
/// served one, compaction summary included.
fn addressable(session: &SessionManager) -> Vec<(String, SessionAgentMessage)> {
    let context = session.active_context();
    context
        .rows
        .iter()
        .filter_map(|row| {
            let message = context.messages.get(row.message_index)?;
            super::super::messages::is_context_message(message)
                .then(|| (row.entry_id.clone(), message.clone()))
        })
        .collect()
}

/// Run a `compress` call: journal ONE compression block over the ranges the
/// model named, then rebuild the live loop context so the next turn serves one
/// `<context-fold bN …>` line where the covered messages used to be.
///
/// The decision and the commit live in
/// [`crate::tools::compress::exec::execute`] (pure stages, one atomic
/// append). Everything model-facing — a refusal, a success no-op, the fold
/// receipt — comes back as the tool result text; only a journal write failure
/// is an error.
///
/// # Errors
///
/// Returns an error when the block row cannot be appended to the session file.
pub async fn acp_compress(
    rt: &AcpRuntime,
    call_id: &str,
    content: &str,
) -> anyhow::Result<String> {
    let mut session = rt.session.lock().await;
    let receipt = crate::tools::compress::exec::execute(&mut session, call_id, content)?;
    if !receipt.applied {
        // A refusal or a no-op changes nothing: the live context already
        // matches the journal, and rebuilding it would be a needless reset.
        return Ok(receipt.text);
    }
    let rebuilt = super::rebuilt_context_after_compaction(&session);
    drop(session);
    if let Some(agent) = rt.agent.get() {
        let loop_messages = super::super::compaction_arms::rebuilt_loop_messages_typed(rebuilt);
        agent.set_messages(loop_messages).await;
    }
    Ok(receipt.text)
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
