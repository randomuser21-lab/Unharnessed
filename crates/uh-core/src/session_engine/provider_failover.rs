//! Provider failover: the resilience loop that keeps a turn alive across
//! configured providers serving the same model.
//!
//! The TS quick-retry loop (`provider-retry.ts`, ported in
//! [`super::auto_retry`]) re-issues a failed turn on the SAME provider and
//! gives up when the retries run out. When the model is served by more than
//! one configured provider, that give-up is premature: a whole provider
//! outage (the "GLM went down and everything broke" failure mode) kills
//! sessions a sibling provider could have finished. This module generalizes
//! the TS backup-model retry (`agent-session.ts`
//! `_handleBackupModelRetry`/`_restorePrimaryModelAfterBackup`): after the
//! per-provider retry budget is spent, the turn re-routes to the next
//! configured provider serving the same model id and retries there, walking
//! the candidate chain in catalog order. The event vocabulary is the TS
//! wire (`auto_retry_start` with `reason: "backup"` and `backupModel`, and
//! `auto_retry_end` with `restoredModel` on success), so the interactive
//! surface renders the progression without new event types.
//!
//! The decision logic is pure and clock-free; the caller owns the actual
//! sleep/attempt cycle and the model switch (the session loop re-binds the
//! agent's model, thinking level, and session-log row).
//!
//! Divergences from TS (operator ruling 2026-09-23, documented per the #289
//! precedent): (1) the whole episode is capped at
//! [`MAX_TOTAL_PROVIDER_RETRIES`] retries (TS has no failover chain at all;
//! its provider-wait loop's 30-attempt class is the "30 retries" the
//! operator ruled too many — this port's chain gives up inside the
//! operator's 5-8 band, anchored like TS's own wait `maxParks: 8`);
//! (2) the default per-provider budget is the TS quick-retry `maxRetries`
//! (3), down from 5; (3) the retry waits carry ±20% jitter
//! (TS `providerRetryDelay` has none) so a fleet of retried sessions
//! spreads off the same exponential-ladder ticks; the jittered value is
//! both waited and reported, keeping the countdown honest.

use std::future::Future;

use uh_agent::abort::AbortSignal;
use uh_agent::types::{AssistantContent, AssistantMessage, StopReason, TextContent};
use uh_types::ai::Model;

use super::auto_retry::{run_turn_with_auto_retry, AutoRetryEvent, RetryStartReason};
use super::provider_park::{is_quota_block_failure, ParkDecisionCallback};
use super::provider_retry::{
    has_emitted_model_output, has_provider_stream_failure, is_agent_lifecycle_failure,
    is_context_overflow_failure, is_faux_provider_queue_exhausted,
    is_permanent_provider_failure_kind, is_unsupported_tool_failure,
    provider_retry_delay_jittered, provider_stream_failure_kind,
    provider_stream_failure_retry_after_ms, provider_stream_failure_status, retry_jitter_rand01,
    ProviderRetryDelay, ProviderRetryPolicy,
};

/// The provider-failover policy: per-provider retry budget and backoff
/// schedule for the failover loop (settings `retry.failover`).
///
/// When the current provider's quick-retry budget is spent and another
/// configured provider serves the same model, the failover schedule takes
/// over: exponential backoff starting at `base_delay_ms`, doubling each
/// retry, capped at `max_delay_ms`, with up to `max_retries` retries per
/// provider before switching to the next one. With no failover candidate
/// the TS quick-retry policy alone governs the turn (byte-identical
/// surfacing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailoverPolicy {
    pub enabled: bool,
    /// Retries per provider before switching to the next provider.
    pub max_retries: u32,
    /// First backoff delay (doubles each retry).
    pub base_delay_ms: u64,
    /// Backoff ceiling per retry.
    pub max_delay_ms: u64,
}

/// Default failover schedule: 3 retries per provider (the TS quick-retry
/// `maxRetries` default), 1s doubling backoff capped at 30s, before switching
/// to the next provider serving the model. (SANCTIONED DIVERGENCE, operator
/// ruling 2026-09-23 "30 retries is a lot for provider failures": this was 5,
/// which walked a multi-provider chain into ~30 attempts.)
pub const DEFAULT_PROVIDER_FAILOVER_POLICY: ProviderFailoverPolicy = ProviderFailoverPolicy {
    enabled: true,
    max_retries: 3,
    base_delay_ms: 1000,
    max_delay_ms: 30000,
};

/// The whole-episode retry ceiling (SANCTIONED DIVERGENCE, operator ruling
/// 2026-09-23): the per-provider budget alone let a chain of N candidate
/// providers stack 5xN retries (the observed "Retry failed after 30
/// attempts"). The operator's standard band tops at 8 — the same anchor as
/// TS's own provider-wait `maxParks: 8` — so the chain gives up after 8
/// retries no matter how many candidates it could walk.
pub const MAX_TOTAL_PROVIDER_RETRIES: u32 = 8;

/// The per-provider retry policy the failover loop derives from the failover
/// schedule plus the TS server-requested-wait cap. The `enabled` flag and the
/// wall-clock budget come from the quick-retry policy: a turn with retries
/// turned off never walks the failover chain either.
fn per_provider_policy(
    failover: &ProviderFailoverPolicy,
    quick_policy: &ProviderRetryPolicy,
) -> ProviderRetryPolicy {
    ProviderRetryPolicy {
        enabled: quick_policy.enabled,
        max_retries: failover.max_retries,
        base_delay_ms: failover.base_delay_ms,
        max_retry_delay_ms: quick_policy.max_retry_delay_ms,
        max_delay_ms: failover.max_delay_ms,
        max_total_retry_ms: quick_policy.max_total_retry_ms,
    }
}

