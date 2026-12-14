//! The `compress` call's `content` argument: ONE plain string holding every
//! range, each block starting with its `mNNNNN–mNNNNN optional topic` header
//! line followed by that block's summary markdown.
//!
//! Design from billion-context (MIT,
//! <https://github.com/ranxianglei/billion-context> @935d3ae); no code is
//! ported. The single-string line form and its refusals come from
//! `kernel/src/parse-compress-input.ts` (`splitLineEntries`, `parseLineEntry`,
//! `UNRECOGNIZED_REF_SEP_RE`), narrowed to the one form this fork advertises
//! (the reference's JSON-array, salvaged and object shapes are not accepted —
//! V0 decision 10 keeps ONE plain string, so there is nothing to salvage).
//!
//! This module only splits the string. It does not validate a ref: the range
//! grammar belongs to [`super::range`], which reads the extracted range list
//! and names the faulty item. That split is why an unrecognised separator
//! (`m00150 => m00168`) is refused HERE instead of reaching the grammar: the
//! grammar would only see `m00150` and fold a pair the model did not write
//! (reference list 1, #18).
//!
//! # Failure list (written BEFORE the code; one test per line below)
//!
//! 1. `""` and whitespace-only content: refused, the how-to is restated.
//! 2. content whose first non-empty line carries no ref (`hello`, `## Notes`):
//!    refused — a compress call is ranges, never free prose.
//! 3. a header alone with no summary after it: refused, the header named
//!    (reference list 3, #9 / #4521).
//! 4. one block, one header, multi-line body: split on the header, the body
//!    kept verbatim (newlines included).
//! 5. every accepted separator (`-`, `–`, `—`, `…`, `~`, `..`, `...`, `to`,
//!    `−`, `－`) resolves the same ref pair.
//! 6. a single-ref header: `m00024 topic` is a one-entry range.
//! 7. a header with NO topic: the header is the range only.
//! 8. several blocks: each header starts a block; the previous body ends.
//! 9. a summary line that merely quotes a ref mid-line does not split a block.
//! 10. an UNRECOGNISED separator between two refs (`m00150 => m00168`) is
//!     refused by name, never narrowed to its first ref.
//! 11. a block id header (`b3`): kept as refs so [`super::range`] refuses it
//!     as a block id (one named refusal, not a silent second grammar here).
//! 12. the assembled summary is the model's headers and bodies in order, so
//!     the same `content` always yields the same stored summary.
//! 13. the block topic is the first header's topic, else derived from the
//!     first markdown heading / first body line, clamped to 60 chars.

/// The literal how-to the refusals restate, so a model that sent the wrong
/// shape is told the right one.
pub const CONTENT_HOW_TO: &str =
    "compress takes ONE 'content' STRING holding every range: each block starts with its \
'mNNNNN–mNNNNN optional topic' header line followed by that block's summary \
markdown, and blocks are separated by ONE BLANK LINE (one header line per range). \
Batch every range into one call.";

/// One parsed `content` string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// The range list, ready for [`super::range::plan`]:
    /// `m00012–m00019, m00024`.
    pub ranges: String,
    /// The summary the block stores: each header (refs and topic) followed by
    /// its body, in the model's order.
    pub summary: String,
    /// The block's short human label.
    pub topic: String,
}

/// One block of the call, before assembly.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Block {
    /// The refs part of the header, verbatim (`m00150–m00220`).
    refs: String,
    /// The optional label after the refs, verbatim.
    topic: Option<String>,
    /// The summary lines, joined by `\n`, trimmed.
    body: String,
}

