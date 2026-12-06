//! Token/line pruning compaction variant (LLMLingua-lite): a cheap,
//! LLM-free context shrinker. Before the request goes out, low-information
//! content in the OLD messages is pruned in place — base64 blobs dropped,
//! huge tool outputs collapsed to head+tail with a marker, repeated lines
//! deduped, runs of whitespace collapsed — while the most recent messages
//! stay byte-identical (the live working set).
//!
//! Unlike [`super::compaction`] (the LLM summarizer), this variant never
//! calls a model: it is a pure text transform wired at the agent loop's
//! `transformContext` seam, so it composes with the summarizer and with
//! the provider prompt cache only on the pruned prefix.

use uh_agent::types::{AgentMessage, Message, ToolResultContent, UserContent, UserPart};

/// How many trailing messages stay untouched (the live working set).
pub const DEFAULT_KEEP_RECENT: usize = 6;
/// A text block longer than this many chars is collapsed to head+tail.
pub const HUGE_TEXT_CHARS: usize = 4_000;
/// Chars kept from the head (and the tail) of a huge text block.
pub const PRUNE_KEEP_CHARS: usize = 1_200;
/// A base64 run longer than this many chars is dropped.
pub const BASE64_MIN_CHARS: usize = 200;
/// The marker a huge text block is collapsed to.
pub const TRUNCATION_MARKER: &str = "\n[... pruned by token-prune: {removed} chars omitted ...]\n";
/// Opaque sentinel standing in for [`TRUNCATION_MARKER`] while the base64
/// pass runs: it carries no base64-alphabet run, so the marker survives
/// the pass that would otherwise eat its alphanumerics.
const MARKER_SENTINEL: &str = "\u{1}token-prune-marker\u{1}";
/// The marker a dropped base64 blob leaves behind.
pub const BASE64_MARKER: &str = "[base64 blob pruned]";

/// One text-pruning pass over a string: base64 drop, huge head+tail
/// collapse, whitespace collapse, repeated-line dedupe. Order matters:
/// the base64 drop runs first so a blob never survives as "one huge
/// line"; the dedupe runs last so the markers the earlier passes insert
/// are themselves subject to it.
#[must_use]
pub fn prune_text(input: &str) -> String {
    let truncated = truncate_huge(input);
    let sentineled = truncated.replace(TRUNCATION_MARKER, MARKER_SENTINEL);
    let without_base64 = drop_base64(&sentineled);
    let restored = without_base64.replace(MARKER_SENTINEL, TRUNCATION_MARKER);
    let collapsed = collapse_whitespace(&restored);
    dedupe_repeated_lines(&collapsed)
}

