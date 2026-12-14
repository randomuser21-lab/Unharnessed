//! The compaction unit battery (moved with its concern): the token estimate,
//! the threshold arithmetic, the due guards and the cut-point search.

use super::cut_points::find_valid_cut_points;
use super::*;
use uh_types::session::{AgentMessage, EntryBase, FileEntry};

fn message_entry(id: &str, parent: &str, message: AgentMessage) -> FileEntry {
    FileEntry::Message {
        message,
        base: EntryBase {
            id: Some(id.to_string()),
            parent_id: Some(parent.to_string()),
            timestamp: Some("2024-01-01T00:00:00.000Z".to_string()),
            seq: None,
            rest: serde_json::Map::default(),
        },
    }
}

fn user_entry(id: &str, parent: &str, text: &str) -> FileEntry {
    message_entry(
        id,
        parent,
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(text.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        }),
    )
}

fn assistant_entry(id: &str, parent: &str) -> FileEntry {
    message_entry(
        id,
        parent,
        AgentMessage::Assistant(uh_types::ai::AssistantMessage {
            content: vec![uh_types::ai::AssistantContentBlock::Text(
                uh_types::ai::TextContent {
                    text: "ok".to_string(),
                    text_signature: None,
                    rest: serde_json::Map::default(),
                },
            )],
            api: "openai-completions".to_string(),
            provider: "p".to_string(),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            usage: uh_types::ai::Usage {
                input: 100,
                output: 50,
                cache_read: 0,
                cache_write: 0,
                total_tokens: 150,
                cost: uh_types::ai::UsageCost::default(),
            },
            stop_reason: uh_types::ai::StopReason::Stop,
            stop_reason_raw: None,
            error_message: None,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }),
    )
}

fn user_message(text: &str, timestamp: u64) -> AgentMessage {
    AgentMessage::User(uh_types::ai::UserMessage {
        content: uh_types::ai::UserContent::Text(text.to_string()),
        timestamp,
        rest: serde_json::Map::default(),
    })
}

fn assistant_message(usage_total: u64, timestamp: u64) -> AgentMessage {
    AgentMessage::Assistant(uh_types::ai::AssistantMessage {
        content: vec![uh_types::ai::AssistantContentBlock::Text(
            uh_types::ai::TextContent {
                text: "ok".to_string(),
                text_signature: None,
                rest: serde_json::Map::default(),
            },
        )],
        api: "openai-completions".to_string(),
        provider: "p".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: uh_types::ai::Usage {
            input: usage_total,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: usage_total,
            cost: uh_types::ai::UsageCost::default(),
        },
        stop_reason: uh_types::ai::StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp,
        rest: serde_json::Map::default(),
    })
}

fn compaction_summary(timestamp: u64) -> AgentMessage {
    AgentMessage::CompactionSummary(uh_types::session::CompactionSummaryMessage {
        summary: "the story so far".to_string(),
        tokens_before: 100,
        retained_message_count: None,
        custom_instructions: None,
        timestamp,
        harness_digest: None,
        harness_state_fingerprint: None,
    })
}

#[test]
fn estimate_context_tokens_anchors_on_the_last_valid_usage() {
    // The last valid assistant usage anchors the estimate; messages
    // after it add their chars/4 estimates (TS estimateContextTokens).
    let messages = vec![
        user_message("turn one", 1),
        assistant_message(1_000, 2),
        user_message("12345678", 3), // 8 chars -> 2 trailing tokens
    ];
    let estimate = estimate_context_tokens(&messages);
    assert_eq!(estimate.last_usage_index, Some(1));
    assert_eq!(estimate.tokens, 1_002);
    // No valid usage: everything falls back to the chars/4 heuristic.
    let messages = vec![user_message("12345678", 1)];
    let estimate = estimate_context_tokens(&messages);
    assert_eq!(estimate.last_usage_index, None);
    assert_eq!(estimate.tokens, 2);
}

fn fold_line_message(block: &str, timestamp: u64) -> AgentMessage {
    AgentMessage::Custom(uh_types::session::CustomMessage {
        custom_type: crate::context::CONTEXT_FOLD.to_string(),
        content: uh_types::ai::UserContent::Text(format!(
            "<context-fold {block} m00001>\n\n<context-fold-summary>\nfolded summary\n</context-fold-summary>"
        )),
        display: false,
        details: None,
        timestamp,
        rest: serde_json::Map::default(),
    })
}

