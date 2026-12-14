//! ACP addressability tags as the screen shows them: the harness writes
//! `< acp tokens="88" type="assistant">m00012< /acp>` before a message, and a
//! model may copy one into its answer. The tag is metadata, not prose: it is
//! found here, then drawn as a line of its own (a mark, its ref, its kind and
//! its size), or as a compact mark inside a sentence, instead of reaching the
//! Markdown reader as raw text.

use std::borrow::Cow;

use crate::text::{glyphs, Glyph, Ink};
use crate::theme::{ACCENT, PYTHON_BLUE};

/// The tag the harness writes opens with `< acp ` and closes with `< /acp>`.
const OPEN: &str = "< acp ";
const CLOSE: &str = "< /acp>";

/// One tag found in a text, in byte offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Tag {
    pub start: usize,
    pub end: usize,
    pub reference: String,
    pub kind: String,
    /// The size the tag carried, when it carried one.
    pub tokens: Option<String>,
}

/// The mark a kind gets: the one a cell's line already carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    User,
    Assistant,
    Bash,
    Python,
    Other,
}

impl Role {
    fn of(kind: &str) -> Role {
        match kind {
            "user" => Role::User,
            "assistant" | "thinking" => Role::Assistant,
            "tool:bash" | "bash" | "execute" => Role::Bash,
            "tool:ipython" | "ipython" | "python" => Role::Python,
            _ => Role::Other,
        }
    }

    /// The two cells a line spends on its mark, as text.
    fn glyph(self) -> &'static str {
        match self {
            Role::User => "●",
            Role::Assistant => "✦",
            Role::Bash => ">_",
            Role::Python => "py",
            Role::Other => "··",
        }
    }

    /// The mark, in the cells a cell's line spends on its own.
    pub(crate) fn mark(self) -> Vec<Glyph> {
        let ink = match self {
            Role::User => Ink::of(ACCENT, 1.0),
            Role::Assistant => Ink::text(),
            Role::Bash => Ink::muted(),
            Role::Python => Ink::of(PYTHON_BLUE, 1.0),
            Role::Other => Ink::faint(),
        };
        glyphs(self.glyph(), ink, 0)
    }

    /// The kind as the line says it, the harness's `tool:` prefix gone.
    fn label(self, kind: &str) -> &str {
        match (self, kind) {
            (Role::Bash, "tool:bash" | "bash" | "execute") => "bash",
            (Role::Python, "tool:ipython" | "ipython" | "python") => "python",
            _ => kind,
        }
    }
}

/// The tag `text` opens on, and what follows it: leading whitespace and the
/// break under the tag are dropped. `None` when the text does not open on one,
/// which is every sentence that merely quotes a tag.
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

/// `text` with every tag but a leading one folded to its compact form. Tags
/// in a fenced block are quoted data and stay as they are.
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
        out.push_str(&compact(&tag));
        at = tag.end;
    }
    out.push_str(&text[at..]);
    Cow::Owned(out)
}

/// Where a tag a message is still streaming opens, so half of one does not
/// flash as raw text: the last `< acp ` no `< /acp>` closes yet, outside a
/// fenced block.
#[must_use]
pub(crate) fn pending(text: &str) -> Option<usize> {
    let last = find(text).last().map(|tag| tag.start);
    let mut fenced = false;
    let mut open = None;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            at += line.len();
            continue;
        }
        if !fenced {
            let mut from = 0;
            while let Some(found) = line[from..].find(OPEN) {
                open = Some(at + from + found);
                from += found + OPEN.len();
            }
        }
        at += line.len();
    }
    open.filter(|open| last != Some(*open))
}

/// The tags in `text`, in order. A fenced block is skipped: what it quotes
/// is data, not metadata.
#[must_use]
pub(crate) fn find(text: &str) -> Vec<Tag> {
    let mut tags = Vec::new();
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
            while let Some(open) = line[from..].find(OPEN) {
                let open = from + open;
                match parse(text, at + open) {
                    Some(tag) => {
                        from = open + (tag.end - at - open);
                        tags.push(tag);
                    }
                    None => from = open + 1,
                }
            }
        }
        at += line.len();
    }
    tags
}

