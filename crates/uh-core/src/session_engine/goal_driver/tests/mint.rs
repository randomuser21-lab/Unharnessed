use super::*;

/// THE 402 REGRESSION (the diagnosis's (a), the repro's acceptance):
/// the mint refuses the continuation when the just-settled turn
/// errored, and finishes the goal with the turn's error text instead
/// of re-prompting the dead provider. The hot loop dies at the first
/// failed boundary.
#[test]
fn the_mint_refuses_and_finishes_on_an_errored_turn() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    let corpse = test_error_turn(
        "server_error",
        None,
        "402 Payment required: wallet drained",
        created_at as i64 + 1,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&corpse))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Error);
    assert_eq!(
        driver.state().last_error.as_deref(),
        Some("402 Payment required: wallet drained")
    );
    assert!(!driver.owns_continuation_wakeup());
    // The refusal persisted: a reload keeps the goal dead.
    assert_eq!(
        GoalDriver::load_persisted(&session).state().status,
        GoalStatus::Error
    );
}

/// The quota-park class keeps the goal (TS `_finishQuotaParkedTurn`:
/// the parked turn is the park's pause, not the goal's death): a
/// rate-limited corpse never triggers the mint's hard finish — the
/// goal stays Active for the park's wake. The empty parked corpse
/// still counts toward the no-output backoff (a delay, not a death),
/// so this consult mints nothing; the next progress turn mints
/// normally.
#[test]
fn a_rate_limited_turn_keeps_the_goal_alive() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    let parked = test_error_turn(
        "rate_limit",
        Some(429),
        "429 Too many concurrent requests",
        created_at as i64 + 1,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&parked))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert!(driver.state().last_error.is_none());
    // Inside the refusal's backoff window even a progress row
    // refuses (the window is the refusal's stickiness).
    let wake_progress = test_progress_turn(created_at as i64 + 2);
    assert!(driver
        .next_continuation_message(&mut session, Some(&wake_progress))
        .unwrap()
        .is_none());
    // The park's wake, minutes later: both refusal windows have
    // elapsed (the wall clock modeled directly in the unit), and the
    // NEW progress turn mints — the goal resumes.
    driver.no_progress_backoff_until_ms = 0;
    driver.parked_refusal_until_ms = 0;
    assert!(driver
        .next_continuation_message(&mut session, Some(&wake_progress))
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 1);
}

/// The consecutive-no-output cap with backoff (the diagnosis's (b)):
/// a turn that produced no output counts once; the consult refuses
/// while the backoff window is armed; the third distinct no-output
/// turn finishes the goal. A turn that produced output resets the
/// streak.
#[test]
fn no_output_turns_count_to_the_cap_and_backoff() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    let empty_one = test_empty_turn(created_at as i64 + 1);
    // The first no-output turn: counted, refused, the goal lives —
    // and the streak is DURABLE (the persisted row carries it, so a
    // worker restart cannot reset the strikes).
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty_one))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert_eq!(driver.state().continuations_used, 0);
    assert_eq!(driver.state().no_progress_streak, Some(1));
    // The same turn re-consulted inside the window: still refused,
    // not re-counted (the counted-turn key dedups within the live
    // process).
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty_one))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().no_progress_streak, Some(1));
    // A rebuilt driver (the worker restart) adopts the persisted
    // strikes: the streak survives the restart — and the counted-turn
    // key too, so the same corpse never strikes twice however often
    // the session rebuilds.
    let mut driver = GoalDriver::load_persisted(&session);
    assert_eq!(driver.state().no_progress_streak, Some(1));
    assert_eq!(driver.no_progress_streak(), 1);
    // The same turn re-consulted after the restart: NOT re-counted
    // (the durable no_progress_turn_ms carries the dedup across the
    // rebuild) — and the wall-clock backoff window does not survive
    // the restart (the rebuild retries the mint immediately; the
    // streak carries the cap, not the delay).
    let reconsult = driver
        .next_continuation_message(&mut session, Some(&empty_one))
        .unwrap();
    assert!(reconsult.is_some(), "the restart retries the mint");
    assert_eq!(driver.no_progress_streak(), 1);
    driver.continuation_consumed();
    // A second distinct no-output turn: counted again (the streak
    // carried over the restart: strike two — a fresh corpse, the
    // restart's own counted-turn key starting empty).
    let empty_two = test_empty_turn(created_at as i64 + 2);
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty_two))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().no_progress_streak, Some(2));
    assert_eq!(driver.state().status, GoalStatus::Active);
    // A progress turn resets the streak and mints (the restart's
    // immediate re-mint above already consumed one slot; this is the
    // second).
    let progress = test_progress_turn(created_at as i64 + 3);
    assert!(driver
        .next_continuation_message(&mut session, Some(&progress))
        .unwrap()
        .is_some());
    assert_eq!(driver.state().continuations_used, 2);
    assert_eq!(driver.state().no_progress_streak, Some(0));
    // Three consecutive no-output turns (the fresh streak): the
    // third hits the cap and finishes the goal.
    for offset in 4..=6 {
        let empty = test_empty_turn(created_at as i64 + offset);
        assert!(driver
            .next_continuation_message(&mut session, Some(&empty))
            .unwrap()
            .is_none());
    }
    assert_eq!(driver.state().status, GoalStatus::Error);
    assert_eq!(
        driver.state().last_reason.as_deref(),
        Some("Goal continuation cap reached: consecutive turns made no progress")
    );
    // The cap persisted: a reload keeps the goal dead.
    assert_eq!(
        GoalDriver::load_persisted(&session).state().status,
        GoalStatus::Error
    );
}

