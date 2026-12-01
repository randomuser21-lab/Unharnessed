use super::*;
use uh_agent::types::{
    AssistantContent, AssistantMessageDiagnostic, TextContent, ThinkingContent, ToolCall, Usage,
};

fn error_message(
    kind: Option<&str>,
    status: Option<u16>,
    retry_after_ms: Option<u64>,
) -> AssistantMessage {
    let details = serde_json::json!({
        "kind": kind,
        "status": status,
        "retryAfterMs": retry_after_ms,
    });
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: String::new(),
            text_signature: None,
        })],
        api: String::new(),
        provider: "test".to_string(),
        model: "m".to_string(),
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
        error_message: Some("provider failed".to_string()),
        timestamp: 0,
    }
}

fn ok_message() -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: "done".to_string(),
            text_signature: None,
        })],
        api: String::new(),
        provider: "test".to_string(),
        model: "m".to_string(),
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

/// The jitter band (SANCTIONED DIVERGENCE, operator ruling 2026-09-23):
/// the wait stretches/shrinks by up to ±20% around the computed backoff,
/// clamped inputs stay inside the band, and the mid-point sample is the
/// identity.
#[test]
fn jitter_stays_inside_the_band_and_mid_is_identity() {
    assert_eq!(jittered_delay_ms(1000, 0.5), 1000);
    assert_eq!(jittered_delay_ms(1000, 0.0), 800);
    assert_eq!(jittered_delay_ms(1000, 1.0), 1200);
    assert_eq!(jittered_delay_ms(1000, 7.5), 1200); // clamped high
    assert_eq!(jittered_delay_ms(1000, -0.5), 800); // clamped low
    assert_eq!(jittered_delay_ms(0, 0.1), 0);
    assert_eq!(jittered_delay_ms(1, 0.5), 1);
    assert_eq!(jittered_delay_ms(1, 0.1), 1); // 0.8 rounds to 1
    assert_eq!(jittered_delay_ms(2, 0.0), 2); // 1.6 rounds to 2
                                              // The live rand stays a valid fraction.
    for _ in 0..64 {
        let sample = retry_jitter_rand01();
        assert!((0.0..=1.0).contains(&sample), "sample {sample}");
    }
}

#[test]
fn retry_delay_exponentially_backs_off() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 2000,
        max_retry_delay_ms: 60000,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    assert_eq!(
        provider_retry_delay(1, None, &policy),
        ProviderRetryDelay::Wait { delay_ms: 2000 }
    );
    assert_eq!(
        provider_retry_delay(2, None, &policy),
        ProviderRetryDelay::Wait { delay_ms: 4000 }
    );
    assert_eq!(
        provider_retry_delay(3, None, &policy),
        ProviderRetryDelay::Wait { delay_ms: 8000 }
    );
    // Server-requested wait wins when larger.
    assert_eq!(
        provider_retry_delay(1, Some(9000), &policy),
        ProviderRetryDelay::Wait { delay_ms: 9000 }
    );
}

#[test]
fn retry_delay_caps_server_requests() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 2000,
        max_retry_delay_ms: 60000,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    assert_eq!(
        provider_retry_delay(1, Some(60001), &policy),
        ProviderRetryDelay::ExceedsCap {
            retry_after_ms: 60001
        }
    );
    // Cap disabled (0): the server wait is honored.
    let uncapped = ProviderRetryPolicy {
        max_retry_delay_ms: 0,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
        ..policy
    };
    assert_eq!(
        provider_retry_delay(1, Some(120_000), &uncapped),
        ProviderRetryDelay::Wait { delay_ms: 120_000 }
    );
}