/// Fold-after-anchor savings are subtracted PER fold line after the
/// anchor, never for fold lines at/before it (the old band-aid subtracted
/// every block's saving when the LAST fold line was after the anchor,
/// double-counting pre-anchor folds).
#[test]
fn fold_savings_apply_only_after_the_anchor() {
    let pre = fold_line_message("b1", 1);
    let post = fold_line_message("b2", 3);
    let messages = vec![
        pre.clone(),
        assistant_message(10_000, 2),
        post.clone(),
        user_message("12345678", 4),
    ];
    let masked = vec![("b1".to_string(), 4_000u64), ("b2".to_string(), 6_000u64)];
    let base = estimate_context_tokens(&messages).tokens;
    let corrected = estimate_tokens_with_fold_savings(&messages, &masked).tokens;
    let post_line = estimate_tokens(&post);
    assert_eq!(corrected, base.saturating_sub(6_000u64.saturating_sub(post_line)));
    // The pre-anchor fold (b1, 4000) must NOT be subtracted again.
    assert!(corrected > base.saturating_sub(10_000));
    // No anchor: the estimate is the served sum, nothing subtracted.
    let no_anchor = vec![post.clone(), user_message("12345678", 4)];
    assert_eq!(
        estimate_tokens_with_fold_savings(&no_anchor, &masked).tokens,
        estimate_context_tokens(&no_anchor).tokens
    );
    let _ = pre;
}

/// The threshold arm sees the fold-corrected size: a context a fold just
/// brought from ~120k to ~60k must not re-trigger a base compaction.
#[test]
fn threshold_due_uses_fold_savings_after_the_anchor() {
    let messages = vec![
        assistant_message(120_000, 2),
        fold_line_message("b2", 3),
        user_message("12345678", 4),
    ];
    let masked = vec![("b2".to_string(), 60_000u64)];
    let settings = CompactionSettings::default();
    assert!(threshold_compaction_due(&messages, 128_000, 0, &settings));
    assert!(!threshold_compaction_due_with_fold_savings(
        &messages, &masked, 128_000, 0, &settings
    ));
}

/// A persisted `retained_message_count` of u64::MAX saturates at the
/// message count instead of overflowing into a panicking slice.
#[test]
fn post_compaction_tokens_saturates_a_huge_retained_count() {
    let summary = AgentMessage::CompactionSummary(uh_types::session::CompactionSummaryMessage {
        summary: "s".to_string(),
        tokens_before: 0,
        retained_message_count: Some(u64::MAX),
        custom_instructions: None,
        timestamp: 1,
        harness_digest: None,
        harness_state_fingerprint: None,
    });
    let messages = vec![summary.clone(), user_message("12345678", 2)];
    let expected = estimate_tokens(&summary) + estimate_tokens(&messages[1]);
    assert_eq!(post_compaction_tokens(&messages), Some(expected));
}

/// Persisted usage values are untrusted u64s: anchor + trailing saturates
/// at u64::MAX instead of wrapping to a tiny estimate (or panicking).
#[test]
fn estimate_context_tokens_saturates_on_huge_usage() {
    let messages = vec![
        assistant_message(u64::MAX, 1),
        user_message("12345678", 2),
    ];
    assert_eq!(estimate_context_tokens(&messages).tokens, u64::MAX);
}

#[test]
fn threshold_crosses_the_reserve_headroom() {
    // The f14 battery shape: 126_010 tokens on a 128k window with a
    // 127_500 reserve leaves a 500-token combined ceiling (a model
    // declaring no output budget) — the crossing fires.
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 127_500,
        keep_recent_tokens: 10,
    };
    let messages = vec![
        user_message("f14 auto seed turn", 1),
        assistant_message(110, 2),
        user_message("f14 threshold crossing turn", 3),
        assistant_message(126_010, 4),
    ];
    assert!(threshold_compaction_due(&messages, 128_000, 0, &settings));
    // Below the headroom nothing fires (the seed turn's default usage).
    let messages = vec![
        user_message("f14 auto seed turn", 1),
        assistant_message(110, 2),
    ];
    assert!(!threshold_compaction_due(&messages, 128_000, 0, &settings));
    // Disabled settings and unknown windows never compact.
    let disabled = CompactionSettings {
        enabled: false,
        reserve_tokens: 127_500,
        keep_recent_tokens: 10,
    };
    assert!(!threshold_compaction_due(&messages, 128_000, 0, &disabled));
    assert!(!threshold_compaction_due(&messages, 0, 0, &settings));
}

