//! Text as the screen takes it: one glyph per grapheme cluster with the
//! cells it fills, cleaned of what would drive the terminal, and broken into
//! rows.

use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::theme::{Rgb, ACCENT, DANGER, FAINT, INK, MUTED};

/// How a glyph is drawn. Its colour lies over what is under it at `alpha`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Ink {
    pub rgb: Rgb,
    pub alpha: f32,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// A tint behind it, over the surface (inline code, a port's pill).
    pub bg: Option<(Rgb, f32)>,
}

impl Ink {
    #[must_use]
    pub(crate) const fn of(rgb: Rgb, alpha: f32) -> Ink {
        Ink {
            rgb,
            alpha,
            bold: false,
            italic: false,
            underline: false,
            bg: None,
        }
    }

    #[must_use]
    pub(crate) const fn text() -> Ink {
        Ink::of(INK, 1.0)
    }

    #[must_use]
    pub(crate) const fn muted() -> Ink {
        Ink::of(INK, MUTED)
    }

    #[must_use]
    pub(crate) const fn faint() -> Ink {
        Ink::of(INK, FAINT)
    }

    #[must_use]
    pub(crate) const fn accent() -> Ink {
        Ink::of(ACCENT, 1.0)
    }

    #[must_use]
    pub(crate) const fn danger() -> Ink {
        Ink::of(DANGER, 1.0)
    }

    #[must_use]
    pub(crate) const fn bold(mut self) -> Ink {
        self.bold = true;
        self
    }

    #[must_use]
    pub(crate) const fn italic(mut self) -> Ink {
        self.italic = true;
        self
    }

    #[must_use]
    pub(crate) const fn alpha(mut self, alpha: f32) -> Ink {
        self.alpha = alpha;
        self
    }

    #[must_use]
    pub(crate) const fn on(mut self, rgb: Rgb, alpha: f32) -> Ink {
        self.bg = Some((rgb, alpha));
        self
    }
}

/// One grapheme cluster on the screen.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Glyph {
    pub ch: char,
    /// The rest of its cluster: combining marks, joiners.
    pub more: Option<Arc<str>>,
    /// The cells it fills, 1 or 2; 0 for a line break.
    pub width: u8,
    pub ink: Ink,
    /// Its byte in the text it renders: the streaming wave times it by that.
    pub src: u32,
}

impl Glyph {
    #[must_use]
    pub(crate) fn is_break(&self) -> bool {
        self.ch == '\n'
    }

    #[must_use]
    pub(crate) fn is_space(&self) -> bool {
        self.ch == ' '
    }

    /// The bytes of the text it renders.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.ch.len_utf8() + self.more.as_ref().map_or(0, |more| more.len())
    }
}

/// `text`'s glyphs, their `src` counted from `src`. A cluster that fills no
/// cell is left out; `text` is expected clean ([`clean`]).
#[must_use]
pub(crate) fn glyphs(text: &str, ink: Ink, src: u32) -> Vec<Glyph> {
    let mut out = Vec::with_capacity(text.len());
    for (at, cluster) in text.grapheme_indices(true) {
        let at = src.saturating_add(u32::try_from(at).unwrap_or(u32::MAX));
        if cluster == "\n" || cluster == "\r\n" {
            out.push(Glyph {
                ch: '\n',
                more: None,
                width: 0,
                ink,
                src: at,
            });
            continue;
        }
        let width = UnicodeWidthStr::width(cluster).min(2);
        if width == 0 {
            continue;
        }
        let mut chars = cluster.chars();
        let Some(ch) = chars.next() else { continue };
        let rest = chars.as_str();
        out.push(Glyph {
            ch,
            more: (!rest.is_empty()).then(|| rest.into()),
            width: width as u8,
            ink,
            src: at,
        });
    }
    out
}

/// The cells `glyphs` fill.
#[must_use]
pub(crate) fn width(glyphs: &[Glyph]) -> usize {
    glyphs.iter().map(|glyph| usize::from(glyph.width)).sum()
}