/// Why a `content` string could not be read. Always phrased as a refusal, so
/// the executor can return it to the model verbatim.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    /// No block at all: empty content, or a first line with no ref.
    #[error("{CONTENT_HOW_TO} (nothing was folded)")]
    NoHeader,
    /// A header line with no summary under it.
    #[error(
        "the block header \"{header}\" has no summary after it — every block is its refs header \
         line THEN its summary text; a note about an already-folded range does not belong in the \
         batch. {CONTENT_HOW_TO} (nothing was folded)"
    )]
    MissingSummary {
        /// The header as written.
        header: String,
    },
    /// Two refs with a separator no rule accepts.
    #[error(
        "the refs in \"{header}\" are separated by something no rule accepts — refusing to narrow \
         a ref pair to its first ref (use -, –, —, …, ~, .., or to). (nothing was folded)"
    )]
    UnrecognizedSeparator {
        /// The header as written.
        header: String,
    },
    /// More than one range on one header line.
    #[error(
        "the block header \"{header}\" puts more than one range on one line — one header line per \
         range (\"m00012–m00019 topic\" then a blank line then \"m00024 topic\"), because the folded \
         block shows its coverage from that line and a second range here would be claimed but \
         never folded. Refusing to narrow it to the first range. (nothing was folded)"
    )]
    SecondRange {
        /// The header as written.
        header: String,
    },
}

/// Conservative token estimate of a text, saturating (the counter the whole
/// fold decision uses). Plain chars/4 undercounts CJK roughly 4x (one
/// Han/kana/hangul character is about one token, not a quarter), which let
/// oversized summaries slip under `MAX_SUMMARY_TOKENS` and the net-shrink
/// gate. Weight CJK/fullwidth characters at one token each and every other
/// character at a quarter token, in quarter-token units: pure-ASCII results
/// are identical to the old chars/4 estimate.
#[must_use]
pub fn tokens(text: &str) -> u32 {
    let quarters = text
        .chars()
        .fold(0u64, |sum, c| sum.saturating_add(if is_cjk(c) { 4 } else { 1 }));
    u32::try_from(quarters.div_ceil(4)).unwrap_or(u32::MAX)
}

/// Han, kana, hangul syllables/jamo and fullwidth forms: scripts whose
/// characters cost roughly a token each in BPE tokenizers.
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{11ff}'
        | '\u{3040}'..='\u{30ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{ac00}'..='\u{d7af}'
        | '\u{f900}'..='\u{faff}'
        | '\u{ff00}'..='\u{ff60}'
    )
}

/// Read one `compress` `content` string into ranges, summary and topic.
///
/// # Errors
/// [`ParseError`] — one named refusal for the whole call.
pub fn parse(content: &str) -> Result<Request, ParseError> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut current: Option<Block> = None;
    let mut seen_header = false;
    // A header opens the content or follows a blank line. A ref-led line INSIDE
    // a summary is body text: it is how the model quotes anchors ("m00420–m00425
    // the refresh fix") for a later decompress, and promoting it would fold a
    // range the model never asked to fold while cutting its summary in two.
    let mut opens_block = true;
    for line in content.lines() {
        let blank = line.trim().is_empty();
        let opened = if opens_block && !blank {
            header(line)?
        } else {
            None
        };
        if let Some(header) = opened {
            seen_header = true;
            if let Some(done) = current.take() {
                blocks.push(finish(done));
            }
            current = Some(Block {
                refs: header.0,
                topic: header.1,
                body: String::new(),
            });
            opens_block = false;
            continue;
        }
        opens_block = blank;
        let Some(block) = current.as_mut() else {
            // Lines before the first header carry no range: ignored, except
            // that a call with NO header at all is refused below.
            continue;
        };
        if !block.body.is_empty() {
            block.body.push('\n');
        }
        block.body.push_str(line.trim_end());
    }
    if let Some(done) = current.take() {
        blocks.push(finish(done));
    }
    if !seen_header || blocks.is_empty() {
        return Err(ParseError::NoHeader);
    }
    if let Some(header) = blocks.iter().find(|block| block.body.trim().is_empty()) {
        return Err(ParseError::MissingSummary {
            header: header_line(header),
        });
    }

    let ranges = blocks
        .iter()
        .map(|block| block.refs.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let mut summary = String::new();
    for block in &blocks {
        if !summary.is_empty() {
            summary.push_str("\n\n");
        }
        summary.push_str(&header_line(block));
        summary.push('\n');
        summary.push_str(block.body.trim());
    }
    let topic = blocks
        .iter()
        .find_map(|block| block.topic.clone())
        .unwrap_or_else(|| derive_topic(&blocks));
    Ok(Request {
        ranges,
        summary,
        topic,
    })
}

/// Trim a block's body and keep it.
fn finish(mut block: Block) -> Block {
    block.body = block.body.trim_end().to_string();
    block
}

