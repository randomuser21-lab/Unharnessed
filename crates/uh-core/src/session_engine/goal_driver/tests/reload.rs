use super::*;

#[test]
fn branch_seedable_rules() {
    let mut session = persisted_session();
    assert!(GoalDriver::is_branch_seedable(&session));
    // A persisted goal means the branch is not seedable.
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    assert!(!GoalDriver::is_branch_seedable(&session));
    // Messages also block seeding.
    let mut other = persisted_session();
    other
        .append_message(uh_types::session::AgentMessage::User(
            uh_types::ai::UserMessage {
                content: UserContent::Text("hi".to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ))
        .unwrap();
    assert!(!GoalDriver::is_branch_seedable(&other));
}

/// Append one raw `thread_goal_state` row (the TS test seam
/// `sessionManager.appendCustomEntry(GOAL_STATE_CUSTOM_TYPE, ...)`)
/// so a reload can observe a branch entry the driver did not write
/// through its own state machine.
pub(super) fn append_goal_row(session: &mut SessionManager, state: &GoalState) {
    let value = serde_json::to_value(state).unwrap();
    session
        .append_custom_entry(GOAL_STATE_CUSTOM_TYPE, Some(value))
        .unwrap();
}

/// A branch move stays faithful to the branch's last persisted goal
/// entry, even when its accounting is lower than the in-memory state.
#[test]
fn reload_follows_the_branch_even_when_lower() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "do work", None).unwrap();
    let goal_id = driver.state().goal_id.clone();
    assert_eq!(driver.state().status, GoalStatus::Active);

    // Bill usage through the same path a real assistant message uses.
    assert_eq!(
        driver
            .record_assistant_usage(&mut session, "a1", &usage(40, 10))
            .unwrap(),
        UsageOutcome::Accounted
    );
    assert!(driver.state().tokens_used >= 50);

    // The branch's last persisted entry for the same goal is lower.
    append_goal_row(
        &mut session,
        &GoalState {
            tokens_used: 1,
            continuations_used: 0,
            time_used_seconds: 0,
            ..driver.state().clone()
        },
    );

    driver.reload_from_branch(&session);
    assert_eq!(driver.state().goal_id, goal_id);
    assert_eq!(driver.state().tokens_used, 1);
}

/// A different goal on the moved branch adopts faithfully.
#[test]
fn reload_adopts_a_different_goal_faithfully() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "first goal", None).unwrap();
    assert_eq!(
        driver
            .record_assistant_usage(&mut session, "a1", &usage(40, 10))
            .unwrap(),
        UsageOutcome::Accounted
    );

    // The moved branch carries another goal with lower counters.
    append_goal_row(
        &mut session,
        &GoalState {
            active: true,
            status: GoalStatus::Active,
            goal_id: Some("other-goal".to_string()),
            objective: Some("second goal".to_string()),
            tokens_used: 3,
            continuations_used: 0,
            time_used_seconds: 0,
            ..empty_goal_state()
        },
    );
    driver.reload_from_branch(&session);
    assert_eq!(driver.state().goal_id.as_deref(), Some("other-goal"));
    assert_eq!(driver.state().objective.as_deref(), Some("second goal"));
    assert_eq!(driver.state().tokens_used, 3);

    // A newer persisted state adopts faithfully as well: the branch's
    // own row wins.
    append_goal_row(
        &mut session,
        &GoalState {
            active: true,
            status: GoalStatus::Active,
            goal_id: Some("other-goal".to_string()),
            objective: Some("second goal".to_string()),
            tokens_used: 500,
            continuations_used: 4,
            time_used_seconds: 9,
            ..empty_goal_state()
        },
    );
    driver.reload_from_branch(&session);
    assert_eq!(driver.state().tokens_used, 500);
    assert_eq!(driver.state().continuations_used, 4);
    assert_eq!(driver.state().time_used_seconds, 9);
}

/// The reload's newest-first scan skips invalid rows (TS
/// `isPersistedGoalState` guard) and the empty state is the
/// no-entry fallthrough.
#[test]
fn reload_skips_invalid_rows() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "do work", None).unwrap();

    // An invalid row (missing the counters) lands after the valid one:
    // the scan skips it and keeps the branch's last VALID entry.
    session
        .append_custom_entry(
            GOAL_STATE_CUSTOM_TYPE,
            Some(serde_json::json!({
                "active": true,
                "status": "active",
            })),
        )
        .unwrap();
    driver.reload_from_branch(&session);
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert!(driver.state().goal_id.is_some());

    // A branch without any goal entry reloads to the empty state.
    let mut fresh = persisted_session();
    fresh
        .append_message(uh_types::session::AgentMessage::User(
            uh_types::ai::UserMessage {
                content: UserContent::Text("no goal here".to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ))
        .unwrap();
    driver.reload_from_branch(&fresh);
    assert_eq!(driver.state(), &empty_goal_state());
}