/// The progress check's scope (the review round's finding): a stale
/// pre-goal error corpse — the live loop's leftover from BEFORE
/// `/goal start` — must not finish the fresh goal. Only a turn the
/// goal's own lifetime produced can judge it (the turn's timestamp
/// against the goal's `created_at`).
#[test]
fn a_stale_pre_goal_corpse_never_finishes_the_new_goal() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    let stale = test_error_turn(
        "invalid_request",
        Some(400),
        "an old corpse from before the goal began",
        created_at as i64 - 1000,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&stale))
        .unwrap()
        .is_some());
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert_eq!(driver.state().continuations_used, 1);
    // The minted continuation admits (the pending guard releases) —
    // then a stale pre-goal EMPTY row does not count toward the cap
    // either: the fresh goal's own three-strike budget is intact.
    driver.continuation_consumed();
    let stale_empty = test_empty_turn(created_at as i64 - 500);
    assert!(driver
        .next_continuation_message(&mut session, Some(&stale_empty))
        .unwrap()
        .is_some());
    assert_eq!(driver.state().no_progress_streak, Some(0));
}

/// A replacement goal never inherits the terminal goal's strikes (the
/// review round's finding): `start` resets the streak, and the fresh
/// goal's row carries its own zero.
#[test]
fn a_replacement_goal_starts_with_a_fresh_streak() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "first", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    let empty = test_empty_turn(created_at as i64 + 1);
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().no_progress_streak, Some(1));
    driver
        .finish_for_terminal_message(
            &mut session,
            uh_types::ai::StopReason::Error,
            Some("provider exploded"),
        )
        .unwrap();
    // A fresh goal on the same session: its own three-strike budget.
    driver.start(&mut session, "second", None).unwrap();
    assert_eq!(driver.state().no_progress_streak, Some(0));
    let fresh_created = driver.state().created_at.unwrap();
    let first_empty = test_empty_turn(fresh_created as i64 + 1);
    let second_empty = test_empty_turn(fresh_created as i64 + 2);
    for empty in [first_empty, second_empty] {
        assert!(driver
            .next_continuation_message(&mut session, Some(&empty))
            .unwrap()
            .is_none());
    }
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert_eq!(driver.state().no_progress_streak, Some(2));
    // The reload adopts the fresh goal's own streak, not the dead
    // goal's.
    assert_eq!(
        GoalDriver::load_persisted(&session)
            .state()
            .no_progress_streak,
        Some(2)
    );
}

