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

#[derive(Debug, Default)]
struct DecoderState {
    event: Option<String>,
    data: Vec<String>,
}

impl DecoderState {
    fn flush(&mut self) -> Option<ServerSentEvent> {
        if self.event.is_none() && self.data.is_empty() {
            return None;
        }
        let event = ServerSentEvent {
            event: self.event.take(),
            data: std::mem::take(&mut self.data).join("\n"),
        };
        Some(event)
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
            self.data.push(value.to_string());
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
        // Hard cap: if a single unterminated line has grown past the limit,
        // drop the oldest bytes (rounded down to a char boundary) so the
        // buffer cannot grow without bound. `start` moves back by the same
        // amount, saturating at 0, keeping later slicing on char boundaries.
        if self.buffer.len() > MAX_BUFFER_LEN {
            let mut excess = self.buffer.len() - MAX_BUFFER_LEN;
            while excess > 0 && !self.buffer.is_char_boundary(excess) {
                excess -= 1;
            }
            self.buffer.drain(..excess);
            self.start = self.start.saturating_sub(excess);
        }
        events
    }

    /// Signal end of stream; flushes the final line and trailing event.
    pub fn finish(&mut self) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        let buffer = std::mem::take(&mut self.buffer);
        let start = self.start;
        self.start = 0;
        // Remaining buffer without a line break is the last line.
        if start < buffer.len() {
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
    fn flushes_trailing_event_at_eof() {
        let mut decoder = SseDecoder::new();
        decoder.push_text("data: partial");
        let events = decoder.finish();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data, "partial");
    }
}
