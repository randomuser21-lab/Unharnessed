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

#[derive(Clone, Debug)]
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

/// Fold `v` into an FNV-style hash state.
fn step(h: &mut u64, v: u64) {
    *h ^= v;
    *h = h.wrapping_mul(0x0000_0100_0000_01b3);
}

/// A cell's contribution to the page hash, from its place and its content.
fn cell_hash(at: usize, cell: &Cell) -> u64 {
    // The place, the character, its marks, and the ink it is drawn in pack
    // into two words — 21 bits of character, 4 of marks, 24 per colour — so
    // a cell costs three multiplies rather than thirteen.
    let marks = u64::from(cell.marks.bold) << 2
        | u64::from(cell.marks.italic) << 1
        | u64::from(cell.marks.underline)
        | u64::from(cell.tail) << 3;
    let fg = u64::from(cell.fg.0) << 16 | u64::from(cell.fg.1) << 8 | u64::from(cell.fg.2);
    let bg = u64::from(cell.bg.0) << 16 | u64::from(cell.bg.1) << 8 | u64::from(cell.bg.2);
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    step(&mut h, at as u64);
    step(&mut h, u64::from(cell.ch) | marks << 21 | fg << 25);
    step(&mut h, bg);
    match &cell.more {
        Some(more) => {
            step(&mut h, 1);
            for byte in more.bytes() {
                step(&mut h, u64::from(byte));
            }
        }
        None => step(&mut h, 0),
    }
    h
}

/// The content hash of one row of cells, `at` being the place of its first.
fn row_hash(cells: &[Cell], at: usize) -> u64 {
    cells.iter().enumerate().fold(0_u64, |h, (x, cell)| {
        h.wrapping_add(cell_hash(at + x, cell))
    })
}

/// The hash every row of blanks has, by row, on a page `width` wide: a page
/// reset to blank takes these instead of hashing the grid again.
fn blank_rows(width: usize, height: usize) -> Vec<u64> {
    let blank = Cell::blank(BG);
    (0..height)
        .map(|y| {
            let at = y * width;
            (0..width).fold(0_u64, |h, x| h.wrapping_add(cell_hash(at + x, &blank)))
        })
        .collect()
}

/// A row's content hash, `None` once a write has changed the row since it
/// was taken. A `Cell` so that a frame can take it out of a `&self`: the
/// question "did this row differ from the last frame?" is asked once per
/// frame, so the answer is worth caching, but a write is one store.
type Row = std::cell::Cell<Option<u64>>;

pub(crate) struct Canvas {
    pub width: u16,
    pub height: u16,
    cells: Vec<Cell>,
    /// Whether every cell is still the blank page: lets `reset` skip a
    /// redundant full-grid fill when nothing was drawn since the last one.
    blank: bool,
    /// Per row, its content hash for as long as no write has touched it.
    rows: Vec<Row>,
    /// The hash of each row of blanks at this width (see `blank_rows`).
    blanks: Vec<u64>,
}

impl Canvas {
    /// A page of `width` by `height` cells.
    #[must_use]
    pub(crate) fn new(width: u16, height: u16) -> Canvas {
        let cells = vec![Cell::blank(BG); usize::from(width) * usize::from(height)];
        let blanks = blank_rows(usize::from(width), usize::from(height));
        let rows = blanks.iter().map(|hash| Row::new(Some(*hash))).collect();
        Canvas {
            width,
            height,
            cells,
            blank: true,
            rows,
            blanks,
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
            self.blanks = blank_rows(usize::from(width), usize::from(height));
            self.rows = self
                .blanks
                .iter()
                .map(|hash| Row::new(Some(*hash)))
                .collect();
            self.blank = true;
        } else if !self.blank {
            self.cells.fill(Cell::blank(BG));
            // A blank row's hash is known already, row by row.
            for (row, hash) in self.rows.iter().zip(&self.blanks) {
                row.set(Some(*hash));
            }
            self.blank = true;
        }
    }

    /// Whether `other` shows the same page: the same size and, by the content
    /// hash each row keeps until it is written, the same cells. Only the rows
    /// a write has touched since they were last hashed are hashed, and the
    /// first row that differs settles it.
    pub(crate) fn same_as(&self, other: &Canvas) -> bool {
        self.width == other.width
            && self.height == other.height
            && (0..self.height).all(|y| self.row(y) == other.row(y))
    }

    /// The content hash of row `y`, taken again if a write has changed the
    /// row since it was last asked for.
    fn row(&self, y: u16) -> u64 {
        let row = &self.rows[usize::from(y)];
        if let Some(hash) = row.get() {
            return hash;
        }
        let width = usize::from(self.width);
        let at = usize::from(y) * width;
        let hash = row_hash(&self.cells[at..at + width], at);
        row.set(Some(hash));
        hash
    }

