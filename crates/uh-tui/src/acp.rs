//! ACP addressability tags: harness metadata the screen does not show.
//! A tag may open a message or be copied into its prose; either way it is
//! stripped before drawing, in both spellings the wire has used (with and
//! without the space after the bracket), so no raw tag, no ref row and no
//! compact mark of one ever reaches the screen. A fenced block keeps its
//! text: what it quotes is data. A doubly-spaced tag is not a tag: it is a
//! body quoting one, kept readable and left alone.

use std::borrow::Cow;

/// The two spellings of a tag opener: the plain one the harness writes,
/// and the spaced one a neutralised body carries. Both are stripped.
const OPENS: [&str; 2] = ["<acp ", "< acp "];

/// One tag found in a text, in byte offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tag {
    pub start: usize,
    pub end: usize,
}

/// The tag `text` opens on, and what follows it: leading whitespace and the
/// break under the tag are dropped. `None` when the text does not open on one,
/// which is every sentence that merely quotes a tag.
#[cfg(test)]
#[must_use]
pub(crate) fn head(text: &str) -> Option<(Tag, &str)> {
    let tags = find(text);
    let tag = tags.first()?;
    if !text[..tag.start].trim().is_empty() {
        return None;
    }
    Some((
        tag.clone(),
        text[tag.end..].trim_start_matches([' ', '\t', '\r', '\n']),
    ))
}

/// `text` with every tag removed. Tags in a fenced block are quoted data
/// and stay as they are.
#[cfg(test)]
#[must_use]
pub(crate) fn inline(text: &str) -> Cow<'_, str> {
    let tags = find(text);
    if tags.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for tag in tags {
        out.push_str(&text[at..tag.start]);
        at = tag.end;
    }
    out.push_str(&text[at..]);
    Cow::Owned(out)
}

/// `text` as prose: a leading tag dropped and every other tag removed, so
/// nothing of a tag is drawn wherever this is the text being shown. A tag
/// still being written on the last line is held back whole too, so the
/// streaming surfaces that show prose (a thought, a side answer) never
/// draw half of one; a tag-like mention the text has already settled on
/// an earlier line is plain text there and stays.
#[must_use]
pub(crate) fn prose(text: &str) -> Cow<'_, str> {
    let (tags, pending) = scan(text);
    shown(text, &tags, pending.unwrap_or(text.len()))
}

/// `text` as the screen shows it, in one scan of it: a leading tag dropped
/// (with the whitespace after it), every other whole tag removed, and —
/// while `streaming` — everything from a tag still being written held
/// back. What [`head`], [`pending`] and [`inline`] would each have done on
/// their own, composed as the drawing of a streaming answer composed them.
#[must_use]
pub(crate) fn screen(text: &str, streaming: bool) -> Cow<'_, str> {
    let (tags, pending) = scan(text);
    let cut = if streaming {
        pending.unwrap_or(text.len())
    } else {
        text.len()
    };
    shown(text, &tags, cut)
}

/// `tags` in `text[..cut]`, with a head tag and the whitespace after it
/// dropped. Everything past `cut` is held back, tag or not.
fn shown<'a>(text: &'a str, tags: &[Tag], cut: usize) -> Cow<'a, str> {
    let start = match tags.first() {
        Some(tag) if text[..tag.start].trim().is_empty() && tag.end <= cut => {
            let after = &text[tag.end..cut];
            let trimmed = after.trim_start_matches([' ', '\t', '\r', '\n']);
            cut - trimmed.len()
        }
        _ => 0,
    };
    if !tags.iter().any(|tag| tag.start >= start && tag.end <= cut) {
        return Cow::Borrowed(&text[start..cut]);
    }
    let mut out = String::with_capacity(cut - start);
    let mut at = start;
    for tag in tags
        .iter()
        .filter(|tag| tag.start >= start && tag.end <= cut)
    {
        out.push_str(&text[at..tag.start]);
        at = tag.end;
    }
    out.push_str(&text[at..cut]);
    Cow::Owned(out)
}

/// Where a tag a message is still streaming opens, so half of one does not
/// show at all: the first opener no closer has finished yet, outside a
/// fenced block — a half-written opener at the very end included.
#[cfg(test)]
#[must_use]
pub(crate) fn pending(text: &str) -> Option<usize> {
    scan(text).1
}

