use super::reload::append_goal_row;
use super::*;

/// The operator's exact case (2026-09-28): a goal created ~2 hours ago
/// reads ~2 hours — the creation-based timer computes fresh from
/// `created_at` on every read, and no accounting write compounds it
/// (the pre-ruling anchor read 73h for the same goal).
#[test]
fn creation_based_timer_reads_the_goals_age() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver
        .start(&mut session, "make the visualizer", None)
        .unwrap();
    // The goal was created 2 hours ago (a rehydrated driver adopts the
    // persisted `created_at`).
    let two_hours_ago = now_millis().saturating_sub(2 * 60 * 60 * 1000);
    let mut reloaded = GoalDriver::restore_persisted(GoalState {
        created_at: Some(two_hours_ago),
        ..GoalDriver::latest_persisted_state(&session)
    });
    // A dozen accounting events must not compound the timer: the read
    // recomputes `now - created_at` fresh every time.
    for index in 0..12 {
        let mut usage = usage(30, 10);
        usage.output += index;
        assert_eq!(
            reloaded
                .record_assistant_usage(&mut session, &format!("a{index}"), &usage)
                .unwrap(),
            UsageOutcome::Accounted
        );
    }
    let elapsed = reloaded.state_with_creation_elapsed();
    assert_eq!(elapsed.status, GoalStatus::Active);
    // The created_at is fabricated 2h in the past, so the read is
    // arithmetic — the lower bound cannot fail; the generous upper
    // bound tolerates a descheduled CI worker between the fabricated
    // anchor and the read (never a tight execution-time window).
    assert!(
        (7_190..=7_260).contains(&elapsed.time_used_seconds),
        "a 2h-old goal reads ~2h, got {}",
        elapsed.time_used_seconds
    );
    // The persisted rows carry the age at write, never an accumulated
    // value (the quadratic compounding class is dead).
    assert!(
        (7_190..=7_260).contains(&reloaded.state().time_used_seconds),
        "the durable row carries the age: {}",
        reloaded.state().time_used_seconds
    );
    // The idle state reads zero: no `created_at`, no age.
    let idle = GoalDriver::new();
    assert_eq!(idle.state_with_creation_elapsed().time_used_seconds, 0);
}

/// The paused goal displays the same creation-based age (the goal's
/// age, not a separately stopped clock — the operator's ruling).
#[test]
fn paused_goal_reads_its_age() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "ship it", None).unwrap();
    driver.pause(&mut session, "Paused by user").unwrap();
    assert_eq!(driver.state().status, GoalStatus::Paused);
    // The paused state keeps `created_at`: its served state still reads
    // the goal's age.
    assert!(driver.state().created_at.is_some());
    assert!(
        driver.state_with_creation_elapsed().time_used_seconds <= 60,
        "a freshly paused goal reads its (small) age"
    );
    // A rehydrated paused goal created 2h ago reads ~2h.
    let two_hours_ago = now_millis().saturating_sub(2 * 60 * 60 * 1000);
    let reloaded = GoalDriver::restore_persisted(GoalState {
        created_at: Some(two_hours_ago),
        ..GoalDriver::latest_persisted_state(&session)
    });
    let elapsed = reloaded.state_with_creation_elapsed();
    assert_eq!(elapsed.status, GoalStatus::Paused);
    assert!(
        (7_190..=7_260).contains(&elapsed.time_used_seconds),
        "a paused 2h-old goal reads its age, got {}",
        elapsed.time_used_seconds
    );
}

/// Goals persisted before the creation-based contract have no
/// `created_at`: the load backfills it from `updated_at`, so the row
/// reads its age sanely instead of compounding nothing.
#[test]
fn rows_without_created_at_backfill_from_updated_at() {
    let mut session = persisted_session();
    let legacy = GoalState {
        active: true,
        status: GoalStatus::Active,
        goal_id: Some("legacy-goal".to_string()),
        objective: Some("legacy pursuit".to_string()),
        tokens_used: 100,
        time_used_seconds: 900,
        continuations_used: 2,
        created_at: None,
        updated_at: Some(now_millis().saturating_sub(60 * 60 * 1000)),
        ..empty_goal_state()
    };
    append_goal_row(&mut session, &legacy);
    let driver = GoalDriver::load_persisted(&session);
    // The backfill: `created_at` adopts `updated_at` (documented
    // migration for pre-contract rows).
    assert_eq!(
        driver.state().created_at,
        driver.state().updated_at,
        "the legacy goal backfills created_at from updated_at"
    );
    let elapsed = driver.state_with_creation_elapsed();
    assert!(
        (3_590..=3_660).contains(&elapsed.time_used_seconds),
        "a legacy 1h-old goal reads ~1h, got {}",
        elapsed.time_used_seconds
    );
    // An empty state (no goal) never fabricates a creation time.
    let mut fresh = persisted_session();
    fresh
        .append_message(uh_types::session::AgentMessage::User(
            uh_types::ai::UserMessage {
                content: UserContent::Text("no goal".to_string()),
                timestamp: 0,
                rest: serde_json::Map::default(),
            },
        ))
        .unwrap();
    assert_eq!(GoalDriver::load_persisted(&fresh).state().created_at, None);
}
