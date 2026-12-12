use super::*;
use std::sync::Arc;
use std::sync::Mutex;
use uh_agent::types::{AssistantContent, TextContent};

/// SANCTIONED DIVERGENCE (the 402 diagnosis): a permanent provider
/// failure on the first attempt still emits the failure-scoped
/// `auto_retry_end` (attempt 0) — the disclosure row must fire for
/// every provider failure, not only retry episodes.
#[tokio::test]
async fn permanent_failures_never_retry_but_disclose() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("invalid_request"), Some(400), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    // No retry happened, but the failure still discloses at attempt 0:
    // the outcome row is failure-scoped, not episode-scoped.
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

/// THE 402 REGRESSION (the diagnosis's variant B): a wallet-drain 402
/// (the `payment_required` kind, classified by status regardless of
/// the body's `error.type` text) is permanent on the FIRST attempt —
/// no retry ladder burns 13-15s on a dead wallet — and the
/// failure-scoped disclosure still fires, so the turn never settles
/// as a silent empty message.
#[tokio::test]
async fn payment_failures_settle_once_with_the_disclosure() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("payment_required"), Some(402), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

/// TS #2472: a safety-filter failure (e.g. a `content_filter`
/// rejection) is a deterministic rejection — one attempt, no retry
/// loop — with the failure-scoped disclosure (attempt 0).
#[tokio::test]
async fn safety_failures_are_permanent_never_retry_but_disclose() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("safety"), Some(400), None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        attempts.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a safety rejection must not retry"
    );
    assert_eq!(message.stop_reason, StopReason::Error);
    // The failure-scoped disclosure still fires at attempt 0.
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

/// A context overflow can never succeed unchanged (TS
/// `_isRetryableError`'s overflow guard): the turn surfaces the error
/// immediately so the compact-and-retry recovery owns it.
#[tokio::test]
async fn context_overflow_never_enters_the_retry_loop() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        200_000,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut overflow = error_message(None, None, None);
                overflow.diagnostics = None;
                overflow.error_message =
                    Some("prompt is too long: 213462 tokens > 200000 maximum".to_string());
                Ok(overflow)
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert!(events.lock().unwrap().is_empty());
}

/// A stream that emitted text and then failed is surfaced as-is: re-issuing
/// the whole turn would show the partial response twice and bill its output
/// tokens twice. A bare error (empty text) still enters the retry ladder.
#[tokio::test]
async fn partial_output_failure_is_surfaced_without_retrying() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let attempts_for_attempt = Arc::clone(&attempts);
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        move || {
            let attempts = Arc::clone(&attempts_for_attempt);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut partial = error_message(Some("server_error"), Some(500), None);
                partial.content = vec![AssistantContent::Text(TextContent {
                    text: "half a sentence".to_string(),
                    text_signature: None,
                    rest: uh_types::JsonMap::new(),
                })];
                Ok(partial)
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

/// A disabled retry policy never retries, but a provider failure
/// still settles with the failure-scoped disclosure (attempt 0).
#[tokio::test]
async fn disabled_policy_never_retries_but_discloses() {
    let policy = ProviderRetryPolicy {
        enabled: false,
        ..fast_policy()
    };
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &policy,
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("server_error"), None, None))
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            success: false,
            attempt: 0,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        }]
    );
}

/// The router's tool-use 404 ("No endpoints found that support tool
/// use") is a permanent capability mismatch: the turn surfaces after
/// one attempt with the failure-scoped disclosure (attempt 0), like
/// the other non-retryable provider failures.
#[tokio::test]
async fn unsupported_tool_failures_surface_with_the_disclosure() {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            let attempts = Arc::clone(&attempts);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut unsupported = error_message(Some("invalid_request"), Some(404), None);
                unsupported.error_message =
                    Some("404 No endpoints found that support tool use.".to_string());
                Ok(unsupported)
            }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    // A provider rejection with a recorded stream failure discloses
    // even though no retry ran.
    assert_eq!(
        events.lock().unwrap().as_slice(),
        &[AutoRetryEvent::End {
            success: false,
            attempt: 0,
            final_error: Some("404 No endpoints found that support tool use.".to_string()),
            restored_model: None,
        }]
    );
}