/// The tag that opens at byte `at`, when it is whole.
fn parse(text: &str, at: usize) -> Option<Tag> {
    let rest = text.get(at..)?.strip_prefix(OPEN)?;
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
    if reference.is_empty() || !after[len..].starts_with(CLOSE) {
        return None;
    }
    Some(Tag {
        start: at,
        end: at + OPEN.len() + gt + 1 + len + CLOSE.len(),
        reference: reference.to_string(),
        kind,
        tokens: tokens.filter(|tokens| !tokens.is_empty()),
    })
}

/// The role a tag's kind names.
#[must_use]
pub(crate) fn role(tag: &Tag) -> Role {
    Role::of(&tag.kind)
}

/// The tag as the line's target says it: its ref.
#[must_use]
pub(crate) fn target(tag: &Tag) -> &str {
    &tag.reference
}

/// What the line says after its target: the kind, and the size it carried.
#[must_use]
pub(crate) fn meta(tag: &Tag) -> String {
    let role = role(tag);
    let kind = role.label(&tag.kind);
    match &tag.tokens {
        Some(tokens) => format!("{kind} \u{00b7} {tokens}t"),
        None => kind.to_string(),
    }
}

/// The tag where a sentence quotes it: its mark, its ref and what it is.
#[must_use]
fn compact(tag: &Tag) -> String {
    format!("{} {} · {}", role(tag).glyph(), tag.reference, meta(tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: &str = "< acp tokens=\"88\" type=\"assistant\">m00012< /acp>";

    #[test]
    fn a_head_tag_glued_to_prose_is_split_off() {
        let text = format!("{TAG}Here is the answer.");
        let (tag, rest) = head(&text).expect("a head tag");
        assert_eq!(tag.reference, "m00012");
        assert_eq!(tag.kind, "assistant");
        assert_eq!(tag.tokens.as_deref(), Some("88"));
        assert_eq!(rest, "Here is the answer.");
    }

    #[test]
    fn a_tag_alone_on_its_line_leaves_no_body() {
        let text = format!("{TAG}\n\nbody");
        let (tag, rest) = head(&text).expect("a head tag");
        assert_eq!(tag.end, TAG.len());
        assert_eq!(rest, "body");
    }

    #[test]
    fn a_tag_inside_prose_is_compact() {
        let text = format!("See {TAG} again.");
        assert!(head(&text).is_none());
        let out = inline(&text);
        assert_eq!(
            out.as_ref(),
            "See \u{2726} m00012 \u{00b7} assistant \u{00b7} 88t again."
        );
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
    }

    #[test]
    fn an_unclosed_tag_is_plain_text() {
        let text = "< acp tokens=\"88\" type=\"assistant\">m00012";
        assert!(find(text).is_empty());
    }

    #[test]
    fn a_tag_without_a_kind_is_plain_text() {
        let text = "< acp tokens=\"88\">m00012< /acp>";
        assert!(find(text).is_empty());
    }

    #[test]
    fn two_tags_are_both_found_and_folded() {
        let other = "< acp tokens=\"2\" type=\"tool:bash\">m00031< /acp>";
        let text = format!("{TAG} then {other}.");
        assert_eq!(find(&text).len(), 2);
        let out = inline(&text);
        assert!(out.contains("\u{2726} m00012"));
        assert!(out.contains(">_ m00031 \u{00b7} bash \u{00b7} 2t"));
    }

    #[test]
    fn half_a_streamed_tag_is_held_back() {
        let text = "< acp tokens=\"8";
        assert_eq!(pending(text), Some(0));
        assert_eq!(pending(&format!("{TAG} done")), None);
    }

    #[test]
    fn the_kind_chooses_mark_and_label() {
        let tag = Tag {
            start: 0,
            end: 0,
            reference: "m00031".to_string(),
            kind: "tool:ipython".to_string(),
            tokens: None,
        };
        assert_eq!(role(&tag), Role::Python);
        assert_eq!(meta(&tag), "python");
    }
}
