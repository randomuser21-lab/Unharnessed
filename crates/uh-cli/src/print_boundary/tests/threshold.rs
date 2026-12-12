use super::*;

/// The threshold arm (TS `_checkCompaction` Case 3): a settled turn whose
/// usage crosses the reserve headroom emits the `threshold` event pair —
/// the start without instructions, the end with the client-facing
/// result and `willRetry: false`. The faux provider estimates usage
/// from the serialized context, so the headroom is measured from a
/// baseline probe turn and placed between the seed turn and the
/// crossing turn (the f14 battery shape; environment-independent
/// margins on both sides).
#[tokio::test]
async fn threshold_compaction_streams_the_ts_event_pair() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    // Probe: one settled turn's measured usage.
    let (probe, _probe_dir, probe_model) = faux_engine_with_settings(
        json!({ "responses": [{"text": "seed reply"}] }),
        compactable_settings(),
        None,
    )
    .await;
    let mut probe_boundary = TurnBoundary::new(false);
    admit(
        &mut probe_boundary,
        &probe,
        &probe_model,
        "seed turn".to_string(),
    )
    .await
    .unwrap();
    let baseline = last_assistant(&probe)
        .await
        .map(|message| message.usage.total_tokens)
        .expect("probe turn produced usage");
    assert!(baseline < 100_000, "implausible baseline: {baseline}");

    // The crossing prompt adds ~12k tokens; the headroom sits halfway.
    let big_prompt = format!("seed turn {} crossing", "x".repeat(48_000));
    let big_tokens = (48_000 + "seed turn  crossing".len() as u64).div_ceil(4);
    let headroom = baseline + big_tokens / 2;
    let settings = json!({
        "compaction": {
            "enabled": true,
            "reserveTokens": 128_000u64.saturating_sub(FAUX_REQUEST_BUDGET + headroom).max(1),
            "keepRecentTokens": 10,
        }
    });
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "crossing reply"},
                {"text": "the summary"},
            ]
        }),
        settings,
        None,
    )
    .await;
    let (sink, events) = capture_sink();
    let mut boundary = TurnBoundary::with_sink(true, sink);
    // The seed turn stays below the headroom: no compaction events.
    admit(&mut boundary, &engine, &model, "seed turn".to_string())
        .await
        .unwrap();
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .all(|event| event["type"] != "compaction_start"),
        "no compaction below the headroom"
    );
    // The crossing turn: the settled usage fires the pair.
    admit(&mut boundary, &engine, &model, big_prompt)
        .await
        .unwrap();
    let events = events.lock().unwrap().clone();
    let start_at = events
        .iter()
        .position(|event| event["type"] == "compaction_start")
        .expect("the compaction_start event");
    assert_eq!(
        events[start_at],
        json!({"type": "compaction_start", "reason": "threshold"})
    );
    let end_at = events
        .iter()
        .position(|event| event["type"] == "compaction_end")
        .expect("the compaction_end event");
    assert!(start_at < end_at);
    assert_eq!(events[end_at]["reason"], "threshold");
    assert_eq!(events[end_at]["result"]["summary"], "the summary");
    assert_eq!(events[end_at]["aborted"], false);
    assert_eq!(events[end_at]["willRetry"], false);
    assert!(
        events[end_at].get("customInstructions").is_none(),
        "the threshold arm carries no request instructions"
    );
    assert_eq!(compaction_count(&engine).await, 1, "the compaction ran");
}