#[test]
fn threshold_fires_before_a_combined_limit_overflow() {
    // The live 400 shape: 1_017_457 input tokens under the old trigger
    // (window - reserve = 1_032_192) but over the combined ceiling once
    // the 32_000 requested output no longer fits — the new trigger
    // fires first.
    let settings = CompactionSettings::default();
    let messages = vec![
        user_message("live session turn", 1),
        assistant_message(1_017_457, 2),
    ];
    assert!(threshold_compaction_due(
        &messages, 1_048_576, 32_000, &settings
    ));
    // Below both ceilings (the old reserve line at 1_032_192 included)
    // nothing fires.
    let messages = vec![
        user_message("live session turn", 1),
        assistant_message(990_000, 2),
    ];
    assert!(!threshold_compaction_due(
        &messages, 1_048_576, 32_000, &settings
    ));
    // A 64k output budget pushes the combined ceiling below the
    // percentage one (1_048_576 - 65_536 - 16_384 = 966_656): 970_000
    // fires on the combined ceiling alone — under the old reserve line
    // AND under 95% of the window.
    let messages = vec![
        user_message("live session turn", 1),
        assistant_message(970_000, 2),
    ];
    assert!(threshold_compaction_due(
        &messages, 1_048_576, 65_536, &settings
    ));
    assert!(!threshold_compaction_due(
        &messages, 1_048_576, 0, &settings
    ));
}

#[test]
fn threshold_percentage_ceiling_guards_large_windows() {
    // Past 95% of a large window the percentage ceiling fires before
    // the combined ceiling (1_048_576 * 0.95 = 996_147).
    let settings = CompactionSettings::default();
    assert!(should_compact(996_148, 1_048_576, 32_000, &settings));
    assert!(!should_compact(996_000, 1_048_576, 32_000, &settings));
}

#[test]
fn threshold_combined_ceiling_guards_small_windows() {
    // A 128k window with a 32k output budget: pure 95% (124_518) would
    // under-reserve — the combined ceiling (131_072 - 32_768 - 16_384
    // = 81_920) comes first.
    let settings = CompactionSettings::default();
    assert_eq!(compaction_threshold(131_072, 32_768, &settings), 81_920);
    assert!(should_compact(82_000, 131_072, 32_768, &settings));
    assert!(!should_compact(81_000, 131_072, 32_768, &settings));
}

#[test]
fn threshold_headroom_floor_covers_estimate_error() {
    // A tiny reserve still keeps the 4_096 estimate-error floor:
    // 131_072 - 32_768 - 4_096 = 94_208 < the 95% ceiling.
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 1,
        keep_recent_tokens: 10,
    };
    assert_eq!(compaction_threshold(131_072, 32_768, &settings), 94_208);
    // A window that cannot fit the requested output plus headroom
    // (128_000 - 124_000 - 16_384 saturates to 0) falls back to the
    // percentage ceiling (121_600) instead of disabling the trigger.
    assert_eq!(
        compaction_threshold(128_000, 124_000, &CompactionSettings::default()),
        121_600
    );
    assert!(should_compact(
        126_000,
        128_000,
        124_000,
        &CompactionSettings::default()
    ));
}

#[test]
fn threshold_degenerate_window_keeps_a_positive_ceiling() {
    // The bug: window <= max_output + headroom saturated the combined
    // ceiling to 0, so the threshold was 0 and `should_compact` could
    // never fire. The percentage ceiling must carry it instead.
    let settings = CompactionSettings::default();
    assert_eq!(compaction_threshold(32_768, 32_768, &settings), 31_129);
    assert!(should_compact(32_000, 32_768, 32_768, &settings));
    assert!(!should_compact(31_000, 32_768, 32_768, &settings));
    // An unknown window (0) uses DEFAULT_CONTEXT_WINDOW, not a 0
    // threshold: 131_072 * 0.95 = 124_518 (the combined ceiling is
    // 131_072 - 32_768 - 16_384 = 81_920, which comes first).
    assert_eq!(compaction_threshold(0, 32_768, &settings), 81_920);
    assert!(should_compact(82_000, 0, 32_768, &settings));
    assert!(!should_compact(81_000, 0, 32_768, &settings));
}

