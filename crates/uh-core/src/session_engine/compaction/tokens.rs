//! The chars/4 token estimate over session messages (TS `estimateTokens`) and
//! the usage-derived context size (TS `calculateContextTokens`).

use uh_types::session::{AgentMessage, FileEntry};

/// Maximum number of characters counted for any single text field.
///
/// The exact safe input size for this estimate is a text field of at most
/// this many chars: longer fields are estimated as if they ended at the
/// cap. That bound is what makes the widening below sound — a `&str` can
/// hold at most `isize::MAX` bytes, so one exact `chars().count()` fits in
/// `u64` on supported targets, but summing many such counts (the original
/// `as u64` casts plus `.sum()`/`+`) could overflow `u64`, panicking with
/// overflow checks on and wrapping to a far-too-small estimate without.
/// Counting stops at the cap (`take`) rather than scanning a huge string
/// to its end, and every accumulation saturates instead of wrapping.
///
/// 16 Mi chars is ~4 Mi tokens at chars/4, far above the context windows
/// compaction compares estimates against, so saturating at the cap cannot
/// change a compaction decision for any input that fits in memory.
const MAX_COUNTED_CHARS: usize = 16 * 1024 * 1024;

/// True for a character the reference counts 1:1 instead of 1/4
/// (`kernel/src/tokenize.ts:11`): CJK unified ideographs, kana, and hangul.
fn is_cjk(ch: char) -> bool {
    matches!(ch as u32, 0x4E00..=0x9FFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

/// Token estimate of one text body: CJK characters count 1:1, everything else
/// `ceil(chars / 4)` (reference `defaultCountTokens`, `tokenize.ts:6-16`).
///
/// The two halves are counted before the division, so a body mixing scripts
/// never rounds its Latin part up per CJK character. Punctuation, digits and
/// symbols in code/JSON stay counted, hence the ceiling on the remainder.
fn estimate_chars(text: &str) -> u64 {
    let mut cjk = 0u64;
    let mut other = 0u64;
    for ch in text.chars().take(MAX_COUNTED_CHARS) {
        if is_cjk(ch) {
            cjk = cjk.saturating_add(1);
        } else {
            other = other.saturating_add(1);
        }
    }
    cjk.saturating_add(div4(other))
}

/// Context tokens from usage: `totalTokens` when present, else the sum.
/// Output counts: the response becomes part of the next prompt.
#[must_use]
pub fn calculate_context_tokens(usage: &uh_types::ai::Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    }
}

pub(super) fn assistant_usage(message: &AgentMessage) -> Option<uh_types::ai::Usage> {
    let AgentMessage::Assistant(assistant) = message else {
        return None;
    };
    match assistant.stop_reason {
        uh_types::ai::StopReason::Aborted | uh_types::ai::StopReason::Error => None,
        _ => Some(assistant.usage),
    }
}

/// Last non-aborted assistant usage from session entries.
#[must_use]
pub fn get_last_assistant_usage(entries: &[FileEntry]) -> Option<uh_types::ai::Usage> {
    for entry in entries.iter().rev() {
        if let FileEntry::Message { message, .. } = entry {
            if let Some(usage) = assistant_usage(message) {
                return Some(usage);
            }
        }
    }
    None
}

/// Chars/4 estimate of a user/custom/tool-result content body: text blocks
/// count their characters, images a flat 4,800 chars (~1,200 tokens), and
/// un-modeled blocks zero (TS sizes only typed blocks).
fn user_content_tokens(content: &uh_types::ai::UserContent) -> u64 {
    match content {
        uh_types::ai::UserContent::Text(text) => estimate_chars(text),
        uh_types::ai::UserContent::Blocks(blocks) => blocks.iter().fold(0u64, |total, block| {
            total.saturating_add(match block {
                uh_types::ai::UserContentBlock::Text(text) => estimate_chars(&text.text),
                uh_types::ai::UserContentBlock::Image(_) => 1_200,
                uh_types::ai::UserContentBlock::Raw(_) => 0,
            })
        }),
    }
}

/// Heuristic token estimate: CJK counts 1:1, everything else chars/4
/// (reference `defaultCountTokens`, `tokenize.ts:6-16`). It remains an
/// APPROXIMATION with no fixed sign for Latin prose and JSON (a token is ~4
/// chars there). It feeds the nudge bands and `acp_status`; the threshold arm
/// keeps its own anchor on the provider's reported usage, which is not this
/// estimate.
#[must_use]
pub fn estimate_tokens(message: &AgentMessage) -> u64 {
    match message {
        AgentMessage::User(user) => user_content_tokens(&user.content),
        AgentMessage::Assistant(assistant) => {
            let mut total = 0u64;
            for block in &assistant.content {
                match block {
                    uh_types::ai::AssistantContentBlock::Text(text) => {
                        total = total.saturating_add(estimate_chars(&text.text));
                    }
                    uh_types::ai::AssistantContentBlock::Thinking(thinking) => {
                        total = total.saturating_add(estimate_chars(&thinking.thinking));
                    }
                    uh_types::ai::AssistantContentBlock::ToolCall(call) => {
                        let arguments = serde_json::to_string(&call.arguments)
                            .map_or(0, |json| estimate_chars(&json));
                        total = total
                            .saturating_add(estimate_chars(&call.name))
                            .saturating_add(arguments);
                    }
                    // Un-modeled block: no estimate beats rejecting the row.
                    uh_types::ai::AssistantContentBlock::Raw(_) => {}
                }
            }
            total
        }
        AgentMessage::Custom(custom) => user_content_tokens(&custom.content),
        AgentMessage::ToolResult(result) => result.content.iter().fold(0u64, |total, block| {
            total.saturating_add(match block {
                uh_types::ai::UserContentBlock::Text(text) => estimate_chars(&text.text),
                uh_types::ai::UserContentBlock::Image(_) => 1_200,
                uh_types::ai::UserContentBlock::Raw(_) => 0,
            })
        }),
        AgentMessage::BashExecution(bash) => {
            estimate_chars(&bash.command).saturating_add(estimate_chars(&bash.output))
        }
        AgentMessage::CompactionSummary(summary) => estimate_chars(&summary.summary),
    }
}

fn div4(chars: u64) -> u64 {
    // Ceiling division by 4 without adding to `chars` first (which would
    // overflow near `u64::MAX`): divide, then add the remainder flag.
    // Saturating keeps the result total even for a saturated input.
    (chars / 4).saturating_add(u64::from(!chars.is_multiple_of(4)))
}