/// Jittered backoff delay before retry `attempt` (1-based) on one provider:
/// `base_delay_ms` doubling each retry, capped at `max_delay_ms`, jittered by
/// `rand01` (the exponential only), then floored by a server-requested wait
/// (`Retry-After`) so a retry never lands before the server's deadline.
#[must_use]
pub fn failover_retry_delay_jittered(
    attempt: u32,
    retry_after_ms: Option<u64>,
    failover: &ProviderFailoverPolicy,
    quick_policy: &ProviderRetryPolicy,
    rand01: f64,
) -> ProviderRetryDelay {
    provider_retry_delay_jittered(
        attempt,
        retry_after_ms,
        &per_provider_policy(failover, quick_policy),
        rand01,
    )
}

/// Drive one turn through the provider-failover chain.
///
/// With failover disabled or no candidate providers, this is exactly
/// [`run_turn_with_auto_retry`] under `quick_policy` (the TS quick-retry
/// loop, unchanged surfacing). Otherwise each provider gets up to
/// `failover.max_retries` quick retries on the failover schedule; when the
/// budget is spent the next candidate takes over immediately (the TS
/// backup-model retry re-issues with `delayMs: 0`). `switch` re-binds the
/// session to a provider (agent model + clamped thinking + session-log
/// row); `restore` hands the primary back and returns its
/// `"provider/model-id"`. Success after a switch restores the primary and
/// reports it; every provider exhausting its budget surfaces the final
/// failure like the single-provider loop does.
///
/// `cancelled` is the host's abort source (in production, the `-p`/ACP
/// cancellation callback — there is no `AbortSignal` to hand this driver).
/// It is checked alongside `signal` at every loop checkpoint, including the
/// budget-exhaustion switch: a cancelled turn never starts a new generation
/// on a backup provider.
///
/// # Errors
///
/// Returns the final attempt's error when every candidate provider exhausts
/// its retry budget, or the `emit`/`switch`/`restore` callbacks' errors as
/// they surface. An `attempt` that errors outright (instead of returning an
/// error-stop message) propagates immediately, without spending any retry
/// budget or invoking a callback — but if a switch already happened the
/// primary is restored first, so a hard error never strands the session on
/// the backup.
#[allow(clippy::too_many_arguments)]
pub async fn run_turn_with_provider_failover<A, AF, E, EF, W, WF, S, SF, R, RF>(
    quick_policy: &ProviderRetryPolicy,
    failover: &ProviderFailoverPolicy,
    candidates: &[Model],
    context_window: u64,
    signal: Option<&AbortSignal>,
    cancelled: &dyn Fn() -> bool,
    mut attempt: A,
    mut emit: E,
    mut wait: W,
    mut switch: S,
    mut restore: R,
    mut park: Option<ParkDecisionCallback<'_>>,
) -> anyhow::Result<AssistantMessage>
where
    A: FnMut() -> AF,
    AF: Future<Output = anyhow::Result<AssistantMessage>>,
    E: FnMut(AutoRetryEvent) -> EF,
    EF: Future<Output = anyhow::Result<()>>,
    W: FnMut(std::time::Duration) -> WF,
    WF: Future<Output = bool>,
    S: FnMut(&Model) -> SF,
    SF: Future<Output = anyhow::Result<()>>,
    R: FnMut() -> RF,
    RF: Future<Output = anyhow::Result<Option<String>>>,
{
    if !quick_policy.enabled || !failover.enabled || candidates.is_empty() {
        // The pass-through moves the park seam: the branch returns, so
        // the loop below cannot reach (and must not reborrow) it.
        return run_turn_with_auto_retry(
            quick_policy,
            context_window,
            signal,
            attempt,
            emit,
            wait,
            park,
        )
        .await;
    }
    // The production host has no AbortSignal: its `cancelled` callback is the
    // real abort source, and must be observed at every checkpoint (including
    // the switch, which never waits and so never hits the wait-cancel guard).
    let aborted = || signal.is_some_and(AbortSignal::is_aborted) || cancelled();
    let mut total_retries = 0u32;
    let mut total_waited_ms = 0u64;
    let mut retries_on_provider = 0u32;
    let mut candidate_index = 0usize;
    let mut switched = false;
    // The model id the turn is currently bound to (the primary until the
    // first switch, then the last backup). `None` until a switch is known,
    // so the first backup is never mistaken for a substitution.
    let mut current_model_id: Option<String> = None;
    // Short "model substituted: X -> Y" notes, one per real model change,
    // surfaced in the returned turn result text.
    let mut substitutions: Vec<String> = Vec::new();
    // The provider the next switch comes from: "primary" until the first
    // backup generation, then the backup that just failed.
    let mut from_provider = String::from("primary");
    loop {
        let mut message = match attempt().await {
            Ok(message) => message,
            Err(error) => {
                // A hard error on a post-switch attempt must not strand the
                // live session on the backup provider/model: restore the
                // primary before propagating the original error.
                if switched {
                    if let Err(restore_error) = restore().await {
                        tracing::warn!(
                            "failover restore after attempt error failed: {restore_error}"
                        );
                    }
                }
                return Err(error);
            }
        };
        if message.stop_reason != StopReason::Error {
            if switched {
                let restored_model = restore().await?;
                emit(AutoRetryEvent::End {
                    success: true,
                    attempt: total_retries,
                    final_error: None,
                    restored_model,
                })
                .await?;
            } else if total_retries > 0 {
                emit(AutoRetryEvent::End {
                    success: true,
                    attempt: total_retries,
                    final_error: None,
                    restored_model: None,
                })
                .await?;
            }
            append_substitution_note(&mut message, &substitutions);
            return Ok(message);
        }
        if aborted() {
            if switched {
                let _ = restore().await?;
            }
            return Ok(with_stop_reason_aborted(message));
        }
        // Permanent and deterministic failures never walk the chain: a
        // rejected request fails the same way on every provider, and
        // lifecycle/faux failures are not provider failures at all.
        let non_retryable = is_agent_lifecycle_failure(&message)
            || is_faux_provider_queue_exhausted(&message)
            // A context overflow fails identically on every provider (TS
            // `_isRetryableError`): the compact-and-retry recovery owns it.
            || is_context_overflow_failure(&message, context_window)
            || is_unsupported_tool_failure(&message)
            // Already streamed/billed output: regenerating the turn would
            // duplicate it in the transcript and the usage. Surface it.
            || has_emitted_model_output(&message)
            || is_permanent_provider_failure_kind(
                provider_stream_failure_kind(&message).as_deref(),
                total_retries,
                provider_stream_failure_status(&message),
            );
        if non_retryable {
            if switched {
                let _ = restore().await?;
            }
            // SANCTIONED DIVERGENCE (the 402 diagnosis, operator ruling):
            // the outcome row is FAILURE-scoped — a first-attempt
            // provider failure (no candidate switch, no retry) still
            // discloses at attempt 0; the self-managed arms (overflow
            // recovery, lifecycle, faux) stay silent. The twin arm of
            // `run_turn_with_auto_retry`'s zero-retry disclosure.
            if total_retries > 0
                || (has_provider_stream_failure(&message)
                    && !is_context_overflow_failure(&message, context_window))
            {
                emit(AutoRetryEvent::End {
                    success: false,
                    attempt: total_retries,
                    final_error: Some(final_error_of(&message)),
                    restored_model: None,
                })
                .await?;
            }
            return Ok(message);
        }
        total_retries += 1;
        retries_on_provider += 1;
        // The whole-episode ceiling binds first (the operator's 5-8 band):
        // a long candidate chain gives up here instead of stacking one
        // per-provider budget after another into the ~30 attempts the
        // operator ruled too many.
        if total_retries > MAX_TOTAL_PROVIDER_RETRIES {
            if switched {
                let _ = restore().await?;
            }
            emit(AutoRetryEvent::End {
                success: false,
                attempt: total_retries - 1,
                final_error: Some(final_error_of(&message)),
                restored_model: None,
            })
            .await?;
            return Ok(message);
        }
        if retries_on_provider > failover.max_retries {
            // This provider's budget is spent: walk to the next provider
            // serving the same model, or surface the failure.
            let Some(next) = candidates.get(candidate_index) else {
                if switched {
                    let _ = restore().await?;
                }
                emit(AutoRetryEvent::End {
                    success: false,
                    attempt: total_retries,
                    final_error: Some(final_error_of(&message)),
                    restored_model: None,
                })
                .await?;
                return Ok(message);
            };
            if aborted() {
                // A cancelled turn must not pay for a blocking auth refresh
                // or persist a `model_change` row, nor start a backup
                // generation: bail out BEFORE the switch.
                if switched {
                    let _ = restore().await?;
                }
                return Ok(with_stop_reason_aborted(message));
            }
            candidate_index += 1;
            retries_on_provider = 0;
            let backup_model = format!("{}/{}", next.provider, next.id);
            if let Err(error) = switch(next).await {
                // The switch may have rebound the provider target before it
                // failed (auth resolution / model persistence): restore the
                // primary so a failed switch never strands the session.
                let _ = restore().await;
                return Err(error);
            }
            switched = true;
            // The switch in the shared log: which provider the turn left
            // and which one serves the next generation.
            tracing::info!(
                event = "provider_failover",
                from_provider = %from_provider,
                to_provider = %next.provider,
                model = %next.id,
                reason = "retry budget exhausted",
            );
            // A failover normally re-serves the SAME model on a sibling
            // provider; when the next candidate serves a DIFFERENT model id,
            // surface the substitution (the model the turn actually
            // continued on changed). The first switch has no known prior id
            // (the primary is not passed in), so it is never a substitution.
            if let Some(previous) = current_model_id.as_deref() {
                if previous != next.id {
                    tracing::warn!(
                        event = "provider_failover_substitution",
                        from = %previous,
                        to = %next.id,
                    );
                    substitutions.push(
                        format!("model substituted: {previous} -> {}", next.id),
                    );
                }
            }
            current_model_id = Some(next.id.clone());
            from_provider = backup_model.clone();
            if aborted() {
                // The switch blocks on auth resolution: a cancel that raced
                // it must still stop before the backup generation starts.
                let _ = restore().await?;
                return Ok(with_stop_reason_aborted(message));
            }
            // The TS backup-model retry re-issues immediately on the backup
            // (`delayMs: 0`): no wait, no countdown. `attempt` is the FIRST
            // attempt on this provider, not the global retry counter — the
            // wire event must never read "attempt 3 of 2".
            if let Err(error) = emit(AutoRetryEvent::Start {
                attempt: 1,
                max_attempts: failover.max_retries,
                delay_ms: 0,
                error_message: final_error_of(&message),
                reason: RetryStartReason::Backup { backup_model },
            })
            .await
            {
                let _ = restore().await;
                return Err(error);
            }
            continue;
        }
        // Jitter only the exponential backoff; the server's `Retry-After`
        // stays a floor re-applied after jitter. The jittered value is both
        // waited and reported, so the countdown stays honest.
        let delay = failover_retry_delay_jittered(
            retries_on_provider,
            provider_stream_failure_retry_after_ms(&message),
            failover,
            quick_policy,
            retry_jitter_rand01(),
        );
        let delay_ms = match delay {
            ProviderRetryDelay::Wait { delay_ms } => delay_ms,
            ProviderRetryDelay::ExceedsCap { retry_after_ms } => {
                if switched {
                    let _ = restore().await?;
                }
                // The give-up sentence of this arm is the park's abort
                // message (the TS wait loop's `reset-too-far` analogue).
                let abort = format!(
                    "Provider requested a {}s wait before retrying (above retry.provider.maxRetryDelayMs={}ms)",
                    retry_after_ms.div_ceil(1000),
                    quick_policy.max_retry_delay_ms,
                );
                // The park seam is a quota-failure seam (TS parks only
                // from the wait path's `usage` arm): other
                // server-requested waits keep the give-up.
                let parked = if is_quota_block_failure(&message) {
                    match park.as_deref_mut() {
                        Some(park) => park(message.clone(), &abort).await,
                        None => None,
                    }
                } else {
                    None
                };
                let final_error = match parked {
                    // The turn settles as the park's pause, not its death:
                    // the parked status replaces the give-up (TS
                    // `_finishQuotaParkedTurn`'s `finalError`).
                    Some(outcome) => outcome.status_message,
                    None => format!(
                        "{abort}: {}",
                        message.error_message.as_deref().unwrap_or("unknown error"),
                    ),
                };
                emit(AutoRetryEvent::End {
                    success: false,
                    attempt: total_retries - 1,
                    final_error: Some(final_error),
                    restored_model: None,
                })
                .await?;
                return Ok(message);
            }
        };
        // The wall-clock budget is the quick-retry policy's (P0): the
        // failover chain must not burn more total wait than a single
        // provider's loop would. 0 disables the budget.
        if quick_policy.max_total_retry_ms > 0
            && total_waited_ms.saturating_add(delay_ms) > quick_policy.max_total_retry_ms
        {
            if switched {
                let _ = restore().await?;
            }
            emit(AutoRetryEvent::End {
                success: false,
                attempt: total_retries - 1,
                final_error: Some(final_error_of(&message)),
                restored_model: None,
            })
            .await?;
            return Ok(message);
        }
        total_waited_ms = total_waited_ms.saturating_add(delay_ms);
        emit(AutoRetryEvent::Start {
            attempt: retries_on_provider,
            max_attempts: failover.max_retries,
            delay_ms,
            error_message: final_error_of(&message),
            reason: RetryStartReason::Quick,
        })
        .await?;
        if !wait(std::time::Duration::from_millis(delay_ms)).await {
            if switched {
                let _ = restore().await?;
            }
            emit(AutoRetryEvent::End {
                success: false,
                attempt: total_retries,
                final_error: Some("Retry cancelled".to_string()),
                restored_model: None,
            })
            .await?;
            return Ok(with_stop_reason_aborted(message));
        }
    }
}

