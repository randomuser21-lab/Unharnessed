use super::*;

/// The compact-and-retry recovery (TS `_checkCompaction` Case 1): an
/// overflow error drops the failed turn from the loop context, runs one
/// compaction, and re-issues the turn; when the retried turn overflows
/// too, the turn ends with the reported failure surface — the durable
/// `compaction_outcome` row with the TS failure text, exactly once.
#[tokio::test]
async fn overflow_compacts_retries_once_then_reports_the_failure() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                overflow_error(0),
                {"text": "the summary"},
                overflow_error(25),
            ]
        }),
        compactable_settings(),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    // A large seed turn, so the overflow recovery has pre-cut history
    // to summarize (the `keepRecentTokens` cut keeps ~10 tokens).
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("seed turn {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("overflow probe {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();

    // One compact-and-retry attempt: the durable compaction entry
    // landed, and the reported failure row is the only outcome row.
    assert_eq!(compaction_count(&engine).await, 1);
    let rows = outcome_rows(&engine).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].content.text(), OVERFLOW_RECOVERY_FAILED_MESSAGE);
    assert_eq!(
        rows[0].details,
        Some(json!({ "reason": "overflow", "outcome": "failed" }))
    );
    // The retried turn settled after the compaction (the serve-time
    // pacing puts its timestamp past the compaction boundary), and the
    // live context ends with the second overflow error — the surface
    // the headless terminal result reads (the row trails it).
    let last = last_assistant(&engine).await.expect("a settled error turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Error);
    assert_eq!(last.error_message.as_deref(), Some(OVERFLOW_ERROR));
    // The retry re-issued without re-adding the user message.
    assert_eq!(user_texts(&engine).await.len(), 2);
}

/// The retry on the compacted context succeeds: one compaction entry,
/// no failure rows, and the recovered turn is the settled outcome.
#[tokio::test]
async fn overflow_retry_succeeds_on_the_compacted_context() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                overflow_error(0),
                {"text": "the summary"},
                {"text": "recovered reply"},
            ]
        }),
        compactable_settings(),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("seed turn {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("overflow probe {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();

    assert_eq!(compaction_count(&engine).await, 1);
    assert_eq!(outcome_rows(&engine).await.len(), 0);
    let last = last_assistant(&engine).await.expect("a settled turn");
    let text = last
        .content
        .iter()
        .filter_map(|block| match block {
            uh_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, "recovered reply");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
    assert_eq!(user_texts(&engine).await.len(), 2);
}

/// A skipped overflow recovery does not re-issue (TS excludes overflow
/// from `resumeAfterFailure`): the durable `skipped` outcome row
/// surfaces, the error turn is gone from the loop context (the next
/// prompt's pre-turn check sees the prior non-error turn, exactly like
/// the TS drop), and the next prompt proceeds without another
/// compaction.
#[tokio::test]
async fn overflow_recovery_skip_surfaces_the_warning_row() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    // `keepRecentTokens` beyond the whole session: the cut keeps
    // everything, so the compaction has no history to summarize.
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                overflow_error(0),
                {"text": "next reply"},
            ]
        }),
        json!({
            "compaction": {
                "enabled": true, "reserveTokens": 1, "keepRecentTokens": 100_000
            }
        }),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    admit(&mut boundary, &engine, &model, "seed turn".to_string())
        .await
        .unwrap();
    admit(&mut boundary, &engine, &model, "overflow probe".to_string())
        .await
        .unwrap();

    let rows = outcome_rows(&engine).await;
    assert_eq!(rows.len(), 1);
    let skipped =
        "Auto-compaction skipped: Session is too short to compact — try again once it grows";
    assert_eq!(rows[0].content.text(), skipped);
    assert_eq!(
        rows[0].details,
        Some(json!({ "reason": "overflow", "outcome": "skipped" }))
    );
    assert_eq!(compaction_count(&engine).await, 0, "nothing committed");
    // The skipped recovery dropped the error turn: the next prompt's
    // pre-turn check finds the prior settled turn and no-ops, so the
    // prompt runs with no second compaction.
    admit(&mut boundary, &engine, &model, "next prompt".to_string())
        .await
        .unwrap();
    assert_eq!(compaction_count(&engine).await, 0);
    assert_eq!(outcome_rows(&engine).await.len(), 1);
    let last = last_assistant(&engine).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
    assert_eq!(
        user_texts(&engine).await,
        ["seed turn", "overflow probe", "next prompt"]
            .map(str::to_string)
            .to_vec()
    );
}

