//! Server-sent event decoding shared by streaming providers.
//!
//! Mirrors the SSE decoder from the Anthropic provider in the TS reference:
//! handles \n, \r\n and \r line breaks, comment lines, `event:`/`data:` fields
//! and multi-line data, flushing on blank lines and at end-of-stream.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSentEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Per-event cap on accumulated `data:` bytes (joined length, counting one
/// separator byte per line). `MAX_BUFFER_LEN` bounds only the pending line
/// buffer, not the `data` lines a never-flushed event accumulates across
/// many pushes. Past the cap the excess is dropped and the event is flushed
/// (on its terminating blank line) with a truncation marker line appended.
const MAX_EVENT_DATA_LEN: usize = 1 << 20; // 1 MiB
/// Per-event cap on accumulated `data:` lines, bounding the `Vec` itself
/// (many empty data lines cost almost no joined bytes but one allocation
/// each).
const MAX_EVENT_DATA_LINES: usize = 16_384;
const EVENT_TRUNCATION_MARKER: &str = "\u{2026}[truncated]";

#[derive(Debug, Default)]
struct DecoderState {
    event: Option<String>,
    data: Vec<String>,
    /// Joined length of `data` so far (each line charged `len + 1` for its
    /// separator), for the per-event cap in `push_data`.
    data_len: usize,
    /// Set once the per-event cap was hit: further `data:` lines for this
    /// event are dropped and the flushed event carries the marker.
    truncated: bool,
}

impl DecoderState {
    fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            self.data_len = 0;
            self.truncated = false;
            return None;
        }
        let event = ServerSentEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
        };
        self.data_len = 0;
        self.truncated = false;
        Some(event)
    }

    /// Flush the in-progress event with the truncation marker appended
    /// (unless it already carries one), used when the pending line buffer
    /// overflows mid-line. `None` when no event is in progress.
    fn flush_truncated(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            self.data_len = 0;
            self.truncated = false;
            return None;
        }
        if !self.truncated {
            self.data.push(EVENT_TRUNCATION_MARKER.to_string());
            self.data_len += EVENT_TRUNCATION_MARKER.len() + 1;
            self.truncated = true;
        }
        self.flush()
    }

    /// Append one `data:` value, enforcing the per-event caps. The line that
    /// crosses the cap is kept only up to the remaining budget (on a char
    /// boundary), followed by the truncation marker; later lines are dropped.
    fn push_data(&mut self, value: &str) {
        if self.truncated {
            return;
        }
        // Full lines are accepted only with room left for the marker, so a
        // later truncation can always append it without exceeding the cap.
        if self.data_len + value.len() + 1 + EVENT_TRUNCATION_MARKER.len() + 1
            > MAX_EVENT_DATA_LEN
            || self.data.len() >= MAX_EVENT_DATA_LINES
        {
            let budget = MAX_EVENT_DATA_LEN
                .saturating_sub(self.data_len)
                .saturating_sub(EVENT_TRUNCATION_MARKER.len() + 1);
            let mut end = budget.min(value.len());
            while end > 0 && !value.is_char_boundary(end) {
                end -= 1;
            }
            if end > 0 {
                self.data.push(value[..end].to_string());
                self.data_len += end + 1;
            }
            self.data.push(EVENT_TRUNCATION_MARKER.to_string());
            self.data_len += EVENT_TRUNCATION_MARKER.len() + 1;
            self.truncated = true;
            return;
        }
        self.data_len += value.len() + 1;
        self.data.push(value.to_string());
    }

    fn decode_line(&mut self, line: &str) -> Option<ServerSentEvent> {
        if line.is_empty() {
            return self.flush();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field_name, value) = match line.find(':') {
            Some(index) => {
                let name = &line[..index];
                let mut value = &line[index + 1..];
                if let Some(stripped) = value.strip_prefix(' ') {
                    value = stripped;
                }
                (name, value)
            }
            None => (line, ""),
        };
        if field_name == "event" {
            self.event = Some(value.to_string());
        } else if field_name == "data" {
            self.push_data(value);
        }
        None
    }
}

/// Consumed bytes are only compacted once this many of them have accumulated
/// and they make up at least half the buffer. That bounds the total bytes
/// memmoved to a constant factor of the input instead of moving the whole
/// pending tail on every chunk.
const COMPACT_THRESHOLD: usize = 4096;