/// The user-visible error text of a failed turn (TS `errorMessage || "Unknown error"`).
fn final_error_of(message: &AssistantMessage) -> String {
    message
        .error_message
        .as_deref()
        .filter(|error| !error.is_empty())
        .unwrap_or("Unknown error")
        .to_string()
}

/// Append the "model substituted: X -> Y" notes (one text block per real
/// model change during failover) to a successful turn result's text, so the
/// caller sees that the turn continued on a different model. No-op when no
/// substitution happened.
fn append_substitution_note(message: &mut AssistantMessage, substitutions: &[String]) {
    if substitutions.is_empty() {
        return;
    }
    message.content.push(AssistantContent::Text(TextContent {
        text: substitutions.join("\n"),
        text_signature: None,
    }));
}

fn with_stop_reason_aborted(mut message: AssistantMessage) -> AssistantMessage {
    message.stop_reason = StopReason::Aborted;
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::Mutex;
    use uh_agent::types::{AssistantContent, AssistantMessageDiagnostic, TextContent, Usage};

    fn model(provider: &str) -> Model {
        serde_json::from_value(serde_json::json!({
            "id": "glm-5.3", "name": "GLM", "api": "openai-completions",
            "provider": provider, "baseUrl": "", "reasoning": false, "input": [],
            "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
            "contextWindow": 128_000, "maxTokens": 8192
        }))
        .unwrap()
    }

    fn error_message(kind: Option<&str>, status: Option<u16>, error: &str) -> AssistantMessage {
        let details = serde_json::json!({ "kind": kind, "status": status });
        AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: String::new(),
                text_signature: None,
            })],
            api: String::new(),
            provider: "primary".to_string(),
            model: "glm-5.3".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: Some(vec![AssistantMessageDiagnostic {
                kind: "provider_stream_failure".to_string(),
                timestamp: 0,
                error: None,
                details: Some(details),
            }]),
            usage: Usage::zero(),
            stop_reason: StopReason::Error,
            stop_reason_raw: None,
            error_message: Some(error.to_string()),
            timestamp: 0,
        }
    }

    fn ok_message(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            api: String::new(),
            provider: "primary".to_string(),
            model: "glm-5.3".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: Usage::zero(),
            stop_reason: StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
        }
    }

    fn quick_policy() -> ProviderRetryPolicy {
        ProviderRetryPolicy {
            enabled: true,
            max_retries: 3,
            base_delay_ms: 2000,
            max_retry_delay_ms: 60000,
            max_delay_ms: super::super::provider_retry::UNBOUNDED_BACKOFF_MS,
            max_total_retry_ms: 60000,
        }
    }

    fn fast_failover() -> ProviderFailoverPolicy {
        ProviderFailoverPolicy {
            enabled: true,
            max_retries: 2,
            base_delay_ms: 5,
            max_delay_ms: 50,
        }
    }

    /// One scripted turn sequence and the observed switches/restores.
    #[derive(Default)]
    struct Harness {
        attempts: usize,
        switches: Vec<String>,
        restores: Vec<Option<String>>,
        waits: Vec<u64>,
        events: Vec<AutoRetryEvent>,
        message: Option<AssistantMessage>,
    }

    /// Run the driver over a scripted attempt sequence with no cancellation.
    async fn drive(
        failover: &ProviderFailoverPolicy,
        candidates: &[Model],
        script: Vec<AssistantMessage>,
    ) -> Harness {
        drive_inner(failover, candidates, script, &|| false).await
    }

    /// The same harness with an injectable host cancellation callback.
    async fn drive_with_cancel(
        failover: &ProviderFailoverPolicy,
        candidates: &[Model],
        script: Vec<AssistantMessage>,
        cancelled: &dyn Fn() -> bool,
    ) -> Harness {
        drive_inner(failover, candidates, script, cancelled).await
    }

    /// Run the driver over a scripted attempt sequence. Each entry is the
    /// assistant message one attempt returns.
    async fn drive_inner(
        failover: &ProviderFailoverPolicy,
        candidates: &[Model],
        script: Vec<AssistantMessage>,
        cancelled: &dyn Fn() -> bool,
    ) -> Harness {
        let script = Arc::new(Mutex::new(script));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let switches: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let restores: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let waits: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let events: Arc<Mutex<Vec<AutoRetryEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let result = run_turn_with_provider_failover(
            &quick_policy(),
            failover,
            candidates,
            0,
            None,
            cancelled,
            {
                let script = Arc::clone(&script);
                let attempts = Arc::clone(&attempts);
                move || {
                    let script = Arc::clone(&script);
                    let attempts = Arc::clone(&attempts);
                    async move {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let mut script = script.lock().unwrap();
                        Ok(script.remove(0))
                    }
                }
            },
            {
                let events = Arc::clone(&events);
                move |event| {
                    let events = Arc::clone(&events);
                    async move {
                        events.lock().unwrap().push(event);
                        Ok(())
                    }
                }
            },
            {
                let waits = Arc::clone(&waits);
                move |delay| {
                    let waits = Arc::clone(&waits);
                    async move {
                        waits.lock().unwrap().push(delay.as_millis() as u64);
                        true
                    }
                }
            },
            {
                let switches = Arc::clone(&switches);
                move |next: &Model| {
                    let switches = Arc::clone(&switches);
                    let next = next.clone();
                    async move {
                        switches
                            .lock()
                            .unwrap()
                            .push(format!("{}/{}", next.provider, next.id));
                        Ok(())
                    }
                }
            },
            {
                let restores = Arc::clone(&restores);
                move || {
                    let restores = Arc::clone(&restores);
                    async move {
                        restores
                            .lock()
                            .unwrap()
                            .push(Some("primary/glm-5.3".to_string()));
                        Ok(Some("primary/glm-5.3".to_string()))
                    }
                }
            },
            None,
        )
        .await
        .unwrap();
        // Bind first: the MutexGuard temporaries must drop before the
        // block's locals (a trailing struct literal keeps them alive to
        // the end of the block).
        let harness = Harness {
            attempts: attempts.load(std::sync::atomic::Ordering::SeqCst),
            switches: switches.lock().unwrap().clone(),
            restores: restores.lock().unwrap().clone(),
            waits: waits.lock().unwrap().clone(),
            events: events.lock().unwrap().clone(),
            message: Some(result),
        };
        harness
    }

    #[test]
    fn backoff_schedule_starts_at_base_doubles_and_caps() {
        let failover = ProviderFailoverPolicy {
            enabled: true,
            max_retries: 5,
            base_delay_ms: 1000,
            max_delay_ms: 30000,
        };
        let schedule: Vec<u64> = (1..=7)
            .map(|attempt| {
                match failover_retry_delay_jittered(
                    attempt,
                    None,
                    &failover,
                    &quick_policy(),
                    0.5,
                ) {
                    ProviderRetryDelay::Wait { delay_ms } => delay_ms,
                    ProviderRetryDelay::ExceedsCap { .. } => panic!("no cap rejection"),
                }
            })
            .collect();
        // 1s doubling: 1, 2, 4, 8, 16, then the 30s ceiling.
        assert_eq!(schedule, vec![1000, 2000, 4000, 8000, 16000, 30000, 30000]);
        // A larger server-requested wait wins over the exponential value.
        assert_eq!(
            failover_retry_delay_jittered(1, Some(5000), &failover, &quick_policy(), 0.5),
            ProviderRetryDelay::Wait { delay_ms: 5000 }
        );
        // The TS server-wait cap still refuses absurd waits.
        assert_eq!(
            failover_retry_delay_jittered(1, Some(60001), &failover, &quick_policy(), 0.5),
            ProviderRetryDelay::ExceedsCap {
                retry_after_ms: 60001
            }
        );
    }

    #[tokio::test]
    async fn provider_failure_switches_to_the_next_provider_then_succeeds() {
        let candidates = vec![model("backup-a"), model("backup-b")];
        // Two failures exhaust the primary's budget (max_retries 2).
        let script = vec![
            error_message(Some("server_error"), Some(500), "primary down 1"),
            error_message(Some("server_error"), Some(500), "primary down 2"),
            error_message(Some("server_error"), Some(500), "primary down 3"),
            ok_message("recovered on backup"),
        ];
        let harness = drive(&fast_failover(), &candidates, script).await;
        // Initial attempt + 2 retries on the primary, then one attempt on
        // the first backup succeeds.
        assert_eq!(harness.attempts, 4);
        assert_eq!(harness.switches, vec!["backup-a/glm-5.3"]);
        assert_eq!(harness.restores, vec![Some("primary/glm-5.3".to_string())]);
        // Two quick waits on the primary (jittered around the 5ms/10ms
        // ladder steps: [4, 7] and [8, 14]), then the immediate backup
        // re-issue (no wait between the switch and the next attempt).
        assert_eq!(harness.waits.len(), 2, "waits: {:?}", harness.waits);
        assert!(
            (4..=7).contains(&harness.waits[0]) && (8..=14).contains(&harness.waits[1]),
            "jittered waits {:?} outside the [4,7]/[8,14] bands",
            harness.waits
        );
        // The progression: two quick starts, the backup switch, the
        // restored-success end. The quick-start delays carry the same
        // jittered values the loop waited.
        let delays: Vec<u64> = harness
            .events
            .iter()
            .filter_map(|event| match event {
                AutoRetryEvent::Start {
                    delay_ms,
                    reason: RetryStartReason::Quick,
                    ..
                } => Some(*delay_ms),
                _ => None,
            })
            .collect();
        assert_eq!(
            delays, harness.waits,
            "reported == waited: {:?}",
            harness.events
        );
        let shape_matches = matches!(
            harness.events.as_slice(),
            [
                AutoRetryEvent::Start {
                    attempt: 1,
                    max_attempts: 2,
                    error_message: error_one,
                    reason: RetryStartReason::Quick,
                    ..
                },
                AutoRetryEvent::Start {
                    attempt: 2,
                    max_attempts: 2,
                    error_message: error_two,
                    reason: RetryStartReason::Quick,
                    ..
                },
                AutoRetryEvent::Start {
                    // First attempt on the backup, not the global retry
                    // counter: the wire event must not read "attempt 3 of 2".
                    attempt: 1,
                    max_attempts: 2,
                    delay_ms: 0,
                    error_message: error_three,
                    reason: RetryStartReason::Backup {
                        backup_model: switched_model,
                    },
                },
                AutoRetryEvent::End {
                    success: true,
                    attempt: 3,
                    final_error: None,
                    restored_model,
                },
            ] if error_one == "primary down 1"
                && error_two == "primary down 2"
                && error_three == "primary down 3"
                && switched_model == "backup-a/glm-5.3"
                && restored_model.as_deref() == Some("primary/glm-5.3")
        );
        assert!(shape_matches, "events: {:?}", harness.events);
    }

    /// Cancellation arriving exactly at the budget-exhaustion switch must
    /// not pay for auth resolution, persist a `model_change` row, or start a
    /// fresh generation on the backup. The injected `cancelled()` callback
    /// turns true on the 4th `aborted()` check — the switch's own guard, after
    /// the three post-attempt guards have already stayed false.
    #[tokio::test]
    async fn cancellation_at_the_switch_boundary_never_starts_a_backup() {
        let candidates = vec![model("backup-a")];
        let script = vec![
            error_message(Some("server_error"), Some(500), "primary down 1"),
            error_message(Some("server_error"), Some(500), "primary down 2"),
            error_message(Some("server_error"), Some(500), "primary down 3"),
            ok_message("never reached"),
        ];
        let cancel_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancel_calls_for_closure = Arc::clone(&cancel_calls);
        let harness = drive_with_cancel(&fast_failover(), &candidates, script, &move || {
            cancel_calls_for_closure.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 3
        })
        .await;
        assert_eq!(harness.attempts, 3, "no attempt on the backup was issued");
        assert!(
            harness.switches.is_empty(),
            "no provider switch was persisted: {:?}",
            harness.switches
        );
        assert!(harness.restores.is_empty(), "nothing was switched away");
        assert_eq!(
            harness.message.expect("aborted message").stop_reason,
            StopReason::Aborted
        );
    }

    /// A hard error on the post-switch attempt used to `?` out of the loop
    /// with the session permanently bound to the backup provider/model.
    #[tokio::test]
    async fn hard_error_after_a_switch_restores_the_primary() {
        let candidates = vec![model("backup-a")];
        let script = Arc::new(Mutex::new(vec![
            Ok(error_message(
                Some("server_error"),
                Some(500),
                "primary down 1",
            )),
            Ok(error_message(
                Some("server_error"),
                Some(500),
                "primary down 2",
            )),
            Ok(error_message(
                Some("server_error"),
                Some(500),
                "primary down 3",
            )),
            Err(anyhow::anyhow!("No response produced.")),
        ]));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let switches: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let restores: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let never = || false;
        let error = run_turn_with_provider_failover(
            &quick_policy(),
            &fast_failover(),
            &candidates,
            0,
            None,
            &never,
            {
                let script = Arc::clone(&script);
                let attempts = Arc::clone(&attempts);
                move || {
                    let script = Arc::clone(&script);
                    let attempts = Arc::clone(&attempts);
                    async move {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        script.lock().unwrap().remove(0)
                    }
                }
            },
            |_| async { Ok(()) },
            |_| async { true },
            {
                let switches = Arc::clone(&switches);
                move |next: &Model| {
                    let switches = Arc::clone(&switches);
                    let next = next.clone();
                    async move {
                        switches
                            .lock()
                            .unwrap()
                            .push(format!("{}/{}", next.provider, next.id));
                        Ok(())
                    }
                }
            },
            {
                let restores = Arc::clone(&restores);
                move || {
                    let restores = Arc::clone(&restores);
                    async move {
                        restores
                            .lock()
                            .unwrap()
                            .push(Some("primary/glm-5.3".to_string()));
                        Ok(Some("primary/glm-5.3".to_string()))
                    }
                }
            },
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "No response produced.");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(switches.lock().unwrap().len(), 1);
        assert_eq!(switches.lock().unwrap()[0], "backup-a/glm-5.3");
        assert_eq!(restores.lock().unwrap().len(), 1, "primary restored once");
    }

    /// A stream that emitted text and then failed must be surfaced once: no
    /// retry wait and no provider switch (the partial is already in the
    /// transcript and already billed).
    #[tokio::test]
    async fn partial_output_failure_never_switches_or_retries() {
        let candidates = vec![model("backup-a")];
        let mut partial = error_message(Some("server_error"), Some(500), "partial then 500");
        partial.content = vec![AssistantContent::Text(TextContent {
            text: "half a sentence".to_string(),
            text_signature: None,
        })];
        let harness = drive(&fast_failover(), &candidates, vec![partial]).await;
        assert_eq!(harness.attempts, 1);
        assert!(harness.switches.is_empty());
        assert!(harness.waits.is_empty());
        assert_eq!(
            harness.events.as_slice(),
            &[AutoRetryEvent::End {
                success: false,
                attempt: 0,
                final_error: Some("partial then 500".to_string()),
                restored_model: None,
            }]
        );
    }

    /// The server's `Retry-After` is a floor on the failover schedule too:
    /// a 40ms wait must not be jittered down to the 5ms exponential's ~4ms.
    #[tokio::test]
    async fn server_retry_after_floor_survives_failover_jitter() {
        let candidates = vec![model("backup-a")];
        let mut first = error_message(Some("rate_limit"), Some(429), "slow down");
        first.diagnostics = Some(vec![AssistantMessageDiagnostic {
            kind: "provider_stream_failure".to_string(),
            timestamp: 0,
            error: None,
            details: Some(serde_json::json!({
                "kind": "rate_limit", "status": 429, "retryAfterMs": 40,
            })),
        }]);
        let harness = drive(
            &fast_failover(),
            &candidates,
            vec![first, ok_message("done")],
        )
        .await;
        assert_eq!(harness.attempts, 2);
        assert_eq!(harness.waits, vec![40]);
        assert!(
            harness
                .events
                .iter()
                .any(|event| matches!(event, AutoRetryEvent::Start { delay_ms: 40, .. })),
            "the reported delay must match the waited floor: {:?}",
            harness.events
        );
    }

    /// The whole-episode ceiling (operator ruling 2026-09-23: "30 retries
    /// is a lot for provider failures"): a long candidate chain never
    /// stacks one per-provider budget after another — the episode gives up
    /// at [`MAX_TOTAL_PROVIDER_RETRIES`] retries, inside the operator's
    /// 5-8 band, instead of walking every candidate to exhaustion.
    #[tokio::test]
    async fn a_long_candidate_chain_gives_up_at_the_episode_cap() {
        // Six backup candidates: without the cap the walk would consume
        // (1 + candidates) * (1 + per-provider budget) attempts (28 with
        // the old 5/provider default, the ~30 the operator ruled out).
        let candidates: Vec<Model> = (1..=6)
            .map(|index| model(&format!("backup-{index}")))
            .collect();
        let script: Vec<AssistantMessage> = (0..32)
            .map(|index| error_message(Some("server_error"), Some(500), &format!("down {index}")))
            .collect();
        let harness = drive(&fast_failover(), &candidates, script).await;
        // 1 initial attempt + MAX_TOTAL_PROVIDER_RETRIES retries: the cap
        // binds before the chain ever reaches its later candidates.
        assert_eq!(harness.attempts, 1 + MAX_TOTAL_PROVIDER_RETRIES as usize);
        // The walk switched once per spent provider budget inside the cap:
        // with the 2-retry budget, providers spend at retries 3 and 6.
        assert_eq!(
            harness.switches.len(),
            2,
            "switches inside the cap: {:?}",
            harness.switches
        );
        let end = harness.events.last().expect("end event");
        assert_eq!(
            end,
            &AutoRetryEvent::End {
                success: false,
                attempt: MAX_TOTAL_PROVIDER_RETRIES,
                final_error: Some("down 8".to_string()),
                restored_model: None,
            }
        );
        assert!(
            harness.events.iter().all(|event| !matches!(
                event,
                AutoRetryEvent::Start { attempt, .. } if *attempt > MAX_TOTAL_PROVIDER_RETRIES
            )),
            "no attempt exceeds the episode cap: {:?}",
            harness.events
        );
    }

    #[tokio::test]
    async fn all_providers_failing_surfaces_the_final_error() {
        let candidates = vec![model("backup-a"), model("backup-b")];
        // Exhaust the primary (3 attempts), backup-a (3), backup-b (3):
        // 9 scripted failures.
        let script: Vec<AssistantMessage> = (0..9)
            .map(|index| error_message(Some("server_error"), Some(500), &format!("down {index}")))
            .collect();
        let harness = drive(&fast_failover(), &candidates, script).await;
        assert_eq!(harness.attempts, 9);
        assert_eq!(
            harness.switches,
            vec!["backup-a/glm-5.3", "backup-b/glm-5.3"]
        );
        // Every provider restored the primary before the final failure.
        assert_eq!(
            harness.restores,
            vec![Some("primary/glm-5.3".to_string()); 1]
        );
        let end = harness.events.last().expect("end event");
        // The whole-episode ceiling (8 retries, the operator's 5-8 band)
        // ends the chain after the 9th attempt instead of walking every
        // candidate's budget.
        assert_eq!(
            end,
            &AutoRetryEvent::End {
                success: false,
                attempt: MAX_TOTAL_PROVIDER_RETRIES,
                final_error: Some("down 8".to_string()),
                restored_model: None,
            }
        );
        // Six quick retries happened across the chain: two per provider.
        let quick_starts = harness
            .events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AutoRetryEvent::Start {
                        reason: RetryStartReason::Quick,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(quick_starts, 6);
    }

    /// A permanent failure never walks the chain, but the failure-scoped
    /// disclosure still emits at attempt 0 (the 402 diagnosis: no provider
    /// failure settles silently).
    #[tokio::test]
    async fn permanent_failures_never_walk_the_chain_but_disclose() {
        let candidates = vec![model("backup-a")];
        let script = vec![error_message(
            Some("invalid_request"),
            Some(400),
            "bad request",
        )];
        let harness = drive(&fast_failover(), &candidates, script).await;
        assert_eq!(harness.attempts, 1);
        assert!(harness.switches.is_empty());
        assert_eq!(
            harness.events.as_slice(),
            &[AutoRetryEvent::End {
                success: false,
                attempt: 0,
                final_error: Some("bad request".to_string()),
                restored_model: None,
            }]
        );
    }

    /// The router's tool-use 404 is permanent even though a plain 404 is
    /// the documented transient exception: every provider serving the
    /// model rejects tools identically, so walking the chain only stacks
    /// ~16 minutes of doomed retries (the dogfood incident).
    #[tokio::test]
    async fn unsupported_tool_failures_never_walk_the_chain_but_disclose() {
        let candidates = vec![model("backup-a")];
        let script = vec![error_message(
            Some("invalid_request"),
            Some(404),
            "404 No endpoints found that support tool use. Try disabling \"ipython\".",
        )];
        let harness = drive(&fast_failover(), &candidates, script).await;
        assert_eq!(harness.attempts, 1);
        assert!(harness.switches.is_empty());
        // The capability mismatch still discloses at attempt 0.
        assert_eq!(
            harness.events.as_slice(),
            &[AutoRetryEvent::End {
                success: false,
                attempt: 0,
                final_error: Some(
                    "404 No endpoints found that support tool use. Try disabling \"ipython\"."
                        .to_string(),
                ),
                restored_model: None,
            }]
        );
    }

    #[tokio::test]
    async fn disabled_failover_or_no_candidates_is_the_plain_quick_loop() {
        let candidates = vec![model("backup-a")];
        // Disabled: the quick policy drives (3 retries at 2000ms base).
        let mut disabled = fast_failover();
        disabled.enabled = false;
        let script: Vec<AssistantMessage> = (0..4)
            .map(|index| error_message(Some("server_error"), None, &format!("down {index}")))
            .collect();
        let harness = drive(&disabled, &candidates, script).await;
        assert_eq!(harness.attempts, 4);
        assert!(harness.switches.is_empty());
        // Jittered around the 2s/4s/8s ladder (±20% with rounding
        // headroom: [1600, 2800], [3200, 5600], [6400, 11200]).
        let band = |base: u64| (base * 4 / 5, base * 7 / 5);
        for (wait, base) in harness.waits.iter().zip([2000u64, 4000, 8000]) {
            let (low, high) = band(base);
            assert!(
                (low..=high).contains(wait),
                "jittered wait {wait} outside [{low}, {high}]: {:?}",
                harness.waits
            );
        }
        let end = harness.events.last().expect("end event");
        assert_eq!(
            end,
            &AutoRetryEvent::End {
                success: false,
                attempt: 3,
                final_error: Some("down 3".to_string()),
                restored_model: None,
            }
        );

        // No candidates: identical quick-loop behavior (the quick policy's
        // own schedule — three retries at its 2000ms base).
        let script: Vec<AssistantMessage> = (0..4)
            .map(|index| error_message(Some("server_error"), None, &format!("down {index}")))
            .collect();
        let harness = drive(&fast_failover(), &[], script).await;
        assert_eq!(harness.attempts, 4);
        assert!(harness.switches.is_empty());
        let band = |base: u64| (base * 4 / 5, base * 7 / 5);
        for (wait, base) in harness.waits.iter().zip([2000u64, 4000, 8000]) {
            let (low, high) = band(base);
            assert!(
                (low..=high).contains(wait),
                "jittered wait {wait} outside [{low}, {high}]: {:?}",
                harness.waits
            );
        }
        assert_eq!(harness.events.len(), 4);
    }

    #[tokio::test]
    async fn success_without_retries_emits_no_events() {
        let candidates = vec![model("backup-a")];
        let harness = drive(&fast_failover(), &candidates, vec![ok_message("done")]).await;
        assert_eq!(harness.attempts, 1);
        assert!(harness.events.is_empty());
        assert!(harness.switches.is_empty());
        assert!(harness.restores.is_empty());
    }

    /// A context overflow fails identically on every provider (TS
    /// `_isRetryableError`'s overflow guard): the failure surfaces without
    /// walking the chain, leaving the compact-and-retry recovery to own it.
    #[tokio::test]
    async fn context_overflow_never_walks_the_provider_chain() {
        let candidates = vec![model("backup-a"), model("backup-b")];
        let mut overflow = error_message(None, None, "prompt is too long");
        overflow.diagnostics = None;
        overflow.error_message =
            Some("prompt is too long: 213462 tokens > 200000 maximum".to_string());
        let harness = drive(&fast_failover(), &candidates, vec![overflow]).await;
        assert_eq!(harness.attempts, 1);
        assert!(harness.events.is_empty());
        assert!(harness.switches.is_empty());
        assert!(harness.restores.is_empty());
    }
}