    /// Row `y` has changed: its hash is taken again when it is next needed.
    fn touched(&mut self, y: u16) {
        if let Some(row) = self.rows.get(usize::from(y)) {
            row.set(None);
        }
    }

    /// Write `cell` at `at`: the caller marks the row it is on as touched.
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
        self.touched(y);
        if self.cells[at].tail && x > 0 {
            let bg = self.cells[at - 1].bg;
            self.set(at - 1, Cell::blank(bg));
        }
        if self.at(x + 1, y).is_some_and(|next| self.cells[next].tail) {
            let bg = self.cells[at + 1].bg;
            self.set(at + 1, Cell::blank(bg));
        }
        let bg = self.cells[at].bg;
        self.set(at, Cell::blank(bg));
    }

    /// Cells `from..to` of row `y` come back blank, the page behind them:
    /// what is drawn there next lies over what was.
    pub(crate) fn wipe(&mut self, y: u16, from: u16, to: u16) {
        self.blank = false;
        self.touched(y);
        for x in from..to.min(self.width) {
            self.clear(x, y);
            if let Some(at) = self.at(x, y) {
                self.set(at, Cell::blank(BG));
            }
        }
    }

    /// Cells `from..to` of row `y` take `rgb` behind them, at `alpha` over what was there.
    pub(crate) fn fill(&mut self, y: u16, from: u16, to: u16, rgb: Rgb, alpha: f32) {
        self.blank = false;
        self.touched(y);
        for x in from..to.min(self.width) {
            if let Some(at) = self.at(x, y) {
                self.cells[at].bg = self.cells[at].bg.mix(rgb, alpha);
            }
        }
    }

    /// `glyphs` on row `y` from `x`, as far as `end` (not included); what
    /// does not fit is not drawn. `alpha` scales every glyph's own.
    pub(crate) fn put(&mut self, x: u16, y: u16, end: u16, glyphs: &[Glyph], alpha: f32) {
        self.blank = false;
        self.touched(y);
        let end = end.min(self.width);
        let mut x = x;
        for glyph in glyphs {
            let cells = u16::from(glyph.width);
            if cells == 0 {
                continue;
            }
            if x + cells > end {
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

    /// The cells a linear selection from `(x1, y1)` to `(x2, y2)` covers
    /// are marked as selected: each cell's colours are swapped, so the
    /// text reads on a lit band.
    pub(crate) fn highlight(&mut self, x1: u16, y1: u16, x2: u16, y2: u16) {
        for (y, from, to) in Self::selection_rows(x1, y1, x2, y2, self.width, self.height) {
            self.touched(y);
            for x in from..to {
                if let Some(at) = self.at(x, y) {
                    let cell = &mut self.cells[at];
                    std::mem::swap(&mut cell.fg, &mut cell.bg);
                }
            }
        }
        self.blank = false;
    }

    /// The screen into ratatui's buffer, in the colours the terminal has.
    ///
    /// `shown` is the page the buffer already holds — the one last drawn to
    /// the terminal: a row whose cells are the same on both is left as it
    /// is, since the buffer already shows it. `None` writes the whole grid.
    pub(crate) fn render(&self, shown: Option<&Canvas>, buffer: &mut Buffer, depth: Depth) {
        let area = buffer.area;
        let shown = shown.filter(|shown| (shown.width, shown.height) == (self.width, self.height));
        // Reused across cells so a glyph with trailing marks needs no fresh
        // String per cell; the common single-char case skips it entirely.
        let mut symbol = [0u8; 64];
        // The style of the last cell, with the ink it was built from: a row
        // is long runs of one ink, so the style of a run is built once.
        let mut run: Option<(Rgb, Rgb, Marks, Style)> = None;
        for y in 0..self.height.min(area.height) {
            if shown.is_some_and(|shown| shown.row(y) == self.row(y)) {
                continue;
            }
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

    use super::{Canvas, BG, INK};
    use crate::text::{glyphs, Ink};
    use crate::theme::{Depth, RAISED};

    fn page() -> Canvas {
        let mut canvas = Canvas::new(8, 3);
        for (y, row) in ["abcdefgh", "ijklmnop", "qrstuvwx"].iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                let (x, y) = (u16::try_from(x).unwrap_or(0), u16::try_from(y).unwrap_or(0));
                if let Some(at) = canvas.at(x, y) {
                    canvas.cells[at].ch = ch;
                    canvas.touched(y);
                }
            }
        }
        canvas
    }

    fn swapped(canvas: &Canvas, x: u16, y: u16) -> bool {
        canvas
            .at(x, y)
            .is_some_and(|at| canvas.cells[at].fg == BG && canvas.cells[at].bg == INK)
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

    // A write that leaves its row looking unchanged makes `same_as` call two
    // different pages the same, and the terminal keeps the frame before it:
    // so each way of writing is checked after the page has been hashed once.
    // (A row that was touched but did not change must still compare equal,
    // or every frame would be written again.)
    #[test]
    fn every_write_shows_up_when_the_next_frame_is_compared() {
        let one = Canvas::new(8, 3);
        let blank = Canvas::new(8, 3);

        let mut written = Canvas::new(8, 3);
        assert!(written.same_as(&blank), "two blank pages");
        written.put(1, 1, 8, &glyphs("ab", Ink::text(), 0), 1.0);
        assert!(!written.same_as(&blank), "a glyph written");

        let mut filled = Canvas::new(8, 3);
        assert!(filled.same_as(&blank));
        filled.fill(2, 0, 8, RAISED, 1.0);
        assert!(!filled.same_as(&blank), "a row's background filled");

        // A fill at full transparency changes nothing on the screen, but it
        // does touch the row: the hash has to tell the two apart.
        let mut faint = Canvas::new(8, 3);
        assert!(faint.same_as(&blank));
        faint.fill(2, 0, 8, RAISED, 0.0);
        assert!(faint.same_as(&blank), "a fill that changed no colour");

        let mut wiped = Canvas::new(8, 3);
        wiped.put(1, 1, 8, &glyphs("ab", Ink::text(), 0), 1.0);
        assert!(!wiped.same_as(&blank));
        wiped.wipe(1, 1, 8);
        assert!(wiped.same_as(&blank), "the row wiped back to blanks");

        let mut lit = page();
        let plain = page();
        assert!(lit.same_as(&plain));
        lit.highlight(0, 1, 2, 2);
        assert!(!lit.same_as(&plain), "a selection marked");

        // A page reset to blank takes the blank hashes of its width: taken at
        // the wrong width, the two pages would never compare equal again.
        let mut resized = Canvas::new(4, 2);
        resized.put(0, 0, 4, &glyphs("abcd", Ink::text(), 0), 1.0);
        resized.reset(8, 3);
        assert!(resized.same_as(&blank), "reset to the size of a blank page");
        assert!(one.same_as(&Canvas::new(8, 3)));
    }

    // The buffer holds the frame last drawn; a row whose cells are the same
    // on both pages is left as it is. Skipping a row that did change, or
    // writing over a buffer that came from another page, is a wrong glyph on
    // the screen: so the frame written this way has to be the frame a full
    // render gives, cell for cell.
    #[test]
    fn a_changed_frame_writes_only_the_rows_that_changed() {
        let shown = page();
        let mut next = page();
        // Row 1 of the page changes; rows 0 and 2 do not.
        next.put(0, 1, 8, &glyphs("ZZZZ", Ink::text(), 0), 1.0);
        let area = Rect::new(0, 0, 8, 3);

        let mut full = Buffer::empty(area);
        next.render(None, &mut full, Depth::True);

        let mut buffer = Buffer::empty(area);
        shown.render(None, &mut buffer, Depth::True);
        next.render(Some(&shown), &mut buffer, Depth::True);
        assert_eq!(buffer, full, "the same cells as a whole-grid render");

        // A row that did not change is not written at all: what is in the
        // buffer behind it survives.
        let mut probe = Buffer::empty(area);
        shown.render(None, &mut probe, Depth::True);
        probe.set_string(0, 0, "XXXXXXXX", Style::default());
        next.render(Some(&shown), &mut probe, Depth::True);
        assert_eq!(
            probe.cell((0, 0)).map(ratatui::buffer::Cell::symbol),
            Some("X")
        );

        // A page of another size is nothing the buffer can skip.
        let mut other = Buffer::empty(area);
        next.render(Some(&Canvas::new(4, 2)), &mut other, Depth::True);
        assert_eq!(other, full, "another size renders the whole grid");
    }

    #[test]
    fn the_highlight_covers_the_same_cells() {
        let mut canvas = page();
        canvas.highlight(2, 0, 5, 2);
        for (x, y) in [(2, 0), (7, 0), (0, 1), (7, 1), (0, 2), (5, 2)] {
            assert!(swapped(&canvas, x, y), "({x}, {y}) selected");
        }
        for (x, y) in [(0, 0), (1, 0), (6, 2), (7, 2)] {
            assert!(!swapped(&canvas, x, y), "({x}, {y}) not selected");
        }
    }
}
