use super::*;

/// The restore-resurrection guard (the diagnosis's (d)): an active
/// newest goal row with a terminal provider failure settled after it
/// (the interrupted settle — the worker died before the error row
/// persisted) adopts the failure as the goal's terminal state at
/// rehydration instead of resurrecting the loop.
#[test]
fn load_persisted_adopts_the_stale_active_failure() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    // The mint's active row is the newest goal row; the corpse
    // message persists after it (message_end precedes the settle's
    // error row — the interrupted-settle ordering).
    driver
        .next_continuation_message(&mut session, None)
        .unwrap();
    session
        .append_message(uh_types::session::AgentMessage::Assistant(wire_error_turn(
            "invalid_request",
            Some(402),
            "402 Insufficient balance",
            0,
        )))
        .unwrap();
    let rehydrated = GoalDriver::load_persisted(&session);
    assert_eq!(rehydrated.state().status, GoalStatus::Error);
    assert_eq!(
        rehydrated.state().last_error.as_deref(),
        Some("402 Insufficient balance")
    );
    // The rate-limit corpse is the park's pause: the goal resurrects
    // (the park wake owns the resume).
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    driver
        .next_continuation_message(&mut session, None)
        .unwrap();
    session
        .append_message(uh_types::session::AgentMessage::Assistant(wire_error_turn(
            "rate_limit",
            Some(429),
            "429 Too many requests",
            0,
        )))
        .unwrap();
    assert_eq!(
        GoalDriver::load_persisted(&session).state().status,
        GoalStatus::Active
    );
    // A settled terminal row (the error row landed after the corpse)
    // is the newest row: no stale adoption, the error stands on its
    // own.
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    driver
        .finish_for_terminal_message(
            &mut session,
            uh_types::ai::StopReason::Error,
            Some("settled failure"),
        )
        .unwrap();
    assert_eq!(
        GoalDriver::load_persisted(&session).state().status,
        GoalStatus::Error
    );
}

/// TS `_resumeGoal` semantics: resume continues the same goal (same
/// id and objective, no re-creation) and only sets a reason when the
/// budget is already exhausted.
#[test]
fn resume_resolves_the_existing_goal() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "ship it", None).unwrap();
    driver.pause(&mut session, "Paused by user").unwrap();
    let paused = driver.state().clone();
    assert!(driver.resume(&mut session).unwrap().is_some());
    assert_eq!(driver.state().goal_id, paused.goal_id);
    assert_eq!(driver.state().objective.as_deref(), Some("ship it"));
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert!(driver.state().last_reason.is_none());
    // An exhausted budget stays budget_limited with the TS reason.
    let mut limited = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut limited, "ship it", Some(100)).unwrap();
    driver
        .record_assistant_usage(&mut limited, "a1", &usage(120, 0))
        .unwrap();
    assert_eq!(driver.state().status, GoalStatus::BudgetLimited);
    assert!(driver.resume(&mut limited).unwrap().is_none());
    assert_eq!(driver.state().status, GoalStatus::BudgetLimited);
    assert_eq!(
        driver.state().last_reason.as_deref(),
        Some("Goal token budget already reached")
    );
}

/// TS `_loadPersistedGoalState` construction rehydration: the
/// persisted state (counts included) is adopted verbatim, wall-clock
/// attribution restarts for an active goal, and nothing re-persists.
#[test]
fn restore_persisted_adopts_the_state_without_rewriting_it() {
    let state = GoalState {
        active: true,
        status: GoalStatus::Active,
        goal_id: Some("goal-1".to_string()),
        objective: Some("ship the port".to_string()),
        token_budget: Some(1000),
        tokens_used: 340,
        time_used_seconds: 12,
        continuations_used: 2,
        created_at: Some(1),
        no_progress_streak: Some(2),
        no_progress_turn_ms: None,
        idle_streak: None,
        updated_at: Some(2),
        last_reason: None,
        last_error: None,
    };
    let driver = GoalDriver::restore_persisted(state);
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert_eq!(driver.state().objective.as_deref(), Some("ship the port"));
    assert_eq!(driver.state().tokens_used, 340);
    assert_eq!(driver.state().continuations_used, 2);
    // The durable no-progress streak adopts with the state (the
    // review round's finding: a restart cannot reset the strikes).
    assert_eq!(driver.no_progress_streak(), 2);
    assert!(driver.owns_continuation_wakeup());
    assert_eq!(driver.active_objective().as_deref(), Some("ship the port"));
    // A budget_limited state stays inactive: no wakeup, no anchor.
    let limited = GoalDriver::restore_persisted(GoalState {
        active: false,
        status: GoalStatus::BudgetLimited,
        objective: Some("ship the port".to_string()),
        continuations_used: 5,
        tokens_used: 1000,
        token_budget: Some(1000),
        ..empty_goal_state()
    });
    assert!(!limited.owns_continuation_wakeup());
    assert!(limited.active_objective().is_none());
    // The next continuation continues the persisted count.
    let mut session = persisted_session();
    let mut driver = GoalDriver::restore_persisted(GoalState {
        active: true,
        status: GoalStatus::Active,
        objective: Some("ship the port".to_string()),
        continuations_used: 2,
        ..empty_goal_state()
    });
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 3);
}
