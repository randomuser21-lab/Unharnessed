//! The screen as the views paint it: a grid of cells in true colours. It
//! goes to the terminal through ratatui's buffer (in the colours the
//! terminal has).

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::style::{Modifier, Style};

use crate::text::Glyph;
use crate::theme::{Depth, Rgb, BG, INK};

/// How a cell's character is set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Marks {
    bold: bool,
    italic: bool,
    underline: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cell {
    ch: char,
    more: Option<Arc<str>>,
    fg: Rgb,
    bg: Rgb,
    marks: Marks,
    /// The second cell of the wide glyph before it.
    tail: bool,
}

impl Cell {
    fn blank(bg: Rgb) -> Cell {
        Cell {
            ch: ' ',
            more: None,
            fg: INK,
            bg,
            marks: Marks::default(),
            tail: false,
        }
    }
}

pub(crate) struct Canvas {
    pub width: u16,
    pub height: u16,
    cells: Vec<Cell>,
    /// Whether every cell is still the blank page: lets `reset` skip a
    /// redundant full-grid fill when nothing was drawn since the last one.
    blank: bool,
}

impl Canvas {
    /// A page of `width` by `height` cells.
    #[must_use]
    pub(crate) fn new(width: u16, height: u16) -> Canvas {
        Canvas {
            width,
            height,
            cells: vec![Cell::blank(BG); usize::from(width) * usize::from(height)],
            blank: true,
        }
    }