#[test]
fn stale_pre_compaction_usage_never_retriggers() {
    // After a compaction the retained tail still carries its
    // pre-compaction usage; the newer compaction boundary guards it.
    let settings = CompactionSettings {
        enabled: true,
        reserve_tokens: 127_500,
        keep_recent_tokens: 10,
    };
    let messages = vec![
        compaction_summary(10),
        user_message("kept turn", 5),
        assistant_message(126_010, 6),
    ];
    assert!(!threshold_compaction_due(&messages, 128_000, 0, &settings));
    // A post-compaction usage crossing still fires.
    let messages = vec![
        compaction_summary(10),
        user_message("new turn", 11),
        assistant_message(126_010, 12),
    ];
    assert!(threshold_compaction_due(&messages, 128_000, 0, &settings));
}

#[test]
fn token_estimation() {
    let user = AgentMessage::User(uh_types::ai::UserMessage {
        content: uh_types::ai::UserContent::Text("12345678".to_string()), // 8 chars -> 2 tokens
        timestamp: 0,
        rest: serde_json::Map::default(),
    });
    assert_eq!(estimate_tokens(&user), 2);
    // CJK counts 1:1 and the Latin remainder keeps chars/4
    // (reference `kernel/src/tokenize.ts:6-16`): eight ideographs are eight
    // tokens, not two, or the nudge bands arrive four times too late.
    let text = |body: &str| {
        AgentMessage::User(uh_types::ai::UserMessage {
            content: uh_types::ai::UserContent::Text(body.to_string()),
            timestamp: 0,
            rest: serde_json::Map::default(),
        })
    };
    assert_eq!(estimate_tokens(&text("圧縮圧縮圧縮圧縮")), 8);
    assert_eq!(estimate_tokens(&text("あいうえお")), 5);
    assert_eq!(estimate_tokens(&text("한국어")), 3);
    // Mixed: one CJK char plus three Latin chars (1 + ceil(3/4) = 2).
    assert_eq!(estimate_tokens(&text("abc中")), 2);
    // Pure Latin is unchanged: 8 chars -> 2, 1 char -> 1 (ceiling).
    assert_eq!(estimate_tokens(&text("abcdefgh")), 2);
    assert_eq!(estimate_tokens(&text("a")), 1);
    assert_eq!(estimate_tokens(&text("")), 0);
    // Usage math: totalTokens wins.
    let usage = uh_types::ai::Usage {
        input: 10,
        output: 5,
        cache_read: 1,
        cache_write: 1,
        total_tokens: 100,
        cost: uh_types::ai::UsageCost::default(),
    };
    assert_eq!(calculate_context_tokens(&usage), 100);
}

#[test]
fn should_compact_threshold() {
    let settings = CompactionSettings::default();
    // No output budget: the default reserve headroom decides.
    assert!(should_compact(120_000, 128_000, 0, &settings)); // > 128k - 16k
    assert!(!should_compact(100_000, 128_000, 0, &settings));
    let disabled = CompactionSettings {
        enabled: false,
        ..settings
    };
    assert!(!should_compact(200_000, 128_000, 0, &disabled));
    assert!(!should_compact(1, 0, 0, &settings));
}

#[test]
fn cut_points_never_tool_results() {
    let entries = vec![
        user_entry("u1", "root", "hello there"),
        assistant_entry("a1", "u1"),
        message_entry(
            "t1",
            "a1",
            AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
                tool_call_id: "c".to_string(),
                tool_name: "bash".to_string(),
                content: vec![uh_types::ai::UserContentBlock::Text(
                    uh_types::ai::TextContent {
                        text: "result".to_string(),
                        text_signature: None,
                        rest: serde_json::Map::default(),
                    },
                )],
                details: None,
                is_error: false,
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
        ),
    ];
    let points = find_valid_cut_points(&entries, 0, 3);
    assert_eq!(points, vec![0, 1]); // no tool result
}

