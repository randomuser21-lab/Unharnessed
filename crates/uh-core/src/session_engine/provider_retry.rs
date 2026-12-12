//! Provider retry policy: the single shared policy for provider-failure
//! retries (permanent kinds, Retry-After-aware capped delays).
//!
//! The session auto-retry loop and the provider-failover driver consume it.
//! The decision logic is pure and clock-free so tests stay deterministic; the
//! caller owns the actual sleep/attempt cycle.
//!
//! Structured failures ride the assistant message as a
//! `provider_stream_failure` diagnostic whose details carry the classified
//! kind, HTTP status, and server-requested `retryAfterMs`.

use rand::Rng;
use serde_json::Value;
use uh_agent::types::{AssistantContent, AssistantMessage};

/// The shared retry policy (TS `ProviderRetryPolicy`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRetryPolicy {
    pub enabled: bool,
    pub max_retries: u32,
    pub base_delay_ms: u64,
    /// Max server-requested retry delay before giving up; 0 disables the cap.
    pub max_retry_delay_ms: u64,
    /// Ceiling on the exponential backoff itself. The TS quick-retry loop
    /// grows without bound, so the default is unbounded; the provider
    /// failover schedule caps its doubling (30s).
    pub max_delay_ms: u64,
    /// Ceiling on the total time spent waiting across all retries in one
    /// episode; 0 disables the budget. The retry loop stops once the
    /// cumulative wait would exceed it (P0: cap the wall-clock a single
    /// failure can burn before it settles).
    pub max_total_retry_ms: u64,
}

/// No backoff ceiling (the TS quick-retry schedule).
pub const UNBOUNDED_BACKOFF_MS: u64 = u64::MAX;

/// Default policy (TS `DEFAULT_PROVIDER_RETRY_POLICY`; also the settings
/// defaults: `retry.enabled` true, `maxRetries` 4, `baseDelayMs` 15000,
/// `provider.maxRetryDelayMs` 60000).
///
/// The schedule is 15s, 15s, 30s, 30s and then the turn gives up: a rate
/// limit that answers `429 retry in 15s` must not be re-hit after the old
/// 1-2s backoff, and three tries were not enough to outlast it. The ladder
/// is `base_delay_ms` (15000) for the first two attempts, then
/// `max_delay_ms` (30000) for the last two, because `exponential_delay`
/// doubles and caps. `max_total_retry_ms` is the budget for those waits
/// (15+15+30+30 = 90s) plus a server-requested `Retry-After`, which is a
/// floor on top of the schedule.
pub const DEFAULT_PROVIDER_RETRY_POLICY: ProviderRetryPolicy = ProviderRetryPolicy {
    enabled: true,
    max_retries: 4,
    base_delay_ms: 15000,
    max_retry_delay_ms: 60000,
    max_delay_ms: 30000,
    max_total_retry_ms: 120_000,
};

/// Resolution of one retry-delay decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRetryDelay {
    /// Wait `delay_ms`, then retry.
    Wait { delay_ms: u64 },
    /// The server-requested wait exceeds the policy cap; give up.
    ExceedsCap { retry_after_ms: u64 },
}

/// Node caps timers at 2^31-1 ms; longer delays overflow setTimeout and fire
/// after ~1ms. Cap the computed wait at the same bound.
const MAX_TIMER_DELAY_MS: u64 = 2_147_483_647;

/// Local listener/lifecycle crashes are not provider failures; never retry them.
#[must_use]
pub fn is_agent_lifecycle_failure(message: &AssistantMessage) -> bool {
    message.diagnostics.as_ref().is_some_and(|diagnostics| {
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.kind == "agent_lifecycle_failure")
    })
}

/// The faux test provider's queue running dry is deterministic; retrying it
/// only stalls tests.
#[must_use]
pub fn is_faux_provider_queue_exhausted(message: &AssistantMessage) -> bool {
    message.provider == "faux"
        && message.error_message.as_deref() == Some("No more faux responses queued")
}

/// A context-overflow failure (TS `_isRetryableError`'s overflow guard): the
/// request itself is too large, so re-issuing it unchanged can never succeed.
/// The session-level compact-and-retry recovery owns it instead.
#[must_use]
pub fn is_context_overflow_failure(message: &AssistantMessage, context_window: u64) -> bool {
    uh_ai::is_context_overflow(
        &overflow_wire_message(message),
        (context_window > 0).then_some(context_window),
    )
}