/// A stale overflow error from a previous run gets its recovery attempt
/// before the next admitted prompt (TS `_runPreTurnCompaction` runs the
/// same Case 1): the resumed session compacts first, then the prompt
/// runs on the compacted context — the flow a `--continue` print run
/// exhibits, verified against the TS binary.
#[tokio::test]
async fn stale_overflow_error_recovers_before_the_next_prompt_after_a_resume() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    // Run one: compaction disabled, the probe overflows, and the error
    // turn stays in the persisted context with no recovery attempt.
    let (engine_a, dir_a, model_a) = faux_engine_with_settings(
        json!({ "responses": [{"text": "seed reply"}, overflow_error(0)] }),
        json!({
            "compaction": { "enabled": false, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    admit(
        &mut boundary,
        &engine_a,
        &model_a,
        format!("seed turn {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    admit(
        &mut boundary,
        &engine_a,
        &model_a,
        format!("overflow probe {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    assert_eq!(compaction_count(&engine_a).await, 0);
    assert_eq!(outcome_rows(&engine_a).await.len(), 0);

    // Run two: a fresh boundary over the persisted session (the
    // `--continue` shape) with compaction enabled — the pre-turn arm
    // recovers before the admitted prompt. The faux queue carries the
    // remaining responses (the summarizer, then the recovered turn).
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
            "responses": [
                {"text": "the stale recovery summary"},
                {"text": "recovered after the resume"},
            ]
        }),
        compactable_settings(),
        Some(resumed),
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    boundary
        .run_pre_turn(&engine_b, &model_b, None)
        .await
        .unwrap();
    assert_eq!(
        compaction_count(&engine_b).await,
        1,
        "the pre-turn arm compacted the stale overflow"
    );
    assert_eq!(outcome_rows(&engine_b).await.len(), 0);
    // The stale error turn left the loop context: the admitted prompt
    // runs on the compacted context.
    let stale = last_assistant(&engine_b).await;
    assert!(
        !matches!(
            &stale,
            Some(message) if message.stop_reason == uh_types::ai::StopReason::Error
        ),
        "the stale overflow error is gone from the context"
    );
    admit(
        &mut boundary,
        &engine_b,
        &model_b,
        "next prompt".to_string(),
    )
    .await
    .unwrap();
    let last = last_assistant(&engine_b).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
    assert_eq!(user_texts(&engine_b).await.len(), 3);
}

/// The overflow compact-and-retry (the observed TS surface): the
/// compaction pair re-issues the turn (`willRetry: true`) and the retried
/// turn settles after exactly one compaction.
#[tokio::test]
async fn overflow_compact_and_retry_streams_the_ts_surface() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                overflow_error(0),
                {"text": "the summary"},
                {"text": "recovered reply"},
            ]
        }),
        compactable_settings(),
        None,
    )
    .await;
    let (sink, events) = capture_sink();
    let mut boundary = TurnBoundary::with_sink(true, sink);
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("seed turn {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("overflow probe {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    let events = events.lock().unwrap().clone();
    let end_at = events
        .iter()
        .position(|event| event["type"] == "compaction_end")
        .expect("the compaction_end event");
    assert_eq!(events[end_at]["willRetry"], true);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "compaction_start")
            .count(),
        1,
        "exactly one compaction"
    );
    let last = last_assistant(&engine).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
}

/// A plain provider error is not an overflow: the arm never fires and
/// the turn ends like any error turn.
#[tokio::test]
async fn non_overflow_error_never_triggers_the_arm() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                {"text": "", "stopReason": "error", "errorMessage": "529 overloaded"},
            ]
        }),
        compactable_settings(),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    admit(&mut boundary, &engine, &model, "seed turn".to_string())
        .await
        .unwrap();
    admit(&mut boundary, &engine, &model, "flaky turn".to_string())
        .await
        .unwrap();
    assert_eq!(compaction_count(&engine).await, 0);
    assert_eq!(outcome_rows(&engine).await.len(), 0);
    let last = last_assistant(&engine)
        .await
        .expect("the settled error turn");
    assert_eq!(last.error_message.as_deref(), Some("529 overloaded"));
}

/// The settings gate (TS `settings.enabled`): with automatic compaction
/// disabled, an overflow error ends the turn with no recovery.
#[tokio::test]
async fn overflow_error_with_compaction_disabled_ends_without_recovery() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (engine, _dir, model) = faux_engine_with_settings(
        json!({
            "responses": [
                {"text": "seed reply"},
                overflow_error(0),
                {"text": "the summary"},
            ]
        }),
        json!({
            "compaction": { "enabled": false, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
        None,
    )
    .await;
    let mut boundary = TurnBoundary::new(false);
    admit(&mut boundary, &engine, &model, "seed turn".to_string())
        .await
        .unwrap();
    admit(&mut boundary, &engine, &model, "overflow probe".to_string())
        .await
        .unwrap();
    assert_eq!(compaction_count(&engine).await, 0);
    assert_eq!(outcome_rows(&engine).await.len(), 0);
    let last = last_assistant(&engine)
        .await
        .expect("the settled error turn");
    assert_eq!(last.error_message.as_deref(), Some(OVERFLOW_ERROR));
}