/// The tags in `text`, in order. A fenced block is skipped: what it quotes
/// is data, not metadata.
#[cfg(test)]
#[must_use]
pub(crate) fn find(text: &str) -> Vec<Tag> {
    scan(text).0
}

/// One scan of `text`: its whole tags, and where a tag still being
/// written opens. A tag is one line's business, and text still
/// arriving only extends the last line, so only an opener on that
/// line (unterminated) can still be finished: an opener on a closed
/// line is the plain text it has settled as, whole tag after it or
/// not. Nothing is searched past the end of a line.
fn scan(text: &str) -> (Vec<Tag>, Option<usize>) {
    let mut tags = Vec::new();
    let mut pending: Option<usize> = None;
    let mut fenced: Option<(char, usize)> = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let line_end = at + line.len();
        pending = None;
        if let Some((ch, len, rest)) = fence_mark(line) {
            match fenced {
                Some(open) => {
                    if ch == open.0 && len >= open.1 && rest.trim().is_empty() {
                        fenced = None;
                    }
                }
                None => {
                    if !(ch == '`' && rest.contains('`')) {
                        fenced = Some((ch, len));
                    }
                }
            }
            at = line_end;
            continue;
        }
        if fenced.is_none() {
            let mut from = 0;
            while from < line.len() {
                let Some(found) = line[from..].find('<') else {
                    break;
                };
                let at_open = from + found;
                let abs = at + at_open;
                let Some(header) = opener_at(text, abs, line_end) else {
                    from = at_open + 1;
                    continue;
                };
                if pending.is_none() {
                    pending = Some(abs);
                }
                // No '>' left on this line: no later opener here can
                // finish a tag either. Stop rather than rescanning to
                // the line's end for every opener on it.
                if !line[at_open..].contains('>') {
                    break;
                }
                match parse(text, abs, header, line_end) {
                    Some(tag) => {
                        if pending == Some(tag.start) {
                            pending = None;
                        }
                        from = tag.end - at;
                        tags.push(tag);
                    }
                    None => from = at_open + 1,
                }
            }
        }
        at = line_end;
    }
    if fenced.is_none() {
        if let Some(start) = partial_opener(text) {
            if pending.is_none() {
                pending = Some(start);
            }
        }
    }
    // A text ending on its break has no line still being written.
    let pending = if text.ends_with('\n') { None } else { pending };
    (tags, pending)
}

/// Where a full opener (`<acp` or `< acp`, then blanks) starts at `at`
/// within `limit`: the byte its attributes start at. A second blank
/// after the `<` is the neutralised quoting of a body, not an opener.
fn opener_at(text: &str, at: usize, limit: usize) -> Option<usize> {
    let rest = text.get(at..limit)?;
    let bytes = rest.as_bytes();
    let mut pos = if rest.starts_with("<acp") {
        4
    } else if rest.starts_with("< acp") {
        5
    } else {
        return None;
    };
    if !matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        return None;
    }
    while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    Some(at + pos)
}

/// A half-written opener the text ends on: the longest suffix of it
/// that an opener (`<acp` or `< acp`) could still grow from.
fn partial_opener(text: &str) -> Option<usize> {
    let opens = [OPENS[0].trim_end(), OPENS[1].trim_end()];
    for len in (1..=5).rev() {
        if text.len() < len {
            continue;
        }
        let Some(suffix) = text.get(text.len() - len..) else {
            continue;
        };
        if opens.iter().any(|open| open.starts_with(suffix)) {
            return Some(text.len() - len);
        }
    }
    None
}

/// A fence line: its character, the run's length and what follows it,
/// blanks at its head aside. Three or more of one char.
fn fence_mark(line: &str) -> Option<(char, usize, &str)> {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let len = trimmed.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    Some((ch, len, &trimmed[ch.len_utf8() * len..]))
}