#[test]
fn cut_point_keeps_recent_tokens() {
    // Several turns; a large keep budget keeps everything from the first turn.
    let entries = vec![
        user_entry("u1", "root", "turn one"),
        assistant_entry("a1", "u1"),
        user_entry("u2", "a1", "turn two"),
        assistant_entry("a2", "u2"),
        user_entry("u3", "a2", "turn three"),
    ];
    let keep_all = find_cut_point(&entries, 0, 5, 10_000);
    assert_eq!(keep_all.first_kept_entry_index, 0);
    assert!(!keep_all.is_split_turn);
    // A tiny budget keeps from the last cut point that crosses it —
    // here the final user message itself.
    let keep_little = find_cut_point(&entries, 0, 5, 1);
    assert!(keep_little.first_kept_entry_index > 0);
    assert!(!keep_little.is_split_turn);

    // An assistant-final session cuts mid-turn: the split needs a turn
    // start prefix summary.
    let assistant_final = vec![
        user_entry("u1", "root", "turn one"),
        assistant_entry("a1", "u1"),
        user_entry("u2", "a1", "turn two"),
        assistant_entry("a2", "u2"),
    ];
    let keep_small = find_cut_point(&assistant_final, 0, 4, 1);
    assert!(keep_small.is_split_turn);
    assert_eq!(keep_small.turn_start_index, Some(2));
}

/// The retained tail must never start on a tool result whose paired
/// call is about to be summarized (the audit's orphan-ToolResult
/// repro: `[u1, a1(tool call), tr1, u2]` with a one-token keep budget).
#[test]
fn cut_point_never_retains_an_orphan_tool_result() {
    let entries = vec![
        user_entry("u1", "root", "turn one"),
        assistant_entry("a1", "u1"),
        message_entry(
            "tr1",
            "a1",
            AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
                tool_call_id: "c".to_string(),
                tool_name: "bash".to_string(),
                content: vec![uh_types::ai::UserContentBlock::Text(
                    uh_types::ai::TextContent {
                        text: "result".to_string(),
                        text_signature: None,
                        rest: serde_json::Map::default(),
                    },
                )],
                details: None,
                is_error: false,
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
        ),
        user_entry("u2", "tr1", "t"),
    ];
    let cut = find_cut_point(&entries, 0, 4, 1);
    assert_eq!(cut.first_kept_entry_index, 3);
    assert!(!cut.is_split_turn);
}

/// Images in a user message score the same 4,800 chars as in the
/// custom-message and tool-result arms (1,200 tokens after chars/4).
#[test]
fn estimate_tokens_scores_user_images() {
    let user = AgentMessage::User(uh_types::ai::UserMessage {
        content: uh_types::ai::UserContent::Blocks(vec![uh_types::ai::UserContentBlock::Image(
            uh_types::ai::ImageContent {
                data: String::new(),
                mime_type: "image/png".to_string(),
                rest: serde_json::Map::default(),
            },
        )]),
        timestamp: 0,
        rest: serde_json::Map::default(),
    });
    assert_eq!(estimate_tokens(&user), 1_200);
}

#[test]
fn summarization_prompt_shapes() {
    let initial = build_summarization_prompt(None, None);
    assert!(initial.contains("Create a structured context checkpoint summary"));
    assert!(initial.contains("the Python kernel keeps running"));
    let update = build_summarization_prompt(None, Some("old summary"));
    assert!(update.contains("NEW conversation messages to incorporate"));
    let custom = build_summarization_prompt(Some("focus on tests"), None);
    assert!(custom.contains("<user-instructions>\nThe user provided these instructions"));
    assert!(custom.contains("focus on tests"));
}

