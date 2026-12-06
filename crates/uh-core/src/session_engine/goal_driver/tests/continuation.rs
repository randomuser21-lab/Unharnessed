use super::*;

/// TS `_getGoalContinuationMessages`'s quiescence arm and
/// `_maybeResumeGoalContinuationAfterRlmWork`: the owed continuation
/// waits without consuming a slot, delivers exactly once when taken,
/// and drops for an inactive goal instead of minting.
#[test]
fn owed_continuation_defers_and_delivers_once() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    // Deferral: no slot consumed while the continuation waits.
    assert!(!driver.owes_continuation());
    driver.mark_continuation_owed();
    assert!(driver.owes_continuation());
    assert_eq!(driver.state().continuations_used, 0);
    // Delivery: one slot consumed, the flag clears.
    let delivered = driver
        .take_owed_continuation(&mut session, None)
        .unwrap()
        .unwrap();
    let UserContent::Text(text) = &delivered.content else {
        panic!("expected text content");
    };
    assert!(text.starts_with("[goal: continuation]"));
    assert_eq!(driver.state().continuations_used, 1);
    assert!(!driver.owes_continuation());
    // A second take (a racing settle site) delivers nothing.
    assert!(driver
        .take_owed_continuation(&mut session, None)
        .unwrap()
        .is_none());
    assert_eq!(driver.state().continuations_used, 1);
    // An inactive goal drops the deferral without minting (TS:
    // "drops the deferral for inactive goals").
    driver.mark_continuation_owed();
    driver.pause(&mut session, "Paused by user").unwrap();
    assert!(driver
        .take_owed_continuation(&mut session, None)
        .unwrap()
        .is_none());
    assert_eq!(driver.state().continuations_used, 1);
    assert!(!driver.owes_continuation());
    // Pause/clear/start reset the flag with the queued contexts.
    driver.mark_continuation_owed();
    driver.clear(&mut session).unwrap();
    assert!(!driver.owes_continuation());
    driver.start(&mut session, "again", None).unwrap();
    driver.mark_continuation_owed();
    driver.start(&mut session, "once more", None).unwrap();
    assert!(!driver.owes_continuation());
}

/// The mint rollback (TS `_getContinuationMessages`'s arrival-epoch
/// restore): a rolled-back mint decrements the slot so the next
/// boundary re-mints without double-counting.
#[test]
fn rollback_continuation_mint_restores_the_count() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 1);
    driver.rollback_continuation_mint(&mut session).unwrap();
    assert_eq!(driver.state().continuations_used, 0);
    // The rollback persists: the reloaded branch sees the restored
    // count (TS `_setGoalState` re-persists the snapshot).
    assert_eq!(
        GoalDriver::load_persisted(&session)
            .state()
            .continuations_used,
        0
    );
    // The next mint counts from the restored slot.
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 1);
}

/// The pending-never-re-arms contract: a minted continuation blocks
/// every further mint until its surface admits it
/// (`continuation_consumed`), and a rollback or an inactive state
/// drops the guard with the mint.
#[test]
fn pending_continuation_never_re_arms() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    // The first mint arms the pending guard.
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert!(driver.pending_continuation());
    // A second mint refuses while the first is pending.
    assert!(
        driver
            .next_continuation_message(&mut session, None)
            .unwrap()
            .is_none(),
        "a pending continuation must not re-arm another"
    );
    assert_eq!(driver.state().continuations_used, 1);
    // The arm never fires BESIDE a pending mint (TS
    // `_goalContinuationAwaitsRlmWork ||= !hasQueuedMessages()`:
    // the pending mint IS this boundary's queued delivery, so a
    // later settle must never deliver a second continuation for the
    // same boundary once the pending one admits).
    driver.mark_continuation_owed();
    assert!(
        !driver.owes_continuation(),
        "the arm is a no-op while a mint is pending"
    );
    // An arm that fired BEFORE the mint waits behind it: the take
    // refuses while the pending mint holds the guard, the armed flag
    // stays put, and the delivery lands once the admission released
    // the guard.
    driver.continuation_consumed();
    assert!(!driver.pending_continuation());
    driver.mark_continuation_owed();
    assert!(driver.owes_continuation());
    assert!(
        driver
            .next_continuation_message(&mut session, None)
            .unwrap()
            .is_some(),
        "a direct mint lands while an earlier arm waits"
    );
    assert!(driver.pending_continuation());
    assert!(driver
        .take_owed_continuation(&mut session, None)
        .unwrap()
        .is_none());
    assert!(driver.owes_continuation());
    assert_eq!(driver.state().continuations_used, 2);
    // The admission releases the guard; the owed delivery mints next.
    driver.continuation_consumed();
    let delivered = driver.take_owed_continuation(&mut session, None).unwrap();
    assert!(delivered.is_some());
    assert!(!driver.owes_continuation());
    assert!(driver.pending_continuation());
    assert_eq!(driver.state().continuations_used, 3);
    // A rollback un-mints and releases the guard together.
    driver.rollback_continuation_mint(&mut session).unwrap();
    assert!(!driver.pending_continuation());
    assert_eq!(driver.state().continuations_used, 2);
    // Pausing drops a pending mint with the queued contexts.
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    assert!(driver.pending_continuation());
    driver.pause(&mut session, "Paused by user").unwrap();
    assert!(!driver.pending_continuation());
    assert!(
        driver
            .next_continuation_message(&mut session, None)
            .unwrap()
            .is_none(),
        "an inactive goal mints nothing"
    );
    // A fresh start resets the guard with the queued contexts.
    driver.start(&mut session, "again", None).unwrap();
    assert!(!driver.pending_continuation());
    assert!(driver
        .next_continuation_message(&mut session, None)
        .unwrap()
        .is_some());
    driver.clear(&mut session).unwrap();
    assert!(!driver.pending_continuation());
}
