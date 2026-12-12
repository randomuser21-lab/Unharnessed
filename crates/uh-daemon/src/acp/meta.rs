//! Namespaced `_meta` payloads for unharnessed capabilities that ACP has no
//! native concept for (cwd reporting, correlation).
//!
//! ACP reserves `_meta` on capability objects, notifications, and content
//! blocks so agents can carry non-standard data. Vanilla ACP clients ignore
//! these keys; an unharnessed-aware client reads them. Non-standard fields
//! never appear at an ACP object root.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The namespace key of every unharnessed `_meta` payload.
pub const UNHARNESSED_META_NAMESPACE: &str = "unharnessed";

/// Where the producer parks a `_meta.unharnessed` payload that is not an
/// object when it stamps the correlation fields: a non-object value has no
/// room for keys, so it is delivered under this key rather than dropped.
pub const UNREADABLE_META_FIELD: &str = "unreadable";

/// A client-requested cwd that differs from the agent's actual startup cwd.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnharnessedCwdMeta {
    pub requested: String,
    pub actual: String,
}

/// Producer-side ordering of an update inside its prompt turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnharnessedEventPhase {
    /// Ordinary streamed work.
    #[serde(rename = "event")]
    Event,
    /// The correlated boundary in front of a prompt response.
    #[serde(rename = "responseBoundary")]
    ResponseBoundary,
    /// The final settled state after the response boundary.
    #[serde(rename = "terminalQuiescence")]
    TerminalQuiescence,
}

/// The outcome carried by a response boundary and terminal envelope. ACP
/// transport stop reasons (including `end_turn`) are never a causal
/// completion signal, so this is deliberately only `result` and `error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnharnessedOutcome {
    #[serde(rename = "result")]
    Result,
    #[serde(rename = "error")]
    Error,
}

/// The unharnessed payload under the `_meta` namespace key.
///
/// `prompt_turn_id` is allocated when ACP accepts a prompt, never inferred
/// from whichever prompt happens to be running when an update is delivered;
/// `0` means a session-scoped event with no prompt origin. `event_sequence`
/// is connection-wide and strictly increases for every published update.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedSessionMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_turn_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<UnharnessedEventPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<UnharnessedOutcome>,
    /// The failure text of an error outcome, so a client that only sees the
    /// boundary (an agent-started turn with no request to error) can show why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_quiescence_expected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<UnharnessedCwdMeta>,
    /// Rich kernel output reported by the ipython tool (attachments the cell
    /// loaded into context, the number of diffs it displayed, the exception
    /// it raised).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipython: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compaction: Option<UnharnessedCompactionMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_start: Option<UnharnessedTurnStartMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<UnharnessedCommandMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<UnharnessedThinkingMeta>,
    /// The provider cut the agent's response at the output limit: the agent
    /// goes on from where it stopped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_limit: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_end: Option<UnharnessedTurnEndMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<UnharnessedUsageMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<UnharnessedSavedMeta>,
    /// One compression block was journaled: what it covers, what it cost,
    /// what it saved. Emitted once per block, never for a refusal.
    #[serde(
        rename = "context_fold",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_fold: Option<UnharnessedContextFoldMeta>,
    /// A nudge was armed for the next request: the band it fired in and the
    /// exact text that request's tail will carry.
    #[serde(
        rename = "context_nudge",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_nudge: Option<UnharnessedContextNudgeMeta>,
    /// The forced compaction turn was admitted: the band, and whether it was
    /// the engine's escalation or the user's own `/compact`.
    #[serde(
        rename = "context_compaction_request",
        skip_serializing_if = "Option::is_none"
    )]
    pub context_compaction_request: Option<UnharnessedContextCompactionRequestMeta>,
    /// The dynamic compaction state behind the assistant message, in the same
    /// numbers `acp_status` readouts: the served estimate, the window, the
    /// active blocks, what they saved and the band the estimate sits in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<UnharnessedContextMeta>,
}

/// One journaled compression block, as an event: ids and token counts only, so
/// a block's summary (which is context, not an event) never rides here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedContextFoldMeta {
    pub block_id: String,
    /// The tool call id that produced the block (the journal row's `runId`).
    /// Two `compress` calls in one turn used to publish two
    /// indistinguishable `context_fold` events; this is the key that ties
    /// each one to its call, its receipt and its block row.
    pub run_id: String,
    /// The covered rows' persisted refs, in branch order.
    pub refs: Vec<String>,
    /// The covered rows' token estimate.
    pub tokens_before: u64,
    /// The summary's token estimate.
    pub tokens_after: u64,
    /// `tokensBefore - tokensAfter`.
    pub gain: u64,
}

/// A nudge that fired: its band as the threshold it is (`45`, `75`, `95`) and
/// the text the next request carries. The consumed percentage of the context
/// is deliberately absent: the model is asked to fold, not told how full it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnharnessedContextNudgeMeta {
    /// `45`, `75` or `95`: the band's threshold, not the context's fill.
    pub band: u64,
    /// The exact text appended to the next request's tail.
    pub text: String,
}

/// The forced compaction turn: the band it was issued in, and whether the
/// engine escalated to it or the user asked for it (`/compact`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedContextCompactionRequestMeta {
    /// `45`, `75`, `95`, or absent below every band (a `/compact` outside
    /// any band still admits the turn).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub band: Option<u64>,
    /// `true` for the engine's escalation, `false` for the user's `/compact`.
    pub escalation: bool,
}