/// The cells `text` fills, without building its glyphs: the same sum
/// [`width`] gives, grapheme by grapheme, capped at two cells each.
#[must_use]
pub(crate) fn width_of(text: &str) -> usize {
    text.grapheme_indices(true)
        .map(|(_, cluster)| UnicodeWidthStr::width(cluster).min(2))
        .sum()
}

/// `text`'s words on one line, the runs of space between them gone.
#[must_use]
pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (at, word) in text.split_whitespace().enumerate() {
        if at > 0 {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Text that came from outside (a command's output, the model's words) made
/// safe to put on the screen: no escape sequence and no control character
/// reaches the terminal, a carriage return restarts its line as a terminal
/// would, a tab becomes spaces.
#[must_use]
pub(crate) fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    Strip::default().feed(&mut out, text);
    out
}

/// The cleaning of a text that comes in pieces, as an answer streams in: what
/// one piece needs to know of the ones before it, so that cleaning the pieces
/// one after another gives exactly what [`clean`] gives of them all at once —
/// a carriage return still knows the line it rewrites, a tab the column it
/// lands on, and an escape sequence cut in two is read whole.
#[derive(Clone, Debug, Default)]
pub(crate) struct Strip {
    /// The line being written: where it starts in the text cleaned so far,
    /// and how many characters it holds.
    line: usize,
    column: usize,
    /// A carriage return seen, not followed by a line feed so far.
    returned: bool,
}

impl Strip {
    /// Cleans `text` onto the end of `out`; answers how many bytes of it were
    /// taken. All of them, but for the tail of an escape sequence this piece
    /// ends inside: that is left for the next piece, so that a sequence split
    /// in two is read as the one sequence it is. A text that ends inside one
    /// and never goes on is cleaned as it stands: the sequence is dropped.
    pub(crate) fn feed(&mut self, out: &mut String, text: &str) -> usize {
        let mut chars = text.chars().peekable();
        // Where the character being read starts in `text`.
        let mut at = 0;
        while let Some(ch) = chars.next() {
            let ahead = at;
            at += ch.len_utf8();
            if ch == '\r' {
                self.returned = true;
                continue;
            }
            if self.returned {
                self.returned = false;
                if ch != '\n' {
                    out.truncate(self.line);
                    self.column = out[self.line..].chars().count();
                }
            }
            match ch {
                '\n' => {
                    out.push('\n');
                    self.line = out.len();
                    self.column = 0;
                }
                '\t' => {
                    for _ in 0..4 - self.column % 4 {
                        out.push(' ');
                        self.column += 1;
                    }
                }
                '\u{1b}' => {
                    // What follows an ESC is read to its end; a text that ends
                    // inside one keeps that sequence for the next piece.
                    let Some(read) = skip_escape(&mut chars) else {
                        return ahead;
                    };
                    // What it read never came through this loop: counted here.
                    at += read;
                }
                // The C0 and C1 controls, and what reorders or hides text.
                '\u{0}'..='\u{1f}'
                | '\u{7f}'..='\u{9f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}' => {}
                _ => {
                    out.push(ch);
                    self.column += 1;
                }
            }
        }
        text.len()
    }
}

/// What follows an ESC, to its end: a CSI sequence, a string (OSC, DCS and
/// the like, closed by BEL or ESC \\), or a two- or three-character escape.
/// Answers how many bytes it took to the end of it; `None` when the text ran
/// out first, and the sequence is then to be read again with what comes next.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<usize> {
    let mut bytes = 0;
    match step(chars, &mut bytes)? {
        '[' => {
            for ch in chars.by_ref() {
                bytes += ch.len_utf8();
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    return Some(bytes);
                }
            }
            None
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            while let Some(ch) = step(chars, &mut bytes) {
                if ch == '\u{7}' {
                    return Some(bytes);
                }
                if ch == '\u{1b}' {
                    // Either it ends the string, or it starts `ESC \\`: at the
                    // text's end that is not yet known, and the sequence waits.
                    match chars.peek() {
                        Some('\\') => {
                            step(chars, &mut bytes);
                            return Some(bytes);
                        }
                        Some(_) => return Some(bytes),
                        None => return None,
                    }
                }
            }
            None
        }
        // A character set's designation: one more character.
        '(' | ')' | '*' | '+' | '#' | '%' | ' ' => step(chars, &mut bytes).map(|_| bytes),
        // A two-character escape, whole.
        _ => Some(bytes),
    }
}