/// The tag that opens at byte `at` (its attributes at `header`), when
/// it is whole within `limit`. Attribute spacing and any further
/// attributes — priced or bare — do not matter; a kind is required,
/// as it always has been. The reference may be empty, and blanks may
/// stand either side of it.
fn parse(text: &str, at: usize, header: usize, limit: usize) -> Option<Tag> {
    let bytes = text.as_bytes();
    let mut gt = None;
    let mut quoted = false;
    let mut pos = header;
    while pos < limit {
        match bytes[pos] {
            b'"' => quoted = !quoted,
            b'>' if !quoted => {
                gt = Some(pos);
                break;
            }
            b'<' | b'\n' if !quoted => return None,
            _ => {}
        }
        pos += 1;
    }
    let gt = gt?;
    let mut kind: Option<String> = None;
    let mut p = header;
    while p < gt {
        while p < gt && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        if p >= gt {
            break;
        }
        let name_at = p;
        while p < gt && !matches!(bytes[p], b' ' | b'\t' | b'=' | b'"') {
            p += 1;
        }
        if p == name_at {
            return None;
        }
        let name = &text[name_at..p];
        while p < gt && matches!(bytes[p], b' ' | b'\t') {
            p += 1;
        }
        let mut value: Option<String> = None;
        if p < gt && bytes[p] == b'=' {
            p += 1;
            while p < gt && matches!(bytes[p], b' ' | b'\t') {
                p += 1;
            }
            if p < gt && bytes[p] == b'"' {
                p += 1;
                let value_at = p;
                while p < gt && bytes[p] != b'"' {
                    p += 1;
                }
                if p >= gt {
                    return None;
                }
                value = Some(text[value_at..p].to_string());
                p += 1;
            } else {
                let value_at = p;
                while p < gt && !matches!(bytes[p], b' ' | b'\t') {
                    p += 1;
                }
                value = Some(text[value_at..p].to_string());
            }
        }
        if name == "type" {
            kind = value.filter(|value| !value.is_empty());
        }
    }
    kind?;
    let mut p = gt + 1;
    while p < limit && matches!(bytes[p], b' ' | b'\t') {
        p += 1;
    }
    while p < limit && !matches!(bytes[p], b' ' | b'\t' | b'<' | b'\n') {
        p += 1;
    }
    while p < limit && matches!(bytes[p], b' ' | b'\t') {
        p += 1;
    }
    let closer = closer_at(text, p, limit)?;
    Some(Tag {
        start: at,
        end: p + closer,
    })
}

