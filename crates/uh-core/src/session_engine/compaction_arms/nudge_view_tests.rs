//! The nudge VIEW over a served context: what the band measures and what the
//! ranges may name are two different sets, and the active-block line the
//! closer's "Only use IDs from visible messages above" needs.
//!
//! The failure list these tests pin (written before the code):
//!
//! 1. a `<context-fold>` line (served, but with no persisted ref) drops out of
//!    the estimate, so the band under-reads the context by the weight of every
//!    summary it already folded;
//! 2. a compaction summary (also served, also without a ref) drops out the same
//!    way;
//! 3. a range names a row that has no ref (it is not addressable, so `compress`
//!    could never resolve it);
//! 4. the estimate is not the estimate of ALL the served context lines;
//! 5. no active block is reported while five blocks still hide rows;
//! 6. the block line names a block whose coverage masks no ref, or prints
//!    `Active blocks (0)` when nothing is folded;
//! 7. the block line's ranges per block are not the block's first/last ref.
use super::helpers::{active_block_map_from, nudge_view};
use crate::session::manager::SessionManager;
use crate::session::{ContextRow, FoldedRow, SessionContext};
use crate::tools::compress::exec;
use uh_types::ai::{UserContent, UserMessage};
use uh_types::session::{AgentMessage, CompactionSummaryMessage, CustomMessage};

fn user(text: &str, timestamp: u64) -> AgentMessage {
    AgentMessage::User(UserMessage {
        content: UserContent::Text(text.to_string()),
        timestamp,
        rest: serde_json::Map::default(),
    })
}

fn fold_line(text: &str, timestamp: u64) -> AgentMessage {
    AgentMessage::Custom(CustomMessage {
        custom_type: crate::context::CONTEXT_FOLD.to_string(),
        content: UserContent::Text(text.to_string()),
        display: true,
        details: None,
        timestamp,
        rest: serde_json::Map::default(),
    })
}

fn compaction_summary(text: &str, timestamp: u64) -> AgentMessage {
    AgentMessage::CompactionSummary(CompactionSummaryMessage {
        summary: text.to_string(),
        tokens_before: 1,
        retained_message_count: None,
        custom_instructions: None,
        harness_digest: None,
        harness_state_fingerprint: None,
        timestamp,
    })
}

fn row(reference: Option<&str>, message_index: usize) -> ContextRow {
    ContextRow {
        reference: reference.map(str::to_string),
        entry_id: format!("e{message_index}"),
        message_index,
        position: message_index,
    }
}

fn folded(block_id: &str, reference: Option<&str>, position: usize) -> FoldedRow {
    FoldedRow {
        reference: reference.map(str::to_string),
        entry_id: format!("e{position}"),
        block_id: block_id.to_string(),
        message: user(
            &format!("covered row {position}"),
            u64::try_from(position).unwrap(),
        ),
        position,
    }
}

fn context(
    messages: Vec<AgentMessage>,
    rows: Vec<ContextRow>,
    folded: Vec<FoldedRow>,
) -> SessionContext {
    SessionContext {
        messages,
        rows,
        folded,
        branch: std::collections::HashSet::new(),
        thinking_level: "off".to_string(),
        service_tier: None,
        model: None,
    }
}

/// `count` addressable user rows, each about 1 000 tokens (chars/4), so the
/// planner's recent tail (3 rows / 5 000 tokens) leaves a real foldable head.
///
/// `m00001` — the branch's first user row — is the session's task statement and
/// is never recommended (fidelity C7), so the `count` rows are `m00002..` in
/// effect: a recommendation starts at `m00002`.
fn big_rows(count: usize) -> (Vec<AgentMessage>, Vec<ContextRow>) {
    let text = "a".repeat(4_000);
    let messages = (0..count)
        .map(|at| user(&text, u64::try_from(at).unwrap_or(0) + 1))
        .collect();
    let rows = (0..count)
        .map(|at| row(Some(&format!("m{:05}", at + 1)), at))
        .collect();
    (messages, rows)
}

#[test]
fn the_estimate_covers_the_lines_that_carry_no_ref() {
    // Served context: addressable rows with a `<context-fold>` line and (below)
    // a compaction summary between them. Only the user rows are addressable;
    // all of them are SERVED, so all of them weigh on the band.
    let (mut messages, mut rows) = big_rows(10);
    let fold = format!("<context-fold b1 m00001–m00001>\n{}", "s".repeat(4_000));
    messages.insert(4, fold_line(&fold, 2));
    rows.insert(4, row(None, 4));
    for at in 5..rows.len() {
        rows[at].message_index = at;
    }
    let view = nudge_view(&context(messages.clone(), rows, Vec::new()), 0);

    // (1) + (2) + (4): the estimate is the estimate of every served line, so
    // the fold line is in it.
    let served = crate::session_engine::compaction::estimate_context_tokens(&messages).tokens;
    assert_eq!(view.estimate_tokens, served);
    let addressable_only: u64 = [messages[0].clone(), messages[1].clone()]
        .iter()
        .map(crate::session_engine::compaction::estimate_tokens)
        .sum();
    assert!(
        view.estimate_tokens > addressable_only,
        "the fold line weighs on the estimate: {} vs {}",
        view.estimate_tokens,
        addressable_only
    );
    // (3): the ranges name addressable rows only, never the fold line, never
    // the task statement, and they stop at the planner's recent tail.
    assert_eq!(view.ranges.len(), 1, "{:?}", view.ranges);
    let (start, end, count, _) = &view.ranges[0];
    assert_eq!(
        (start.as_str(), end.as_str(), *count),
        ("m00002", "m00005", 4)
    );
}