/// `m00150–m00220 topic`, as it will read inside the summary.
fn header_line(block: &Block) -> String {
    match &block.topic {
        Some(topic) if !topic.is_empty() => format!("{} {topic}", block.refs),
        _ => block.refs.clone(),
    }
}

/// The block label when no header carried one: the first markdown heading,
/// else the first body line, clamped to 60 chars (reference list 1, #21).
fn derive_topic(blocks: &[Block]) -> String {
    for block in blocks {
        for line in block.body.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let label = line.trim_start_matches('#').trim();
            if label.is_empty() {
                continue;
            }
            return clamp(label, 60);
        }
    }
    "compressed range".to_string()
}

/// At most `limit` chars, on a char boundary.
fn clamp(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.chars().count() >= limit {
            break;
        }
        out.push(ch);
    }
    out.trim_end().to_string()
}

/// The header of one line, or `None` when the line is body text.
///
/// # Errors
/// [`ParseError::UnrecognizedSeparator`] when the line is a ref followed by a
/// separator no rule accepts and then another ref, and
/// [`ParseError::SecondRange`] when one header line carries more than one
/// range (`m00012–m00019, m00024 topic`): the grammar would read the first
/// range and drop the rest into the topic, and [`header_line`] would then
/// write a coverage the block does not hold into the stored summary — the one
/// corruption the model cannot see and cannot undo.
fn header(line: &str) -> Result<Option<(String, Option<String>)>, ParseError> {
    let trimmed = line.trim();
    let Some(end) = refs_end(trimmed) else {
        return Ok(None);
    };
    let refs = trimmed[..end].trim_end().to_string();
    let tail = &trimmed[end..];
    let topic = tail.trim();
    if carries_another_range(tail) {
        return Err(ParseError::SecondRange {
            header: trimmed.to_string(),
        });
    }
    if looks_like_unrecognized_separator(tail) {
        return Err(ParseError::UnrecognizedSeparator {
            header: trimmed.to_string(),
        });
    }
    Ok(Some((refs, (!topic.is_empty()).then(|| topic.to_string()))))
}

/// Whether a header line's tail opens another range instead of a topic: an
/// optional `,`/`;` (the list punctuation a model uses for a second range),
/// then whitespace, then a ref.
///
/// `m00012–m00019, m00024 sujet` and `m00012–m00019, m00006–m00010 sujet` both
/// answer `true`; `m00012–m00019 we fixed a, b and c` answers `false` (the
/// comma's next word is not a ref), and so does a topic that merely CONTAINS a
/// ref later on.
fn carries_another_range(tail: &str) -> bool {
    let mut rest = tail.trim_start();
    if let Some(after) = rest.strip_prefix([',', ';']) {
        rest = after.trim_start();
        return rest.split_whitespace().next().is_some_and(is_ref_like);
    }
    // A separator no rule accepts (`=>`, `->`) is the other refusal's job; a
    // bare ref here means `refs_end` already refused to pair them.
    false
}

/// The byte index just after the refs part of a line, or `None` when the line
/// does not open with a ref.
fn refs_end(line: &str) -> Option<usize> {
    let end = one_ref(line, 0)?;
    // A separator glued to the refs opens the second half of the pair.
    let mut at = end;
    let mut saw_space = false;
    while matches!(line[at..].chars().next(), Some(' ' | '\t')) {
        at += line[at..].chars().next().map_or(0, char::len_utf8);
        saw_space = true;
    }
    if at == line.len() {
        // End of line after the ref: a single-ref header.
        return Some(end);
    }
    let Some(after) = strip_separator(&line[at..]) else {
        // `m00012, m00024 topic` opens a header so that `header()` can refuse
        // the second range by name; without this the line would carry no
        // header at all and vanish into a `NoHeader` (or a previous block's
        // body), folding nothing while reading as a request.
        if carries_another_range(&line[at..]) {
            return Some(end);
        }
        // `m00012 topic` is a header; `m00012foo` is not (reference boundary
        // rule: EOL, whitespace or a separator after the ref).
        return saw_space.then_some(end);
    };
    let after = after.trim_start();
    let consumed = line.len() - after.len();
    match one_ref(line, consumed) {
        Some(second) => Some(second),
        // An open range (`m00012-`): keep the separator so the grammar names
        // it as an open range instead of a topic.
        None => Some(consumed),
    }
}

