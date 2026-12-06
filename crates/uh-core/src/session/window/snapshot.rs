//! Live-append folding into the retained window's snapshot.

use uh_types::session::FileEntry;

use super::super::window_cache::Snapshot;
use super::entries::{valid_goal, valid_warning_shown};

pub(in crate::session) fn update_snapshot(snapshot: &mut Snapshot, entry: &FileEntry) {
    if !matches!(
        entry,
        FileEntry::Header { .. }
            | FileEntry::ModelChange { .. }
            | FileEntry::ThinkingLevelChange { .. }
            | FileEntry::ServiceTierChange { .. }
    ) {
        snapshot.non_bootstrap = true;
    }
    if let Some(goal) = valid_goal(entry) {
        snapshot.goal = Some(goal);
    }
    if let Some(todo) = crate::todos::persisted_todo_state(entry) {
        snapshot.todo = Some(todo);
    }
    if let Some(ledger) = crate::ledger::persisted_ledger_state(entry) {
        snapshot.ledger = Some(ledger);
    }
    // A live append of the warning marker folds into the retained window's
    // snapshot the same way, so the sidecar the next reload serves stays
    // current without a re-walk.
    if valid_warning_shown(entry) {
        snapshot.anthropic_warning_shown = true;
    }
    match entry {
        FileEntry::ThinkingLevelChange { payload, .. } => {
            snapshot.thinking.clone_from(&payload.thinking_level);
            snapshot.thinking_present = true;
        }
        FileEntry::ServiceTierChange { payload, .. } => {
            snapshot.tier = payload.service_tier;
            snapshot.tier_present = true;
        }
        FileEntry::ModelChange { payload, .. } => {
            snapshot.model = Some((payload.provider.clone(), payload.model_id.clone()));
        }
        FileEntry::Message { message, .. } => {
            snapshot.message_count += 1;
            if let uh_types::session::AgentMessage::Assistant(message) = message {
                snapshot.model = Some((message.provider.clone(), message.model.clone()));
            }
            if snapshot.first_user.is_none()
                && matches!(message, uh_types::session::AgentMessage::User(_))
            {
                snapshot.first_user = serde_json::to_value(message).ok();
            }
        }
        _ => {}
    }
}

/// Test-only oracle for the retained wire lines. Production no longer keeps
/// a second `Vec<String>` copy of every retained row — the JSONL file is the
/// durable raw copy — so the parity tests derive their expected raw lines
/// from the parsed entries here instead. The header is skipped, matching the
/// old `raw_entries()` contract.
#[cfg(test)]
pub(super) fn test_raw_lines(entries: &[FileEntry]) -> Vec<String> {
    entries
        .iter()
        .skip(1)
        .map(|entry| serde_json::to_string(entry).expect("retained entry serializes"))
        .collect()
}
