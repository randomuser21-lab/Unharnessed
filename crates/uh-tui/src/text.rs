//! Text as the screen takes it: one glyph per grapheme cluster with the
//! cells it fills, cleaned of what would drive the terminal, and broken into
//! rows.

use std::sync::Arc;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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
    clean_into(&mut out, text);
    out
}

/// The same, onto the end of `out`: a text is cleaned whole every time, as a
/// streaming answer is once a frame, so nothing carries from one cleaning to
/// the next. What `out` holds before it is taken as the line the text starts
/// on: a carriage return rewrites it, a tab lands on the columns after it.
pub(crate) fn clean_into(out: &mut String, text: &str) {
    let line = out.rfind('\n').map_or(0, |at| at + 1);
    let column = UnicodeWidthStr::width(&out[line..]);
    // `starting_at` begins a line at column 0; the line `out`
    // already holds sets the column a tab in `text` lands on.
    let mut cleaner = Cleaner::starting_at(line);
    cleaner.column = column;
    cleaner.feed_str(out, text);
}

/// Text cleaned a piece at a time, as a stream arrives: the state a whole
/// cleaning would carry across a chunk boundary — a carriage return whose
/// line the next chunk rewrites, an escape sequence cut in two — is kept
/// here, so cleaning the pieces gives what cleaning the whole text gives,
/// for the cost of the pieces alone.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cleaner {
    /// Where the line being written starts in the output.
    line: usize,
    /// The cells the current line holds, for a tab's width.
    column: usize,
    /// A carriage return seen, not followed by a line feed so far.
    returned: bool,
    esc: Esc,
}

/// Where an escape sequence stands between two characters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Esc {
    /// In the text.
    #[default]
    Normal,
    /// An ESC just read: what follows decides the sequence.
    After,
    /// Inside a CSI sequence, to its final character.
    Csi,
    /// Inside a string (OSC, DCS and the like), to BEL or ESC.
    Str,
    /// An ESC inside such a string: a following `\` ends it, any other
    /// character is text again from there.
    StrEsc,
    /// A character set's designation: one more character belongs to it.
    OneMore,
}

impl Cleaner {
    /// A cleaner for output already holding `line` bytes of the current line
    /// behind it (the line starts at the output's end, as [`clean_into`]
    /// has always begun).
    pub(crate) fn starting_at(line: usize) -> Cleaner {
        Cleaner::at(line, 0)
    }

    /// A cleaner over output whose current line starts at byte `line` and
    /// holds `column` characters.
    pub(crate) fn at(line: usize, column: usize) -> Cleaner {
        Cleaner {
            line,
            column,
            ..Cleaner::default()
        }
    }

    /// Clean `text` onto the end of `out`.
    pub(crate) fn feed_str(&mut self, out: &mut String, text: &str) {
        for ch in text.chars() {
            self.feed(out, ch);
        }
    }

    fn feed(&mut self, out: &mut String, ch: char) {
        // One character, or — an ESC inside a string that turned out not to
        // end it — the same character again as text.
        let ch = ch;
        loop {
            match self.esc {
                Esc::After => {
                    self.esc = match ch {
                        '[' => Esc::Csi,
                        ']' | 'P' | 'X' | '^' | '_' => Esc::Str,
                        '(' | ')' | '*' | '+' | '#' | '%' | ' ' => Esc::OneMore,
                        // A two-character escape, whole.
                        _ => Esc::Normal,
                    };
                    return;
                }
                Esc::Csi => {
                    if ('\u{40}'..='\u{7e}').contains(&ch) {
                        self.esc = Esc::Normal;
                    }
                    return;
                }
                Esc::Str => {
                    if ch == '\u{7}' {
                        self.esc = Esc::Normal;
                    } else if ch == '\u{1b}' {
                        self.esc = Esc::StrEsc;
                    }
                    return;
                }
                Esc::StrEsc => {
                    self.esc = Esc::Normal;
                    if ch == '\\' {
                        return;
                    }
                    // Text again, from this character on.
                    continue;
                }
                Esc::OneMore => {
                    self.esc = Esc::Normal;
                    return;
                }
                Esc::Normal => {}
            }
            if ch == '\r' {
                self.returned = true;
                return;
            }
            if self.returned {
                self.returned = false;
                if ch != '\n' {
                    out.truncate(self.line);
                    self.column = UnicodeWidthStr::width(&out[self.line..]);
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
                // What follows an ESC is read to its end; a text that ends
                // inside one drops the sequence with it (the state above
                // simply never leaves the escape).
                '\u{1b}' => self.esc = Esc::After,
                // The C0 and C1 controls, and what reorders or hides
                // text: the bidi marks and isolates, the invisible
                // operators and word joiner, the line and paragraph
                // separators, the soft hyphen.
                '\u{0}'..='\u{1f}'
                | '\u{7f}'..='\u{9f}'
                | '\u{ad}'
                | '\u{61c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}' => {}
                _ => {
                    out.push(ch);
                    self.column += ch.width().unwrap_or(0);
                }
            }
            return;
        }
    }
}

/// Rows of at most `width` cells: broken at spaces, inside a word longer
/// than a row, and at each line break. The spaces a row breaks at are left
/// out; those that start a line stay (an indent).
#[must_use]
pub(crate) fn wrap(glyphs: Vec<Glyph>, width: usize) -> Vec<Vec<Glyph>> {
    broken(glyphs, width, false)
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
    broken(glyphs, width, true)
}

/// The rows of both: broken at a word's end, or, `hard`, wherever a row is
/// full.
fn broken(glyphs: Vec<Glyph>, width: usize, hard: bool) -> Vec<Vec<Glyph>> {
    if width == 0 {
        return Vec::new();
    }
    let mut ended_with_break = false;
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
        ended_with_break = glyph.is_break();
        if hard {
            if glyph.is_break() {
                rows.end_row();
            } else {
                rows.push(glyph);
            }
        } else if glyph.is_break() {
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
    if !hard {
        rows.place();
    }
    // A trailing break already ended its row; it starts no empty
    // one after it. No glyphs at all still leave their one row.
    if !ended_with_break {
        rows.end_row();
    }
    rows.done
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
            // A sequence, a return, a designation and a tab in one text.
            (
                "\u{1b}[38;5;196mx\u{1b}]8;;file:///a\u{1b}\\y\u{7}z\r\u{1b}(0w\t漢v",
                "w   漢v",
            ),
            (
                "one\r\ntwo\rthree\tfour\n\u{1b}[1;1Hfive",
                "one\nthree   four\nfive",
            ),
        ] {
            assert_eq!(clean(dirty), clean_text, "{dirty:?}");
        }
    }