/// `Retry-After` is a floor, never a jitter target: the server's 9000ms
/// deadline must survive both ends of the ±20% band, while the exponential
/// backoff alone is jittered when no (or a smaller) floor is present.
#[test]
fn jitter_never_undercuts_the_server_retry_after_floor() {
    let policy = DEFAULT_PROVIDER_RETRY_POLICY;
    for rand01 in [0.0, 0.5, 1.0] {
        assert_eq!(
            provider_retry_delay_jittered(1, Some(9000), &policy, rand01),
            ProviderRetryDelay::Wait { delay_ms: 9000 },
            "floor undercut at rand01={rand01}"
        );
    }
    // No floor: jitter the exponential (2000ms) as before.
    assert_eq!(
        provider_retry_delay_jittered(1, None, &policy, 0.0),
        ProviderRetryDelay::Wait { delay_ms: 1600 }
    );
    assert_eq!(
        provider_retry_delay_jittered(1, None, &policy, 1.0),
        ProviderRetryDelay::Wait { delay_ms: 2400 }
    );
    // A smaller floor does not raise the jittered exponential to itself.
    assert_eq!(
        provider_retry_delay_jittered(1, Some(100), &policy, 0.0),
        ProviderRetryDelay::Wait { delay_ms: 1600 }
    );
    // Cap rejection happens before any jitter; the timer ceiling after.
    assert_eq!(
        provider_retry_delay_jittered(1, Some(60001), &policy, 0.0),
        ProviderRetryDelay::ExceedsCap {
            retry_after_ms: 60001
        }
    );
    let uncapped = ProviderRetryPolicy {
        max_retry_delay_ms: 0,
        ..policy
    };
    assert_eq!(
        provider_retry_delay_jittered(1, Some(MAX_TIMER_DELAY_MS + 1), &uncapped, 0.0),
        ProviderRetryDelay::Wait {
            delay_ms: MAX_TIMER_DELAY_MS
        }
    );
}

#[test]
fn permanent_kinds_never_retry() {
    assert!(is_permanent_provider_failure_kind(
        Some("invalid_request"),
        0,
        Some(400)
    ));
    assert!(is_permanent_provider_failure_kind(Some("refusal"), 0, None));
    assert!(is_permanent_provider_failure_kind(
        Some("permission"),
        0,
        None
    ));
    // TS #2472: safety filters deterministically reject identical
    // requests, so they never retry.
    assert!(is_permanent_provider_failure_kind(Some("safety"), 0, None));
    assert!(is_permanent_provider_failure_kind(
        Some("safety"),
        0,
        Some(400)
    ));
    // Auth retries AUTH_FAILURE_RETRIES times before it can be marked stale.
    assert!(!is_permanent_provider_failure_kind(
        Some("auth"),
        AUTH_FAILURE_RETRIES - 1,
        Some(401)
    ));
    assert!(is_permanent_provider_failure_kind(
        Some("auth"),
        AUTH_FAILURE_RETRIES,
        Some(401)
    ));
    // 404 is transient.
    assert!(!is_permanent_provider_failure_kind(
        Some("invalid_request"),
        0,
        Some(404)
    ));
    // A 402's deterministic kind is permanent on the first attempt:
    // a wallet drain does not refill inside the retry ladder.
    assert!(is_permanent_provider_failure_kind(
        Some("payment_required"),
        0,
        Some(402)
    ));
    assert!(!is_permanent_provider_failure_kind(
        Some("server_error"),
        0,
        None
    ));
    assert!(!is_permanent_provider_failure_kind(None, 0, None));
}