/// The next character, and how many bytes it took.
fn step(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, bytes: &mut usize) -> Option<char> {
    let ch = chars.next()?;
    *bytes += ch.len_utf8();
    Some(ch)
}

/// Rows of at most `width` cells: broken at spaces, inside a word longer
/// than a row, and at each line break. The spaces a row breaks at are left
/// out; those that start a line stay (an indent).
#[must_use]
pub(crate) fn wrap(glyphs: Vec<Glyph>, width: usize) -> Vec<Vec<Glyph>> {
    if width == 0 {
        return Vec::new();
    }
    let mut rows = Rows {
        width,
        done: Vec::new(),
        row: Vec::new(),
        used: 0,
        spaces: Vec::new(),
        word: Vec::new(),
        first: true,
    };
    for glyph in glyphs {
        if glyph.is_break() {
            rows.place();
            rows.end_row();
            rows.spaces.clear();
            rows.first = true;
        } else if glyph.is_space() {
            rows.place();
            rows.spaces.push(glyph);
        } else {
            rows.word.push(glyph);
        }
    }
    rows.place();
    rows.end_row();
    rows.done
}

/// The rows [`wrap`] builds.
struct Rows {
    width: usize,
    done: Vec<Vec<Glyph>>,
    row: Vec<Glyph>,
    used: usize,
    /// The spaces since the last word.
    spaces: Vec<Glyph>,
    /// The word being read.
    word: Vec<Glyph>,
    /// On a line's first row: the spaces that start it are its indent.
    first: bool,
}

impl Rows {
    fn end_row(&mut self) {
        self.done.push(std::mem::take(&mut self.row));
        self.used = 0;
    }

    /// One glyph, on the next row when this one is full; one wider than a row is left out.
    fn push(&mut self, glyph: Glyph) {
        let cells = usize::from(glyph.width);
        if cells > self.width {
            return;
        }
        if self.used + cells > self.width {
            self.end_row();
            self.first = false;
        }
        self.used += cells;
        self.row.push(glyph);
    }

    /// The word read, after the spaces before it, or on the next row without them.
    fn place(&mut self) {
        if self.word.is_empty() {
            return;
        }
        let spaces = std::mem::take(&mut self.spaces);
        let word = std::mem::take(&mut self.word);
        let fits = self.used + width(&spaces) + width(&word) <= self.width;
        if !fits && !self.row.is_empty() {
            self.end_row();
            self.first = false;
        } else if !self.row.is_empty() || self.first {
            for glyph in spaces {
                self.push(glyph);
            }
        }
        for glyph in word {
            self.push(glyph);
        }
    }
}

/// Rows of at most `width` cells, broken wherever a row is full and at each
/// line break: code keeps its columns.
#[must_use]
pub(crate) fn wrap_hard(glyphs: Vec<Glyph>, width: usize) -> Vec<Vec<Glyph>> {
    if width == 0 {
        return Vec::new();
    }
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut used = 0;
    for glyph in glyphs {
        if glyph.is_break() {
            rows.push(std::mem::take(&mut row));
            used = 0;
            continue;
        }
        let cells = usize::from(glyph.width);
        if cells > width {
            continue;
        }
        if used + cells > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        used += cells;
        row.push(glyph);
    }
    rows.push(row);
    rows
}

