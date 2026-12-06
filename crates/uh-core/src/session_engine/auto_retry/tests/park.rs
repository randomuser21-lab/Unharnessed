use super::*;
use std::sync::Arc;
use std::sync::Mutex;

/// A `rate_limit` failure whose server-requested wait exceeds the cap
/// parks the session when the park seam reports a park: the give-up
/// status becomes the parked sentence (TS #2375).
#[tokio::test]
async fn quota_reset_beyond_cap_parks_through_the_seam() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let parked_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let events_for_emit = Arc::clone(&events);
    let parked_calls_for_seam = Arc::clone(&parked_calls);
    let mut seam = move |message: AssistantMessage, abort: &str| {
        let parked_calls = Arc::clone(&parked_calls_for_seam);
        let abort = abort.to_string();
        Box::pin(async move {
            parked_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // The seam sees the failed message and the give-up
            // sentence; the park answers with the parked status.
            assert_eq!(message.stop_reason, StopReason::Error);
            assert!(abort.contains("Provider requested a 4363s wait"));
            Some(
                    crate::session_engine::provider_park::ProviderParkOutcome {
                        status_message: format!(
                            "{abort}. Session parked until 2026-09-24T00:00:00.000Z and will resume automatically: {}",
                            message.error_message.as_deref().unwrap_or("unknown error"),
                        ),
                    },
                )
        }) as crate::session_engine::provider_park::ParkFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Ok(error_message(Some("rate_limit"), None, Some(4_363_000))) },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        Some(&mut seam),
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
        parked_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the park seam runs exactly once at the give-up"
    );
    let events = events.lock().unwrap().clone();
    // One parked end, no retry starts.
    assert_eq!(events.len(), 1, "one parked end: {events:?}");
    let final_error = match events.as_slice() {
        [AutoRetryEvent::End {
            success: false,
            final_error: Some(final_error),
            ..
        }] => final_error.clone(),
        other => panic!("expected one parked end, got {other:?}"),
    };
    assert!(final_error.contains("Session parked until 2026-09-24T00:00:00.000Z"));
}

/// A park seam that declines keeps the give-up: the surfaced status
/// stays the plain exceeds-cap sentence.
#[tokio::test]
async fn quota_reset_beyond_cap_keeps_the_give_up_when_the_seam_declines() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let mut seam = move |_message: AssistantMessage, _abort: &str| {
        Box::pin(async move { None }) as crate::session_engine::provider_park::ParkFuture
    };
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Ok(error_message(Some("rate_limit"), None, Some(4_363_000))) },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        Some(&mut seam),
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Error);
    let events = events.lock().unwrap().clone();
    let final_error = match events.as_slice() {
        [AutoRetryEvent::End {
            success: false,
            final_error: Some(final_error),
            ..
        }] => final_error.clone(),
        other => panic!("expected one give-up end, got {other:?}"),
    };
    assert!(final_error.contains("Provider requested a 4363s wait before retrying"));
    assert!(!final_error.contains("Session parked"));
}

/// The park seam is only consulted for quota failures: a
/// server-requested wait on a non-quota failure keeps the give-up
/// even when a park is armed (TS parks only from the usage path).
#[tokio::test]
async fn non_quota_exceeds_cap_never_consults_the_park_seam() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let seam_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seam_ran_for_seam = Arc::clone(&seam_ran);
    let mut seam = move |_message: AssistantMessage, _abort: &str| {
        let seam_ran = Arc::clone(&seam_ran_for_seam);
        Box::pin(async move {
            seam_ran.store(true, std::sync::atomic::Ordering::SeqCst);
            None
        }) as crate::session_engine::provider_park::ParkFuture
    };
    let _ = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Ok(error_message(Some("server_error"), None, Some(4_363_000))) },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { true },
        Some(&mut seam),
    )
    .await
    .unwrap();
    assert!(
        !seam_ran.load(std::sync::atomic::Ordering::SeqCst),
        "the park seam must not run for a non-quota failure"
    );
}

#[tokio::test]
async fn server_retry_after_over_cap_ends_the_loop() {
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
                Ok(error_message(Some("rate_limit"), Some(429), Some(500)))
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
    // The cap (50ms) rejects the server's 500ms wait on the first retry
    // request; the loop stops and reports the refused wait (TS
    // `exceeds-cap` end event, attempt 0 because no retry finished).
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
    assert_eq!(
            events.lock().unwrap().as_slice(),
            &[AutoRetryEvent::End {
                success: false,
                attempt: 0,
                final_error: Some(
                    "Provider requested a 1s wait before retrying (above retry.provider.maxRetryDelayMs=50ms): provider down"
                        .to_string(),
                ),
                restored_model: None,
            }]
        );
}
