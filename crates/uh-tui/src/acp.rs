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
/// The two spellings of a tag closer, plain and spaced.
const CLOSES: [&str; 2] = ["</acp>", "< /acp>"];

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
        text[tag.end..].trim_start_matches([' ', '\t', '\n']),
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
/// nothing of a tag is drawn wherever this is the text being shown.
#[must_use]
pub(crate) fn prose(text: &str) -> Cow<'_, str> {
    screen(text, false)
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
    let start = match tags.first() {
        Some(tag) if text[..tag.start].trim().is_empty() && tag.end <= cut => {
            let after = &text[tag.end..cut];
            let trimmed = after.trim_start_matches([' ', '\t', '\n']);
            cut - trimmed.len()
        }
        _ => 0,
    };
    let gone: Vec<&Tag> = (tags.iter())
        .filter(|tag| tag.start >= start && tag.end <= cut)
        .collect();
    if gone.is_empty() {
        return Cow::Borrowed(&text[start..cut]);
    }
    let mut out = String::with_capacity(cut - start);
    let mut at = start;
    for tag in gone {
        out.push_str(&text[at..tag.start]);
        at = tag.end;
    }
    out.push_str(&text[at..cut]);
    Cow::Owned(out)
}

/// Where a tag a message is still streaming opens, so half of one does not
/// show at all: the last opener no closer finishes yet, outside a fenced
/// block.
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

/// One scan of `text`: its whole tags, and where a tag still being written
/// opens. The last opener seen outside a fenced block is the pending one,
/// unless it is the last whole tag itself.
fn scan(text: &str) -> (Vec<Tag>, Option<usize>) {
    let mut tags = Vec::new();
    let mut open: Option<usize> = None;
    let mut fenced = false;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            at += line.len();
            continue;
        }
        if !fenced {
            let mut from = 0;
            while let Some(found) = line[from..].find('<') {
                let at_open = from + found;
                if OPENS.iter().any(|opener| line[at_open..].starts_with(opener)) {
                    open = Some(at + at_open);
                }
                match parse(text, at + at_open) {
                    Some(tag) => {
                        from = at_open + (tag.end - at - at_open);
                        tags.push(tag);
                    }
                    None => from = at_open + 1,
                }
            }
        }
        at += line.len();
    }
    let last = tags.last().map(|tag| tag.start);
    let pending = open.filter(|open| last != Some(*open));
    (tags, pending)
}

/// The tag that opens at byte `at`, when it is whole.
fn parse(text: &str, at: usize) -> Option<Tag> {
    let after_open = text.get(at..)?;
    let opener_len = if after_open.starts_with(OPENS[0]) {
        OPENS[0].len()
    } else if after_open.starts_with(OPENS[1]) {
        OPENS[1].len()
    } else {
        return None;
    };
    let rest = &after_open[opener_len..];
    let gt = rest.find('>')?;
    let mut kind = None;
    let mut tokens = None;
    for part in rest[..gt].split_whitespace() {
        let (name, value) = part.split_once('=')?;
        let value = value.trim_matches('"');
        match name {
            "type" => kind = Some(value.to_string()),
            "tokens" => tokens = Some(value.to_string()),
            _ => return None,
        }
    }
    let kind = kind.filter(|kind| !kind.is_empty())?;
    let after = &rest[gt + 1..];
    let len = after.find(|ch: char| ch.is_whitespace() || ch == '<')?;
    let reference = &after[..len];
    let closer_len = if after[len..].starts_with(CLOSES[0]) {
        CLOSES[0].len()
    } else if after[len..].starts_with(CLOSES[1]) {
        CLOSES[1].len()
    } else {
        return None;
    };
    if reference.is_empty() {
        return None;
    }
    let _ = kind;
    let _ = tokens;
    Some(Tag {
        start: at,
        end: at + opener_len + gt + 1 + len + closer_len,
    })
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

}