/// Upper bound on the pending buffer. A server that streams bytes with no line
/// break would otherwise keep `start == 0` and grow `buffer` without bound
/// (OOM risk). Past this limit the oldest pending bytes are dropped so memory
/// stays bounded; normal newline-delimited streams never reach it because
/// `start` advances and the compaction above keeps the buffer small.
const MAX_BUFFER_LEN: usize = 1 << 20; // 1 MiB

/// Incremental SSE decoder over text chunks.
#[derive(Debug, Default)]
pub struct SseDecoder {
    state: DecoderState,
    buffer: String,
    /// Start of the unterminated line inside `buffer`; everything before it
    /// has already been decoded into `state`.
    start: usize,
    /// Discarding the remainder of an oversized unterminated line (past
    /// `MAX_BUFFER_LEN`) through its next line break, so parsing never
    /// resumes mid-line as if the suffix were a fresh line. While set, the
    /// buffer is empty at `push_text` boundaries.
    discarding: bool,
}

impl SseDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk of decoded text; returns complete events in order.
    pub fn push_text(&mut self, text: &str) -> Vec<ServerSentEvent> {
        // Bytes before `self.start` were scanned by an earlier push and hold
        // no line breaks, so resume scanning exactly where that push stopped.
        let mut index = self.buffer.len();
        self.buffer.push_str(text);
        let mut events = Vec::new();
        let mut line_start = self.start;
        let bytes = self.buffer.as_bytes();
        while index < bytes.len() {
            let break_len = match bytes[index] {
                b'\r' if bytes.get(index + 1) == Some(&b'\n') => 2,
                b'\r' | b'\n' => 1,
                _ => {
                    index += 1;
                    continue;
                }
            };
            if self.discarding {
                // Remainder of an oversized line: skip through this break
                // without decoding it, then resume at the next line.
                index += break_len;
                line_start = index;
                self.discarding = false;
                continue;
            }
            if let Some(event) = self.state.decode_line(&self.buffer[line_start..index]) {
                events.push(event);
            }
            index += break_len;
            line_start = index;
        }
        self.start = line_start;
        // Compact once, only when the prefix is big enough to amortize the
        // move; the pending tail is then at most as large as what we drop.
        if self.start >= COMPACT_THRESHOLD && self.start >= self.buffer.len() / 2 {
            self.buffer.drain(..self.start);
            self.start = 0;
        }
        // Hard cap: keep the buffer bounded without ever resuming mid-line.
        // `start` is the start of the unterminated line; bytes before it are
        // already decoded, so excess within that prefix is safe to drop
        // (rounded down to a char boundary). Excess past `start` means the
        // unterminated line itself is oversized: flush the in-progress event
        // with a truncation marker, drop the pending bytes, and discard
        // through the line's next break instead of parsing its suffix as a
        // fresh line.
        if self.buffer.len() > MAX_BUFFER_LEN {
            let mut excess = self.buffer.len() - MAX_BUFFER_LEN;
            while excess > 0 && !self.buffer.is_char_boundary(excess) {
                excess -= 1;
            }
            if excess <= self.start {
                self.buffer.drain(..excess);
                self.start = self.start.saturating_sub(excess);
            } else {
                if let Some(event) = self.state.flush_truncated() {
                    events.push(event);
                }
                self.buffer.clear();
                self.start = 0;
                self.discarding = true;
                return events;
            }
        }
        if self.discarding {
            // No line break in this push: the whole pending segment is the
            // remainder of the oversized line, so drop it (this resets the
            // discard scan to the next push's bytes).
            self.buffer.clear();
            self.start = 0;
        }
        events
    }

    /// Signal end of stream; flushes the final line and trailing event.
    pub fn finish(&mut self) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        let buffer = std::mem::take(&mut self.buffer);
        let start = self.start;
        self.start = 0;
        let discarding = self.discarding;
        self.discarding = false;
        // Remaining buffer without a line break is the last line, unless it
        // is the discarded remainder of an oversized line.
        if !discarding && start < buffer.len() {
            if let Some(event) = self.state.decode_line(&buffer[start..]) {
                events.push(event);
            }
        }
        if let Some(event) = self.state.flush() {
            events.push(event);
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_basic_events() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text("event: message_start\ndata: {\"a\":1}\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event.as_deref(), Some("message_start"));
        assert_eq!(events[0].data, "{\"a\":1}");
    }

    #[test]
    fn handles_crlf_and_multiline_data() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text("data: line1\r\ndata: line2\r\n\r\n");
        assert_eq!(events[0].data, "line1\nline2");
        assert_eq!(events[0].event, None);
    }

    #[test]
    fn skips_comments_and_unknown_fields() {
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text(": keep-alive\ndata: x\nid: 3\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "x");
    }

    #[test]
    fn decodes_prime_inference_capture() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/testdata/prime_inference_glm53_flash.sse"
        ))
        .unwrap();
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text(&text);
        let extra = decoder.finish();
        assert_eq!(events.len() + extra.len(), 44); // 43 chunks + [DONE]
        let expected_lines: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("data: "))
            .map(|line| &line[6..])
            .collect();
        let actual: Vec<&str> = events
            .iter()
            .chain(extra.iter())
            .map(|event| event.data.as_str())
            .collect();
        assert_eq!(actual, expected_lines);
        let empty: Vec<&str> = events
            .iter()
            .chain(extra.iter())
            .filter(|e| e.data.is_empty())
            .map(|_| "empty")
            .collect();
        assert!(empty.is_empty(), "found empty data events");
        assert!(events[0].data.contains("chat.completion.chunk"));
    }

    #[test]
    fn preserves_fragmented_line_breaks() {
        let mut decoder = SseDecoder::new();
        assert!(decoder.push_text("data: first\r").is_empty());
        assert_eq!(
            decoder.push_text("\n"),
            vec![ServerSentEvent {
                event: None,
                data: "first".into(),
            }]
        );
        assert_eq!(
            decoder.push_text("event: update\rdata: next\n\n"),
            vec![ServerSentEvent {
                event: Some("update".into()),
                data: "next".into(),
            }]
        );
        assert!(decoder.push_text("data: final").is_empty());
        assert_eq!(
            decoder.finish(),
            vec![ServerSentEvent {
                event: None,
                data: "final".into(),
            }]
        );
    }
    #[test]
    fn caps_total_data_per_event_with_truncation_marker() {
        // One oversized data line: kept only up to the cap, then the marker.
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text(&format!(
            "data: {}\n\n",
            "x".repeat(MAX_EVENT_DATA_LEN + 16)
        ));
        assert_eq!(events.len(), 1);
        assert!(events[0].data.len() <= MAX_EVENT_DATA_LEN);
        assert!(events[0].data.ends_with(EVENT_TRUNCATION_MARKER));
        assert!(events[0].data.starts_with("xxx"));

        // Many lines accumulating past the cap are bounded the same way, and
        // the next event starts clean.
        let mut decoder = SseDecoder::new();
        let line = format!("data: {}\n", "y".repeat(1024));
        let mut text = line.repeat(MAX_EVENT_DATA_LEN / 1024 + 4);
        text.push('\n');
        let events = decoder.push_text(&text);
        assert_eq!(events.len(), 1);
        assert!(events[0].data.len() <= MAX_EVENT_DATA_LEN);
        assert!(events[0].data.ends_with(EVENT_TRUNCATION_MARKER));
        let events = decoder.push_text("data: ok\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }

    #[test]
    fn oversized_unterminated_line_is_discarded_through_next_break() {
        // A prior data line is flushed with the truncation marker when the
        // following unterminated line blows the buffer cap; its remainder
        // (including a fake suffix line) is never parsed.
        let mut decoder = SseDecoder::new();
        assert_eq!(decoder.push_text("data: first\n"), vec![]);
        let events = decoder.push_text(&"x".repeat(MAX_BUFFER_LEN + 32));
        assert_eq!(events.len(), 1);
        assert!(events[0].data.starts_with("first"));
        assert!(events[0].data.ends_with(EVENT_TRUNCATION_MARKER));
        assert!(!events[0].data.contains("xxxx"));
        assert_eq!(decoder.push_text("data: garbage-without-break"), vec![]);
        let events = decoder.push_text("tail\n\ndata: ok\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");

        // Oversized line with no event in progress: no spurious event.
        let mut decoder = SseDecoder::new();
        let events = decoder.push_text(&format!(
            "data: {}",
            "x".repeat(MAX_BUFFER_LEN + 32)
        ));
        assert_eq!(events, vec![]);
        assert_eq!(decoder.push_text("\n\n"), vec![]);
        let events = decoder.push_text("data: ok\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "ok");
    }

    #[test]
    fn flushes_trailing_event_at_eof() {
        let mut decoder = SseDecoder::new();
        decoder.push_text("data: partial");
        let events = decoder.finish();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "partial");
    }
}
