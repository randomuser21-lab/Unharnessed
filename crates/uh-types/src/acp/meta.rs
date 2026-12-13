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

/// What the ipython tool reported beyond its text: the attachments a cell put
/// into context, how many diffs it displayed, and the exception it raised.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedIpythonMeta {
    /// One row per attachment: its type, its path and its size in bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<IpythonAttachment>,
    /// How many diffs the cell displayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_count: Option<u64>,
    /// The exception a failed cell raised, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_ename: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpythonAttachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The decoded size, not the base64 text's length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// What the client puts under `_meta.unharnessedTui` when it sends a prompt:
/// the names of the images it pasted, and whether the prompt is a side
/// question (`/btw`) that leaves the session log alone.
///
/// The screen writes this and the daemon reads it, so it is a wire contract
/// like the rest of `_meta`, not the client's private bookkeeping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnharnessedTuiMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<bool>,
}

/// The namespace key of the client's own `_meta` payload.
pub const UNHARNESSED_TUI_NAMESPACE: &str = "unharnessedTui";

/// What a listed slash command is: the agent's own command, a prompt template,
/// or a skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedCommandListMeta {
    pub kind: String,
    /// For a skill: where it was found (`builtin`, `user`, `project`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// The `_meta` of one listed command (`{ unharnessed: { kind, source? } }`).
#[must_use]
pub fn command_list_meta(command: &UnharnessedCommandListMeta) -> Value {
    json!({ UNHARNESSED_META_NAMESPACE: command })
}

/// The `kind` values a listed command carries.
pub mod command_kind {
    pub const COMMAND: &str = "command";
    pub const PROMPT: &str = "prompt";
    pub const SKILL: &str = "skill";
}

/// The `source` values a listed skill carries: the agent's own, the user's,
/// a folder it reads, or the project's.
pub mod skill_source {
    pub const BUILTIN: &str = "builtin";
    pub const USER: &str = "user";
    pub const FOLDER: &str = "folder";
    pub const PROJECT: &str = "project";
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipython: Option<UnharnessedIpythonMeta>,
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
    #[serde(rename = "context_fold", skip_serializing_if = "Option::is_none")]
    pub context_fold: Option<UnharnessedContextFoldMeta>,
    /// A nudge was armed for the next request: the band it fired in and the
    /// exact text that request's tail will carry.
    #[serde(rename = "context_nudge", skip_serializing_if = "Option::is_none")]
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
///
/// The counts default because a fold is also announced in part — a block that
/// opened (`blockId`, `expanded`) before its summary and its numbers exist — and
/// a screen that could only read the full event would drop the opening. `summary`,
/// `expanded` and `coverageRefs` are the parts an opening carries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedContextFoldMeta {
    pub block_id: String,
    /// The tool call id that produced the block (the journal row's `runId`).
    /// Two `compress` calls in one turn used to publish two
    /// indistinguishable `context_fold` events; this is the key that ties
    /// each one to its call, its receipt and its block row.
    ///
    /// Defaulted because a fold is also announced in part: the opening
    /// (`blockId`, `expanded`) names no call, and an event that dropped out
    /// whole for the want of one field would leave the block unreadable.
    #[serde(default)]
    pub run_id: String,
    /// The covered rows' persisted refs, in branch order.
    #[serde(default)]
    pub refs: Vec<String>,
    /// The covered rows' token estimate.
    #[serde(default)]
    pub tokens_before: u64,
    /// The summary's token estimate.
    #[serde(default)]
    pub tokens_after: u64,
    /// `tokensBefore - tokensAfter`.
    #[serde(default)]
    pub gain: u64,
    /// The block's summary, once it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Whether the block shows unfolded: an opening says so, a journaled block
    /// says nothing and reads as folded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    /// The rows the block covers, when the event names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub coverage_refs: Vec<String>,
}

/// A nudge that fired: its band as the threshold it is (`45`, `75`) and the
/// text the next request carries. The consumed percentage of the context is
/// deliberately absent: the model is asked to fold, not told how full it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnharnessedContextNudgeMeta {
    /// `45` or `75`: the band's threshold, not the context's fill.
    pub band: u64,
    /// The exact text appended to the next request's tail.
    pub text: String,
}

/// The forced compaction turn: the band it was issued in, and whether the
/// engine escalated to it or the user asked for it (`/compact`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedContextCompactionRequestMeta {
    /// `45`, `75`, or absent below every band (a `/compact` outside any band
    /// still admits the turn).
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
    /// `45` or `75` when the estimate sits in a nudge band.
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

/// The `origin` values a turn start carries.
pub mod turn_origin {
    /// The user's own prompt.
    pub const PROMPT: &str = "prompt";
    /// A wake: a detached `bash()` finished, or a quota reset (`wake` says
    /// which).
    pub const WAKE: &str = "wake";
    /// A side question (`/btw`): answered, but not written to the session log.
    pub const SIDE: &str = "side";
    /// A message steered into the running turn (`_unharnessed/session/steer`)
    /// joined it here.
    pub const STEER: &str = "steer";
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
    /// What started the turn: [`turn_origin`]'s four values -- a prompt, a
    /// wake, a side question (`/btw`), or a message steered into the turn.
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
#[must_use]
pub fn unharnessed_meta(payload: &UnharnessedSessionMeta) -> Value {
    json!({ UNHARNESSED_META_NAMESPACE: payload })
}

/// What a `model` picker value is, beyond its label: the client shows the
/// context window, the input kinds and the price beside the name.
///
/// Every field is optional, and that is the point: the picker's value carries
/// these details when the catalog has them and nothing when it does not, and a
/// choice with no details at all is still a model the user can pick (its
/// `["provider", "id"]` pair names it). A required field here would make the
/// whole menu unreadable the first time a catalog omitted one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnharnessedModelMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// `text`, `image`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Vec<crate::ai::ModelInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelPrice>,
    /// Where the model sits in its provider's allowance, when the provider
    /// publishes one: `free_unlimited`, `free`, `premium_only`. A value this
    /// build does not know is shown as nothing rather than wrong.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// What a turn on it costs in the provider's own multiplier ("0.5"),
    /// exactly as the provider published it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_x: Option<String>,
}

/// Dollars per million tokens, as a picker value carries them.
///
/// Not [`crate::ai::ModelCost`]: that one is the catalog's, where all four
/// prices are known and required. A picker value may carry the two a catalog
/// always has and leave the cache prices out, so they default here rather than
/// loosening the catalog's type and silently accepting a half-read `models.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<crate::JsNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<crate::JsNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<crate::JsNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<crate::JsNumber>,
}

impl ModelPrice {
    /// The catalog's four prices, as a picker value carries them.
    #[must_use]
    pub fn of(cost: &crate::ai::ModelCost) -> ModelPrice {
        ModelPrice {
            input: Some(cost.input),
            output: Some(cost.output),
            cache_read: Some(cost.cache_read),
            cache_write: Some(cost.cache_write),
        }
    }
}

/// The `_meta` of one `model` picker value (`{ unharnessed: { model } }`).
#[must_use]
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
