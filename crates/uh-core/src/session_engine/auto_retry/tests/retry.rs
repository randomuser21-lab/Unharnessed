use super::*;
use std::sync::Arc;
use std::sync::Mutex;

#[tokio::test]
async fn transient_failure_is_retried_until_success_with_events() {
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
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if attempt < 3 {
                    Ok(error_message(Some("server_error"), Some(500), None))
                } else {
                    Ok(ok_message())
                }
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
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    assert_eq!(message.stop_reason, StopReason::Stop);
    // Two retry starts (one per retry) and one success end. The delays
    // sit in the jitter band around the 5ms/10ms ladder steps
    // (jittered: [4, 7] and [8, 14] with the ±20% rounding headroom).
    let events = events.lock().unwrap().clone();
    assert_eq!(events.len(), 3, "two starts + one end: {events:?}");
    let shape_matches = matches!(
        events.as_slice(),
        [
            AutoRetryEvent::Start {
                attempt: 1,
                max_attempts: 3,
                error_message: error_one,
                reason: RetryStartReason::Quick,
                ..
            },
            AutoRetryEvent::Start {
                attempt: 2,
                max_attempts: 3,
                error_message: error_two,
                reason: RetryStartReason::Quick,
                ..
            },
            AutoRetryEvent::End {
                success: true,
                attempt: 2,
                final_error: None,
                restored_model: None,
            },
        ] if error_one == "provider down" && error_two == "provider down"
    );
    assert!(shape_matches, "unexpected events: {events:?}");
    let delays: Vec<u64> = events
        .iter()
        .filter_map(|event| match event {
            AutoRetryEvent::Start { delay_ms, .. } => Some(*delay_ms),
            AutoRetryEvent::End { .. } => None,
        })
        .collect();
    assert_eq!(delays.len(), 2, "two retry starts: {events:?}");
    assert!(
        (4..=7).contains(&delays[0]) && (8..=14).contains(&delays[1]),
        "jittered delays {delays:?} outside the [4,7]/[8,14] bands"
    );
}

#[tokio::test]
async fn exhausted_retries_surface_the_final_error() {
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
    // One initial attempt plus three retries.
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
    assert_eq!(message.stop_reason, StopReason::Error);
    let events = events.lock().unwrap().clone();
    assert_eq!(
        events.last(),
        Some(&AutoRetryEvent::End {
            success: false,
            attempt: 3,
            final_error: Some("provider down".to_string()),
            restored_model: None,
        })
    );
    assert_eq!(events.len(), 4); // three starts + one end
}

/// A server-requested wait within the cap is a floor: the 5ms exponential
/// jittered down to 4ms must still wait the server's full 40ms, and the
/// reported delay must match the waited one.
#[tokio::test]
async fn server_retry_after_floor_survives_jitter() {
    let policy = ProviderRetryPolicy {
        max_retry_delay_ms: 100,
        ..fast_policy()
    };
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let waited = Arc::new(Mutex::new(Vec::new()));
    let attempts_for_attempt = Arc::clone(&attempts);
    let waited_for_wait = Arc::clone(&waited);
    let message = run_turn_with_auto_retry(
        &policy,
        0,
        None,
        move || {
            let attempts = Arc::clone(&attempts_for_attempt);
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if attempt == 1 {
                    Ok(error_message(Some("rate_limit"), Some(429), Some(40)))
                } else {
                    Ok(ok_message())
                }
            }
        },
        |_| async { Ok(()) },
        move |delay| {
            let waited = Arc::clone(&waited_for_wait);
            async move {
                waited.lock().unwrap().push(delay.as_millis() as u64);
                true
            }
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Stop);
    assert_eq!(
        waited.lock().unwrap().as_slice(),
        &[40],
        "the server's floor must not be undercut by jitter"
    );
}

#[tokio::test]
async fn cancelled_wait_aborts_with_retry_cancelled() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let events_for_emit = Arc::clone(&events);
    let mut attempts = 0;
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || {
            attempts += 1;
            async { Ok(error_message(Some("server_error"), None, None)) }
        },
        move |event| {
            let events = Arc::clone(&events_for_emit);
            async move {
                events.lock().unwrap().push(event);
                Ok(())
            }
        },
        |_| async { false },
        None,
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(message.stop_reason, StopReason::Aborted);
    // TS `_retryAfterDelay`'s abort path closes the started retry.
    assert_eq!(
        events.lock().unwrap().last(),
        Some(&AutoRetryEvent::End {
            success: false,
            attempt: 1,
            final_error: Some("Retry cancelled".to_string()),
            restored_model: None,
        })
    );
}

#[tokio::test]
async fn aborted_signal_racing_failure_stops_aborted() {
    let controller = uh_agent::abort::AbortController::new();
    controller.abort();
    let message = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        Some(&controller.signal()),
        || async { Ok(error_message(Some("server_error"), None, None)) },
        |_| async { Ok(()) },
        |_| async { true },
        None,
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Aborted);
}

#[tokio::test]
async fn attempt_errors_propagate() {
    let error = run_turn_with_auto_retry(
        &fast_policy(),
        0,
        None,
        || async { Err(anyhow::anyhow!("turn crashed")) },
        |_| async { Ok(()) },
        |_| async { true },
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "turn crashed");
}