    // Listed before the code, how cleaning a stream in pieces can differ
    // from cleaning it whole: an escape cut at every place it can be cut
    // (CSI, a string ended by BEL, by ESC backslash, by an ESC that is not
    // its end, a designation), a carriage return at a chunk's end rewriting
    // the line the next chunk writes, a tab whose column the piece before
    // it set.
    #[test]
    fn cleaning_in_pieces_is_cleaning_whole() {
        for dirty in [
            "a\u{1b}[31mred\u{1b}[0m",
            "\u{1b}]0;title\u{7}x",
            "\u{1b}]8;;http://a\u{1b}\\link\u{1b}]8;;\u{1b}\\",
            "\u{1b}]8;;u\u{1b}Xafter",
            "\u{1b}(Bplain",
            "abc\u{1b}",
            "abc\u{1b}[12",
            "10%\r50%\r100%\n",
            "a\r\nb",
            "done\r",
            "a\tb",
            "x\n\ty",
            "\u{1b}[38;5;196mx\u{1b}]8;;file:///a\u{1b}\\y\u{7}z\r\u{1b}(0w\t漢v",
            "one\r\ntwo\rthree\tfour\n\u{1b}[1;1Hfive",
            "ab\rcd\ref\n\tg",
        ] {
            let whole = clean(dirty);
            // Char by char, and in two pieces at every character boundary.
            let mut cuts: Vec<usize> = dirty.char_indices().map(|(at, _)| at).collect();
            cuts.push(dirty.len());
            for cut in &cuts {
                let mut out = String::new();
                let mut cleaner = Cleaner::default();
                cleaner.feed_str(&mut out, &dirty[..*cut]);
                cleaner.feed_str(&mut out, &dirty[*cut..]);
                assert_eq!(out, whole, "cut at {cut} of {dirty:?}");
            }
            let mut out = String::new();
            let mut cleaner = Cleaner::default();
            for ch in dirty.chars() {
                cleaner.feed_str(&mut out, &ch.to_string());
            }
            assert_eq!(out, whole, "char by char {dirty:?}");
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

    // Finding (14): a tab lands on cells, not characters: a wide
    // character before it is two cells, a combining mark is none.
    #[test]
    fn a_tab_counts_cells_not_characters() {
        assert_eq!(clean("漢\tb"), "漢  b");
        assert_eq!(clean("e\u{301}\tb"), "e\u{301}   b");
        assert_eq!(clean("漢漢\tb"), "漢漢    b");
        assert_eq!(clean("ab\tc"), "ab  c");
    }

    // Finding (15): clean_into takes what the output already holds as
    // the current line: a tab lands after it, a carriage return
    // rewrites it.
    #[test]
    fn clean_into_starts_on_the_line_already_there() {
        let mut out = String::from("ab");
        clean_into(&mut out, "\tc");
        assert_eq!(out, "ab  c");
        let mut out = String::from("ab");
        clean_into(&mut out, "\rX");
        assert_eq!(out, "X");
        let mut out = String::from("x\nab");
        clean_into(&mut out, "\rX");
        assert_eq!(out, "x\nX");
        let mut out = String::from("x\nab");
        clean_into(&mut out, "\tc");
        assert_eq!(out, "x\nab  c");
    }

    // Finding (16): invisible marks that reorder or vanish text, and
    // the soft hyphen, the line and paragraph separators: none of
    // them reaches the terminal through clean.
    #[test]
    fn clean_drops_invisible_marks_and_separators() {
        for ch in [
            '\u{200e}', '\u{200f}', '\u{061c}', '\u{2028}', '\u{2029}', '\u{2060}', '\u{2061}',
            '\u{00ad}',
        ] {
            assert_eq!(clean(&format!("a{ch}b")), "ab", "{ch:?}");
        }
        // Joiners that build a grapheme are not marks to drop.
        assert_eq!(clean("a\u{200d}b"), "a\u{200d}b");
    }

    // Finding (18): a break at the very end ends its row; it does not
    // add an empty row after it. Empty text keeps its one row.
    #[test]
    fn a_trailing_break_adds_no_empty_row() {
        assert_eq!(rows("a\n", 5), ["a"]);
        assert_eq!(rows("a\n\n", 5), ["a", ""]);
        assert_eq!(rows("\n", 5), [""]);
        assert_eq!(rows("", 5), [""]);
        let hard: Vec<String> = wrap_hard(glyphs("a\n", Ink::text(), 0), 5)
            .iter()
            .map(|row| row.iter().map(|g| g.ch).collect())
            .collect();
        assert_eq!(hard, ["a"]);
    }
}
