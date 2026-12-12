//! JSON parsing with repair and partial (streaming) tolerance.
//! Ported from `packages/ai/src/utils/json-parse.ts`. The partial parser
//! reproduces the semantics of the npm `partial-json` package used by the TS
//! reference: return the longest usable prefix of truncated JSON (truncated
//! strings keep their content, truncated containers are closed, incomplete
//! keys/values are dropped), and fail only on genuinely invalid input.

use std::fmt::Write as _;

use serde_json::{Map, Value};

/// Maximum container nesting accepted by the partial parser.
///
/// `parse_value` recurses through `parse_array`/`parse_object`, so without a
/// bound a deeply nested (but syntactically valid) JSON payload — a truncated
/// SSE stream can produce one — grows the native stack until it overflows and
/// aborts the process. Past this depth the parser returns
/// [`ParseError::Invalid`] instead of recursing further.
const MAX_JSON_DEPTH: usize = 128;

const VALID_JSON_ESCAPES: [char; 8] = ['"', '\\', '/', 'b', 'f', 'n', 'r', 't'];

fn is_control_character(ch: char) -> bool {
    (ch as u32) <= 0x1f
}

fn escape_control_character(ch: char) -> String {
    match ch {
        '\u{0008}' => "\\b".to_string(),
        '\u{000C}' => "\\f".to_string(),
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        other => format!("\\u{:04x}", other as u32),
    }
}

/// Repairs malformed JSON string literals by:
/// - escaping raw control characters inside strings
/// - doubling backslashes before invalid escape characters
#[must_use]
pub(crate) fn repair_json(json: &str) -> String {
    let mut repaired = String::with_capacity(json.len());
    let mut in_string = false;
    let mut chars = json.chars().peekable();

    while let Some(ch) = chars.next() {
        if !in_string {
            repaired.push(ch);
            if ch == '"' {
                in_string = true;
            }
            continue;
        }

        if ch == '"' {
            repaired.push(ch);
            in_string = false;
            continue;
        }

        if ch == '\\' {
            match chars.peek().copied() {
                Some('u') => {
                    // `\uXXXX` is only kept when all four hex digits are
                    // present; otherwise the backslash is doubled and the
                    // `u` is re-read as a plain character.
                    let mut lookahead = chars.clone();
                    let mut digits = String::with_capacity(4);
                    for _ in 0..4 {
                        match lookahead.next() {
                            Some(c) if c.is_ascii_hexdigit() => digits.push(c),
                            _ => break,
                        }
                    }
                    if digits.len() == 4 {
                        let _ = write!(repaired, "\\u{digits}");
                        chars = lookahead;
                        continue;
                    }
                    repaired.push_str("\\\\");
                }
                Some(next) if VALID_JSON_ESCAPES.contains(&next) => {
                    chars.next();
                    repaired.push('\\');
                    repaired.push(next);
                }
                None | Some(_) => {
                    repaired.push_str("\\\\");
                }
            }
            continue;
        }

        if is_control_character(ch) {
            repaired.push_str(&escape_control_character(ch));
        } else {
            repaired.push(ch);
        }
    }

    repaired
}

