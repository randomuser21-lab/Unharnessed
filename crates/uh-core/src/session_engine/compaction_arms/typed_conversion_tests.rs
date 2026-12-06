use super::helpers::session_message_to_loop_typed;
use super::*;

fn row(value: serde_json::Value) -> SessionAgentMessage {
    serde_json::from_value(value).expect("wire row")
}

/// The typed session -> loop conversion must produce exactly the row the
/// shared JSON round-trip produced: the live-context rebuild swaps the
/// round-trip for the typed path, and a row the two disagree on would
/// change what the next request carries.
#[test]
fn typed_matches_the_json_round_trip() {
    let rows = vec![
        row(serde_json::json!({ "role": "user", "content": "hi", "timestamp": 1 })),
        row(
            serde_json::json!({ "role": "user", "content": [{ "type": "text", "text": "hi" }], "timestamp": 2 }),
        ),
        row(
            serde_json::json!({ "role": "assistant", "content": [{ "type": "text", "text": "yo" }], "api": "openai-completions", "provider": "p", "model": "m", "usage": { "input": 1, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 3, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } }, "stopReason": "stop", "timestamp": 3 }),
        ),
        row(
            serde_json::json!({ "role": "assistant", "content": [{ "type": "toolCall", "id": "c1", "name": "bash", "arguments": { "command": "ls" } }], "api": "openai-completions", "provider": "p", "model": "m", "usage": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0, "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 } }, "stopReason": "toolUse", "timestamp": 4 }),
        ),
        row(
            serde_json::json!({ "role": "toolResult", "toolCallId": "c1", "toolName": "bash", "content": [{ "type": "text", "text": "out" }], "isError": false, "timestamp": 5 }),
        ),
        row(
            serde_json::json!({ "role": "bashExecution", "command": "ls", "output": "out", "cancelled": false, "truncated": false, "timestamp": 6 }),
        ),
        row(
            serde_json::json!({ "role": "custom", "customType": "goal_context", "content": "ctx", "display": false, "timestamp": 7 }),
        ),
        row(
            serde_json::json!({ "role": "compactionSummary", "summary": "s", "tokensBefore": 10, "timestamp": 8 }),
        ),
    ];
    for row in rows {
        let typed = session_message_to_loop_typed(row.clone());
        let json = session_message_to_loop(&row);
        assert_eq!(typed, json, "row {row:?}");
    }
}