/// The dynamic compaction state read off the session (the `acp_status`
/// numbers, structured): what the client's context gauge needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedContextMeta {
    /// The anchored context estimate the model is served.
    pub estimate_tokens: u64,
    /// The model's context window.
    pub window: u64,
    /// The active compression blocks' ids, sorted.
    pub blocks: Vec<String>,
    /// What those blocks save: the masked tokens minus the summaries serving
    /// in their place.
    pub saved_tokens: u64,
    /// `45`, `75` or `95` when the estimate sits in a nudge band.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub band: Option<u64>,
}

/// The saved conversation an admitted session writes to, as `session/list`
/// names it: its id (what `session/load` takes) and its file (what
/// `--resume` takes; absent without persistence). A new session's file is
/// written at its first prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedSavedMeta {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// What the session has used, for the panel's context gauge: published
/// when the session opens, after each message the loop settles, around a
/// compaction and after a picker change, whenever it changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedUsageMeta {
    /// The context's tokens: the latest reply's usage plus an estimate of
    /// the messages after it. Absent until a reply measures it (and again
    /// right after a compaction).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// The model's context window; 0 when unknown.
    pub window: u64,
    /// The context's tokens past which a compaction runs on its own;
    /// absent when automatic compaction is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_at: Option<u64>,
    /// What the conversation has cost so far, in dollars: the replies and
    /// the compaction summaries, at the catalog's prices.
    pub cost: f64,
    /// Prompt tokens each reply could reuse from the provider's cache (the
    /// request before it), and those it did.
    pub cache_reusable: u64,
    pub cache_reused: u64,
    /// Dollars the cache reads saved, at each reply's own prices.
    pub cache_saved: f64,
    /// A compaction runs.
    pub compacting: bool,
    /// Mean time-to-first-token over the session's completed requests,
    /// in milliseconds; absent until one completes with a first token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_ttft_ms: Option<f64>,
    /// Mean output throughput over the session, in tokens per second;
    /// absent until a completed request produced output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avg_tokens_per_sec: Option<f64>,
}

/// How a turn of a loaded conversation ended (`session/load` replays it;
/// a live turn ends with its prompt's answer or its response boundary).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnharnessedTurnEndMeta {
    /// `done`, `cancelled` or `failed`.
    pub state: String,
    /// Why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A reasoning block of the streaming assistant message opened or closed.
/// Its text, when the provider sends any, comes as `agent_thought_chunk`s
/// with the same `messageId`, between the two.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedThinkingMeta {
    /// `start` or `end`.
    pub state: String,
    pub message_id: String,
}

/// What started a prompt turn, published first in it: the client's
/// `session/prompt`, or a wake the agent runs on its own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedTurnStartMeta {
    /// `prompt`, `wake`, or `steer`: a message steered into the running
    /// turn (`_unharnessed/session/steer`) joined it here.
    pub origin: String,
    /// What woke the agent: `bash` (a detached `bash()` finished) or `quota`
    /// (a provider usage limit reset).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake: Option<String>,
    /// Where the conversation stood before the prompt: going back there
    /// (`_unharnessed/session/rewind`) lets it be sent again, changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewind_to: Option<String>,
}

/// What a session command answered (`/compact`, a refusal):
/// its result rows, in order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnharnessedCommandMeta {
    pub name: String,
    pub text: String,
    /// `info`, `warning` or `error`.
    pub severity: String,
}

/// One compaction that ended during the session: what ran, or — when nothing
/// ran — WHICH way it did not.
///
/// `outcome` is the discriminator that makes the frame readable. Before it,
/// a failed auto-compaction, a skipped one and a cancelled one published the
/// same `{tokensBefore: null, summary: null}` payload, so a client could not
/// tell "nothing to do" from "the summarizer returned 429", nor show why. The
/// three used to be distinguishable only in the durable `compaction_outcome`
/// row — which a client never sees.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedCompactionMeta {
    /// `ran`, `skipped`, `cancelled` or `failed`, the same vocabulary as the
    /// durable `compaction_outcome` row's `outcome`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Why an unsuccessful run ended the way it did (the disclosure text the
    /// durable row carries), so the reason survives the frame too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Wrap an unharnessed payload in its namespaced `_meta` envelope.
pub fn unharnessed_meta(payload: &UnharnessedSessionMeta) -> Value {
    json!({ UNHARNESSED_META_NAMESPACE: payload })
}

/// What a `model` picker value is, beyond its label: the client shows the
/// context window, the input kinds and the price beside the name.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedModelMeta {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub context_window: u64,
    /// `text`, `image`.
    pub input: Vec<uh_types::ai::ModelInput>,
    /// Dollars per million tokens.
    pub cost: uh_types::ai::ModelCost,
}

/// The `_meta` of one `model` picker value (`{ unharnessed: { model } }`).
pub fn model_meta(model: &UnharnessedModelMeta) -> Value {
    json!({ UNHARNESSED_META_NAMESPACE: { "model": model } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_wraps_under_the_namespace_key() {
        let wrapped = unharnessed_meta(&UnharnessedSessionMeta {
            prompt_turn_id: Some(1),
            event_sequence: Some(2),
            phase: Some(UnharnessedEventPhase::ResponseBoundary),
            outcome: Some(UnharnessedOutcome::Error),
            ..Default::default()
        });
        assert_eq!(
            wrapped,
            json!({ "unharnessed": {
                "promptTurnId": 1,
                "eventSequence": 2,
                "phase": "responseBoundary",
                "outcome": "error",
            }})
        );
    }
}