/// `glyphs` on one row of at most `width` cells: cut, with an ellipsis, when
/// they do not fit. A line break ends them.
#[must_use]
pub(crate) fn fit(mut glyphs: Vec<Glyph>, width: usize) -> Vec<Glyph> {
    if let Some(at) = glyphs.iter().position(Glyph::is_break) {
        glyphs.truncate(at);
    }
    if self::width(&glyphs) <= width {
        return glyphs;
    }
    let Some(room) = width.checked_sub(1) else {
        return Vec::new();
    };
    let mut used = 0;
    let mut keep = 0;
    for glyph in &glyphs {
        if used + usize::from(glyph.width) > room {
            break;
        }
        used += usize::from(glyph.width);
        keep += 1;
    }
    let ink = glyphs.get(keep).map_or_else(Ink::faint, |glyph| glyph.ink);
    let src = glyphs.get(keep).map_or(0, |glyph| glyph.src);
    glyphs.truncate(keep);
    glyphs.push(Glyph {
        ch: '…',
        more: None,
        width: 1,
        ink: Ink { bg: None, ..ink },
        src,
    });
    glyphs
}

#[cfg(test)]
mod tests {
    use super::*;

    // What can go wrong, listed before the code was written: an escape
    // sequence reaching the terminal (colours, a title, a hyperlink, cursor
    // moves, one cut short at the end), a carriage return of a progress
    // line, a tab, a control or a text-reordering character.
    #[test]
    fn clean_keeps_the_terminal_out_of_reach() {
        for (dirty, clean_text) in [
            ("a\u{1b}[31mred\u{1b}[0m", "ared"),
            ("\u{1b}]0;title\u{7}x", "x"),
            ("\u{1b}]8;;http://a\u{1b}\\link\u{1b}]8;;\u{1b}\\", "link"),
            ("\u{1b}[2K\u{1b}[1Gline", "line"),
            ("abc\u{1b}", "abc"),
            ("abc\u{1b}[12", "abc"),
            ("\u{1b}(Bplain", "plain"),
            ("10%\r50%\r100%\n", "100%\n"),
            ("a\r\nb", "a\nb"),
            ("done\r", "done"),
            ("a\tb", "a   b"),
            ("x\n\ty", "x\n    y"),
            ("a\u{7}b\u{0}c\u{9b}d\u{7f}e", "abcde"),
            ("a\u{202e}b\u{feff}c", "abc"),
        ] {
            assert_eq!(clean(dirty), clean_text, "{dirty:?}");
        }
    }

    /// `text` cleaned in pieces of `cuts` (byte offsets, ascending): what a
    /// streaming answer does, one delta at a time, a piece that ends inside an
    /// escape sequence keeping what was not read for the next one.
    fn in_pieces(text: &str, cuts: &[usize]) -> String {
        let mut strip = Strip::default();
        let mut out = String::new();
        let mut rest = String::new();
        let mut from = 0;
        for to in cuts.iter().copied().chain(std::iter::once(text.len())) {
            rest.push_str(&text[from..to]);
            let taken = strip.feed(&mut out, &rest);
            rest.drain(..taken);
            from = to;
        }
        out
    }