#[tokio::test]
async fn transient_failure_is_retried_until_success() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_attempt = std::sync::Arc::clone(&attempts);
    let waited = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let waited_for_wait = std::sync::Arc::clone(&waited);
    let message = complete_with_provider_retry(
        &policy,
        None,
        move |delay| {
            let waited = std::sync::Arc::clone(&waited_for_wait);
            async move {
                waited.lock().unwrap().push(delay.as_millis() as u64);
                true
            }
        },
        move || {
            let attempts = std::sync::Arc::clone(&attempts_for_attempt);
            async move {
                let attempt = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                if attempt < 3 {
                    Ok(error_message(Some("server_error"), Some(500), None))
                } else {
                    Ok(ok_message())
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    // The waits sit in the ±20% jitter band around the 5ms/10ms
    // ladder steps (SANCTIONED DIVERGENCE, operator ruling
    // 2026-09-23): [4, 7] and [8, 14] with rounding headroom.
    let waits = waited.lock().unwrap().clone();
    assert_eq!(waits.len(), 2, "two waits: {waits:?}");
    assert!(
        (4..=7).contains(&waits[0]) && (8..=14).contains(&waits[1]),
        "jittered waits {waits:?} outside the [4,7]/[8,14] bands"
    );
    assert_eq!(message.stop_reason, StopReason::Stop);
    let AssistantContent::Text(text) = &message.content[0] else {
        panic!("text content");
    };
    assert_eq!(text.text, "done");
}

#[tokio::test]
async fn retries_exhaust_after_max_retries() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 2,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let mut attempts = 0;
    let message = complete_with_provider_retry(
        &policy,
        None,
        |_| async { true },
        || {
            attempts += 1;
            async { Ok(error_message(Some("server_error"), None, None)) }
        },
    )
    .await
    .unwrap();
    // One initial attempt plus two retries.
    assert_eq!(attempts, 3);
    assert_eq!(message.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn disabled_policy_never_retries() {
    let policy = ProviderRetryPolicy {
        enabled: false,
        max_retries: 5,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let mut attempts = 0;
    let message = complete_with_provider_retry(
        &policy,
        None,
        |_| async { true },
        || {
            attempts += 1;
            async { Ok(error_message(Some("server_error"), None, None)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(message.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn permanent_failure_returns_without_waiting() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_attempt = std::sync::Arc::clone(&attempts);
    let waited = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let waited_for_wait = std::sync::Arc::clone(&waited);
    let message = complete_with_provider_retry(
        &policy,
        None,
        move |_| {
            let waited = std::sync::Arc::clone(&waited_for_wait);
            async move {
                waited.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            }
        },
        move || {
            let attempts = std::sync::Arc::clone(&attempts_for_attempt);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(error_message(Some("invalid_request"), None, Some(400)))
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(waited.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(message.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn aborted_signal_racing_failure_stops_aborted() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let controller = uh_agent::abort::AbortController::new();
    controller.abort();
    let message = complete_with_provider_retry(
        &policy,
        Some(&controller.signal()),
        |_| async { true },
        || async { Ok(error_message(Some("server_error"), None, None)) },
    )
    .await
    .unwrap();
    assert_eq!(message.stop_reason, StopReason::Aborted);
}

#[tokio::test]
async fn aborted_wait_stops_aborted() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let mut attempts = 0;
    let message = complete_with_provider_retry(
        &policy,
        None,
        |_| async { false },
        || {
            attempts += 1;
            async { Ok(error_message(Some("server_error"), None, None)) }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(message.stop_reason, StopReason::Aborted);
}

#[tokio::test]
async fn lifecycle_and_faux_failures_are_never_retried() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let mut lifecycle = error_message(None, None, None);
    lifecycle.diagnostics = Some(vec![AssistantMessageDiagnostic {
        kind: "agent_lifecycle_failure".to_string(),
        timestamp: 0,
        error: None,
        details: None,
    }]);
    let mut attempts = 0;
    let message = complete_with_provider_retry(
        &policy,
        None,
        |_| async { true },
        || {
            attempts += 1;
            async { Ok(lifecycle.clone()) }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(message.stop_reason, StopReason::Error);

    let mut faux = error_message(None, None, None);
    faux.provider = "faux".to_string();
    faux.error_message = Some("No more faux responses queued".to_string());
    let mut attempts = 0;
    let message = complete_with_provider_retry(
        &policy,
        None,
        |_| async { true },
        || {
            attempts += 1;
            async { Ok(faux.clone()) }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(message.stop_reason, StopReason::Error);
}

#[tokio::test]
async fn attempt_errors_propagate() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let error = complete_with_provider_retry(
        &policy,
        None,
        |_| async { true },
        || async { Err(anyhow::anyhow!("attempt failed")) },
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "attempt failed");
}

#[test]
fn stream_failure_fields_read_from_diagnostics() {
    let message = error_message(Some("server_error"), Some(500), Some(120));
    assert_eq!(
        provider_stream_failure_kind(&message).as_deref(),
        Some("server_error")
    );
    assert_eq!(provider_stream_failure_status(&message), Some(500));
    assert_eq!(provider_stream_failure_retry_after_ms(&message), Some(120));
    let retry_after = provider_retry_delay(1, Some(120), &DEFAULT_PROVIDER_RETRY_POLICY);
    assert_eq!(retry_after, ProviderRetryDelay::Wait { delay_ms: 2000 });
}

/// A failed message that already streamed output must be surfaced, not
/// regenerated (doubled transcript + doubled output billing). Empty text
/// placeholders — what a failure with no emitted tokens carries — stay
/// retryable.
#[test]
fn emitted_output_is_detected_from_content_blocks() {
    let bare = error_message(Some("server_error"), Some(500), None);
    assert!(!has_emitted_model_output(&bare));

    let mut partial = bare.clone();
    partial.content = vec![AssistantContent::Text(TextContent {
        text: "half a sentence".to_string(),
        text_signature: None,
    })];
    assert!(has_emitted_model_output(&partial));

    let mut thinking = bare.clone();
    thinking.content = vec![AssistantContent::Thinking(ThinkingContent {
        thinking: "reasoning trace".to_string(),
        thinking_signature: None,
        redacted: None,
    })];
    assert!(has_emitted_model_output(&thinking));

    let mut redacted = bare.clone();
    redacted.content = vec![AssistantContent::Thinking(ThinkingContent {
        thinking: String::new(),
        thinking_signature: Some("opaque".to_string()),
        redacted: Some(true),
    })];
    assert!(has_emitted_model_output(&redacted));

    let mut tool = bare;
    tool.content = vec![AssistantContent::ToolCall(ToolCall {
        id: "call-1".to_string(),
        name: "bash".to_string(),
        arguments: serde_json::json!({}),
        thought_signature: None,
    })];
    assert!(has_emitted_model_output(&tool));
}

/// The router's tool-use rejection (the dogfood incident text) is
/// permanent, matched case-insensitively — but only together with
/// the classified 404 status: provider-controllable text alone
/// never steers the retry policy. A plain routing-blip 404 without
/// the marker stays transient, and a 5xx quoting the marker stays
/// retryable.
#[test]
fn unsupported_tool_rejections_are_terminal() {
    let mut unsupported = error_message(Some("invalid_request"), Some(404), None);
    unsupported.error_message = Some(
        "404 No endpoints found that support tool use. Try disabling \"ipython\".".to_string(),
    );
    assert!(is_unsupported_tool_failure(&unsupported));
    let mut upper = unsupported;
    upper.error_message = Some("404 NO ENDPOINTS FOUND THAT SUPPORT TOOL USE".to_string());
    assert!(is_unsupported_tool_failure(&upper));
    let mut blip = error_message(Some("invalid_request"), Some(404), None);
    blip.error_message = Some("404 model route not found".to_string());
    assert!(!is_unsupported_tool_failure(&blip));
    // The marker text without the 404 status is not a tool-capability
    // rejection: a transient 5xx quoting the router's words stays
    // retryable (the status gate keeps the text from steering the
    // policy on its own).
    let mut transient = error_message(Some("server_error"), Some(503), None);
    transient.error_message = Some("503 No endpoints found that support tool use".to_string());
    assert!(!is_unsupported_tool_failure(&transient));
    // No classified status at all: same rule.
    let mut unclassified = error_message(Some("server_error"), None, None);
    unclassified.error_message = Some("No endpoints found that support tool use".to_string());
    assert!(!is_unsupported_tool_failure(&unclassified));
    let empty = error_message(Some("server_error"), Some(500), None);
    assert!(!is_unsupported_tool_failure(&empty));
}

#[tokio::test]
async fn unsupported_tool_failures_never_retry() {
    let policy = ProviderRetryPolicy {
        enabled: true,
        max_retries: 3,
        base_delay_ms: 5,
        max_retry_delay_ms: 50,
        max_delay_ms: UNBOUNDED_BACKOFF_MS,
        max_total_retry_ms: 60000,
    };
    let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let attempts_for_attempt = std::sync::Arc::clone(&attempts);
    let message = complete_with_provider_retry(
        &policy,
        None,
        |_| async { true },
        move || {
            let attempts = std::sync::Arc::clone(&attempts_for_attempt);
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut unsupported = error_message(Some("invalid_request"), Some(404), None);
                unsupported.error_message =
                    Some("404 No endpoints found that support tool use.".to_string());
                Ok(unsupported)
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(message.stop_reason, StopReason::Error);
}
