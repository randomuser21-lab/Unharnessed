//! The failover loop itself: drive one turn through the candidate provider
//! chain, spending each provider's retry budget before switching.

use std::future::Future;

use uh_agent::abort::AbortSignal;
use uh_agent::types::{AssistantContent, AssistantMessage, StopReason, TextContent};
use uh_types::ai::Model;

use super::delay::failover_retry_delay_jittered;
use super::policy::{ProviderFailoverPolicy, MAX_TOTAL_PROVIDER_RETRIES};
use crate::session_engine::auto_retry::{
    run_turn_with_auto_retry, AutoRetryEvent, RetryStartReason,
};
use crate::session_engine::provider_park::{is_quota_block_failure, ParkDecisionCallback};
use crate::session_engine::provider_retry::{
    has_emitted_model_output, has_provider_stream_failure, is_agent_lifecycle_failure,
    is_context_overflow_failure, is_faux_provider_queue_exhausted,
    is_permanent_provider_failure_kind, is_unsupported_tool_failure, provider_stream_failure_kind,
    provider_stream_failure_retry_after_ms, provider_stream_failure_status, retry_jitter_rand01,
    ProviderRetryDelay, ProviderRetryPolicy,
};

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
/// its retry budget, or the `emit`/`switch` callbacks' errors as they
/// surface. `restore` is best-effort: its failure is logged and never
/// discards the turn's message nor replaces the original error. An `attempt` that errors outright (instead of returning an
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
                // Best-effort restore: a restore failure must not discard
                // the successful message the turn just produced.
                let restored_model = match restore().await {
                    Ok(restored) => restored,
                    Err(restore_error) => {
                        tracing::warn!("failover restore after success failed: {restore_error}");
                        None
                    }
                };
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                    if let Err(restore_error) = restore().await {
                        tracing::warn!("failover restore failed: {restore_error}");
                    }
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
                    if let Err(restore_error) = restore().await {
                        tracing::warn!("failover restore failed: {restore_error}");
                    }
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                    substitutions.push(format!("model substituted: {previous} -> {}", next.id));
                }
            }
            current_model_id = Some(next.id.clone());
            from_provider = backup_model.clone();
            if aborted() {
                // The switch blocks on auth resolution: a cancel that raced
                // it must still stop before the backup generation starts.
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                    if let Err(restore_error) = restore().await {
                        tracing::warn!("failover restore failed: {restore_error}");
                    }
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
                if let Err(restore_error) = restore().await {
                    tracing::warn!("failover restore failed: {restore_error}");
                }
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
        rest: uh_types::JsonMap::new(),
    }));
}

fn with_stop_reason_aborted(mut message: AssistantMessage) -> AssistantMessage {
    message.stop_reason = StopReason::Aborted;
    message
}
