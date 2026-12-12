//! The cut-point search over session entries (TS `findCutPoints` /
//! `findCutPoint`): which entry index a compaction keeps from.

use uh_types::session::{AgentMessage, FileEntry};

use super::tokens::estimate_tokens;

/// Valid cut point indices: user/assistant/custom/compaction-summary
/// messages plus `custom_message` entries. Never tool results.
pub(super) fn find_valid_cut_points(
    entries: &[FileEntry],
    start_index: usize,
    end_index: usize,
) -> Vec<usize> {
    let mut cut_points = Vec::new();
    for (i, entry) in entries
        .iter()
        .enumerate()
        .take(end_index.min(entries.len()))
        .skip(start_index)
    {
        match entry {
            FileEntry::Message { message, .. } => match message {
                AgentMessage::User(_)
                | AgentMessage::Assistant(_)
                | AgentMessage::Custom(_)
                | AgentMessage::BashExecution(_)
                | AgentMessage::CompactionSummary(_) => cut_points.push(i),
                AgentMessage::ToolResult(_) => {}
            },
            FileEntry::CustomMessage { .. } => cut_points.push(i),
            _ => {}
        }
    }
    cut_points
}

/// The user/bashExecution message (or custom message) starting the turn
/// containing `entry_index`; None when no turn start exists before it.
fn find_turn_start_index(
    entries: &[FileEntry],
    entry_index: usize,
    start_index: usize,
) -> Option<usize> {
    for i in (start_index..=entry_index).rev() {
        let entry = &entries[i];
        match entry {
            FileEntry::CustomMessage { .. }
            | FileEntry::Message {
                message: AgentMessage::User(_) | AgentMessage::BashExecution(_),
                ..
            } => return Some(i),
            _ => {}
        }
    }
    None
}

/// The chosen cut point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CutPointResult {
    pub first_kept_entry_index: usize,
    /// Turn start when splitting mid-turn (None otherwise).
    pub turn_start_index: Option<usize>,
    pub is_split_turn: bool,
    /// The cut had no valid cut point: nothing can be summarized, so the
    /// caller must skip instead of committing a no-op compaction that keeps
    /// the whole tail (the audit's empty-cut repro).
    pub is_empty_cut: bool,
}

/// The latest valid cut point at or before `max_index` (inclusive), with the
/// same turn-start / split-turn classification [`find_cut_point`] applies.
///
/// This is the re-anchor the fold journal asks for
/// ([`crate::session::blocks_stranded_by_cut`]): a cut moved *back* to a row
/// that keeps an active block whole is still a legal cut point, so it must be
/// classified exactly like the primary search's result (a non-split turn when
/// it lands on a user row).
#[must_use]
pub fn cut_point_at_or_before(
    entries: &[FileEntry],
    start_index: usize,
    max_index: usize,
) -> Option<CutPointResult> {
    let cut_points = find_valid_cut_points(entries, start_index, max_index.saturating_add(1));
    let cut_index = *cut_points.last()?;
    let is_user_message = matches!(
        &entries[cut_index],
        FileEntry::Message {
            message: AgentMessage::User(_),
            ..
        }
    );
    let turn_start_index = if is_user_message {
        None
    } else {
        find_turn_start_index(entries, cut_index, start_index)
    };
    Some(CutPointResult {
        first_kept_entry_index: cut_index,
        is_split_turn: !is_user_message && turn_start_index.is_some(),
        turn_start_index,
        is_empty_cut: false,
    })
}

/// Find the cut point keeping approximately `keep_recent_tokens`.
#[must_use]
pub fn find_cut_point(
    entries: &[FileEntry],
    start_index: usize,
    end_index: usize,
    keep_recent_tokens: u64,
) -> CutPointResult {
    let cut_points = find_valid_cut_points(entries, start_index, end_index);
    if cut_points.is_empty() {
        return CutPointResult {
            first_kept_entry_index: start_index,
            turn_start_index: None,
            is_split_turn: false,
            is_empty_cut: true,
        };
    }
    let mut accumulated = 0u64;
    let mut cut_index = cut_points[0];
    for (i, entry) in entries
        .iter()
        .enumerate()
        .take(end_index.min(entries.len()))
        .skip(start_index)
        .rev()
    {
        let FileEntry::Message { message, .. } = entry else {
            continue;
        };
        accumulated = accumulated.saturating_add(estimate_tokens(message));
        if accumulated >= keep_recent_tokens {
            cut_index = cut_points
                .get(cut_points.len().saturating_sub(1))
                .copied()
                .unwrap_or(cut_index);
            for &point in &cut_points {
                if point >= i {
                    cut_index = point;
                    break;
                }
            }
            break;
        }
    }
    // Walk back over non-message entries that sit *before* the cut: a
    // custom-message row (an injected goal turn) belongs with its reply,
    // so the cut must not land on the reply alone. Testing the entry
    // before the cut pulls the boundary back to the whole-turn start.
    while cut_index > start_index {
        match &entries[cut_index - 1] {
            FileEntry::Compaction { .. } | FileEntry::Message { .. } => break,
            _ => cut_index -= 1,
        }
    }
    let is_user_message = matches!(
        &entries[cut_index],
        FileEntry::Message {
            message: AgentMessage::User(_),
            ..
        }
    );
    let turn_start_index = if is_user_message {
        None
    } else {
        find_turn_start_index(entries, cut_index, start_index)
    };
    CutPointResult {
        first_kept_entry_index: cut_index,
        is_split_turn: !is_user_message && turn_start_index.is_some(),
        turn_start_index,
        is_empty_cut: false,
    }
}