/// The wire shape the shared overflow classifier reads, built field by field.
///
/// The classifier only inspects `stop_reason`, `error_message` and `usage`, but
/// a full serde round-trip also has to carry every other field — and a failure
/// message's diagnostic `error` is an arbitrary JSON value on the loop side and
/// a typed object on the wire, so the round trip failed on exactly the failure
/// messages this classifier exists for. A failed round-trip read as "not an
/// overflow", which disabled the compact-and-retry recovery on a real one.
fn overflow_wire_message(message: &AssistantMessage) -> uh_types::ai::AssistantMessage {
    uh_types::ai::AssistantMessage {
        content: Vec::new(),
        api: message.api.clone(),
        provider: message.provider.clone(),
        model: message.model.clone(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: (&message.usage).into(),
        stop_reason: message.stop_reason.into(),
        stop_reason_raw: None,
        error_message: message.error_message.clone(),
        timestamp: 0,
        rest: uh_types::JsonMap::new(),
    }
}

/// The model router's tool-use rejection marker (observed on
/// a provider as a 404 whose body the SDK surfaces verbatim:
/// `404 No endpoints found that support tool use. Try disabling ...`).
/// Matched case-insensitively against the user-facing failure text,
/// but only together with the classified 404 status: the text alone is
/// provider-controllable and must never steer the retry policy on its
/// own (a transient 5xx quoting the same words stays retryable).
const UNSUPPORTED_TOOL_FAILURE_MARKER: &str = "no endpoints found that support tool use";

/// A router rejection for a model that cannot serve tool use. Unlike the
/// plain routing-blip 404 (transient), the request's tools make this a
/// permanent capability mismatch: every provider serving the same model
/// rejects it identically, so it is never retried and never fails over.
#[must_use]
pub fn is_unsupported_tool_failure(message: &AssistantMessage) -> bool {
    provider_stream_failure_status(message) == Some(404)
        && message.error_message.as_deref().is_some_and(|error| {
            error
                .to_ascii_lowercase()
                .contains(UNSUPPORTED_TOOL_FAILURE_MARKER)
        })
}

/// The `details` payload of the `provider_stream_failure` diagnostic.
#[must_use]
pub fn provider_stream_failure_details(message: &AssistantMessage) -> Option<&Value> {
    message
        .diagnostics
        .as_ref()?
        .iter()
        .find(|diagnostic| diagnostic.kind == "provider_stream_failure")
        .and_then(|diagnostic| diagnostic.details.as_ref())
        .filter(|details| details.is_object())
}

pub fn provider_stream_failure_kind(message: &AssistantMessage) -> Option<String> {
    provider_stream_failure_details(message)?
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_string)
}

pub fn provider_stream_failure_retry_after_ms(message: &AssistantMessage) -> Option<u64> {
    provider_stream_failure_details(message)?
        .get("retryAfterMs")
        .and_then(Value::as_u64)
}

pub fn provider_stream_failure_status(message: &AssistantMessage) -> Option<u16> {
    provider_stream_failure_details(message)?
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
}

/// Whether a failed turn recorded a provider stream failure (the
/// `provider_stream_failure` diagnostic): the failure-scoped disclosure's
/// gate. Agent-lifecycle failures and the faux test provider's queue
/// exhaustion carry none, and an abort conversion is a user action, not a
/// provider failure — those stay silent (the 402 diagnosis: only a real
/// provider failure must never settle silently).
#[must_use]
pub fn has_provider_stream_failure(message: &AssistantMessage) -> bool {
    !is_faux_provider_queue_exhausted(message) && provider_stream_failure_details(message).is_some()
}

/// Whether a failed turn already emitted model-visible output to the client.
///
/// A stream that produced text/thinking/tool blocks and then failed has
/// already had those deltas rendered (and the output tokens billed). Re-issuing
/// the whole turn would show the partial response a second time and bill the
/// tokens twice, so the retry chains surface it instead of regenerating it.
/// A bare error message (empty text placeholder, like the error fixtures)
/// has emitted nothing and stays retryable.
#[must_use]
pub fn has_emitted_model_output(message: &AssistantMessage) -> bool {
    message.content.iter().any(|content| match content {
        AssistantContent::Text(text) => !text.text.trim().is_empty(),
        AssistantContent::Thinking(thinking) => {
            !thinking.thinking.trim().is_empty() || thinking.redacted == Some(true)
        }
        // A tool call is model-visible and may already have been executed:
        // replaying it would duplicate the side effect.
        AssistantContent::ToolCall(_) => true,
    })
}

/// How many retries an auth failure gets before it is marked stale: another
/// process sharing the login may be mid-refresh (an OAuth refresh revokes the
/// access token the others hold), and the retries reread the stored login, so
/// a few backoff steps (2 + 4 + 8 + 16 s) let the new token land.
pub const AUTH_FAILURE_RETRIES: u32 = 4;

