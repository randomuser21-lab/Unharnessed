//! The base compaction's cut against the active fold journal (`des-model`
//! D3, "LE POINT DE RUPTURE").
//!
//! Failure list, written BEFORE the code (each entry is a way the cut can go
//! wrong; the tests below pin them):
//!
//!  1. a cut that lands past an active block's own row strands the block: the
//!     journal still calls it active while neither its summary nor the rows it
//!     covers are served any more;
//!  2. the shift that avoids stranding is taken even when the retained tail
//!     then exceeds the ceiling the compaction exists to restore, so the run
//!     frees nothing;
//!  3. when the shift is impossible the journal keeps claiming an active
//!     coverage nobody serves (no `retired` transition, no trace);
//!  4. the shift is taken when it leaves nothing to summarize, so the run
//!     commits a no-op compaction.
use super::*;
use uh_types::ai::{AssistantContentBlock, AssistantMessage, TextContent, UserContent};

fn user_row(text: &str) -> AgentMessage {
    AgentMessage::User(uh_types::ai::UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}

fn assistant_row(text: &str) -> AgentMessage {
    AgentMessage::Assistant(AssistantMessage {
        content: vec![AssistantContentBlock::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage {
            input: 100,
            output: 20,
            cache_read: 0,
            cache_write: 0,
            total_tokens: 120,
            cost: uh_types::ai::UsageCost::default(),
        },
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp: 0,
        rest: serde_json::Map::default(),
    })
}

/// `count` user/assistant turn pairs appended to `session` (the shape
/// `session_with_turns` writes, appendable to a live session).
fn grow(session: &mut SessionManager, from: usize, count: usize) {
    for i in from..from + count {
        session
            .append_message(user_row(&format!("turn {i} message with some words")))
            .unwrap();
        session
            .append_message(assistant_row(&format!("reply {i}")))
            .unwrap();
    }
}

/// The message rows' ids in file order (the block coverage's own domain).
fn message_ids(session: &SessionManager) -> Vec<String> {
    session
        .retained_entries()
        .iter()
        .filter(|entry| matches!(entry, FileEntry::Message { .. }))
        .filter_map(|entry| entry.id().map(str::to_string))
        .collect()
}

/// Fold `message_ids[range]` behind block `b1`, then let the session grow so a
/// natural cut lands *past* the block's own row (the production shape: folds
/// happen mid-session, the compaction comes later).
fn folded_then_grown(session: &mut SessionManager, range: std::ops::Range<usize>) -> String {
    let ids = message_ids(session);
    let coverage = ids[range].to_vec();
    session
        .append_compression_block(&crate::context::CompressionBlock::new(
            "b1",
            "run-1",
            0,
            "the folded turns",
            "The user asked for the folded turns and every marker came back.",
            coverage.clone(),
            40,
        ))
        .unwrap();
    grow(session, 4, 6);
    coverage[0].clone()
}

fn retired_block_ids(session: &SessionManager) -> Vec<String> {
    session
        .retained_entries()
        .iter()
        .filter_map(crate::context::CompressionBlockState::from_entry)
        .filter(|state| state.retired == Some(true))
        .map(|state| state.block_id)
        .collect()
}

fn options(
    model: uh_types::ai::Model,
    settings: super::super::compaction::CompactionSettings,
) -> CompactOptions<'static> {
    CompactOptions {
        model,
        api_key: None,
        custom_instructions: None,
        settings,
        abort: None,
        auxiliary: None,
        summary_delta: None,
    }
}

fn summarizer_step() -> uh_ai::faux::FauxResponseStep {
    uh_ai::faux::FauxResponseStep::Message(uh_ai::faux::faux_assistant_text_message(
        "## Goal\nsummarized goal",
        uh_ai::faux::FauxAssistantMessageOptions::default(),
    ))
}

/// (1) A cut that would strand an active block is re-anchored at (or before)
/// the block's coverage head, so the summary and the coverage stay served and
/// the journal needs no transition.
#[tokio::test]
async fn a_base_compaction_re_anchors_its_cut_before_a_stranded_block() {
    let registration = faux_registration();
    registration.set_responses(vec![summarizer_step(), summarizer_step()]);
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_turns(tmp.path(), 4);
    // Turns 2 and 3 (message rows 4..8) fold; the block's own row lands after
    // them, and six further turns arrive so the natural cut passes it.
    let coverage_head = folded_then_grown(&mut session, 4..8);
    let outcome = execute_compaction(
        &mut session,
        options(
            model,
            super::super::compaction::CompactionSettings {
                // 1000-token window - 100 reserve: the retained tail after the
                // shift (a few dozen tokens) still fits.
                reserve_tokens: 100,
                keep_recent_tokens: 20,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(run) = outcome else {
        panic!("expected the compaction to run");
    };
    // The cut moved back to the coverage head: nothing of b1 is cut away.
    assert_eq!(run.entry.first_kept_entry_id, coverage_head);
    // The invariant: no active block covers a rank the compaction no longer
    // serves.
    assert_eq!(
        crate::session::blocks_stranded_by_cut(
            session.retained_entries(),
            &run.entry.first_kept_entry_id
        ),
        Vec::<String>::new()
    );
    // A shift needs no transition: the block is still active and still folded.
    assert_eq!(retired_block_ids(&session), Vec::<String>::new());
    let journal = crate::context::BlockJournal::scan(session.retained_entries()).unwrap();
    assert!(journal.get("b1").expect("b1").is_active());
    registration.unregister();
}

/// (2) The shift is not taken when the retained tail it restores exceeds the
/// ceiling the compaction exists to restore (`window - reserve`): the run
/// would free nothing.
#[tokio::test]
async fn a_shift_past_the_token_ceiling_is_not_taken() {
    let registration = faux_registration();
    registration.set_responses(vec![summarizer_step(), summarizer_step()]);
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_turns(tmp.path(), 4);
    let coverage_head = folded_then_grown(&mut session, 4..8);
    let natural_cut_rows = message_ids(&session);
    let outcome = execute_compaction(
        &mut session,
        options(
            model,
            super::super::compaction::CompactionSettings {
                // Ceiling = 1000 - 1000 = 0: no shift can fit.
                reserve_tokens: 1_000,
                keep_recent_tokens: 20,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(run) = outcome else {
        panic!("expected the compaction to run");
    };
    // The natural cut stands (it is past the block's coverage head).
    assert_ne!(run.entry.first_kept_entry_id, coverage_head);
    let kept_at = natural_cut_rows
        .iter()
        .position(|id| id == &run.entry.first_kept_entry_id)
        .expect("the cut names a message row");
    let head_at = natural_cut_rows
        .iter()
        .position(|id| id == &coverage_head)
        .expect("the coverage head is a message row");
    assert!(kept_at > head_at);
    // (3) …and the journal says what the cut took: b1 is retired, so no active
    // block covers a rank the compaction no longer serves.
    assert_eq!(retired_block_ids(&session), ["b1"]);
    assert_eq!(
        crate::session::blocks_stranded_by_cut(
            session.retained_entries(),
            &run.entry.first_kept_entry_id
        ),
        Vec::<String>::new()
    );
    let journal = crate::context::BlockJournal::scan(session.retained_entries()).unwrap();
    assert!(!journal.get("b1").expect("b1").is_active());
    registration.unregister();
}

/// (4) A shift that would leave nothing to summarize is refused (it would
/// commit a no-op compaction); the block is retired instead.
#[tokio::test]
async fn a_shift_that_leaves_nothing_to_summarize_is_refused() {
    let registration = faux_registration();
    registration.set_responses(vec![summarizer_step(), summarizer_step()]);
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_turns(tmp.path(), 4);
    // The folded coverage starts at the first message row: re-anchoring there
    // leaves the header alone as history.
    let folded_head = folded_then_grown(&mut session, 0..4);
    let outcome = execute_compaction(
        &mut session,
        options(
            model,
            super::super::compaction::CompactionSettings {
                reserve_tokens: 100,
                keep_recent_tokens: 20,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(run) = outcome else {
        panic!("expected the compaction to run");
    };
    assert_ne!(run.entry.first_kept_entry_id, folded_head);
    assert_eq!(retired_block_ids(&session), ["b1"]);
    registration.unregister();
}

/// (5, §6) The cut is resolved against the SUBTREE, and the block it retires is
/// the ROOT.
///
/// Failure list, written before the fix:
///  5a. the straddle is judged on the DIRECT coverage only, so a cut inside a
///      covered child's ranks is invisible when the parent's own rows all sit
///      after the cut;
///  5b. the re-anchor target is the stranded BLOCK's coverage head instead of
///      its ROOT's: the shift then lands inside the root's own coverage and the
///      root is stranded anyway (an invariant test that passes on b1 alone and
///      fails on b2);
///  5c. the `retired` transition names the covered CHILD, which frees nothing:
///      the parent goes on masking the child's ranks and two summaries stay in
///      the journal for one stretch of history.
#[tokio::test]
async fn a_cut_is_resolved_against_the_subtree_and_retires_the_root() {
    let registration = faux_registration();
    registration.set_responses(vec![summarizer_step(), summarizer_step()]);
    let model = registration.get_model();
    let tmp = tempfile::tempdir().unwrap();
    let mut session = session_with_turns(tmp.path(), 4);
    // b1 covers four turns; b2 covers b1's ROW **and** one message row that sits
    // BEFORE b1's coverage head, so the subtree's head is not b1's head.
    let child_head = folded_then_grown(&mut session, 4..8);
    let ids = message_ids(&session);
    let b1_row = crate::context::BlockJournal::scan(session.retained_entries())
        .expect("journal")
        .get("b1")
        .expect("b1")
        .entry_id
        .clone();
    let root_head = ids[2].clone();
    assert_ne!(root_head, child_head, "the subtree head is not the child's");
    session
        .append_compression_block(&crate::context::CompressionBlock::new(
            "b2",
            "run-2",
            0,
            "the parent",
            "The turns before the block were folded once already.",
            vec![root_head.clone(), b1_row],
            40,
        ))
        .unwrap();
    let outcome = execute_compaction(
        &mut session,
        options(
            model,
            super::super::compaction::CompactionSettings {
                reserve_tokens: 100,
                keep_recent_tokens: 20,
                ..Default::default()
            },
        ),
    )
    .await
    .unwrap();
    let CompactOutcome::Ran(run) = outcome else {
        panic!("expected the compaction to run");
    };
    // (5b) the shift keeps the ROOT whole, not just b1.
    assert_eq!(run.entry.first_kept_entry_id, root_head);
    // (5a) the invariant, judged on the subtree: nothing active covers a rank
    // the compaction no longer serves.
    assert_eq!(
        crate::session::blocks_stranded_by_cut(
            session.retained_entries(),
            &run.entry.first_kept_entry_id
        ),
        Vec::<String>::new()
    );
    // (5c) a shift needs no transition at all, and had it needed one it would
    // have named b2.
    assert_eq!(retired_block_ids(&session), Vec::<String>::new());
    registration.unregister();
}