/// The byte index just after `mNNNNN` / `bNNNNN` starting at `from`, when the
/// ref there is well formed enough to be a header.
fn one_ref(line: &str, from: usize) -> Option<usize> {
    let rest = &line[from..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if !matches!(first, 'm' | 'b') {
        return None;
    }
    let mut end = None;
    for (index, ch) in chars {
        if ch.is_ascii_digit() {
            end = Some(from + index + ch.len_utf8());
            continue;
        }
        break;
    }
    end.filter(|end| *end > from + 1)
}

/// Strip one accepted separator, longest first (the grammar's own set).
fn strip_separator(text: &str) -> Option<&str> {
    for separator in [
        "...", "..", "\u{2026}", "\u{2013}", "\u{2014}", "\u{2212}", "\u{ff0d}", "-", "~",
    ] {
        if let Some(rest) = text.strip_prefix(separator) {
            return Some(rest);
        }
    }
    let rest = text.strip_prefix("to")?;
    rest.starts_with([' ', '\t']).then_some(rest)
}

/// `m00150 => m00168 topic`: a run of separator punctuation followed by a ref,
/// which no rule accepts. Refusing here is the whole point (reference list 1,
/// #18): the grammar alone would read the first ref and fold a single message
/// the model never asked for.
fn looks_like_unrecognized_separator(tail: &str) -> bool {
    let mut rest = tail;
    let mut punctuation = 0usize;
    while let Some(ch) = rest.chars().next() {
        if is_separator_punctuation(ch) || ch.is_whitespace() {
            punctuation += 1;
            rest = &rest[ch.len_utf8()..];
            continue;
        }
        break;
    }
    punctuation > 0 && rest.split_whitespace().next().is_some_and(is_ref_like)
}

/// Punctuation a model reaches for when it means "range" and the grammar does
/// not accept it. Deliberately narrow: a parenthesis or a quote before a ref is
/// ordinary prose inside a topic, not a separator.
fn is_separator_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '=' | '>' | '<' | ':' | '|' | '/' | '\\' | '\u{2192}' | '+' | '*' | '-'
    )
}

/// Whether a bare token names a ref (`m00168`, `b3`).
fn is_ref_like(token: &str) -> bool {
    one_ref(token, 0).is_some()
}

#[cfg(test)]
mod tests {
    use super::{parse, tokens, ParseError, Request, CONTENT_HOW_TO};

    fn request(content: &str) -> Request {
        parse(content).expect("content parses")
    }

    // 1: empty and whitespace-only content.
    #[test]
    fn c01_empty_content_is_refused() {
        for content in ["", "   ", "\n\n\t\n"] {
            let error = parse(content).expect_err("refused");
            assert!(matches!(error, ParseError::NoHeader), "{content:?}");
            assert!(error.to_string().contains("ONE 'content' STRING"));
            assert!(CONTENT_HOW_TO.len() > 20);
        }
    }

    // 2: a first line with no ref is not a compress call.
    #[test]
    fn c02_prose_without_a_header_is_refused() {
        for content in [
            "hello",
            "## Notes\nsummary text",
            "no refs here at all\nsummary",
        ] {
            assert_eq!(parse(content).expect_err("refused"), ParseError::NoHeader);
        }
    }

    // 3: a header with no summary is refused, and the header is named.
    #[test]
    fn c03_header_only_is_refused() {
        let error = parse("m00010–m00020 topic only").expect_err("refused");
        match &error {
            ParseError::MissingSummary { header } => {
                assert_eq!(header, "m00010–m00020 topic only");
            }
            other => panic!("expected a missing summary, got {other:?}"),
        }
        assert!(error.to_string().contains("has no summary after it"));
        // The same in a mixed batch: the batch is atomic, nothing folds. The
        // second header is announced by a blank line — without one it would be
        // body text (see c16/c19: a header opens the content or follows a
        // blank line).
        assert!(matches!(
            parse("m00001–m00005 ok\nbody\n\nm00010–m00020 no body").expect_err("refused"),
            ParseError::MissingSummary { .. }
        ));
    }