/// Deterministic rejections never retry; auth gets [`AUTH_FAILURE_RETRIES`]
/// before it can be marked stale. A 404 is the exception: a live model briefly 404s on routing
/// blips, so it counts as transient unavailability, not a permanent rejection.
/// Safety filters deterministically reject identical requests, so they never
/// retry (TS #2472: a `content_filter` rejection surfaces immediately).
#[must_use]
pub fn is_permanent_provider_failure_kind(
    kind: Option<&str>,
    retries_performed: u32,
    status: Option<u16>,
) -> bool {
    match kind {
        Some("invalid_request") if status == Some(404) => false,
        // A payment failure (HTTP 402's deterministic kind) never
        // reflills mid-ladder: no retry can succeed until the wallet is
        // topped up, so it settles on the first attempt (the disclosure
        // row still fires — the failure-scoped outcome).
        Some("invalid_request" | "refusal" | "permission" | "safety" | "payment_required") => true,
        Some("auth") => retries_performed >= AUTH_FAILURE_RETRIES,
        _ => false,
    }
}

/// Jitter band on the computed backoff (SANCTIONED DIVERGENCE from TS
/// `providerRetryDelay`, which has none): every retry wait stretches or
/// shrinks by up to [`RETRY_JITTER_FRACTION`] on each side, so a fleet of
/// sessions hammering one rate-limited provider does not re-converge on the
/// same exponential-ladder ticks (the 429-storm operator incident: every
/// session retried in lockstep). The jittered value is what the caller
/// waits AND what `auto_retry_start` reports, so the live countdown stays
/// honest.
const RETRY_JITTER_FRACTION: f64 = 0.2;

/// The retry wait for `delay_ms`, jittered by `rand01` (a uniform sample in
/// `[0, 1]`; `0.5` is the no-change identity). Pure so tests stay
/// deterministic: `jittered_delay_ms(1000, 0.0) == 800`,
/// `jittered_delay_ms(1000, 1.0) == 1200`.
#[must_use]
pub fn jittered_delay_ms(delay_ms: u64, rand01: f64) -> u64 {
    let rand01 = rand01.clamp(0.0, 1.0);
    let factor = 1.0 + RETRY_JITTER_FRACTION * (2.0 * rand01 - 1.0);
    ((delay_ms as f64) * factor).round() as u64
}

/// One uniform sample in `[0, 1]` for [`jittered_delay_ms`]: a coarse
/// `rand` draw (uniformity is not security here, only spread across
/// concurrent processes). The sample keeps the same `1/10_000` granularity as
/// the previous hand-rolled xorshift, so the jitter distribution is
/// unchanged.
#[must_use]
pub fn retry_jitter_rand01() -> f64 {
    f64::from(rand::thread_rng().gen_range(0..10_000)) / 10_000.0
}

/// The server-requested wait when it exceeds the policy cap (0 disables it).
fn exceeds_cap(retry_after_ms: Option<u64>, policy: &ProviderRetryPolicy) -> Option<u64> {
    retry_after_ms.filter(|ms| policy.max_retry_delay_ms > 0 && *ms > policy.max_retry_delay_ms)
}

/// The exponential backoff for retry `attempt` (1-based), before any floor.
fn exponential_delay(attempt: u32, policy: &ProviderRetryPolicy) -> u64 {
    policy
        .base_delay_ms
        .saturating_mul(2u64.saturating_pow(attempt.saturating_sub(1)))
        .min(policy.max_delay_ms)
}

/// Delay before retry `attempt` (1-based), honoring a server-requested wait.
#[must_use]
pub fn provider_retry_delay(
    attempt: u32,
    retry_after_ms: Option<u64>,
    policy: &ProviderRetryPolicy,
) -> ProviderRetryDelay {
    if let Some(retry_after_ms) = exceeds_cap(retry_after_ms, policy) {
        return ProviderRetryDelay::ExceedsCap { retry_after_ms };
    }
    let delay_ms = exponential_delay(attempt, policy)
        .max(retry_after_ms.unwrap_or(0))
        .min(MAX_TIMER_DELAY_MS);
    ProviderRetryDelay::Wait { delay_ms }
}

/// Jittered delay before retry `attempt` (1-based).
///
/// `Retry-After` is a FLOOR the server mandated, not a target to jitter: only
/// the exponential backoff is jittered, then the server wait is re-applied with
/// `max`. Jittering a 9000ms floor by -20% used to produce an actual 7200ms
/// wait — retrying before the server's deadline and re-hitting a rate limit.
/// The cap check stays before jitter, and the timer ceiling after the floor.
#[must_use]
pub fn provider_retry_delay_jittered(
    attempt: u32,
    retry_after_ms: Option<u64>,
    policy: &ProviderRetryPolicy,
    rand01: f64,
) -> ProviderRetryDelay {
    if let Some(retry_after_ms) = exceeds_cap(retry_after_ms, policy) {
        return ProviderRetryDelay::ExceedsCap { retry_after_ms };
    }
    let jittered = jittered_delay_ms(exponential_delay(attempt, policy), rand01);
    let delay_ms = jittered
        .max(retry_after_ms.unwrap_or(0))
        .min(MAX_TIMER_DELAY_MS);
    ProviderRetryDelay::Wait { delay_ms }
}

#[cfg(test)]
mod tests;