/// THE WAVE'S REGRESSIONS (the late-review round):
/// (1) the quota-park class never consumes the no-progress budget —
///     three parked corpses must not mark an otherwise live goal dead
///     (the park's own wake/budget owns the retry cadence);
/// (2) an all-empty-parts corpse (the abort conversion's
///     `vec![Text { text: "" }]` shape) IS a no-output turn;
/// (3) the streak survives a consult that sees an OLDER progress row
///     (the drop-revealed row after the failed pair's removal).
#[test]
fn rate_limit_and_empty_text_corpses_and_the_examined_gate() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();

    // (1) Three parked corpses: no strikes, the goal stays alive (the
    // mint refuses the parked boundary without counting).
    for offset in 1..=3 {
        let parked = test_error_turn(
            "rate_limit",
            Some(429),
            "429 Too many concurrent requests",
            created_at as i64 + offset,
        );
        assert!(driver
            .next_continuation_message(&mut session, Some(&parked))
            .unwrap()
            .is_none());
    }
    assert_eq!(driver.no_progress_streak(), 0);
    assert_eq!(driver.state().status, GoalStatus::Active);

    // (2) The abort conversion's empty-text corpse counts as no-output
    // (the bare is_empty check would have mistaken it for progress).
    let mut empty_text = test_progress_turn(created_at as i64 + 10);
    empty_text.content = vec![uh_agent::types::AssistantContent::Text(
        uh_agent::types::TextContent {
            text: String::new(),
            text_signature: None,
        },
    )];
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty_text))
        .unwrap()
        .is_none());
    assert_eq!(driver.no_progress_streak(), 1);

    // (3) The drop-revealed OLDER progress row: the examined gate
    // skips it — the strike survives (the naive consult would have
    // reset the streak to 0).
    let older_progress = test_progress_turn(created_at as i64 + 5);
    assert!(driver
        .next_continuation_message(&mut session, Some(&older_progress))
        .unwrap()
        .is_none());
    assert_eq!(driver.no_progress_streak(), 1, "the older row never resets");

    // A NEWER progress row still resets (the wake's turn made it).
    let newer_progress = test_progress_turn(created_at as i64 + 20);
    assert!(driver
        .next_continuation_message(&mut session, Some(&newer_progress))
        .unwrap()
        .is_some());
    assert_eq!(driver.no_progress_streak(), 0);
    driver.continuation_consumed();
}

/// THE ORDER-SAFETY PIN (the operator's ruling, the last thread): the
/// wire rows carry no per-attempt id, so the examined-turn dedup keys
/// on the millisecond timestamp — NOT a total order across settle
/// paths. A TERMINAL provider error that shares the preceding
/// no-output turn's millisecond (or precedes it) must still refuse the
/// continuation: the kill is UNCONDITIONAL (outside the dedup gate),
/// so the collision can never resurrect the loop.
#[test]
fn a_terminal_error_sharing_the_millisecond_still_refuses() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();

    // Strike one: a no-output turn at millisecond T (the streak
    // counts, the examined key adopts T).
    let empty = test_empty_turn(created_at as i64 + 1000);
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty))
        .unwrap()
        .is_none());
    assert_eq!(driver.no_progress_streak(), 1);

    // The same millisecond T: a TERMINAL provider error — the dedup's
    // timestamp comparison alone would skip it as already-examined
    // (`T > T` is false). The unconditional kill refuses the
    // continuation and finishes the goal.
    let same_ms_corpse = test_error_turn(
        "invalid_request",
        Some(400),
        "402 Insufficient balance (team wallet drained)",
        created_at as i64 + 1000,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&same_ms_corpse))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Error);
    assert_eq!(
        driver.state().last_error.as_deref(),
        Some("402 Insufficient balance (team wallet drained)")
    );
    // An EARLIER-millisecond terminal error on a fresh goal refuses
    // too (the wall clock is not monotonic across settle paths).
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    assert!(driver
        .next_continuation_message(
            &mut session,
            Some(&test_empty_turn(created_at as i64 + 2000))
        )
        .unwrap()
        .is_none());
    assert!(driver
        .next_continuation_message(
            &mut session,
            Some(&test_error_turn(
                "invalid_request",
                Some(400),
                "an earlier-ms terminal error",
                created_at as i64 + 1999,
            ))
        )
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Error);
}

/// THE WAVE-7 PINS (the split-head review):
/// (T1) a fresh goal started in the SAME millisecond as a prior
///      terminal-error row never adopts that pre-goal row — the gate
///      requires a STRICTLY later turn (a same-ms row is not the new
///      goal's own);
/// (T2) a parked refusal clears an earlier strike's backoff window:
///      `backoff_wake_at` never exposes a deadline during the quota
///      park (the park's own wake owns the retry).
#[test]
fn a_same_ms_pre_goal_corpse_never_judges_the_new_goal() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();

    // A pre-goal terminal corpse AT the goal's own creation
    // millisecond: the strict-later gate excludes it — the fresh
    // goal mints.
    let same_ms = test_error_turn(
        "invalid_request",
        Some(400),
        "a corpse from before the goal began, same millisecond",
        created_at as i64,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&same_ms))
        .unwrap()
        .is_some());
    assert_eq!(driver.state().status, GoalStatus::Active);
    driver.continuation_consumed();

    // A turn a millisecond LATER is the goal's own and judges it.
    let next_ms = test_error_turn(
        "invalid_request",
        Some(400),
        "the goal's own corpse, one millisecond later",
        created_at as i64 + 1,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&next_ms))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Error);
}