    // 4: one header, a multi-line body, kept verbatim.
    #[test]
    fn c04_one_block_multiline_body() {
        let request = request("m00001–m00003 the setup\nline one\n  line two\n");
        assert_eq!(request.ranges, "m00001–m00003");
        assert_eq!(
            request.summary,
            "m00001–m00003 the setup\nline one\n  line two"
        );
        assert_eq!(request.topic, "the setup");
    }

    // 5: every accepted separator resolves the same pair.
    #[test]
    fn c05_accepted_separators() {
        for separator in [
            "-", "\u{2013}", "\u{2014}", "\u{2026}", "~", "..", "...", " to ", "\u{2212}",
            "\u{ff0d}",
        ] {
            let content = format!("m00001{separator}m00004 t\nsummary");
            assert_eq!(
                request(&content).ranges,
                format!("m00001{separator}m00004"),
                "separator {separator:?}"
            );
        }
    }

    // 6: a single-ref header is a one-entry range.
    #[test]
    fn c06_single_ref_header() {
        let request = request("m00024 lone entry\nbody");
        assert_eq!(request.ranges, "m00024");
        assert_eq!(request.topic, "lone entry");
    }

    // 7: a header with no topic is the range only.
    #[test]
    fn c07_header_without_topic() {
        let request = request("m00012–m00019\nbody");
        assert_eq!(request.ranges, "m00012–m00019");
        assert_eq!(request.summary, "m00012–m00019\nbody");
    }

    // 8: several blocks split on each header, in the model's order.
    #[test]
    fn c08_several_blocks() {
        // The blocks are separated by a blank line: a header only opens a block
        // at the content's start or after a blank line (c16).
        let request =
            request("m00100–m00110 part A\n## A\nsummary A\n\nm00200–m00220 part B\nsummary B");
        assert_eq!(request.ranges, "m00100–m00110, m00200–m00220");
        assert_eq!(request.topic, "part A");
        assert_eq!(
            request.summary,
            "m00100–m00110 part A\n## A\nsummary A\n\nm00200–m00220 part B\nsummary B"
        );
    }

    // 9: a ref quoted mid-line inside a summary does not split the block.
    #[test]
    fn c09_internal_ref_does_not_split() {
        let request = request("m00001–m00005 head\nsee m00004 for the error\nand m00005");
        assert_eq!(request.ranges, "m00001–m00005");
        assert_eq!(
            request.summary,
            "m00001–m00005 head\nsee m00004 for the error\nand m00005"
        );
    }

    // 10: an unrecognised separator is refused, never narrowed.
    #[test]
    fn c10_unrecognized_separator_is_refused() {
        for content in [
            "m00150 => m00168 topic\nsummary",
            "m00150 => m00168\nsummary",
            "m00150 ->m00168\nsummary",
        ] {
            let error = parse(content).expect_err("refused");
            assert!(
                matches!(error, ParseError::UnrecognizedSeparator { .. }),
                "{content:?} -> {error:?}"
            );
            assert!(error.to_string().contains("refusing to narrow"));
        }
    }

    // 11: a block id is handed to the grammar, which names it properly.
    #[test]
    fn c11_block_id_is_a_header() {
        let request = request("b3 topic\nsummary");
        assert_eq!(request.ranges, "b3");
    }

    // 12: the same content always assembles the same summary.
    #[test]
    fn c12_summary_is_deterministic() {
        let content = "m00001–m00002 a\nbody\nm00005–m00006 b\nbody two";
        assert_eq!(request(content), request(content));
    }

    // 13: the topic falls back to the first heading / body line, clamped.
    #[test]
    fn c13_derived_topic() {
        assert_eq!(request("m00001–m00002\n## Findings\nx").topic, "Findings");
        let long = "y".repeat(200);
        let topic = request(&format!("m00001–m00002\n{long}")).topic;
        assert_eq!(topic.chars().count(), 60);
        // A block with no body at all is refused before a topic is derived.
        assert!(matches!(
            parse("m00001–m00002\n\n\n").expect_err("refused"),
            ParseError::MissingSummary { .. }
        ));
    }

