//! Row predicates and folds over session entries.

use std::collections::HashMap;

use uh_types::session::FileEntry;

use super::older_path::{OlderPathUsage, WindowStats};

/// The wire `type` tag of `entry` (the `kind` the walk matches on). Known
/// variants return their canonical `snake_case` tag; an `Unknown` row returns
/// its preserved `type` (empty when the row carried none).
pub(super) fn entry_kind(entry: &FileEntry) -> &str {
    match entry {
        FileEntry::Header { .. } => "session",
        FileEntry::Message { .. } => "message",
        FileEntry::ThinkingLevelChange { .. } => "thinking_level_change",
        FileEntry::ServiceTierChange { .. } => "service_tier_change",
        FileEntry::ModelChange { .. } => "model_change",
        FileEntry::Compaction { .. } => "compaction",
        FileEntry::Custom { .. } => "custom",
        FileEntry::ChildUsageAttributed { .. } => "child_usage_attributed",
        FileEntry::Label { .. } => "label",
        FileEntry::SessionInfo { .. } => "session_info",
        FileEntry::SessionState { .. } => "session_state",
        FileEntry::GitState { .. } => "git_state",
        FileEntry::CustomMessage { .. } => "custom_message",
        FileEntry::Unknown { rest } => rest
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(""),
    }
}

/// Whether `entry` is a `message` row whose role is `user`.
pub(super) fn entry_message_is_user(entry: &FileEntry) -> bool {
    match entry {
        FileEntry::Message { message, .. } => {
            matches!(message, uh_types::session::AgentMessage::User(_))
        }
        FileEntry::Unknown { rest } => {
            rest.get("type").and_then(serde_json::Value::as_str) == Some("message")
                && rest
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(serde_json::Value::as_str)
                    == Some("user")
        }
        _ => false,
    }
}

/// The `(provider, model)` of an assistant `message` row, if this is one
/// carrying both. A typed assistant always has them; a row that degraded to
/// `Unknown` (an older assistant without the now-required `api`) is read
/// leniently from its preserved JSON, matching the previous `Envelope`.
pub(super) fn entry_assistant_model(entry: &FileEntry) -> Option<(String, String)> {
    match entry {
        FileEntry::Message {
            message: uh_types::session::AgentMessage::Assistant(assistant),
            ..
        } => Some((assistant.provider.clone(), assistant.model.clone())),
        FileEntry::Unknown { rest } => {
            if rest.get("type").and_then(serde_json::Value::as_str) != Some("message") {
                return None;
            }
            let message = rest.get("message")?;
            if message.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                return None;
            }
            let provider = message.get("provider")?.as_str()?;
            let model = message.get("model")?.as_str()?;
            Some((provider.to_owned(), model.to_owned()))
        }
        _ => None,
    }
}

/// Fold one older-path `message` row into the whole-branch stats (and record
/// an assistant's raw usage for the later attribution fold). Typed rows take
/// the direct path; a row that degraded to `Unknown` is read leniently from
/// its preserved JSON, matching the previous `Envelope` (no re-parse).
pub(super) fn fold_older_message(
    entry: &FileEntry,
    id: &str,
    stats: &mut WindowStats,
    older_usage: &mut Vec<(String, OlderPathUsage)>,
) {
    match entry {
        FileEntry::Message { message, .. } => {
            stats.total_messages += 1;
            match message {
                uh_types::session::AgentMessage::User(_) => stats.user_messages += 1,
                uh_types::session::AgentMessage::ToolResult(_) => stats.tool_results += 1,
                uh_types::session::AgentMessage::Assistant(assistant) => {
                    stats.assistant_messages += 1;
                    stats.tool_calls += assistant
                        .content
                        .iter()
                        .filter(|block| {
                            matches!(block, uh_types::ai::AssistantContentBlock::ToolCall(_))
                        })
                        .count() as u64;
                    older_usage.push((
                        id.to_owned(),
                        OlderPathUsage::from_usage_struct(&assistant.usage),
                    ));
                }
                _ => {}
            }
        }
        FileEntry::Unknown { rest } => {
            if rest.get("type").and_then(serde_json::Value::as_str) != Some("message") {
                return;
            }
            let Some(message) = rest.get("message") else {
                return;
            };
            stats.total_messages += 1;
            match message.get("role").and_then(serde_json::Value::as_str) {
                Some("user") => stats.user_messages += 1,
                Some("toolResult") => stats.tool_results += 1,
                Some("assistant") => {
                    stats.assistant_messages += 1;
                    if let Some(blocks) =
                        message.get("content").and_then(serde_json::Value::as_array)
                    {
                        stats.tool_calls += blocks
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(serde_json::Value::as_str)
                                    == Some("toolCall")
                            })
                            .count() as u64;
                    }
                    let usage = message
                        .get("usage")
                        .map(OlderPathUsage::from_usage)
                        .unwrap_or_default();
                    older_usage.push((id.to_owned(), usage));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// The `customType` of a `custom` row, if this is one.
pub(super) fn entry_custom_type(entry: &FileEntry) -> Option<&str> {
    match entry {
        FileEntry::Custom { payload, .. } => Some(payload.custom_type.as_str()),
        _ => None,
    }
}

/// Whether `entry` is the session's Anthropic subscription warning shown
/// marker (the once-per-lifecycle gate's persisted row,
/// [`crate::session::ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE`] with
/// `data.shown == true`).
pub(super) fn valid_warning_shown(entry: &FileEntry) -> bool {
    let FileEntry::Custom { payload, .. } = entry else {
        return false;
    };
    payload.custom_type == crate::session::ANTHROPIC_WARNING_SHOWN_CUSTOM_TYPE
        && payload
            .data
            .as_ref()
            .and_then(|data| data.get("shown"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
}

pub(super) fn valid_goal(entry: &FileEntry) -> Option<crate::goals::GoalState> {
    let FileEntry::Custom { payload, .. } = entry else {
        return None;
    };
    let data = payload.data.as_ref()?;
    if payload.custom_type != crate::goals::GOAL_STATE_CUSTOM_TYPE
        || !crate::goals::is_persisted_goal_state(data)
    {
        return None;
    }
    serde_json::from_value(data.clone())
        .ok()
        .map(crate::goals::normalize_goal_state)
}

/// Fold `child_usage_attributed` aggregates into their target assistant rows.
/// An id -> row index is built once, so the fold is O(m + e) instead of
/// O(m * e): every attribution used to rescan every entry. Later rows win,
/// which is the file-order fold the previous nested loop produced.
pub(super) fn apply_attributions(entries: &mut [FileEntry], metadata: &[String]) {
    let index: HashMap<String, usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(position, entry)| entry.id().map(|id| (id.to_owned(), position)))
        .collect();
    for row in metadata {
        let Ok(FileEntry::ChildUsageAttributed { payload, .. }) = serde_json::from_str(row) else {
            continue;
        };
        if let Some(&position) = index.get(&payload.target_id) {
            if let FileEntry::Message {
                message: uh_types::session::AgentMessage::Assistant(message),
                ..
            } = &mut entries[position]
            {
                message.usage = payload.aggregate_usage;
            }
        }
    }
}