/// A closer at `at` within `limit`: either spelling the wire has
/// used, blanks before its `>` aside. Its length.
fn closer_at(text: &str, at: usize, limit: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut p = at;
    if bytes.get(p) != Some(&b'<') {
        return None;
    }
    p += 1;
    if bytes.get(p) == Some(&b' ') {
        p += 1;
    }
    if !text.get(p..limit)?.starts_with("/acp") {
        return None;
    }
    p += 4;
    while matches!(bytes.get(p), Some(b' ' | b'\t')) {
        p += 1;
    }
    if bytes.get(p) == Some(&b'>') {
        Some(p + 1 - at)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: &str = "<acp tokens=\"88\" type=\"assistant\">m00012</acp>";
    const TAG_SPACED: &str = "< acp tokens=\"88\" type=\"assistant\">m00012< /acp>";

    #[test]
    fn a_head_tag_glued_to_prose_is_split_off() {
        let text = format!("{TAG}Here is the answer.");
        let (tag, rest) = head(&text).expect("a head tag");
        assert_eq!(&text[tag.start..tag.end], TAG);
        assert_eq!(rest, "Here is the answer.");
        assert_eq!(prose(&text).as_ref(), "Here is the answer.");
    }

    #[test]
    fn a_tag_alone_on_its_line_leaves_no_body() {
        let text = format!("{TAG}\n\nbody");
        let (tag, rest) = head(&text).expect("a head tag");
        assert_eq!(tag.end, TAG.len());
        assert_eq!(rest, "body");
    }

    #[test]
    fn a_tag_inside_prose_is_removed() {
        let text = format!("See {TAG} again.");
        assert!(head(&text).is_none());
        assert_eq!(inline(&text).as_ref(), "See  again.");
        let spaced = format!("See {TAG_SPACED} again.");
        assert_eq!(inline(&spaced).as_ref(), "See  again.");
        assert_eq!(prose(&text).as_ref(), "See  again.");
    }

    #[test]
    fn a_fenced_tag_is_quoted_data() {
        let text = format!("```\n{TAG}\n```\n");
        assert!(find(&text).is_empty());
        assert_eq!(inline(&text).as_ref(), text);
    }

    #[test]
    fn a_neutralized_body_tag_is_not_a_tag() {
        let text = "<  acp tokens=\"3\" type=\"user\">m00007<  /acp>";
        assert!(find(text).is_empty());
        assert_eq!(inline(text).as_ref(), text);
    }

    #[test]
    fn an_unclosed_tag_is_plain_text() {
        let text = "<acp tokens=\"88\" type=\"assistant\">m00012";
        assert!(find(text).is_empty());
    }

    #[test]
    fn a_tag_without_a_kind_is_plain_text() {
        let text = "<acp tokens=\"88\">m00012</acp>";
        assert!(find(text).is_empty());
    }

    #[test]
    fn two_tags_are_both_found_and_removed() {
        let other = "<acp tokens=\"2\" type=\"tool:bash\">m00031</acp>";
        let text = format!("{TAG} then {other}.");
        assert_eq!(find(&text).len(), 2);
        let out = inline(&text);
        assert_eq!(out.as_ref(), " then .");
    }

    // The screen's one scan must do what head, pending and inline did
    // composed: a head tag dropped with its whitespace, a tag in prose
    // removed, a half-written tag held back whole while streaming (and
    // shown as text when not), a fenced tag kept as data. No raw tag may
    // reach the screen in either spelling (the constants above).
    #[test]
    fn the_screen_strips_what_head_pending_and_inline_stripped() {
        for tag in [TAG, TAG_SPACED] {
            let texts = [
                format!("{tag}Here."),
                format!("  {tag}\n\nHere."),
                format!("See {tag} again."),
                format!("{tag} mid {tag} end."),
                format!("```\n{tag}\n```\nkept"),
                "no tags here".to_string(),
            ];
            let wants: [&str; 6] = [
                "Here.",
                "Here.",
                "See  again.",
                "mid  end.",
                "```\nTAGLINE\n```\nkept",
                "no tags here",
            ];
            for (text, want) in texts.iter().zip(wants) {
                let want = want.replace("TAGLINE", tag);
                assert_eq!(screen(text, false).as_ref(), want, "shown {text:?}");
                assert_eq!(screen(text, true).as_ref(), want, "streaming {text:?}");
                assert_eq!(prose(text).as_ref(), want, "prose {text:?}");
            }
            // A tag still streaming: held back whole, never half shown.
            let half = format!("done {}tokens=\"8\"", OPENS[0]);
            let opening = format!("done {}", OPENS[0]);
            assert_eq!(screen(&half, true).as_ref(), "done ");
            assert_eq!(screen(&opening, true).as_ref(), "done ");
            assert_eq!(screen(&opening, false).as_ref(), opening.as_str());
        }
        // Nothing of a tag shows: no opener, no ref, no closer.
        let both = format!("{TAG}answer {TAG}");
        let shown = screen(&both, true);
        assert!(!shown.contains("acp") && !shown.contains("m00012"), "{shown:?}");
    }

    #[test]
    fn half_a_streamed_tag_is_held_back() {
        let text = format!("{}tokens=\"8\"", OPENS[0]);
        assert_eq!(pending(&text), Some(0));
        assert_eq!(pending(&format!("{}tokens=\"8\"", OPENS[1])), Some(0));
        assert_eq!(pending(&format!("{TAG} done")), None);
    }

    // Finding (1): a tag whose '>' is on the next line panicked the scan
    // (`from` past the end of its line). A tag lives on one line; a
    // would-be tag spread over two is plain text, whole.
    #[test]
    fn a_multiline_would_be_tag_is_plain_text_not_a_panic() {
        let text = format!(
            "{}tokens=\"88\"\ntype=\"assistant\">m00012{} body",
            OPENS[0], "</acp>"
        );
        assert!(find(&text).is_empty());
        assert_eq!(inline(&text).as_ref(), text);
        assert_eq!(screen(&text, false).as_ref(), text);
        assert_eq!(screen(&text, true).as_ref(), text);
    }

    // Finding (2): half an opener at the very end, still streaming, is
    // held back whole, at whatever length it has been written so far.
    #[test]
    fn a_partial_opener_at_the_end_is_held_back() {
        for suffix in ["<", "<a", "<ac", "<acp", "< ac", "< acp"] {
            let text = format!("done {suffix}");
            assert_eq!(pending(&text), Some(5), "{text:?}");
            assert_eq!(screen(&text, true).as_ref(), "done ", "{text:?}");
            assert_eq!(prose(&text).as_ref(), "done ", "{text:?}");
        }
    }

    // Finding (3): an opener nobody closes stays pending even when a
    // whole tag follows it; the whole tag no longer overwrites it.
    #[test]
    fn an_orphan_opener_before_a_whole_tag_stays_pending() {
        let text = format!("a {}tokens=1 type=u>m1 {}tail", OPENS[0], TAG);
        assert_eq!(pending(&text), Some(2));
        assert_eq!(screen(&text, true).as_ref(), "a ");
        // The whole tag after it is still found and stripped when shown
        // finished, and the orphan (determined plain text, on an earlier
        // line) stays readable in finished prose.
        let shown = format!("a {}tokens=1 type=u>m1 {}\nlast", OPENS[0], TAG);
        assert_eq!(
            prose(&shown).as_ref(),
            format!("a {}tokens=1 type=u>m1 \nlast", OPENS[0])
        );
    }

    // Finding (4): tag-shaped variants a copied or echoed tag can take
    // are still tags. (No kind at all stays plain text: above.)
    #[test]
    fn tag_shaped_variants_are_stripped() {
        for variant in [
            "<acp tokens=\"1\" type=\"user\" id=9>m00007</acp>hi",
            "<acp tokens=\"1\" type=\"user\" hidden>m00007</acp>hi",
            "<acp tokens = \"1\" type = \"user\">m00007</acp>hi",
            "<acp\ttokens=\"1\"\ttype=\"user\">m00007</acp>hi",
            "<acp tokens=\"1\" type=\"user\">m00007 </acp>hi",
            "<acp tokens=\"1\" type=\"user\"></acp>hi",
            "<acp tokens=1 type=user>m00007</acp>hi",
            "< acp tokens=\"1\" type=\"user\">m00007< /acp >hi",
        ] {
            assert_eq!(find(variant).len(), 1, "{variant:?}");
            assert_eq!(prose(variant).as_ref(), "hi", "{variant:?}");
            assert_eq!(inline(variant).as_ref(), "hi", "{variant:?}");
        }
    }

    // Finding (6): fences are fences by their char and length, tilde
    // fences are fences, and a fence line with an info string inside a
    // block is code, not its end.
    #[test]
    fn fenced_variants_keep_their_quoted_tags() {
        for text in [
            format!("````\n```\n{TAG}\n````\n"),
            format!("~~~\n{TAG}\n~~~\n"),
            format!("```\n```rust\n{TAG}\n```\n"),
        ] {
            assert!(find(&text).is_empty(), "{text:?}");
            assert_eq!(inline(&text).as_ref(), text);
        }
        // A proper fence with an info string still opens and closes.
        let text = format!("```rust\ncode\n```\n{TAG}\nafter");
        assert_eq!(find(&text).len(), 1);
        assert_eq!(prose(&text).as_ref(), "```rust\ncode\n```\n\nafter");
    }

    // Finding (5): prose never draws half a tag being written on the
    // last line, while a determined tag-like mention in finished text
    // (an earlier line) stays as the plain text it is.
    #[test]
    fn prose_holds_back_a_half_written_tag_on_its_last_line() {
        assert_eq!(prose("thinking <acp tokens=\"8\"").as_ref(), "thinking ");
        let text = format!("{TAG}done <acp tokens=\"8\"");
        assert_eq!(prose(&text).as_ref(), "done ");
        let finished = "see <acp tokens=\"1\">words\nlast line";
        assert_eq!(prose(finished).as_ref(), finished);
    }

    // Finding (10): the break under a head tag is dropped whatever
    // spelling of line ending it takes.
    #[test]
    fn a_head_tag_followed_by_cr_leaves_the_body() {
        for ending in ["\r\n", "\r"] {
            let text = format!("{TAG}{ending}body");
            let (_, rest) = head(&text).expect("a head tag");
            assert_eq!(rest, "body", "{ending:?}");
            assert_eq!(prose(&text).as_ref(), "body", "{ending:?}");
        }
    }

    // Finding (8): many openers with no '>' anywhere must not rescan to
    // the end of the text for each of them.
    #[test]
    fn repeated_openers_without_a_close_scan_once() {
        let text = OPENS[0].repeat(1_000);
        assert!(find(&text).is_empty());
        assert_eq!(pending(&text), Some(0));
        assert_eq!(screen(&text, true).as_ref(), "");
    }
}