/// Parse JSON; when parsing fails, retry once against the repaired text.
///
/// # Errors
///
/// Returns the original parse error when the text stays invalid after repair
/// (including when the repair leaves it unchanged), otherwise the parse error
/// of the repaired text.
pub(crate) fn parse_json_with_repair(json: &str) -> Result<Value, serde_json::Error> {
    match serde_json::from_str::<Value>(json) {
        Ok(value) => Ok(value),
        Err(error) => {
            let repaired = repair_json(json);
            if repaired == json {
                Err(error)
            } else {
                serde_json::from_str::<Value>(&repaired)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParseError {
    /// Genuinely invalid JSON (not just truncated).
    Invalid,
    /// Input ended in the middle of a literal or container member: the member
    /// is unusable but the enclosing prefix is recoverable.
    Truncated,
}

/// Tolerant partial-JSON parser. `Ok` means a usable value was recovered
/// (possibly a partial one); `Err(ParseError::Invalid)` means the input is not
/// parseable JSON even with truncation tolerance.
///
/// # Errors
///
/// Returns `Err(ParseError::Invalid)` when the input is not usable even with
/// truncation tolerance: a truncated top-level literal, malformed input, or
/// trailing non-whitespace after the recovered value.
pub(crate) fn parse_partial_json(input: &str) -> Result<Value, ParseError> {
    let mut parser = PartialParser {
        text: input,
        pos: 0,
    };
    parser.skip_whitespace();
    let value = match parser.parse_value(0) {
        Ok(value) => value,
        Err(ParseError::Truncated) => return Err(ParseError::Invalid),
        Err(error) => return Err(error),
    };
    parser.skip_whitespace();
    // Trailing non-whitespace input is invalid, matching strict JSON.
    if parser.pos < parser.text.len() {
        return Err(ParseError::Invalid);
    }
    Ok(value)
}

struct PartialParser<'a> {
    text: &'a str,
    pos: usize,
}

impl PartialParser<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek();
        if let Some(ch) = ch {
            self.pos += ch.len_utf8();
        }
        ch
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\n' | '\r')) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<Value, ParseError> {
        if depth > MAX_JSON_DEPTH {
            return Err(ParseError::Invalid);
        }
        match self.peek() {
            Some('{') => self.parse_object(depth + 1),
            Some('[') => self.parse_array(depth + 1),
            Some('"') => {
                let (value, closed) = self.parse_string()?;
                if !closed {
                    // Unclosed string is EOF truncation: consume any partial
                    // escape remainder so the enclosing container closes on
                    // the recovered prefix instead of resuming mid-escape
                    // and failing the whole parse as invalid trailing input.
                    self.pos = self.text.len();
                }
                Ok(Value::String(value))
            }
            Some('t') => self.parse_literal("true", Value::Bool(true)),
            Some('f') => self.parse_literal("false", Value::Bool(false)),
            Some('n') => self.parse_literal("null", Value::Null),
            Some(ch) if ch == '-' || ch.is_ascii_digit() => self.parse_number(),
            None | Some(_) => Err(ParseError::Invalid),
        }
    }

    fn parse_literal(&mut self, text: &str, value: Value) -> Result<Value, ParseError> {
        for expected in text.chars() {
            match self.bump() {
                Some(actual) if actual == expected => {}
                // Truncated literal at EOF: the value is dropped, but the
                // enclosing container prefix remains usable.
                None => return Err(ParseError::Truncated),
                Some(_) => return Err(ParseError::Invalid),
            }
        }
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<Value, ParseError> {
        let start = self.pos;
        while matches!(self.peek(), Some('0'..='9' | '-' | '+' | '.' | 'e' | 'E')) {
            self.pos += 1;
        }
        let text = &self.text[start..self.pos];
        let mut candidate = text;
        // Take the longest prefix that is a valid JSON number.
        while !candidate.is_empty() {
            if serde_json::from_str::<f64>(candidate).is_ok() {
                break;
            }
            candidate = candidate.trim_end_matches(['.', 'e', 'E', '+', '-']);
            if !candidate.is_empty() && serde_json::from_str::<f64>(candidate).is_ok() {
                break;
            }
            if candidate.len() > 1 {
                candidate = &candidate[..candidate.len() - 1];
            } else {
                candidate = "";
            }
        }
        if candidate.is_empty() {
            return Err(ParseError::Invalid);
        }
        let number = serde_json::from_str::<f64>(candidate).map_err(|_| ParseError::Invalid)?;
        // When the number was truncated mid-literal ("12.", "1e"), consume the
        // whole fragment so the trailing remainder is treated as truncation
        // rather than invalid trailing input.
        self.pos = start + text.len();
        // Keep integers as integers so partial parses compare equal to the
        // strict-JSON representation (the npm partial-json package produces
        // JS numbers, which are indistinguishable between 12 and 12.0).
        if !candidate.contains('.') && !candidate.contains('e') && !candidate.contains('E') {
            if let Ok(int) = candidate.parse::<i64>() {
                return Ok(Value::Number(int.into()));
            }
            // Above `i64::MAX` (but within `u64`), strict serde_json keeps an
            // exact unsigned integer; try `u64` before the `f64` fallback so
            // the partial parse does not silently lose precision/type.
            if let Ok(uint) = candidate.parse::<u64>() {
                return Ok(Value::Number(uint.into()));
            }
        }
        Ok(Value::Number(
            serde_json::Number::from_f64(number).ok_or(ParseError::Invalid)?,
        ))
    }

    /// Parse a string. Returns the content plus whether the closing quote was
    /// seen (false when EOF truncated the string).
    fn parse_string(&mut self) -> Result<(String, bool), ParseError> {
        // Consume opening quote.
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump() {
                None => return Ok((out, false)),
                Some('"') => return Ok((out, true)),
                Some('\\') => match self.bump() {
                    None => return Ok((out, false)),
                    Some(esc) => match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'b' => out.push('\u{0008}'),
                        'f' => out.push('\u{000C}'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let mut code = String::new();
                            for _ in 0..4 {
                                match self.bump() {
                                    Some(c) if c.is_ascii_hexdigit() => code.push(c),
                                    // Truncated escape: keep what we have.
                                    None => return Ok((out, false)),
                                    Some(_) => return Err(ParseError::Invalid),
                                }
                            }
                            let value =
                                u16::from_str_radix(&code, 16).map_err(|_| ParseError::Invalid)?;
                            if (0xD800..0xDC00).contains(&value) {
                                // High surrogate: expect a following low surrogate escape.
                                let lookahead = self.text.as_bytes().get(self.pos) == Some(&b'\\')
                                    && self.text.as_bytes().get(self.pos + 1) == Some(&b'u');
                                if lookahead {
                                    self.pos += 2;
                                    let mut low = String::new();
                                    let mut complete = true;
                                    for _ in 0..4 {
                                        match self.bump() {
                                            Some(c) if c.is_ascii_hexdigit() => low.push(c),
                                            None => {
                                                complete = false;
                                                break;
                                            }
                                            Some(_) => return Err(ParseError::Invalid),
                                        }
                                    }
                                    if complete {
                                        if let Ok(low_value) = u16::from_str_radix(&low, 16) {
                                            if (0xDC00..0xE000).contains(&low_value) {
                                                let combined = 0x10000
                                                    + ((u32::from(value) - 0xD800) << 10)
                                                    + (u32::from(low_value) - 0xDC00);
                                                if let Some(ch) = char::from_u32(combined) {
                                                    out.push(ch);
                                                    continue;
                                                }
                                            }
                                        }
                                    } else {
                                        // EOF split this escape: the string is
                                        // truncated, so consume to the end
                                        // (the `false` closed flag) instead of
                                        // rewinding to the escape start, where
                                        // callers would resume mid-escape.
                                        self.pos = self.text.len();
                                        return Ok((out, false));
                                    }
                                    // Invalid surrogate pair content.
                                    return Err(ParseError::Invalid);
                                }
                                // Lone high surrogate kept as replacement char.
                                out.push('\u{FFFD}');
                            } else if (0xDC00..0xE000).contains(&value) {
                                out.push('\u{FFFD}');
                            } else if let Some(ch) = char::from_u32(u32::from(value)) {
                                out.push(ch);
                            }
                        }
                        _ => return Err(ParseError::Invalid),
                    },
                },
                Some(ch) => out.push(ch),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Value, ParseError> {
        self.bump(); // '['
        let mut items: Vec<Value> = Vec::new();
        loop {
            self.skip_whitespace();
            match self.peek() {
                None => return Ok(Value::Array(items)),
                Some(']') => {
                    self.bump();
                    return Ok(Value::Array(items));
                }
                Some(',') if items.is_empty() => return Err(ParseError::Invalid),
                Some(',') => {
                    // Trailing comma before EOF or ']': tolerate at EOF.
                    self.bump();
                    self.skip_whitespace();
                    match self.peek() {
                        None => return Ok(Value::Array(items)),
                        Some(']') => {
                            self.bump();
                            return Ok(Value::Array(items));
                        }
                        Some(_) => continue,
                    }
                }
                Some(_) => {}
            }
            match self.parse_value(depth) {
                Ok(value) => items.push(value),
                // Truncated member at EOF: drop it and close the array.
                Err(ParseError::Truncated) => {
                    self.pos = self.text.len();
                    return Ok(Value::Array(items));
                }
                Err(ParseError::Invalid) => return Err(ParseError::Invalid),
            }
            self.skip_whitespace();
            match self.peek() {
                None => return Ok(Value::Array(items)),
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(Value::Array(items));
                }
                Some(_) => return Err(ParseError::Invalid),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<Value, ParseError> {
        self.bump(); // '{'
        let mut object: Map<String, Value> = Map::new();
        loop {
            self.skip_whitespace();
            match self.peek() {
                None => return Ok(Value::Object(object)),
                Some('}') => {
                    self.bump();
                    return Ok(Value::Object(object));
                }
                Some(',') if !object.is_empty() => {
                    self.bump();
                    self.skip_whitespace();
                    match self.peek() {
                        None => return Ok(Value::Object(object)),
                        Some('}') => {
                            self.bump();
                            return Ok(Value::Object(object));
                        }
                        Some(_) => continue,
                    }
                }
                Some('"') => {}
                Some(_) => return Err(ParseError::Invalid),
            }

            // Key: on EOF inside the key string the pair is dropped.
            // parse_string never fails on truncation, only on invalid
            // escape sequences inside the key.
            let Ok((key, key_closed)) = self.parse_string() else {
                return Err(ParseError::Invalid);
            };
            self.skip_whitespace();
            if !key_closed || self.peek() != Some(':') {
                // Truncated before a value: drop the pair, close the object.
                self.pos = self.text.len();
                return Ok(Value::Object(object));
            }
            self.bump(); // ':'
            self.skip_whitespace();
            // Special case: EOF right after the colon drops the pair.
            if self.peek().is_none() {
                self.pos = self.text.len();
                return Ok(Value::Object(object));
            }
            let value = match self.parse_value(depth) {
                Ok(value) => value,
                // Truncated value at EOF: drop the pair and close the object.
                Err(ParseError::Truncated) => {
                    self.pos = self.text.len();
                    return Ok(Value::Object(object));
                }
                Err(ParseError::Invalid) => return Err(ParseError::Invalid),
            };
            object.insert(key, value);
            self.skip_whitespace();
            match self.peek() {
                None => return Ok(Value::Object(object)),
                Some(',') => {
                    self.bump();
                }
                Some('}') => {
                    self.bump();
                    return Ok(Value::Object(object));
                }
                Some(_) => return Err(ParseError::Invalid),
            }
        }
    }
}

/// The explicit outcome of a bounded, local repair of a (possibly malformed
/// or truncated) tool-call argument string.
///
/// Never silent: a string that cannot be recovered is reported as
/// [`ToolArgsRepair::Failed`] with the underlying error, not a fabricated
/// empty object. [`ToolArgsRepair::Ok`] carries the recovered value, which may
/// be a partial prefix of truncated JSON.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ToolArgsRepair {
    /// Arguments recovered: either parsed as-is, repaired, or recovered as a
    /// truncation-tolerant partial value.
    Ok(Value),
    /// Arguments could not be recovered after a single repair attempt; the
    /// payload is the strict parse error.
    Failed { error: String },
}

/// Bounded local repair of a tool-call argument string: strict parse, then AT
/// MOST ONE repair pass (`repair_json` runs at most once and its result is
/// reused), then a truncation-tolerant partial parse of both the original and
/// the repaired text. Returns an explicit [`ToolArgsRepair`]; it never
/// silently substitutes an empty object for unrecoverable input.
#[must_use]
pub(crate) fn repair_tool_call_arguments(raw: &str) -> ToolArgsRepair {
    // An empty (or whitespace-only) argument string is a legitimate empty
    // object, not a malformed payload.
    if raw.trim().is_empty() {
        return ToolArgsRepair::Ok(Value::Object(Map::new()));
    }
    // 1. Strict parse of the original. Its error is the one step 4 reports,
    //    so it is kept rather than re-parsed there.
    let strict_error = match serde_json::from_str::<Value>(raw) {
        Ok(value) => return ToolArgsRepair::Ok(value),
        Err(error) => error,
    };
    // 2. Repair once; reuse the repaired text for every later attempt so the
    //    repair pass runs at most once.
    let repaired = repair_json(raw);
    let changed = repaired != raw;
    if changed {
        if let Ok(value) = serde_json::from_str::<Value>(&repaired) {
            return ToolArgsRepair::Ok(value);
        }
    }
    // 3. Truncation-tolerant partial parse: original first, then repaired.
    if let Ok(value) = parse_partial_json(raw) {
        return ToolArgsRepair::Ok(value);
    }
    if changed {
        if let Ok(value) = parse_partial_json(&repaired) {
            return ToolArgsRepair::Ok(value);
        }
    }
    // 4. Unrecoverable: report the strict error explicitly.
    ToolArgsRepair::Failed {
        error: strict_error.to_string(),
    }
}

/// Attempts to parse potentially incomplete JSON during streaming.
/// Always returns a valid object, even if the JSON is incomplete.
#[must_use]
pub(crate) fn parse_streaming_json(partial_json: Option<&str>) -> Value {
    let Some(partial_json) = partial_json else {
        return Value::Object(Map::new());
    };
    match repair_tool_call_arguments(partial_json) {
        ToolArgsRepair::Ok(value) => value,
        // Streaming previews have no channel to surface a hard failure: the
        // block settle logs it instead (see the provider stream), so the
        // preview falls back to an empty object here.
        ToolArgsRepair::Failed { .. } => Value::Object(Map::new()),
    }
}

const EAGER_PARSE_LENGTH: usize = 8 * 1024;

/// Upper bound on accumulated tool-call argument text. Legitimate payloads
/// (e.g. a file write streamed as one tool call) can be multi-MiB, so this
/// is a runaway bound, not a normal-size limit: past it the accumulator
/// stops appending and keeps a truncation marker in `text()` so the settle
/// parse surfaces the failure explicitly instead of growing without bound.
const MAX_ACCUMULATED_ARGUMENT_BYTES: usize = 8 * 1024 * 1024;
const ARGUMENT_TRUNCATION_MARKER: &str = "\u{2026}[truncated]";

/// Truncate `text` to the accumulator cap (on a char boundary, leaving room
/// for the marker) and append the marker. Returns whether it truncated.
fn truncate_argument_text(text: &mut String) -> bool {
    if text.len() <= MAX_ACCUMULATED_ARGUMENT_BYTES {
        return false;
    }
    let budget = MAX_ACCUMULATED_ARGUMENT_BYTES.saturating_sub(ARGUMENT_TRUNCATION_MARKER.len());
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(ARGUMENT_TRUNCATION_MARKER);
    true
}

/// Streamed tool-call argument JSON with a best-effort parsed preview (port of
/// the TS `StreamingJsonAccumulator`).
///
/// Re-parsing the whole buffer on every delta is quadratic in the argument
/// size, so past `EAGER_PARSE_LENGTH` the preview is refreshed only after the
/// buffer grew by 1/16 since the last parse, keeping total parse work linear.
/// Callers still parse `text` with [`parse_streaming_json`] when the block
/// ends.
pub struct StreamingJsonAccumulator {
    text: String,
    /// Buffer length in UTF-16 code units, the metric of the TS reference
    /// (`String::length`); maintained incrementally so `append` stays O(delta).
    len_utf16: usize,
    parsed_length: usize,
    /// Set once the cap was hit: further deltas are dropped and `text`
    /// carries [`ARGUMENT_TRUNCATION_MARKER`] at its tail.
    truncated: bool,
}

impl StreamingJsonAccumulator {
    pub fn new(text: impl Into<String>) -> Self {
        let mut text = text.into();
        let truncated = truncate_argument_text(&mut text);
        let len_utf16 = text.chars().map(char::len_utf16).sum();
        Self {
            text,
            len_utf16,
            parsed_length: 0,
            truncated,
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Appends a delta and returns a fresh partial parse, or `None` while the
    /// refresh is throttled (the caller keeps the previous preview).
    pub fn append(&mut self, delta: &str) -> Option<Value> {
        if self.truncated {
            // Cap already hit: drop the delta, keep the marked text (and
            // the caller's last preview) unchanged.
            return None;
        }
        if self.text.len() + delta.len() > MAX_ACCUMULATED_ARGUMENT_BYTES {
            let budget = MAX_ACCUMULATED_ARGUMENT_BYTES
                .saturating_sub(ARGUMENT_TRUNCATION_MARKER.len())
                .saturating_sub(self.text.len());
            let mut end = budget.min(delta.len());
            while end > 0 && !delta.is_char_boundary(end) {
                end -= 1;
            }
            let kept = &delta[..end];
            self.len_utf16 += kept.chars().map(char::len_utf16).sum::<usize>();
            self.text.push_str(kept);
            self.len_utf16 += ARGUMENT_TRUNCATION_MARKER
                .chars()
                .map(char::len_utf16)
                .sum::<usize>();
            self.text.push_str(ARGUMENT_TRUNCATION_MARKER);
            self.truncated = true;
            // One forced parse at the crossing so the preview reflects the
            // truncation (later appends return `None` above).
            return Some(self.parse());
        }
        self.text.push_str(delta);
        self.len_utf16 += delta.chars().map(char::len_utf16).sum::<usize>();
        let length = self.len_utf16;
        // `length - parsed_length < parsed_length / 16` (the TS float
        // comparison) in exact integer form.
        if length > EAGER_PARSE_LENGTH && 16 * (length - self.parsed_length) < self.parsed_length {
            return None;
        }
        Some(self.parse())
    }

    /// Parses text not covered by the last returned parse; `None` when the
    /// preview is already current.
    pub fn flush(&mut self) -> Option<Value> {
        (self.parsed_length != self.len_utf16).then(|| self.parse())
    }

    fn parse(&mut self) -> Value {
        self.parsed_length = self.len_utf16;
        parse_streaming_json(Some(&self.text))
    }
}

impl Default for StreamingJsonAccumulator {
    fn default() -> Self {
        Self::new(String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_complete_json() {
        assert_eq!(parse_streaming_json(Some(r#"{"a":1}"#)), json!({"a": 1}));
    }

    #[test]
    fn repairs_invalid_escapes() {
        // \q is invalid; repair doubles the backslash.
        assert_eq!(
            parse_json_with_repair(r#"{"a":"\q"}"#).unwrap(),
            json!({"a": "\\q"})
        );
        // Raw control characters get escaped.
        assert_eq!(
            parse_json_with_repair("{\"a\":\"x\ny\"}").unwrap(),
            json!({"a": "x\ny"})
        );
    }

    #[test]
    fn parses_partial_strings() {
        assert_eq!(
            parse_partial_json("{\"a\": \"b").unwrap(),
            json!({"a": "b"})
        );
        assert_eq!(parse_partial_json("[1, 2, 3").unwrap(), json!([1, 2, 3]));
        assert_eq!(
            parse_partial_json("{\"arr\": [1, 2").unwrap(),
            json!({"arr": [1, 2]})
        );
    }

    #[test]
    fn parses_partial_string_split_in_low_surrogate_escape() {
        // EOF splitting the low-surrogate `\u` escape is truncation of the
        // string, not invalid input: the recovered prefix closes cleanly.
        assert_eq!(
            parse_partial_json("{\"a\": \"x\\uD83D\\uDE").unwrap(),
            json!({"a": "x"})
        );
        assert_eq!(
            parse_partial_json("[\"x\\uD83D\\uDE0").unwrap(),
            json!(["x"])
        );
    }

    #[test]
    fn drops_incomplete_keys_and_literals() {
        assert_eq!(parse_partial_json("{\"a\"").unwrap(), json!({}));
        assert_eq!(parse_partial_json("{\"a\": tru").unwrap(), json!({}));
        assert_eq!(
            parse_partial_json("{\"name\": \"John\", \"ag").unwrap(),
            json!({"name": "John"})
        );
    }

    #[test]
    fn parses_partial_numbers() {
        assert_eq!(parse_partial_json("[12").unwrap(), json!([12]));
        assert_eq!(parse_partial_json("{\"n\": 12.").unwrap(), json!({"n": 12}));
        assert_eq!(parse_partial_json("{\"n\": 1e").unwrap(), json!({"n": 1}));
        // Integers above i64::MAX keep the exact u64 representation strict
        // parsing produces, instead of degrading to f64.
        assert_eq!(
            parse_partial_json("[9223372036854775808]").unwrap(),
            serde_json::from_str::<Value>("[9223372036854775808]").unwrap()
        );
        assert_eq!(
            parse_partial_json("[18446744073709551615").unwrap(),
            json!([u64::MAX])
        );
    }

    #[test]
    fn fails_on_invalid_input() {
        assert!(parse_partial_json("xyz").is_err());
        assert!(parse_partial_json("{").is_ok()); // empty object partial
        assert!(parse_partial_json("{\"a\": @}").is_err());
    }

    #[test]
    fn streaming_fallback_returns_object() {
        assert_eq!(parse_streaming_json(None), json!({}));
        assert_eq!(parse_streaming_json(Some("  ")), json!({}));
        assert_eq!(parse_streaming_json(Some("garbage {")), json!({}));
    }
    #[test]
    fn repair_tool_call_arguments_is_explicit_and_bounded() {
        // Failure list (not derived from the code): empty payload, valid
        // JSON, invalid escape, truncated string/object, and genuinely
        // malformed input.
        // Empty / whitespace is a legitimate empty object.
        assert_eq!(
            repair_tool_call_arguments(""),
            ToolArgsRepair::Ok(json!({}))
        );
        assert_eq!(
            repair_tool_call_arguments("   "),
            ToolArgsRepair::Ok(json!({}))
        );
        // Already-valid JSON passes through unrepaired.
        assert_eq!(
            repair_tool_call_arguments("{\"a\":1}"),
            ToolArgsRepair::Ok(json!({"a": 1}))
        );
        // Invalid escape is repaired once.
        assert_eq!(
            repair_tool_call_arguments("{\"a\":\"\\q\"}"),
            ToolArgsRepair::Ok(json!({"a": "\\q"}))
        );
        // Truncated string / object recover as a partial value.
        assert_eq!(
            repair_tool_call_arguments("{\"a\": \"b"),
            ToolArgsRepair::Ok(json!({"a": "b"}))
        );
        assert_eq!(
            repair_tool_call_arguments("{\"a\": [1, 2"),
            ToolArgsRepair::Ok(json!({"a": [1, 2]}))
        );
        // Genuinely malformed input is an explicit failure, never a silent {}.
        assert!(matches!(
            repair_tool_call_arguments("xyz"),
            ToolArgsRepair::Failed { .. }
        ));
        assert!(matches!(
            repair_tool_call_arguments("{\"a\": @}"),
            ToolArgsRepair::Failed { .. }
        ));
    }

    #[test]
    fn accumulator_keeps_exact_live_parse_while_small() {
        let mut acc = StreamingJsonAccumulator::default();
        assert_eq!(acc.flush(), None);
        // `\q` is an invalid escape and the raw newline is invalid JSON: the
        // preview must still track the repaired partial parse exactly.
        let text = concat!(
            r#"{"command":"say \"hi\"","note":"bad \q escape","#,
            r#""multi":"line"#,
            "\n",
            r#"break"}"#
        );
        for ch in text.chars() {
            let mut one = [0u8; 4];
            let preview = acc.append(ch.encode_utf8(&mut one));
            assert_eq!(preview, Some(parse_streaming_json(Some(acc.text()))));
        }
    }

    #[test]
    fn accumulator_throttles_large_buffers_to_linear_parse_work_and_flushes_the_tail() {
        let mut acc = StreamingJsonAccumulator::default();
        let payload = format!(r#"{{"content":"{}"}}"#, "x".repeat(256 * 1024));
        let mut last_parsed_length = 0usize;
        let mut parses = 0usize;
        for offset in (0..payload.len()).step_by(16) {
            let delta = &payload[offset..(offset + 16).min(payload.len())];
            if acc.append(delta).is_some() {
                parses += 1;
                last_parsed_length = acc.text().len();
            } else {
                // The ASCII payload makes byte length equal the TS
                // `text.length` (UTF-16 code units).
                assert!(acc.text().len() - last_parsed_length < last_parsed_length / 16 + 1);
            }
        }
        assert!(parses < 700);
        assert_eq!(acc.flush(), Some(parse_streaming_json(Some(acc.text()))));
        assert_eq!(acc.flush(), None);
    }

    #[test]
    fn accumulator_caps_runaway_argument_text() {
        // Construction past the cap truncates with a marker and stays capped.
        let mut acc =
            StreamingJsonAccumulator::new("x".repeat(MAX_ACCUMULATED_ARGUMENT_BYTES + 16));
        assert!(acc.text().len() <= MAX_ACCUMULATED_ARGUMENT_BYTES);
        assert!(acc.text().ends_with(ARGUMENT_TRUNCATION_MARKER));
        let capped = acc.text().to_string();
        assert_eq!(acc.append("more"), None);
        assert_eq!(acc.text(), capped);

        // Crossing the cap via append truncates the same way.
        let mut acc = StreamingJsonAccumulator::default();
        acc.append(&"y".repeat(MAX_ACCUMULATED_ARGUMENT_BYTES + 16));
        assert!(acc.text().len() <= MAX_ACCUMULATED_ARGUMENT_BYTES);
        assert!(acc.text().ends_with(ARGUMENT_TRUNCATION_MARKER));
    }

    // Benchmark, not a CI test: measures the throttled accumulator against
    // the pre-PR per-delta reparse. Run with:
    // cargo test -p uh-ai --release accumulator_benchmark -- --ignored --nocapture
    #[test]
    #[ignore = "benchmark; see the comment above for the run command"]
    fn accumulator_benchmark_10k_deltas() {
        // Synthetic tool-call arguments through a 10k-delta stream: the
        // per-delta whole-buffer reparse (pre-PR behavior) vs the
        // growth-throttled accumulator.
        let payload = format!(
            r#"{{"content":"{}","path":"/tmp/stream.json"}}"#,
            "x".repeat(150 * 1024)
        );
        let delta_count = 10_000usize;
        let delta_len = payload.len().div_ceil(delta_count);

        let mut parses = 0usize;
        let mut parsed_bytes = 0usize;
        let started = std::time::Instant::now();
        let mut buffer = String::new();
        for offset in (0..payload.len()).step_by(delta_len) {
            buffer.push_str(&payload[offset..(offset + delta_len).min(payload.len())]);
            let _ = parse_streaming_json(Some(&buffer));
            parses += 1;
            parsed_bytes += buffer.len();
        }
        let per_delta_reparse = started.elapsed();

        let mut parses_after = 0usize;
        let mut parsed_bytes_after = 0usize;
        let started = std::time::Instant::now();
        let mut acc = StreamingJsonAccumulator::default();
        for offset in (0..payload.len()).step_by(delta_len) {
            if acc
                .append(&payload[offset..(offset + delta_len).min(payload.len())])
                .is_some()
            {
                parses_after += 1;
                parsed_bytes_after += acc.text().len();
            }
        }
        let accumulator = started.elapsed();

        eprintln!(
            "accumulator_benchmark_10k_deltas payload_bytes={} deltas={} \
             per_delta_reparse parses={parses} parsed_bytes={parsed_bytes} elapsed_ms={:.1} \
             accumulator parses={parses_after} parsed_bytes={parsed_bytes_after} elapsed_ms={:.1}",
            payload.len(),
            delta_count,
            per_delta_reparse.as_secs_f64() * 1000.0,
            accumulator.as_secs_f64() * 1000.0,
        );
    }
}
