use super::*;

#[test]
fn usage_accounting_and_budget_limit() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", Some(100)).unwrap();
    assert_eq!(
        driver
            .record_assistant_usage(&mut session, "a1", &usage(30, 10))
            .unwrap(),
        UsageOutcome::Accounted
    );
    assert_eq!(driver.state().tokens_used, 40);
    // Double-counting the same message is ignored.
    assert_eq!(
        driver
            .record_assistant_usage(&mut session, "a1", &usage(30, 10))
            .unwrap(),
        UsageOutcome::Ignored
    );
    assert_eq!(driver.state().tokens_used, 40);
    // Budget reached transitions to budget_limited.
    assert_eq!(
        driver
            .record_assistant_usage(&mut session, "a2", &usage(50, 10))
            .unwrap(),
        UsageOutcome::BudgetReached
    );
    assert_eq!(driver.state().status, GoalStatus::BudgetLimited);
    assert_eq!(
        driver.state().last_reason.as_deref(),
        Some("Reached 100 token goal budget")
    );
    // Usage while inactive is ignored.
    assert_eq!(
        driver
            .record_assistant_usage(&mut session, "a3", &usage(50, 10))
            .unwrap(),
        UsageOutcome::Ignored
    );
    // Resuming an exhausted goal stays budget_limited.
    assert!(driver.resume(&mut session).unwrap().is_none());
    assert_eq!(driver.state().status, GoalStatus::BudgetLimited);
}

#[test]
fn continuations_increment() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let first = driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .unwrap();
    let UserContent::Text(text) = &first.content else {
        panic!("expected text content");
    };
    assert!(text.contains("- status: active"));
    assert_eq!(driver.state().continuations_used, 1);
    // The first mint's admission (its surface consumed it) releases the
    // pending guard: the next boundary mints again.
    driver.continuation_consumed();
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 2);
    // Inactive goals produce no continuations.
    driver.pause(&mut session, "Paused by user").unwrap();
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_none());
    // The mint persists the state change: the session branch's latest
    // goal-state entry carries the incremented count.
    driver.start(&mut session, "work again", None).unwrap();
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 1);
    let reloaded = GoalDriver::load_persisted(&session);
    assert_eq!(reloaded.state().continuations_used, 1);
}