/// Replace every long base64 run with [`BASE64_MARKER`]. A run is a
/// maximal stretch of base64 alphabet characters; the length floor keeps
/// ordinary identifiers and short hashes untouched.
#[must_use]
pub fn drop_base64(input: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/=";
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        if ALPHABET.contains(&bytes[index]) {
            let start = index;
            while index < bytes.len() && ALPHABET.contains(&bytes[index]) {
                index += 1;
            }
            if index - start >= BASE64_MIN_CHARS {
                out.push_str(BASE64_MARKER);
            } else {
                // The run is ASCII by construction, so this slice is a
                // char boundary.
                out.push_str(&input[start..index]);
            }
        } else {
            let ch = input[index..].chars().next().expect("index < len");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

/// Collapse a text block longer than [`HUGE_TEXT_CHARS`] to its head and
/// tail with [`TRUNCATION_MARKER`] between them.
#[must_use]
pub fn truncate_huge(input: &str) -> String {
    let char_count = input.chars().count();
    if char_count <= HUGE_TEXT_CHARS {
        return input.to_string();
    }
    let head: String = input.chars().take(PRUNE_KEEP_CHARS).collect();
    let tail: String = input
        .chars()
        .rev()
        .take(PRUNE_KEEP_CHARS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let removed = char_count - head.chars().count() - tail.chars().count();
    format!(
        "{head}{}",
        TRUNCATION_MARKER.replace("{removed}", &removed.to_string())
    ) + &tail
}

/// Collapse every run of whitespace (spaces, tabs) to one space, and
/// runs of 3+ newlines to two. Indentation inside code fences is
/// preserved line-wise only when the whole text is short — the cheap
/// path is uniform, which is the point.
#[must_use]
pub fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut space_run = false;
    let mut newline_run = 0usize;
    for ch in input.chars() {
        match ch {
            ' ' | '\t' => {
                if !space_run {
                    out.push(' ');
                    space_run = true;
                }
            }
            '\n' => {
                space_run = false;
                newline_run += 1;
                if newline_run <= 2 {
                    out.push('\n');
                }
            }
            _ => {
                space_run = false;
                newline_run = 0;
                out.push(ch);
            }
        }
    }
    out
}

/// Drop a line that is byte-identical to the previous kept line; the
/// first occurrence always survives. Blank lines are left to
/// [`collapse_whitespace`].
#[must_use]
pub fn dedupe_repeated_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut previous: Option<&str> = None;
    for line in input.split_inclusive('\n') {
        let bare = line.strip_suffix('\n').unwrap_or(line);
        if previous == Some(bare) {
            continue;
        }
        previous = Some(bare);
        out.push_str(line);
    }
    out
}

/// Prune one text block's text.
fn prune_block(block: &UserPart) -> UserPart {
    match block {
        UserPart::Text(text) => UserPart::Text(uh_agent::types::TextContent {
            text: prune_text(&text.text),
            text_signature: text.text_signature.clone(),
        }),
        other => other.clone(),
    }
}

/// Prune one message's text content; non-text blocks pass through.
fn prune_message(message: &AgentMessage) -> AgentMessage {
    match message {
        AgentMessage::Standard(Message::User(user)) => {
            let mut pruned = user.clone();
            pruned.content = match &user.content {
                UserContent::Text(text) => UserContent::Text(prune_text(text)),
                UserContent::Parts(blocks) => {
                    UserContent::Parts(blocks.iter().map(prune_block).collect::<Vec<_>>())
                }
            };
            AgentMessage::Standard(Message::User(pruned))
        }
        AgentMessage::Standard(Message::ToolResult(result)) => {
            let mut pruned = result.clone();
            pruned.content = result
                .content
                .iter()
                .map(|block| match block {
                    ToolResultContent::Text(text) => {
                        ToolResultContent::Text(uh_agent::types::TextContent {
                            text: prune_text(&text.text),
                            text_signature: text.text_signature.clone(),
                        })
                    }
                    ToolResultContent::Image(image) => ToolResultContent::Image(image.clone()),
                })
                .collect();
            AgentMessage::Standard(Message::ToolResult(pruned))
        }
        other => other.clone(),
    }
}

/// The pruning transform over the live loop context: every message
/// except the last `keep_recent` is pruned; the tail is untouched, so
/// the model's working set stays byte-identical and the request prefix
/// shrinks.
#[must_use]
pub fn prune_messages(messages: Vec<AgentMessage>, keep_recent: usize) -> Vec<AgentMessage> {
    let split = messages.len().saturating_sub(keep_recent);
    let mut out = Vec::with_capacity(messages.len());
    for (index, message) in messages.into_iter().enumerate() {
        if index < split {
            out.push(prune_message(&message));
        } else {
            out.push(message);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_message(text: &str) -> AgentMessage {
        AgentMessage::user(text)
    }

    /// The text of a user message (the kept-tail assertions compare
    /// content, since the helper mints a fresh timestamp per call).
    fn user_text(message: &AgentMessage) -> &str {
        let AgentMessage::Standard(Message::User(user)) = message else {
            panic!("expected a user message");
        };
        let UserContent::Text(text) = &user.content else {
            panic!("expected text content");
        };
        text
    }

    fn tool_result(text: &str) -> AgentMessage {
        AgentMessage::Standard(Message::ToolResult(uh_agent::types::ToolResultMessage {
            tool_call_id: "call-1".to_string(),
            tool_name: "bash".to_string(),
            content: vec![ToolResultContent::text(text)],
            details: None,
            is_error: false,
            timestamp: 0,
        }))
    }

    #[test]
    fn huge_output_collapses_to_head_and_tail_with_marker() {
        let huge = format!("HEAD!CONTENT{}TAIL!CONTENT", ".".repeat(50_000));
        let pruned = prune_text(&huge);
        assert!(pruned.contains("HEAD!CONTENT"));
        assert!(pruned.contains("TAIL!CONTENT"));
        assert!(pruned.contains("[... pruned by token-prune:"));
        assert!(pruned.chars().count() < huge.chars().count() / 10);
        // A short text is untouched.
        assert_eq!(prune_text("short text"), "short text");
    }

    #[test]
    fn base64_blob_is_dropped_but_short_tokens_survive() {
        let blob = "A".repeat(5_000);
        let input = format!("before {blob} after");
        let pruned = prune_text(&input);
        assert!(pruned.contains(BASE64_MARKER));
        assert!(!pruned.contains(&blob));
        assert!(pruned.contains("before"));
        assert!(pruned.contains("after"));
        // Short base64-alphabet words are ordinary text and stay.
        assert_eq!(prune_text("deadbeef1234"), "deadbeef1234");
    }

    #[test]
    fn repeated_lines_dedupe_keeps_first_occurrence() {
        let input = "same line\nsame line\nsame line\nother\n";
        assert_eq!(prune_text(input), "same line\nother\n");
    }

    #[test]
    fn whitespace_runs_collapse() {
        assert_eq!(prune_text("a    \t\tb"), "a b");
        assert_eq!(prune_text("a\n\n\n\nb"), "a\n\nb");
    }

    #[test]
    fn recent_messages_stay_intact() {
        let messages = vec![
            tool_result(&format!("old! {}", ".".repeat(40_000))),
            text_message("line\nline\n"),
            text_message("keep me  exactly"),
        ];
        let pruned = prune_messages(messages, 2);
        let AgentMessage::Standard(Message::ToolResult(result)) = &pruned[0] else {
            panic!("first message stays a tool result");
        };
        let ToolResultContent::Text(text) = &result.content[0] else {
            panic!("first block stays text");
        };
        assert!(text.text.contains("[... pruned by token-prune:"));
        // The kept tail is byte-identical: compare content, not the
        // per-message timestamp the helper mints fresh on each call.
        assert_eq!(user_text(&pruned[1]), "line\nline\n");
        assert_eq!(user_text(&pruned[2]), "keep me  exactly");
    }

    #[test]
    fn prune_is_idempotent_on_its_own_output() {
        // A second pass must not keep shrinking or re-marking the text:
        // the head+tail collapse already brought it under the huge
        // threshold and the markers carry no base64-alphabet run.
        let huge = format!("HEAD {} TAIL {}", "x".repeat(30_000), "y".repeat(30_000));
        let once = prune_text(&huge);
        let twice = prune_text(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn huge_text_with_embedded_base64_collapses_then_drops() {
        // The huge pass runs first (head+tail with a sentinel marker), then
        // the base64 pass drops any long run that survived in the kept
        // head/tail; the truncation marker itself is preserved.
        let blob = "QUJD".repeat(2_000); // 8_000 base64 chars
        let input = format!("head {} middle {} tail", blob, "z".repeat(20_000));
        let pruned = prune_text(&input);
        assert!(pruned.contains("[... pruned by token-prune:"));
        assert!(!pruned.contains(&blob));
        assert!(pruned.chars().count() < input.chars().count() / 5);
    }

    #[test]
    fn keep_recent_zero_prunes_everything() {
        let messages = vec![text_message("a    b"), text_message("c    d")];
        let pruned = prune_messages(messages, 0);
        assert_eq!(user_text(&pruned[0]), "a b");
        assert_eq!(user_text(&pruned[1]), "c d");
    }
}
