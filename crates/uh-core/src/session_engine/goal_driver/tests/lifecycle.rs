use super::*;

#[tokio::test]
async fn compacted_goal_restore_and_mutation_do_not_hydrate_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("goal.jsonl");
    let expected = GoalState {
        active: true,
        status: GoalStatus::Active,
        goal_id: Some("goal".to_owned()),
        objective: Some("finish work".to_owned()),
        tokens_used: 17,
        ..empty_goal_state()
    };
    let rows = [
        serde_json::json!({"type":"session","version":3,"id":"s","cwd":"/tmp","timestamp":"2026-01-01T00:00:00Z"}),
        serde_json::json!({"type":"custom","id":"goal","parentId":null,"customType":GOAL_STATE_CUSTOM_TYPE,"data":expected}),
        serde_json::json!({"type":"message","id":"old","parentId":"goal","message":{"role":"user","content":"old history","timestamp":0}}),
        serde_json::json!({"type":"message","id":"kept","parentId":"old","message":{"role":"user","content":"retained","timestamp":0}}),
        serde_json::json!({"type":"compaction","id":"compact","parentId":"kept","summary":"summary","firstKeptEntryId":"kept","tokensBefore":1000}),
        serde_json::json!({"type":"custom","id":"invalid","parentId":"compact","customType":GOAL_STATE_CUSTOM_TYPE,"data":{"active":true}}),
    ];
    let original: String = rows.iter().fold(String::new(), |mut output, row| {
        let _ = writeln!(output, "{row}");
        output
    });
    std::fs::write(&path, &original).unwrap();
    let mut session = SessionManager::open_windowed(dir.path(), dir.path(), &path)
        .await
        .unwrap();
    assert!(!session.is_full_history());
    assert!(!GoalDriver::is_branch_seedable(&session));
    let mut driver = GoalDriver::load_persisted(&session);
    assert_eq!(driver.state(), &expected);
    driver.pause(&mut session, "pause").unwrap();
    assert_eq!(GoalDriver::load_persisted(&session).state(), driver.state());
    assert!(!session.is_full_history());
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .starts_with(&original));
}

#[test]
fn start_resume_pause_lifecycle() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    assert_eq!(driver.state(), &empty_goal_state());
    let goal = driver
        .start(&mut session, "  ship the mission  ", Some(1000))
        .unwrap();
    assert_eq!(goal.status, GoalStatus::Active);
    assert_eq!(goal.objective.as_deref(), Some("ship the mission"));
    assert_eq!(goal.token_budget, Some(1000));
    assert!(goal.goal_id.is_some());
    assert!(driver.owns_continuation_wakeup());
    // Validation errors.
    assert!(driver.start(&mut session, "", None).is_err());
    let long = "x".repeat(MAX_THREAD_GOAL_OBJECTIVE_CHARS + 1);
    assert!(driver.start(&mut session, &long, None).is_err());
    assert!(driver.start(&mut session, "ok", Some(0)).is_err());
    // Pause keeps the objective; resume returns a continuation context.
    driver.pause(&mut session, "Paused by user").unwrap();
    assert_eq!(driver.state().status, GoalStatus::Paused);
    assert!(!driver.owns_continuation_wakeup());
    let continuation = driver.resume(&mut session).unwrap().unwrap();
    assert_eq!(
        continuation.custom_type,
        crate::goals::GOAL_CONTEXT_CUSTOM_TYPE
    );
    let UserContent::Text(text) = &continuation.content else {
        panic!("expected text content");
    };
    assert!(text.starts_with("[goal: continuation]"));
    // Rehydrating from the session restores the active goal.
    let reloaded = GoalDriver::load_persisted(&session);
    assert_eq!(reloaded.state().status, GoalStatus::Active);
    assert_eq!(
        reloaded.state().objective.as_deref(),
        Some("ship the mission")
    );
    // Clear resets everything.
    driver.clear(&mut session).unwrap();
    assert_eq!(driver.state().status, GoalStatus::Idle);
    assert_eq!(driver.state().objective, None);
}

#[test]
fn terminal_messages_fail_or_keep_the_goal() {
    use uh_types::ai::StopReason;
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    // Aborted keeps the goal active.
    driver
        .finish_for_terminal_message(&mut session, StopReason::Aborted, None)
        .unwrap();
    assert_eq!(driver.state().status, GoalStatus::Active);
    // Error fails it with the provided message.
    driver
        .finish_for_terminal_message(&mut session, StopReason::Error, Some("provider exploded"))
        .unwrap();
    assert_eq!(driver.state().status, GoalStatus::Error);
    assert_eq!(
        driver.state().last_error.as_deref(),
        Some("provider exploded")
    );
    // Terminal handling is inert when the goal is not active.
    driver
        .finish_for_terminal_message(&mut session, StopReason::Error, None)
        .unwrap();
    assert_eq!(driver.state().status, GoalStatus::Error);
}
