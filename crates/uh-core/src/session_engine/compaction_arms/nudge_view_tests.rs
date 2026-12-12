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
use crate::session::{ContextRow, FoldedRow, SessionContext};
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
        thinking_level: "off".to_string(),
        service_tier: None,
        model: None,
    }
}

#[test]
fn the_estimate_covers_the_lines_that_carry_no_ref() {
    // Served context, in order: an addressable user row, a `<context-fold>`
    // line (the summary of what was already folded), an addressable user row.
    // Only the first and the third are addressable; all three are SERVED, so
    // all three weigh on the band.
    let fold = format!("<context-fold b1 m00001–m00001>\n{}", "s".repeat(4_000));
    let messages = vec![
        user("first prompt", 1),
        fold_line(&fold, 2),
        user("second prompt", 3),
    ];
    let rows = vec![row(Some("m00001"), 0), row(None, 1), row(Some("m00002"), 2)];
    let view = nudge_view(&context(messages.clone(), rows, Vec::new()), 0);

    // (1) + (2) + (4): the estimate is the estimate of every served line, so
    // the 1 000-token fold line is in it.
    let served = crate::session_engine::compaction::estimate_context_tokens(&messages).tokens;
    assert_eq!(view.estimate_tokens, served);
    let addressable_only: u64 = [messages[0].clone(), messages[2].clone()]
        .iter()
        .map(crate::session_engine::compaction::estimate_tokens)
        .sum();
    assert!(
        view.estimate_tokens > addressable_only,
        "the fold line weighs on the estimate: {} vs {}",
        view.estimate_tokens,
        addressable_only
    );
    // (3): the ranges name the two addressable rows only, never the fold line.
    assert_eq!(view.ranges.len(), 1);
    let (start, end, count, _) = &view.ranges[0];
    assert_eq!(
        (start.as_str(), end.as_str(), *count),
        ("m00001", "m00002", 2)
    );
}

#[test]
fn a_compaction_summary_weighs_on_the_estimate_too() {
    let summary = "the story so far ".repeat(1_000);
    let messages = vec![
        user("prompt", 1),
        compaction_summary(&summary, 2),
        user("next prompt", 3),
    ];
    let rows = vec![row(Some("m00001"), 0), row(None, 1), row(Some("m00002"), 2)];
    let view = nudge_view(&context(messages.clone(), rows, Vec::new()), 0);
    assert_eq!(
        view.estimate_tokens,
        crate::session_engine::compaction::estimate_context_tokens(&messages).tokens
    );
    assert_eq!(view.ranges[0].2, 2, "the summary is not addressable");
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