    // 14: two ranges on one header line are refused, never narrowed: the
    // stored header line would claim a coverage the block does not hold.
    // Failure list: comma, semicolon, a second range with a topic, a block id
    // after the comma, three ranges, and a single ref followed by a comma.
    #[test]
    fn c14_second_range_on_one_header_line_is_refused() {
        for content in [
            "m00012\u{2013}m00019, m00024 sujet\nbody",
            "m00012\u{2013}m00019; m00024 sujet\nbody",
            "m00001\u{2013}m00005, m00006\u{2013}m00009 topic\nbody",
            "m00001\u{2013}m00005, b3 folded\nbody",
            "m00001\u{2013}m00005, m00006\u{2013}m00009, m00011 topic\nbody",
            "m00024, m00025 topic\nbody",
            "m00012-m00019 , m00024 sujet\nbody",
        ] {
            let error = parse(content).expect_err("refused");
            assert!(
                matches!(error, ParseError::SecondRange { .. }),
                "{content:?} -> {error:?}"
            );
            assert!(error.to_string().contains("one header line per range"));
            assert!(error.to_string().contains("nothing was folded"));
        }
    }

    // 15: a comma inside prose is ordinary topic text, not a second range:
    // the word after it is not a ref.
    #[test]
    fn c15_comma_in_prose_stays_topic_text() {
        let prose = request("m00001 \u{2013} m00005 we fixed a, b and c\nbody");
        assert_eq!(prose.ranges, "m00001 \u{2013} m00005");
        assert_eq!(prose.topic, "we fixed a, b and c");
        // A ref quoted deeper in the topic is prose too (only the word right
        // after the comma decides).
        let deeper = request("m00001\u{2013}m00005, then m00009 was the culprit\nbody");
        assert_eq!(deeper.topic, ", then m00009 was the culprit");
    }

    // 16: a summary line that merely STARTS with an anchor ref is body text,
    // not a second block: promoting it folds a range the model never asked to
    // fold and cuts its summary in two. Failure list (written before the code):
    // mid-block anchor, anchor on the last line, anchor right under the header.
    #[test]
    fn c16_ref_led_summary_line_stays_body_text() {
        for content in [
            "m00001\u{2013}m00005 head\nintro\nm00420\u{2013}m00425 fix du refresh\ntail",
            "m00001\u{2013}m00005 head\nintro\nm00420\u{2013}m00425 fix du refresh",
            "m00001\u{2013}m00005 head\nm00420\u{2013}m00425 fix du refresh",
            "m00001\u{2013}m00005 head\n- m00420\u{2013}m00425 fix\nm00006 the next one",
        ] {
            let request = request(content);
            assert_eq!(request.ranges, "m00001\u{2013}m00005", "{content:?}");
            assert_eq!(request.summary, content, "{content:?}");
        }
    }

    // 17: one block per range, separated by a blank line, still splits: the
    // documented multi-range shape keeps working, and a blank line between
    // summary paragraphs does not close the block for plain prose.
    #[test]
    fn c17_blank_line_opens_the_next_block() {
        let request = request(
            "m00001\u{2013}m00005 part A\npara one\n\npara two\n\nm00012\u{2013}m00019 part B\nsummary B",
        );
        assert_eq!(request.ranges, "m00001\u{2013}m00005, m00012\u{2013}m00019");
        assert_eq!(
            request.summary,
            "m00001\u{2013}m00005 part A\npara one\n\npara two\n\nm00012\u{2013}m00019 part B\nsummary B"
        );
    }

    // 18: the content itself may open with a header after leading blank lines.
    #[test]
    fn c18_leading_blank_lines_keep_the_first_header() {
        let request = request("\n\nm00001\u{2013}m00005 head\nbody");
        assert_eq!(request.ranges, "m00001\u{2013}m00005");
    }

