//! The provider-failover unit battery (moved with its concern): the scripted
//! candidate chains, the switch/restore bookkeeping and the backoff schedule.

use std::sync::Arc;
use std::sync::Mutex;

use uh_agent::types::{
    AssistantContent, AssistantMessage, AssistantMessageDiagnostic, StopReason, TextContent, Usage,
};
use uh_types::ai::Model;

use super::{
    failover_retry_delay_jittered, run_turn_with_provider_failover, ProviderFailoverPolicy,
    MAX_TOTAL_PROVIDER_RETRIES,
};
use crate::session_engine::auto_retry::{AutoRetryEvent, RetryStartReason};
use crate::session_engine::provider_retry::{ProviderRetryDelay, ProviderRetryPolicy};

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
            rest: uh_types::JsonMap::new(),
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
        rest: uh_types::JsonMap::new(),
    }
}

fn ok_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: uh_types::JsonMap::new(),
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
        rest: uh_types::JsonMap::new(),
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
            match failover_retry_delay_jittered(attempt, None, &failover, &quick_policy(), 0.5) {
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
        rest: uh_types::JsonMap::new(),
    })];
    let harness = drive(&fast_failover(), &candidates, vec![partial]).await;
    assert_eq!(harness.attempts, 1);
    assert_eq!(harness.switches.len(), 0);
    assert_eq!(harness.waits.len(), 0);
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
    assert_eq!(harness.switches.len(), 0);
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
    assert_eq!(harness.switches.len(), 0);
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
    assert_eq!(harness.switches.len(), 0);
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
    assert_eq!(harness.switches.len(), 0);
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
    assert_eq!(harness.events.len(), 0);
    assert_eq!(harness.switches.len(), 0);
    assert_eq!(harness.restores.len(), 0);
}

/// A context overflow fails identically on every provider (TS
/// `_isRetryableError`'s overflow guard): the failure surfaces without
/// walking the chain, leaving the compact-and-retry recovery to own it.
#[tokio::test]
async fn context_overflow_never_walks_the_provider_chain() {
    let candidates = vec![model("backup-a"), model("backup-b")];
    let mut overflow = error_message(None, None, "prompt is too long");
    overflow.diagnostics = None;
    overflow.error_message = Some("prompt is too long: 213462 tokens > 200000 maximum".to_string());
    let harness = drive(&fast_failover(), &candidates, vec![overflow]).await;
    assert_eq!(harness.attempts, 1);
    assert_eq!(harness.events.len(), 0);
    assert_eq!(harness.switches.len(), 0);
    assert_eq!(harness.restores.len(), 0);
}