/// The pre-turn threshold arm (TS `_runPreTurnCompaction` Case 3): a
/// session that ended above the reserve headroom (run one, compaction
/// disabled) compacts before its first resumed prompt (run two, the
/// `--continue` shape with compaction enabled) — the `threshold` event
/// pair streams, and the admitted prompt runs on the compacted
/// context.
#[tokio::test]
async fn pre_turn_threshold_arm_compacts_a_resumed_session_before_the_prompt() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    // Run one: compaction disabled, the crossing turn settles above
    // the headroom (20000-token window, reserve 1) with no compaction.
    let (engine_a, dir_a, model_a) = faux_engine_with_settings(
        json!({
            "contextWindow": 20000,
            // A small output budget keeps the combined input+output
            // ceiling satisfiable on the 20k window.
            "maxTokens": 2000,
            "responses": [{"text": "seed reply"}, {"text": "crossing reply"}],
        }),
        json!({
            "compaction": { "enabled": false, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    admit(&mut boundary, &engine_a, &model_a, "seed turn".to_string())
        .await
        .unwrap();
    admit(
        &mut boundary,
        &engine_a,
        &model_a,
        format!("crossing turn {}", "x".repeat(100_000)),
    )
    .await
    .unwrap();
    assert_eq!(compaction_count(&engine_a).await, 0);
    assert_eq!(outcome_rows(&engine_a).await.len(), 0);

    // Run two: a fresh boundary over the persisted session with
    // compaction enabled — the pre-turn arm compacts above the
    // headroom before the admitted prompt.
    let session_file = dir_a
        .path()
        .join("sessions")
        .read_dir()
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|extension| extension.to_str()) == Some("jsonl"))
        .expect("the run-one session file");
    let resumed = SessionManager::open(dir_a.path(), &dir_a.path().join("sessions"), &session_file);
    let (engine_b, _dir_b, model_b) = faux_engine_with_settings(
        json!({
            "contextWindow": 20000,
            "maxTokens": 2000,
            "responses": [{"text": "the resumed summary"}, {"text": "recovered after the resume"}],
        }),
        json!({
            "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
        Some(resumed),
    )
    .await;
    let (sink, events) = capture_sink();
    let mut boundary = TurnBoundary::with_sink(true, sink);
    boundary
        .run_pre_turn(&engine_b, &model_b, None)
        .await
        .unwrap();
    let events = events.lock().unwrap().clone();
    assert_eq!(
        events[0],
        json!({"type": "compaction_start", "reason": "threshold"})
    );
    assert_eq!(events[1]["type"], "compaction_end");
    assert_eq!(events[1]["reason"], "threshold");
    assert_eq!(events[1]["result"]["summary"], "the resumed summary");
    assert_eq!(events[1]["willRetry"], false);
    assert_eq!(compaction_count(&engine_b).await, 1);
    assert_eq!(outcome_rows(&engine_b).await.len(), 0);
    // The admitted prompt runs on the compacted context; its settled
    // boundary stays quiet (the stale-usage guard holds).
    admit(
        &mut boundary,
        &engine_b,
        &model_b,
        "next prompt".to_string(),
    )
    .await
    .unwrap();
    assert_eq!(compaction_count(&engine_b).await, 1);
    let last = last_assistant(&engine_b).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
    assert_eq!(user_texts(&engine_b).await.len(), 3);
}

/// The pre-turn abort arm (TS `_checkCompaction`'s aborted branch with
/// `skipAbortedCheck=false`): after an aborted trailing turn the check
/// continues without firing (no compaction entries, no outcome rows);
/// the next prompt proceeds normally.
#[tokio::test]
async fn pre_turn_abort_arm_continues() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "", "stopReason": "aborted"},
                {"text": "next reply"},
            ]
        }),
        compactable_settings(),
        None,
    )
    .await;
    let (sink, events) = capture_sink();
    let mut boundary = TurnBoundary::with_sink(true, sink);
    admit(&mut boundary, &engine, &model, "seed turn".to_string())
        .await
        .unwrap();
    admit(&mut boundary, &engine, &model, "abort me".to_string())
        .await
        .unwrap();
    let last = last_assistant(&engine).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Aborted);
    events.lock().unwrap().clear();
    boundary.run_pre_turn(&engine, &model, None).await.unwrap();
    assert!(events.lock().unwrap().is_empty(), "no compaction events");
    assert_eq!(compaction_count(&engine).await, 0);
    assert_eq!(outcome_rows(&engine).await.len(), 0);
    // The check continued: the next prompt admits normally.
    admit(&mut boundary, &engine, &model, "next prompt".to_string())
        .await
        .unwrap();
    assert_eq!(compaction_count(&engine).await, 0);
    let last = last_assistant(&engine).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
}