    // How cleaning in pieces could differ from cleaning whole, listed before
    // the code was written: an escape sequence cut in two (a colour, an OSC
    // with its BEL or its ESC \\, a character set's designation) leaks or
    // loses what follows it; an ESC that ends a piece is eaten and the next
    // piece's sequence reaches the terminal; a carriage return at the end of
    // a piece does not rewrite the line it returns to, or rewrites it from
    // the wrong place; a tab counts its column from the piece and not from
    // its line; a control character at a piece's edge is kept or dropped.
    #[test]
    fn cleaning_in_pieces_is_cleaning_whole() {
        let texts = [
            "a\u{1b}[31mred\u{1b}[0m",
            "\u{1b}]0;title\u{7}x",
            "\u{1b}]8;;http://a\u{1b}\\link\u{1b}]8;;\u{1b}\\",
            "\u{1b}[2K\u{1b}[1Gline",
            "abc\u{1b}",
            "abc\u{1b}[12",
            "\u{1b}(Bplain",
            "10%\r50%\r100%\n",
            "a\r\nb",
            "done\r",
            "a\tb",
            "x\n\ty",
            "a\u{7}b\u{0}c\u{9b}d\u{7f}e",
            "a\u{202e}b\u{feff}c",
            // The pieces meet inside a sequence, a carriage return, a tab.
            "\u{1b}[38;5;196mx\u{1b}]8;;file:///a\u{1b}\\y\u{7}z\r\u{1b}(0w\t漢v",
            "one\r\ntwo\rthree\tfour\n\u{1b}[1;1Hfive",
        ];
        for text in texts {
            let whole = clean(text);
            // Two pieces, at every boundary there is.
            for cut in 0..=text.len() {
                if text.is_char_boundary(cut) {
                    let pieces = in_pieces(text, &[cut]);
                    assert_eq!(
                        pieces, whole,
                        "{text:?} cut at {cut} (two pieces): {pieces:?} != {whole:?}"
                    );
                }
            }
            // Three pieces, at every pair of boundaries: an OSC's BEL, its
            // ESC \\, a designation's character, each in a piece of its own.
            for first in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                for second in (first..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                    assert_eq!(
                        in_pieces(text, &[first, second]),
                        whole,
                        "{text:?} cut at {first} and {second} (three pieces)"
                    );
                }
            }
            // And one byte at a time, which cuts every sequence there is.
            let every: Vec<usize> = (1..text.len())
                .filter(|at| text.is_char_boundary(*at))
                .collect();
            assert_eq!(in_pieces(text, &every), whole, "{text:?} a byte at a time");
        }
    }

    fn rows(text: &str, width: usize) -> Vec<String> {
        wrap(glyphs(text, Ink::text(), 0), width)
            .iter()
            .map(|row| {
                let mut text = String::new();
                for glyph in row {
                    text.push(glyph.ch);
                    text.push_str(glyph.more.as_deref().unwrap_or_default());
                }
                text
            })
            .collect()
    }

    // Listed before the code: a word longer than a row, a wide character
    // where one cell is left, a combining mark cut from its letter, the
    // spaces a row breaks at, an indent, an indent wider than the row, a
    // row of no cell or of one.
    #[test]
    fn wrap_breaks_where_it_should() {
        assert_eq!(rows("aaa bbb ccc", 7), ["aaa bbb", "ccc"]);
        assert_eq!(rows("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(rows("ab漢", 3), ["ab", "漢"]);
        assert_eq!(rows("aaa   bbb", 3), ["aaa", "bbb"]);
        assert_eq!(rows("  x y", 10), ["  x y"]);
        assert_eq!(rows("a\n\nb", 5), ["a", "", "b"]);
        assert_eq!(rows("e\u{301}x", 1), ["e\u{301}", "x"]);
        assert_eq!(rows("漢a", 1), ["a"]);
        assert_eq!(rows("anything", 0).len(), 0);
    }

    #[test]
    fn no_row_is_wider_than_asked() {
        let text = "      indented, a-very-long-word-without-any-space 漢字漢字漢字 e\u{301}\u{301} 👩‍👩‍👧 end\n\n  \n x";
        for cells in 1..=24 {
            for row in wrap(glyphs(text, Ink::text(), 0), cells) {
                assert!(
                    width(&row) <= cells,
                    "{cells} cells: a row of {}",
                    width(&row)
                );
            }
            for row in wrap_hard(glyphs(text, Ink::text(), 0), cells) {
                assert!(
                    width(&row) <= cells,
                    "{cells} cells, hard: a row of {}",
                    width(&row)
                );
            }
            assert!(width(&fit(glyphs(text, Ink::text(), 0), cells)) <= cells);
        }
    }
}
