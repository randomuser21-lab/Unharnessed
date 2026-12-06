use super::*;

/// The in-run autonomous continuation loop (the composed
/// natural-turn-end hook) still crosses the boundary arms where TS
/// runs them inside the loop: a continuation turn that overflows gets
/// its compact-and-retry at the settled boundary — the run ends on the
/// error turn, the boundary recovers it (the #229 reconciliation
/// under the in-run shape). The limit stop writes no row: the durable
/// store carries no `autonomous_status` stop entry, and the headless
/// exit contract carries the stop.
#[tokio::test]
async fn autonomous_continuation_turns_cross_the_boundary_arms() {
    let _faux = FAUX_TEST_LOCK.lock().await;
    let (built, dir, model) = faux_engine_with_settings(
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
    let engine = std::sync::Arc::new(built);
    let mut boundary = TurnBoundary::new(false);
    // The autonomous run (one continuation, no gates) with its
    // accounting and the composed in-run hook wired: the settled seed
    // turn mints the continuation inside the same agent run.
    let run = std::sync::Arc::new(crate::headless_autonomous::HeadlessAutonomous::from_cli(
        &crate::args::AutonomousConfig {
            max_continuations: Some(1),
            ..Default::default()
        },
        dir.path(),
    ));
    let _accounting = run.wire_accounting(engine.session.agent()).await;
    let goal = std::sync::Arc::new(crate::print_goal::PrintGoalSurface::new(false));
    crate::print_autonomous::wire_continuation_hook(
        &engine,
        engine.session.agent(),
        &model,
        &goal,
        &run,
    );
    admit(
        &mut boundary,
        &engine,
        &model,
        format!("seed turn {}", "x".repeat(48_000)),
    )
    .await
    .unwrap();
    // The in-run continuation turn overflows and the settled boundary
    // recovered it: one compaction, the retry settled, no failure rows.
    assert_eq!(compaction_count(&engine).await, 1);
    assert!(outcome_rows(&engine).await.is_empty());
    let last = last_assistant(&engine).await.expect("a settled turn");
    assert_eq!(last.stop_reason, uh_types::ai::StopReason::Stop);
    let text = last
        .content
        .iter()
        .filter_map(|block| match block {
            uh_types::ai::AssistantContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<String>();
    assert_eq!(text, "recovered reply");
    // The CLI prompt plus the injected continuation; the overflow
    // retry re-issued without re-adding a user message.
    assert_eq!(user_texts(&engine).await.len(), 2);
    assert!(user_texts(&engine).await[1].starts_with("[autonomous-continuation]"));
    // The limit stop surfaces only through the headless exit contract:
    // no durable `autonomous_status` row (the TS shape, probed against
    // the binary).
    assert!(engine
        .session
        .entries()
        .await
        .into_iter()
        .all(|entry| !matches!(
            &entry,
            uh_types::session::FileEntry::CustomMessage { payload, .. }
                if payload.custom_type == "autonomous_status"
        )));
    let stderr = run
        .exit_stderr(false)
        .await
        .expect("the limit stop exits non-zero");
    assert!(stderr.starts_with("Autonomous run stopped before terminal evidence;"));
}