#[test]
fn a_parked_refusal_clears_an_earlier_strikes_window() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();

    // Strike one: the backoff window arms (the wake would be exposed).
    let empty = test_empty_turn(created_at as i64 + 1);
    assert!(driver
        .next_continuation_message(&mut session, Some(&empty))
        .unwrap()
        .is_none());
    assert_eq!(driver.no_progress_streak(), 1);
    assert!(driver.backoff_wake_at().is_some());

    // The parked corpse: the refusal CLEARS the strike's window and
    // arms only the parked refusal — no wake is ever exposed during
    // the quota park.
    let parked = test_error_turn(
        "rate_limit",
        Some(429),
        "429 Too many concurrent requests",
        created_at as i64 + 2,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&parked))
        .unwrap()
        .is_none());
    assert!(
        driver.backoff_wake_at().is_none(),
        "no wake during the park"
    );
    assert_eq!(driver.no_progress_streak(), 1, "the strike stays durable");
}

/// THE WAVE-4 REGRESSION: the quota-park refusal STICKS — the
/// standard backoff window arms, so a re-consult (the same corpse,
/// or the older progress row the pair-drop exposes) refuses too;
/// only a NEW turn (the wake's) re-enters.
#[test]
fn the_rate_limit_refusal_sticks_across_reconsults() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    let parked = test_error_turn(
        "rate_limit",
        Some(429),
        "429 Too many concurrent requests",
        created_at as i64 + 1,
    );
    assert!(driver
        .next_continuation_message(&mut session, Some(&parked))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert_eq!(driver.no_progress_streak(), 0);
    // The re-consult of the SAME corpse: refused (the window).
    assert!(driver
        .next_continuation_message(&mut session, Some(&parked))
        .unwrap()
        .is_none());
    // The drop-revealed OLDER progress row: refused too (the window
    // holds; the row never resets anything).
    let older_progress = test_progress_turn(created_at as i64 - 1);
    assert!(driver
        .next_continuation_message(&mut session, Some(&older_progress))
        .unwrap()
        .is_none());
    assert_eq!(
        driver.no_progress_streak(),
        0,
        "no strikes for parked corpses"
    );
}

/// THE WAVE-3 REGRESSION: a restored goal already AT the cap (a
/// restart or a failed terminal persist between the streak row and
/// the error row leaves `Active` with `no_progress_streak == 3`)
/// finishes at the FIRST consult — the examined-turn gate must never
/// shield a cap that already struck.
#[test]
fn a_restored_goal_at_the_cap_finishes_at_the_first_consult() {
    let mut session = persisted_session();
    let mut driver = GoalDriver::new();
    driver.start(&mut session, "work", None).unwrap();
    let created_at = driver.state().created_at.unwrap();
    for offset in 1..=3 {
        let empty = test_empty_turn(created_at as i64 + offset);
        driver
            .next_continuation_message(&mut session, Some(&empty))
            .unwrap();
    }
    assert_eq!(driver.state().status, GoalStatus::Error);
    // Simulate the interrupted terminal transition: the durable rows
    // keep the streak-3 Active row as the newest (the error row
    // never landed). A rebuilt driver adopts Active-at-cap.
    let rows = session_rows_with_reverted_terminal(&mut session);
    let mut driver = GoalDriver::restore_persisted(rows);
    assert_eq!(driver.state().status, GoalStatus::Active);
    assert_eq!(driver.no_progress_streak(), 3);
    // The FIRST consult — of ANY turn, examined or not — enforces
    // the cap: the goal finishes.
    assert!(driver
        .next_continuation_message(&mut session, Some(&test_empty_turn(created_at as i64 + 3)))
        .unwrap()
        .is_none());
    assert_eq!(driver.state().status, GoalStatus::Error);
    assert_eq!(
        driver.state().last_reason.as_deref(),
        Some("Goal continuation cap reached: consecutive turns made no progress")
    );
}
