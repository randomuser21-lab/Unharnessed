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

/// One message's characters, split into the two buckets the estimate needs.
///
/// The split is kept until the WHOLE message is counted, so the `/4` ceiling is
/// applied once per message, like the reference's `defaultCountTokens` call on
/// the joined message text — rounding each block separately inflated a message
/// of three short blocks from 1 token to 3.
#[derive(Default)]
pub(crate) struct TokenCount {
    cjk: u64,
    other: u64,
    /// Tokens added flat (an image block's fixed weight).
    extra: u64,
}

impl TokenCount {
    /// A counter for one message: add every body, then ask for [`Self::tokens`]
    /// once, so the `/4` ceiling applies to the message and not to each block.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Add one text body.
    pub(crate) fn add(&mut self, text: &str) {
        for ch in text.chars().take(MAX_COUNTED_CHARS) {
            if is_cjk(ch) {
                self.cjk = self.cjk.saturating_add(1);
            } else {
                self.other = self.other.saturating_add(1);
            }
        }
    }

    /// Add one image block's flat weight.
    pub(crate) fn add_image(&mut self) {
        self.extra = self.extra.saturating_add(IMAGE_TOKENS);
    }

    /// The message's estimate.
    pub(crate) fn tokens(&self) -> u64 {
        self.cjk
            .saturating_add(div4(self.other))
            .saturating_add(self.extra)
    }
}

/// The flat token weight of one image block (~1 200 tokens).
pub(crate) const IMAGE_TOKENS: u64 = 1_200;

/// Add one user/tool-result content body to `counts`.
fn add_user_content(counts: &mut TokenCount, content: &uh_types::ai::UserContent) {
    match content {
        uh_types::ai::UserContent::Text(text) => counts.add(text),
        uh_types::ai::UserContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    uh_types::ai::UserContentBlock::Text(text) => counts.add(&text.text),
                    uh_types::ai::UserContentBlock::Image(_) => counts.add_image(),
                    uh_types::ai::UserContentBlock::Raw(_) => {}
                }
            }
        }
    }
}

/// Heuristic token estimate of one session message: CJK counts 1:1, everything
/// else chars/4 (reference `defaultCountTokens`, `tokenize.ts:6-16`), rounded
/// ONCE for the whole message. It remains an APPROXIMATION with no fixed sign
/// for Latin prose and JSON (a token is ~4 chars there). It feeds the nudge
/// bands and `acp_status`; the threshold arm keeps its own anchor on the
/// provider's reported usage, which is not this estimate.
#[must_use]
pub fn estimate_tokens(message: &AgentMessage) -> u64 {
    let mut counts = TokenCount::new();
    match message {
        AgentMessage::User(user) => add_user_content(&mut counts, &user.content),
        AgentMessage::Custom(custom) => add_user_content(&mut counts, &custom.content),
        AgentMessage::ToolResult(result) => {
            for block in &result.content {
                match block {
                    uh_types::ai::UserContentBlock::Text(text) => counts.add(&text.text),
                    uh_types::ai::UserContentBlock::Image(_) => counts.add_image(),
                    uh_types::ai::UserContentBlock::Raw(_) => {}
                }
            }
        }
        AgentMessage::Assistant(assistant) => {
            for block in &assistant.content {
                match block {
                    uh_types::ai::AssistantContentBlock::Text(text) => counts.add(&text.text),
                    uh_types::ai::AssistantContentBlock::Thinking(thinking) => {
                        counts.add(&thinking.thinking);
                    }
                    uh_types::ai::AssistantContentBlock::ToolCall(call) => {
                        counts.add(&call.name);
                        if let Ok(json) = serde_json::to_string(&call.arguments) {
                            counts.add(&json);
                        }
                    }
                    // Un-modeled block: no estimate beats rejecting the row.
                    uh_types::ai::AssistantContentBlock::Raw(_) => {}
                }
            }
        }
        AgentMessage::BashExecution(bash) => {
            counts.add(&bash.command);
            counts.add(&bash.output);
        }
        AgentMessage::CompactionSummary(summary) => counts.add(&summary.summary),
    }
    counts.tokens()
}

fn div4(chars: u64) -> u64 {
    // Ceiling division by 4 without adding to `chars` first (which would
    // overflow near `u64::MAX`): divide, then add the remainder flag.
    // Saturating keeps the result total even for a saturated input.
    (chars / 4).saturating_add(u64::from(!chars.is_multiple_of(4)))
}