    /// Make this an all-blank page of `width` by `height`, keeping the cells
    /// already allocated when the size has not changed.
    pub(crate) fn reset(&mut self, width: u16, height: u16) {
        if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            let cells = usize::from(width) * usize::from(height);
            // The cells that were there come back blank; the ones a resize
            // added already are.
            let kept = self.cells.len().min(cells);
            self.cells.resize(cells, Cell::blank(BG));
            self.cells[..kept].fill(Cell::blank(BG));
            self.blank = true;
        } else if !self.blank {
            self.cells.fill(Cell::blank(BG));
            self.blank = true;
        }
    }

    /// Whether `other` shows the same page: the same size and the same cells.
    #[cfg(test)]
    pub(crate) fn same_as(&self, other: &Canvas) -> bool {
        self.width == other.width && self.height == other.height && self.cells == other.cells
    }

    /// Write `cell` at `at`.
    fn set(&mut self, at: usize, cell: Cell) {
        self.cells[at] = cell;
    }

    fn at(&self, x: u16, y: u16) -> Option<usize> {
        (x < self.width && y < self.height)
            .then(|| usize::from(y) * usize::from(self.width) + usize::from(x))
    }

    /// Whatever wide glyph lies over the cell goes: both its cells come back blank.
    fn clear(&mut self, x: u16, y: u16) {
        let Some(at) = self.at(x, y) else { return };
        self.blank = false;
        if self.cells[at].tail && x > 0 {
            let bg = self.cells[at - 1].bg;
            self.set(at - 1, Cell::blank(bg));
        }
        if usize::from(x) + 1 < usize::from(self.width) && self.cells[at + 1].tail {
            let bg = self.cells[at + 1].bg;
            self.set(at + 1, Cell::blank(bg));
        }
        let bg = self.cells[at].bg;
        self.set(at, Cell::blank(bg));
    }

    /// `from..to` of row `y`, widened to whole glyphs: a range that begins
    /// or ends inside a wide glyph takes the whole of it, so neither cell
    /// of the pair is left holding the other's half — a blank head beside
    /// a tinted tail, or a tail blanked over the head's old ground.
    fn glyph_range(&self, y: u16, from: u16, to: u16) -> (u16, u16) {
        let to = to.min(self.width);
        let from = from.min(to);
        if from >= to {
            return (from, to);
        }
        let mut from = from;
        let mut to = to;
        if self.at(from, y).is_some_and(|at| self.cells[at].tail) && from > 0 {
            from -= 1;
        }
        if self.at(to - 1, y).is_some_and(|at| !self.cells[at].tail)
            && self.at(to, y).is_some_and(|at| self.cells[at].tail)
        {
            to += 1;
        }
        (from, to)
    }

    /// Cells `from..to` of row `y` come back blank, the page behind them:
    /// what is drawn there next lies over what was.
    pub(crate) fn wipe(&mut self, y: u16, from: u16, to: u16) {
        self.blank = false;
        let (from, to) = self.glyph_range(y, from, to);
        for x in from..to {
            self.clear(x, y);
            if let Some(at) = self.at(x, y) {
                self.set(at, Cell::blank(BG));
            }
        }
    }

    /// Cells `from..to` of row `y` take `rgb` behind them, at `alpha` over what was there.
    pub(crate) fn fill(&mut self, y: u16, from: u16, to: u16, rgb: Rgb, alpha: f32) {
        self.blank = false;
        let (from, to) = self.glyph_range(y, from, to);
        for x in from..to {
            if let Some(at) = self.at(x, y) {
                self.cells[at].bg = self.cells[at].bg.mix(rgb, alpha);
            }
        }
    }

    /// `glyphs` on row `y` from `x`, as far as `end` (not included); what
    /// does not fit is not drawn. `alpha` scales every glyph's own.
    pub(crate) fn put(&mut self, x: u16, y: u16, end: u16, glyphs: &[Glyph], alpha: f32) {
        self.blank = false;
        let end = end.min(self.width);
        let mut x = x;
        for glyph in glyphs {
            // No glyph fills more than two cells (see `Glyph::width`): a
            // wider claim is drawn in the two a terminal can give it,
            // tail and all, never with stale cells left under it.
            let cells = u16::from(glyph.width).min(2);
            if cells == 0 {
                continue;
            }
            if usize::from(x) + usize::from(cells) > usize::from(end) {
                break;
            }
            self.clear(x, y);
            if cells == 2 {
                self.clear(x + 1, y);
            }
            let Some(at) = self.at(x, y) else { break };
            if let Some((tint, strength)) = glyph.ink.bg {
                for cell in &mut self.cells[at..at + usize::from(cells)] {
                    cell.bg = cell.bg.mix(tint, strength * alpha);
                }
            }
            {
                let cell = &mut self.cells[at];
                cell.ch = glyph.ch;
                cell.more.clone_from(&glyph.more);
                cell.fg = cell.bg.mix(glyph.ink.rgb, glyph.ink.alpha * alpha);
                cell.marks = Marks {
                    bold: glyph.ink.bold,
                    italic: glyph.ink.italic,
                    underline: glyph.ink.underline,
                };
            }
            if cells == 2 {
                self.set(
                    at + 1,
                    Cell {
                        tail: true,
                        ..self.cells[at + 1].clone()
                    },
                );
            }
            x += cells;
        }
    }

    /// The rows a selection from `(x1, y1)` to `(x2, y2)` covers, in
    /// reading order: each row `y`, and the cells `from..to` it covers,
    /// clipped to a page of `width` by `height`. Linear, as a terminal
    /// selects: from the anchor cell to the end of its row, the rows
    /// between whole, then the last row from its start to the pointer
    /// cell — whichever way the drag went.
    #[cfg(test)]
    fn selection_rows(
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        width: u16,
        height: u16,
    ) -> Vec<(u16, u16, u16)> {
        if width == 0 || height == 0 {
            return Vec::new();
        }
        let ((sx, sy), (ex, ey)) = if (y1, x1) <= (y2, x2) {
            ((x1, y1), (x2, y2))
        } else {
            ((x2, y2), (x1, y1))
        };
        let last_y = height - 1;
        if sy > last_y {
            return Vec::new();
        }
        (sy..=ey.min(last_y))
            .filter_map(|y| {
                let from = if y == sy { sx.min(width) } else { 0 };
                let to = if y == ey {
                    ex.saturating_add(1).min(width)
                } else {
                    width
                };
                (from < to).then_some((y, from, to))
            })
            .collect()
    }

    /// The text a linear selection from `(x1, y1)` to `(x2, y2)` covers,
    /// row by row: trailing spaces dropped, a wide glyph's second cell
    /// skipped, blank edge lines gone.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn text(&self, x1: u16, y1: u16, x2: u16, y2: u16) -> String {
        let mut lines: Vec<String> = Vec::new();
        for (y, from, to) in Self::selection_rows(x1, y1, x2, y2, self.width, self.height) {
            let mut row = String::new();
            for x in from..to {
                if let Some(at) = self.at(x, y) {
                    let cell = &self.cells[at];
                    if !cell.tail {
                        row.push(cell.ch);
                        if let Some(more) = &cell.more {
                            row.push_str(more);
                        }
                    }
                }
            }
            while row.ends_with(' ') {
                row.pop();
            }
            lines.push(row);
        }
        while lines.first().is_some_and(String::is_empty) {
            lines.remove(0);
        }
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        lines.join("\n")
    }

    /// The screen into ratatui's buffer, in the colours the terminal has.
    ///
    /// The whole grid is written. A row could be left alone where the buffer
    /// already holds it, but the buffer is not ours to presume on: ratatui
    /// resets it (a resize, a terminal made again), and a row skipped then is
    /// never drawn — the screen goes black but for what changes. ratatui's
    /// own flush is the diff that spares the terminal; this copy is cheap.
    pub(crate) fn render(&self, buffer: &mut Buffer, depth: Depth) {
        let area = buffer.area;
        // Reused across cells so a glyph with trailing marks needs no fresh
        // String per cell; the common single-char case skips it entirely.
        let mut symbol = [0u8; 64];
        // The style of the last cell, with the ink it was built from: a row
        // is long runs of one ink, so the style of a run is built once.
        let mut run: Option<(Rgb, Rgb, Marks, Style)> = None;
        for y in 0..self.height.min(area.height) {
            for x in 0..self.width.min(area.width) {
                let Some(at) = self.at(x, y) else { continue };
                let cell = &self.cells[at];
                let Some(target) = buffer.cell_mut((area.x + x, area.y + y)) else {
                    continue;
                };
                if cell.tail {
                    // Hidden by the wide glyph before it, as ratatui expects.
                    target.reset();
                    continue;
                }
                if let Some(more) = &cell.more {
                    let mut used = cell.ch.encode_utf8(&mut symbol).len();
                    let extra = more.as_bytes();
                    if used + extra.len() <= symbol.len() {
                        symbol[used..used + extra.len()].copy_from_slice(extra);
                        used += extra.len();
                        // Built from a char and a `str`, so it is valid UTF-8.
                        let text = std::str::from_utf8(&symbol[..used]).unwrap_or("\u{fffd}");
                        target.set_symbol(text);
                    } else {
                        let mut text = String::from(cell.ch);
                        text.push_str(more);
                        target.set_symbol(&text);
                    }
                } else {
                    target.set_char(cell.ch);
                }
                let style = match run {
                    Some((fg, bg, marks, style))
                        if fg == cell.fg && bg == cell.bg && marks == cell.marks =>
                    {
                        style
                    }
                    _ => {
                        let mut modifier = Modifier::empty();
                        modifier.set(Modifier::BOLD, cell.marks.bold);
                        modifier.set(Modifier::ITALIC, cell.marks.italic);
                        modifier.set(Modifier::UNDERLINED, cell.marks.underline);
                        let style = Style::new()
                            .fg(depth.color(cell.fg))
                            .bg(depth.color(cell.bg))
                            .add_modifier(modifier);
                        run = Some((cell.fg, cell.bg, cell.marks, style));
                        style
                    }
                };
                target.set_style(style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Style;

    use super::Canvas;
    use crate::text::{glyphs, Glyph, Ink};
    use crate::theme::{Depth, BG, INK};

    fn page() -> Canvas {
        let mut canvas = Canvas::new(8, 3);
        for (y, row) in ["abcdefgh", "ijklmnop", "qrstuvwx"].iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                let (x, y) = (u16::try_from(x).unwrap_or(0), u16::try_from(y).unwrap_or(0));
                if let Some(at) = canvas.at(x, y) {
                    canvas.cells[at].ch = ch;
                }
            }
        }
        canvas
    }

    // How a linear selection can go wrong: a rectangle taken instead (the
    // rows between cut at the anchor and pointer columns, the anchor's row
    // not run to its end, the pointer's row not run from its start); a
    // drag backwards read forwards; one row read as several; a pointer
    // past the page taken unclipped.
    #[test]
    fn a_selection_runs_from_the_anchor_to_the_pointer() {
        let canvas = page();
        assert_eq!(canvas.text(2, 0, 5, 2), "cdefgh\nijklmnop\nqrstuv");
        assert_eq!(canvas.text(5, 2, 2, 0), "cdefgh\nijklmnop\nqrstuv");
        assert_eq!(canvas.text(2, 1, 5, 1), "klmn");
        assert_eq!(canvas.text(5, 1, 2, 1), "klmn");
        assert_eq!(canvas.text(3, 1, 3, 1), "l");
        assert_eq!(canvas.text(6, 0, 99, 99), "gh\nijklmnop\nqrstuvwx");
        assert_eq!(canvas.text(99, 99, 6, 0), "gh\nijklmnop\nqrstuvwx");
    }

    // The buffer is not ours to presume on. ratatui resets it when it resizes,
    // and a terminal made again starts blank: a frame that wrote only the rows
    // that changed left the rest of the page off the screen, and the report was
    // a screen gone black but for the row the caret sat on. So a frame writes
    // every cell, whatever the buffer held before.
    #[test]
    fn a_frame_writes_every_cell_whatever_the_buffer_held() {
        let mut next = page();
        // Row 1 of the page changes: rows 0 and 2 do not.
        next.put(0, 1, 8, &glyphs("ZZZZ", Ink::text(), 0), 1.0);
        let area = Rect::new(0, 0, 8, 3);

        let mut full = Buffer::empty(area);
        next.render(&mut full, Depth::True);

        let mut blank = Buffer::empty(area);
        next.render(&mut blank, Depth::True);
        assert_eq!(blank, full, "a blank buffer takes the whole page");

        // A buffer holding another page, and one holding text of its own.
        let mut stale = Buffer::empty(area);
        page().render(&mut stale, Depth::True);
        stale.set_string(0, 0, "XXXXXXXX", Style::default());
        next.render(&mut stale, Depth::True);
        assert_eq!(stale, full, "a stale buffer takes the whole page");
    }

    // A surface operation that begins or ends inside a wide glyph closes
    // the pair: tinting the tail's half tints the head too, wiping from
    // the tail wipes the head, and what is written over either half next
    // inherits one ground, not a notch of the old one.
    #[test]
    fn a_wide_glyph_is_never_split_by_a_surface() {
        let mut canvas = Canvas::new(8, 3);
        canvas.put(2, 0, 8, &glyphs("\u{4e2d}", Ink::text(), 0), 1.0);
        let head = canvas.at(2, 0).expect("the head");
        assert!(canvas.cells[head + 1].tail, "the second cell is its tail");
        canvas.fill(0, 3, 5, INK, 1.0);
        assert_eq!(canvas.cells[head].bg, INK, "the head took the tint");
        assert_eq!(canvas.cells[head + 1].bg, INK, "and its tail with it");

        canvas.wipe(0, 3, 6);
        assert_eq!(
            canvas.cells[head].ch, ' ',
            "the head is wiped with its tail"
        );
        assert_eq!(canvas.cells[head].bg, BG);
        assert!(!canvas.cells[head].tail);
        assert_eq!(canvas.cells[head + 1].bg, BG);
        assert!(!canvas.cells[head + 1].tail);
    }

    #[test]
    fn a_glyph_wider_than_two_cells_is_drawn_in_two() {
        let mut canvas = Canvas::new(8, 3);
        let wide = Glyph {
            ch: 'X',
            more: None,
            width: 3,
            ink: Ink::text(),
            src: 0,
        };
        canvas.put(0, 0, 8, std::slice::from_ref(&wide), 1.0);
        let head = canvas.at(0, 0).expect("the glyph");
        assert_eq!(canvas.cells[head].ch, 'X');
        assert!(canvas.cells[head + 1].tail, "its second cell is its tail");
        assert_eq!(canvas.cells[head + 2].ch, ' ', "no third cell is taken");
    }
}