#[test]
fn last_assistant_usage_skips_aborted() {
    let entries = vec![
        assistant_entry("a1", "root"),
        message_entry(
            "a2",
            "a1",
            AgentMessage::Assistant(uh_types::ai::AssistantMessage {
                content: vec![],
                api: "openai-completions".to_string(),
                provider: "p".to_string(),
                model: "m".to_string(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                usage: uh_types::ai::Usage {
                    input: 1,
                    output: 1,
                    cache_read: 0,
                    cache_write: 0,
                    total_tokens: 2,
                    cost: uh_types::ai::UsageCost::default(),
                },
                stop_reason: uh_types::ai::StopReason::Aborted,
                stop_reason_raw: None,
                error_message: None,
                timestamp: 0,
                rest: serde_json::Map::default(),
            }),
        ),
    ];
    let usage = get_last_assistant_usage(&entries).unwrap();
    assert_eq!(usage.total_tokens, 150);
}

fn summary_with_retained(
    tokens_before: u64,
    retained: Option<u64>,
    timestamp: u64,
) -> AgentMessage {
    AgentMessage::CompactionSummary(uh_types::session::CompactionSummaryMessage {
        summary: "the story so far".to_string(),
        tokens_before,
        retained_message_count: retained,
        custom_instructions: None,
        harness_digest: None,
        harness_state_fingerprint: None,
        timestamp,
    })
}

#[test]
fn compact_growth_floor_scales_down_on_small_windows() {
    // Large window: the fixed 50k floor stands (0.45 * 1M = 450k).
    assert_eq!(compact_growth_floor(1_000_000), COMPACT_GROWTH_FLOOR_TOKENS);
    // 128k window: 0.45 * 128k = 57.6k > 50k, so the fixed floor still fits.
    assert_eq!(compact_growth_floor(128_000), COMPACT_GROWTH_FLOOR_TOKENS);
    // 100k window: 0.45 * 100k = 45k < 50k -> scaled down to 45k.
    assert_eq!(compact_growth_floor(100_000), 45_000);
    // 64k window: 0.45 * 64k = 28.8k -> 28_800.
    assert_eq!(compact_growth_floor(64_000), 28_800);
    // The floor never exceeds the trigger-ratio ceiling of the window.
    for window in [64_000, 100_000, 128_000, 200_000, 1_000_000] {
        assert!(compact_growth_floor(window) <= (window as f64 * COMPACT_TRIGGER_RATIO) as u64);
    }
}

#[test]
fn post_compaction_tokens_baselines_on_summary_plus_kept_tail() {
    // The kept tail is the `retained_message_count` messages right after
    // the summary; later messages (new turns) are excluded.
    let summary = summary_with_retained(90_000, Some(2), 1);
    let kept_a = user_message("kept a", 2);
    let kept_b = user_message("kept b", 3);
    let later = assistant_message(60_000, 4);
    let messages = vec![summary.clone(), kept_a.clone(), kept_b.clone(), later];
    let expected = estimate_tokens(&summary) + estimate_tokens(&kept_a) + estimate_tokens(&kept_b);
    assert_eq!(post_compaction_tokens(&messages), Some(expected));
    // The pre-compaction peak (tokens_before = 90k) is NOT the baseline.
    assert!(expected < 90_000);
}

#[test]
fn post_compaction_tokens_none_without_a_summary() {
    let messages = vec![user_message("hi", 1), assistant_message(1_000, 2)];
    assert_eq!(post_compaction_tokens(&messages), None);
}

#[test]
fn post_compaction_tokens_without_retained_count_is_the_summary_alone() {
    // Older sessions carry no `retained_message_count`: the baseline is
    // the summary message alone.
    let summary = summary_with_retained(90_000, None, 1);
    let messages = vec![summary.clone(), user_message("kept", 2)];
    assert_eq!(
        post_compaction_tokens(&messages),
        Some(estimate_tokens(&summary))
    );
}
/// An empty cut-point list (only tool results between the boundary and
/// the tip) flags `is_empty_cut`, so the caller skips instead of
/// committing a no-op compaction that keeps the whole tail (the audit's
/// empty-cut repro).
#[test]
fn cut_point_flags_an_empty_cut() {
    let entries = vec![message_entry(
        "tr1",
        "root",
        AgentMessage::ToolResult(uh_types::ai::ToolResultMessage {
            tool_call_id: "c".to_string(),
            tool_name: "bash".to_string(),
            content: vec![],
            details: None,
            is_error: false,
            timestamp: 0,
            rest: serde_json::Map::default(),
        }),
    )];
    let cut = find_cut_point(&entries, 0, 1, 10);
    assert!(cut.is_empty_cut);
    assert_eq!(cut.first_kept_entry_index, 0);

    // A normal session with a real cut point is not flagged.
    let normal = vec![
        user_entry("u1", "root", "turn one"),
        assistant_entry("a1", "u1"),
    ];
    let cut = find_cut_point(&normal, 0, 2, 1);
    assert!(!cut.is_empty_cut);
}