    // 20: the coverage a stored header DECLARES is exactly the coverage the
    // block holds. The header line is the only thing a later reader (and the
    // model itself) sees of a folded block, so a header naming a ref the block
    // does not cover is the one corruption nothing can undo. Cases: one range,
    // two ranges, two ranges with topics, a coverage with a HOLE, a reversed
    // range.
    #[test]
    fn c20_the_stored_header_declares_exactly_the_coverage() {
        use crate::tools::compress::range;
        use std::collections::{BTreeSet, HashSet};

        fn branch(count: u32) -> range::Branch {
            range::Branch::new(
                (1..=count)
                    .map(|at| range::BranchEntry {
                        id: format!("m{at:05}"),
                        // 700 a row: the two-row cases clear the batch floor
                        // on their own, so the test measures coverage only.
                        tokens: 700,
                    })
                    .collect(),
                HashSet::new(),
            )
        }

        /// The refs the stored summary claims, read the way a later reader
        /// reads them: every header line (the first, and each line after a
        /// blank line).
        fn declared(summary: &str) -> BTreeSet<u32> {
            let mut out = BTreeSet::new();
            let mut opens = true;
            for line in summary.lines() {
                let blank = line.trim().is_empty();
                if opens && !blank {
                    if let Ok(Some((refs, _))) = super::header(line) {
                        // A header names one ref or a pair: the pair claims
                        // EVERY ref between its ends, which is the whole point.
                        let values: Vec<u32> = refs
                            .split(|ch: char| !ch.is_ascii_alphanumeric())
                            .filter_map(|token| token.strip_prefix('m'))
                            .filter_map(|digits| digits.parse().ok())
                            .collect();
                        if let (Some(low), Some(high)) = (values.iter().min(), values.iter().max())
                        {
                            out.extend(*low..=*high);
                        }
                    }
                }
                opens = blank;
            }
            out
        }

        for (content, expected, uncvrd) in [
            // one range
            ("m00001\u{2013}m00003 one\nbody", vec![1, 2, 3], 4),
            // two ranges
            (
                "m00001\u{2013}m00002 a\nbody\n\nm00005\u{2013}m00006 b\nbody",
                vec![1, 2, 5, 6],
                3,
            ),
            // two ranges, each with a topic
            (
                "m00001\u{2013}m00002 part A\nbody\n\nm00005\u{2013}m00006 part B\nbody",
                vec![1, 2, 5, 6],
                3,
            ),
            // a coverage with a hole: nothing may claim the rows in it
            (
                "m00001\u{2013}m00002 head\nbody\n\nm00007\u{2013}m00008 tail\nbody",
                vec![1, 2, 7, 8],
                5,
            ),
            // a reversed range: the set, not the direction, is what counts
            ("m00006\u{2013}m00003 reversed\nbody", vec![3, 4, 5, 6], 7),
        ] {
            let request = request(content);
            let plan = range::plan(&branch(12), &request.ranges, 20).expect("the range resolves");
            let range::Decision::Fold(plan) = plan else {
                panic!("expected a fold plan for {content:?}, got {plan:?}");
            };
            let covered: BTreeSet<u32> = plan
                .ranges
                .iter()
                .flat_map(|resolved| resolved.ids.iter())
                .map(|id| id.trim_start_matches('m').parse().expect("a numeric ref"))
                .collect();
            let claimed = declared(&request.summary);
            assert_eq!(
                claimed, covered,
                "the stored header of {content:?} claims {claimed:?} but the block covers \
                 {covered:?}"
            );
            assert_eq!(
                covered,
                expected.iter().copied().collect::<BTreeSet<u32>>(),
                "{content:?}"
            );
            assert!(
                !claimed.contains(&uncvrd),
                "{content:?} claims the hole at m{uncvrd:05}"
            );
        }
    }

    // 19: a closing header with no body is still refused, and so is one named
    // after a blank line (the blank line is what makes a line a header).
    #[test]
    fn c19_header_without_a_body_is_refused() {
        assert!(matches!(
            parse("m00001\u{2013}m00005 ok\nbody\n\nm00010\u{2013}m00020 no body")
                .expect_err("refused"),
            ParseError::MissingSummary { .. }
        ));
    }
    #[test]
    fn tokens_counts_cjk_at_a_token_per_character() {
        // ASCII keeps the old chars/4 estimate exactly.
        assert_eq!(tokens("abcdefgh"), 2);
        assert_eq!(tokens("abcde"), 2);
        // CJK: ~1 token per character, not 1/4 (the 4x undercount).
        assert_eq!(tokens("压缩压缩"), 4);
        assert_eq!(tokens(&"压".repeat(100)), 100);
        // Mixed: CJK at full weight + ASCII at quarter weight (ceil).
        assert_eq!(tokens("压缩abcd"), 3);
        assert_eq!(tokens(""), 0);
    }

}
