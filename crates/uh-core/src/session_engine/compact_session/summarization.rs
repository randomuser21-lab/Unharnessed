//! Compact-session summarization math (moved with its concern): the two
//! summary calls' completion budgets, the chars/4 request estimate, and
//! the exact-request window estimator the auxiliary-model routing consults.
use super::AgentMessage;

/// The history summary's completion budget (TS `generateSummary`:
/// `Math.floor(0.8 * reserveTokens)`): multiply before dividing so
/// sub-5 budgets round toward the true floor instead of collapsing to
/// zero (`/ 5 * 4` truncates first and yields 0 for reserves 1–4, and
/// 4 for 9 where the TS floor is 7).
pub(crate) fn history_summary_completion_budget(reserve_tokens: u64) -> u64 {
    reserve_tokens.saturating_mul(4) / 5
}

/// The split-turn prefix summary's completion budget (TS
/// `generateTurnPrefixSummary`: `Math.floor(0.5 * reserveTokens)`).
pub(crate) fn turn_prefix_summary_completion_budget(reserve_tokens: u64) -> u64 {
    reserve_tokens / 2
}

/// The tokens the summarizer request text occupies under the compaction
/// module's OWN estimator (TS #2411's math, CJK-aware): the shared
/// [`super::super::compaction::estimate_tokens`] counts CJK ideographs
/// 1:1 and everything else at chars/4, where the old chars/4 here
/// under-read a CJK-heavy request by up to 4x and routed it to an
/// auxiliary model whose window could not fit it. The request is a
/// single user text body; estimate the whole request so the /4 ceiling
/// applies once, on the joined body, like the message estimator.
pub(crate) fn summarizer_request_tokens(request: &[AgentMessage]) -> u64 {
    let mut counts = super::super::compaction::TokenCount::new();
    for message in request {
        if let AgentMessage::User(user) = message {
            counts.add(&user.content.text());
        }
    }
    counts.tokens()
}

/// Estimate the context window the compaction's summary calls need (TS
/// #2411's `estimateSummaryRequestTokens`) from the request bodies the run
/// will actually issue: the shared system prompt, the chars/4 body
/// estimate, and each call's completion budget — the largest slice wins,
/// because routing must fit every request the compaction will issue. The
/// bodies are passed in already built (the wire calls build each one once
/// and share it here), so the conversation is serialized and the prompt
/// formatted a single time per request instead of once per consumer. A
/// `None` body is a call the run skips (the no-history split arm).
pub(crate) fn required_summary_request_tokens(
    history_request: Option<&[AgentMessage]>,
    turn_prefix_request: Option<&[AgentMessage]>,
    reserve_tokens: u64,
) -> u64 {
    let mut system_counts = super::super::compaction::TokenCount::new();
    system_counts.add(super::compaction_utils::SUMMARIZATION_SYSTEM_PROMPT);
    let system_prompt_tokens = system_counts.tokens();
    let mut required = 0u64;
    if let Some(request) = history_request {
        // Saturating: an unclamped persisted reserve (u64::MAX) must not
        // wrap the required window back to a tiny number that routes the
        // request to a model that cannot fit it.
        required = required.max(
            system_prompt_tokens
                .saturating_add(summarizer_request_tokens(request))
                .saturating_add(history_summary_completion_budget(reserve_tokens)),
        );
    }
    // A split turn's prefix summary is a separate request with its own
    // body and a smaller completion budget, so it can exceed the history
    // slice.
    if let Some(request) = turn_prefix_request {
        required = required.max(
            system_prompt_tokens
                .saturating_add(summarizer_request_tokens(request))
                .saturating_add(turn_prefix_summary_completion_budget(reserve_tokens)),
        );
    }
    required
}

/// Estimate the context window the compaction's summary calls need (TS
/// #2411's `estimateSummaryRequestTokens`): the exact request bodies
/// through the same builders as the wire calls
/// ([`build_summarization_request`], [`build_turn_prefix_request`]), then
/// [`required_summary_request_tokens`] over them. `history` and
/// `turn_prefix` are the messages the run will summarize (see
/// [`execute_compaction`]). `recent_state_anchor` mirrors the anchor block
/// the history wire request always carries when the kept tail has assistant
/// text (TS follow-up 771611b14): an estimate without it would accept an
/// auxiliary model whose window fits the underestimate while the real
/// request goes over-limit.
#[cfg(test)]
pub fn estimate_summary_request_tokens(
    history: &[AgentMessage],
    turn_prefix: &[AgentMessage],
    is_split_turn: bool,
    previous_summary: Option<&str>,
    recent_state_anchor: Option<&str>,
    custom_instructions: Option<&str>,
    reserve_tokens: u64,
) -> u64 {
    // Reflects prod exactly: the same `build_summarization_request` /
    // `build_turn_prefix_request` builders and the same
    // `required_summary_request_tokens` the production path
    // (`super::compact_session`) issues, so the measured window is the real
    // one. The history-call guard below is kept in lockstep with
    // `compact_session`'s `issues_history_call` (same three-term formula): a
    // split turn whose kept cut leaves no history issues no history request
    // ("No prior history." is a literal stand-in, no wire call).
    let issues_history_call = !history.is_empty() || !is_split_turn || turn_prefix.is_empty();
    let history_request = issues_history_call.then(|| {
        super::compaction_exec::build_summarization_request(
            history,
            custom_instructions,
            previous_summary,
            recent_state_anchor,
            reserve_tokens,
        )
    });
    let turn_prefix_request = (!turn_prefix.is_empty())
        .then(|| super::compaction_exec::build_turn_prefix_request(turn_prefix));
    required_summary_request_tokens(
        history_request.as_deref(),
        turn_prefix_request.as_deref(),
        reserve_tokens,
    )
}
