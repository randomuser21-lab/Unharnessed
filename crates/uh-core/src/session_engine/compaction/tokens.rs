//! The chars/4 token estimate over session messages (TS `estimateTokens`) and
//! the usage-derived context size (TS `calculateContextTokens`).

use uh_types::session::{AgentMessage, FileEntry};

/// Context tokens from usage: `totalTokens` when present, else the sum.
/// Output counts: the response becomes part of the next prompt.
#[must_use]
pub fn calculate_context_tokens(usage: &uh_types::ai::Usage) -> u64 {
    if usage.total_tokens > 0 {
        usage.total_tokens
    } else {
        usage.input + usage.output + usage.cache_read + usage.cache_write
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
    let chars = |text: &str| text.chars().count() as u64;
    div4(match content {
        uh_types::ai::UserContent::Text(text) => chars(text),
        uh_types::ai::UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                uh_types::ai::UserContentBlock::Text(text) => chars(&text.text),
                uh_types::ai::UserContentBlock::Image(_) => 4_800, // ~1200 tokens
                uh_types::ai::UserContentBlock::Raw(_) => 0,
            })
            .sum(),
    })
}

/// Chars/4 heuristic token estimate (conservative; overestimates).
#[must_use]
pub fn estimate_tokens(message: &AgentMessage) -> u64 {
    let chars = |text: &str| text.chars().count() as u64;
    match message {
        AgentMessage::User(user) => user_content_tokens(&user.content),
        AgentMessage::Assistant(assistant) => {
            let mut total = 0u64;
            for block in &assistant.content {
                match block {
                    uh_types::ai::AssistantContentBlock::Text(text) => total += chars(&text.text),
                    uh_types::ai::AssistantContentBlock::Thinking(thinking) => {
                        total += chars(&thinking.thinking);
                    }
                    uh_types::ai::AssistantContentBlock::ToolCall(call) => {
                        total += chars(&call.name)
                            + serde_json::to_string(&call.arguments)
                                .map_or(0, |json| json.chars().count() as u64);
                    }
                }
            }
            div4(total)
        }
        AgentMessage::Custom(custom) => user_content_tokens(&custom.content),
        AgentMessage::ToolResult(result) => div4(
            result
                .content
                .iter()
                .map(|block| match block {
                    uh_types::ai::UserContentBlock::Text(text) => chars(&text.text),
                    uh_types::ai::UserContentBlock::Image(_) => 4_800,
                    uh_types::ai::UserContentBlock::Raw(_) => 0,
                })
                .sum(),
        ),
        AgentMessage::BashExecution(bash) => div4(chars(&bash.command) + chars(&bash.output)),
        AgentMessage::CompactionSummary(summary) => div4(chars(&summary.summary)),
    }
}

fn div4(chars: u64) -> u64 {
    chars.div_ceil(4)
}
