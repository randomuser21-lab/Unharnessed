use super::helpers::early_growth_due;
use super::*;
use uh_types::ai::{AssistantMessage, StopReason, TextContent, Usage, UsageCost};

fn test_model(context_window: u64) -> uh_types::ai::Model {
    serde_json::from_value(serde_json::json!({
        "id": "m", "name": "m", "api": "openai-completions", "provider": "test",
        "baseUrl": "http://localhost", "reasoning": false, "input": ["text"],
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": context_window, "maxTokens": 1000
    }))
    .unwrap()
}

fn user(text: &str, timestamp: u64) -> SessionAgentMessage {
    SessionAgentMessage::User(uh_types::ai::UserMessage {
        content: uh_types::ai::UserContent::Text(text.to_string()),
        timestamp,
        rest: serde_json::Map::default(),
    })
}

fn assistant(total: u64, timestamp: u64) -> SessionAgentMessage {
    SessionAgentMessage::Assistant(AssistantMessage {
        content: vec![uh_types::ai::AssistantContentBlock::Text(TextContent {
            text: "ok".to_string(),
            text_signature: None,
            rest: serde_json::Map::default(),
        })],
        api: "openai-completions".to_string(),
        provider: "test".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        usage: Usage {
            input: total,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            total_tokens: total,
            cost: UsageCost::default(),
        },
        stop_reason: StopReason::Stop,
        stop_reason_raw: None,
        error_message: None,
        timestamp,
        rest: serde_json::Map::default(),
    })
}

fn summary(tokens_before: u64, retained: Option<u64>, timestamp: u64) -> SessionAgentMessage {
    SessionAgentMessage::CompactionSummary(uh_types::session::CompactionSummaryMessage {
        summary: "the story so far".to_string(),
        tokens_before,
        retained_message_count: retained,
        custom_instructions: None,
        harness_digest: None,
        harness_state_fingerprint: None,
        timestamp,
    })
}

fn to_loop(rows: &[SessionAgentMessage]) -> Vec<AgentMessage> {
    rows.iter().filter_map(session_message_to_loop).collect()
}

fn settings(enabled: bool) -> compaction::CompactionSettings {
    compaction::CompactionSettings {
        enabled,
        ..Default::default()
    }
}

// Regression: the baseline is the POST-compaction size, not the
// pre-compaction `tokensBefore` peak. Here the peak (90k) is above the
// live context (60k): the old code computed growth = 0 and never fired;
// the fixed code measures growth from the kept tail and fires.
#[test]
fn early_growth_measures_from_post_compaction_not_the_peak() {
    let model = test_model(100_000);
    let rows = vec![
        summary(90_000, Some(1), 1),
        user("kept", 2),
        assistant(60_000, 3),
    ];
    let messages = to_loop(&rows);
    assert!(early_growth_due(&messages, &model, &settings(true)));
}

// The scaled floor: on a 100k window the floor is 45k (not the fixed
// 50k), so a 47k context (never compacted, baseline 0) clears it.
#[test]
fn early_growth_uses_the_scaled_floor_on_small_windows() {
    let model = test_model(100_000);
    let rows = vec![assistant(47_000, 1)];
    let messages = to_loop(&rows);
    assert!(early_growth_due(&messages, &model, &settings(true)));
}

// Below the scaled floor the early arm stays quiet.
#[test]
fn early_growth_quiet_below_the_floor() {
    let model = test_model(100_000);
    let rows = vec![assistant(44_000, 1)];
    let messages = to_loop(&rows);
    assert!(!early_growth_due(&messages, &model, &settings(true)));
}

// The early arm respects settings.enabled like the threshold arm.
#[test]
fn early_growth_respects_disabled_settings() {
    let model = test_model(100_000);
    let rows = vec![
        summary(90_000, Some(1), 1),
        user("kept", 2),
        assistant(60_000, 3),
    ];
    let messages = to_loop(&rows);
    assert!(!early_growth_due(&messages, &model, &settings(false)));
}