#[test]
fn a_compaction_summary_weighs_on_the_estimate_too() {
    let (mut messages, mut rows) = big_rows(10);
    let summary = "the story so far ".repeat(1_000);
    messages.insert(4, compaction_summary(&summary, 2));
    rows.insert(4, row(None, 4));
    for at in 5..rows.len() {
        rows[at].message_index = at;
    }
    let view = nudge_view(&context(messages.clone(), rows, Vec::new()), 0);
    assert_eq!(
        view.estimate_tokens,
        crate::session_engine::compaction::estimate_context_tokens(&messages).tokens
    );
    assert_eq!(
        view.ranges[0].2, 4,
        "the summary is not addressable, and the statement is never offered"
    );
}

#[test]
fn five_active_blocks_are_named_with_their_ref_ranges() {
    let mut rows = Vec::new();
    let mut position = 0;
    for block in 1..=5 {
        for _ in 0..2 {
            rows.push(folded(
                &format!("b{block}"),
                Some(&format!("m{position:05}")),
                position,
            ));
            position += 1;
        }
    }
    let map = active_block_map_from(&rows);
    // (5) + (7): one entry per block, ids in id order, first and last ref.
    assert_eq!(
        map,
        "Active blocks (5): b1=m00000–m00001 · b2=m00002–m00003 · b3=m00004–m00005 · \
         b4=m00006–m00007 · b5=m00008–m00009"
    );
    // A single-row block names one ref, not a range to itself.
    let single = active_block_map_from(&[folded("b1", Some("m00042"), 0)]);
    assert_eq!(single, "Active blocks (1): b1=m00042");
    // (6): nothing folded prints nothing at all, and a block whose coverage
    // has no ref contributes no range.
    assert_eq!(active_block_map_from(&[]), "");
    assert_eq!(
        active_block_map_from(&[folded("b1", None, 0)]),
        "Active blocks (1): b1"
    );
}

#[test]
fn the_nudge_view_carries_the_block_map_of_an_active_fold() {
    // The call site hands `view.block_map` to `render_nudge`; the view is where
    // the line is built, so a session with one active block must see it here
    // (it used to pass `""` and the closer's "Only use IDs from visible
    // messages above" had nothing to name).
    let messages = vec![user("prompt", 1)];
    let rows = vec![row(Some("m00001"), 0)];
    let view = nudge_view(
        &context(messages, rows, vec![folded("b1", Some("m00001"), 0)]),
        0,
    );
    assert_eq!(view.block_map, "Active blocks (1): b1=m00001");
    assert_eq!(view.folds, 1);
}

/// A ref of `refs` covered by some recommended span, as a numeric range: a
/// recommendation "m00001–m00005" claims every ref between its ends.
fn claims(ranges: &[(String, String, usize, u64)], reference: &str) -> bool {
    let value = |ref_id: &str| ref_id.trim_start_matches('m').parse::<u32>().ok();
    let target = value(reference);
    ranges.iter().any(|(start, end, _, _)| {
        matches!((value(start), value(end), target), (Some(low), Some(high), Some(at))
            if at >= low && at <= high)
    })
}

#[test]
fn the_nudge_never_recommends_a_ref_an_active_block_masks() {
    // prompts.md C2 / invariants.md C2 / fidelity.md C1: the nudge emitted ONE
    // span from the oldest served ref to the keep line. It straddled every
    // active block, so `compress` refused the whole batch (`AlreadyFolded`) at
    // the exact moment the model was told to fold. Failure cases: (a) a
    // recommended span covers a masked ref, (b) the recommended span is refused
    // instead of folding.
    let mut session = SessionManager::in_memory(std::path::Path::new("/tmp/uh-nudge-view"));
    let text = "x".repeat(4_000);
    for _ in 0..20 {
        session.append_message(user(&text, 1)).expect("append");
    }
    let refs: Vec<String> = session
        .retained_entries()
        .iter()
        .filter_map(uh_types::session::FileEntry::ref_id)
        .collect();
    let window = crate::session_engine::compaction_arms::WindowCredit::default();
    window.open();
    // Fold m00002–m00006: those rows leave the served view and become folded.
    let folded = exec::execute(
        &mut session,
        "call-1",
        &format!(
            "{}\u{2013}{} the middle\n## Summary\n{}",
            refs[1],
            refs[5],
            "s".repeat(200)
        ),
        &window,
    )
    .expect("executor");
    assert!(folded.applied, "{}", folded.text);

    let context = session.active_context();
    let hidden: Vec<String> = context
        .folded
        .iter()
        .filter_map(|r| r.reference.clone())
        .collect();
    assert_eq!(hidden.len(), 5, "the block masks five refs: {hidden:?}");

    let view = nudge_view(&context, 0);
    assert!(
        !view.ranges.is_empty(),
        "the fresh rows must still be recommended"
    );
    for reference in &hidden {
        assert!(
            !claims(&view.ranges, reference),
            "the nudge recommended a span covering the masked {reference}: {:?}",
            view.ranges
        );
    }
    // The recommendation is a BATCH, exactly as the nudge's own `ONE_CALL_HINT`
    // says ("fold every range you keep into a single compress call"): the
    // planner's floor is the sum of the runs one call sends, so a 1 000-token
    // run next to a 9 000-token one is foldable only together.
    let batch = view
        .ranges
        .iter()
        .map(|(start, end, _, _)| {
            format!("{start}\u{2013}{end} part\n## Summary\n{}", "s".repeat(100))
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let receipt = exec::execute(&mut session, "call-2", &batch, &window).expect("executor");
    assert!(
        receipt.applied,
        "the nudge recommended {:?} but compress refused the batch: {}",
        view.ranges, receipt.text
    );
}
