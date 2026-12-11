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

#[derive(Clone, Debug, PartialEq)]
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
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    step(&mut h, at as u64);
    step(&mut h, cell.ch as u64);
    step(&mut h, u64::from(cell.tail));
    step(&mut h, u64::from(cell.marks.bold));
    step(&mut h, u64::from(cell.marks.italic));
    step(&mut h, u64::from(cell.marks.underline));
    step(&mut h, u64::from(cell.fg.0));
    step(&mut h, u64::from(cell.fg.1));
    step(&mut h, u64::from(cell.fg.2));
    step(&mut h, u64::from(cell.bg.0));
    step(&mut h, u64::from(cell.bg.1));
    step(&mut h, u64::from(cell.bg.2));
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

/// The content hash of a whole page of cells.
fn hash_cells(cells: &[Cell]) -> u64 {
    cells
        .iter()
        .enumerate()
        .fold(0_u64, |h, (at, cell)| h.wrapping_add(cell_hash(at, cell)))
}

pub(crate) struct Canvas {
    pub width: u16,
    pub height: u16,
    cells: Vec<Cell>,
    /// Whether every cell is still the blank page: lets `reset` skip a
    /// redundant full-grid fill when nothing was drawn since the last one.
    blank: bool,
    /// A content hash of every cell, kept up to date as cells are written:
    /// two pages of the same size and hash show the same cells, so a frame
    /// is told from the last in O(1) instead of cell by cell.
    hash: u64,
}

impl PartialEq for Canvas {
    fn eq(&self, other: &Canvas) -> bool {
        self.width == other.width && self.height == other.height && self.cells == other.cells
    }
}

impl Canvas {
    /// A page of `width` by `height` cells.
    #[must_use]
    pub(crate) fn new(width: u16, height: u16) -> Canvas {
        let cells = vec![Cell::blank(BG); usize::from(width) * usize::from(height)];
        let hash = hash_cells(&cells);
        Canvas {
            width,
            height,
            cells,
            blank: true,
            hash,
        }
    }

    /// Make this an all-blank page of `width` by `height`, keeping the cells
    /// already allocated when the size has not changed.
    pub(crate) fn reset(&mut self, width: u16, height: u16) {
        let changed = if (self.width, self.height) != (width, height) {
            self.width = width;
            self.height = height;
            let cells = usize::from(width) * usize::from(height);
            // The cells that were there come back blank; the ones a resize
            // added already are.
            let kept = self.cells.len().min(cells);
            self.cells.resize(cells, Cell::blank(BG));
            self.cells[..kept].fill(Cell::blank(BG));
            self.blank = true;
            true
        } else if !self.blank {
            self.cells.fill(Cell::blank(BG));
            self.blank = true;
            true
        } else {
            false
        };
        // The fill above is already a full pass over the cells, so the hash
        // is rebuilt there for free; an untouched blank page keeps its hash.
        if changed {
            self.hash = hash_cells(&self.cells);
        }
    }

    /// Whether `other` shows the same page: the same size and, by the content
    /// hash kept as cells are written, the same cells. O(1), so an unchanged
    /// frame is not compared cell by cell.
    pub(crate) fn same_as(&self, other: &Canvas) -> bool {
        self.width == other.width && self.height == other.height && self.hash == other.hash
    }

    /// Write `cell` at `at`, keeping the content hash in step.
    fn set(&mut self, at: usize, cell: Cell) {
        let before = cell_hash(at, &self.cells[at]);
        self.cells[at] = cell;
        self.hash = self
            .hash
            .wrapping_sub(before)
            .wrapping_add(cell_hash(at, &self.cells[at]));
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
        for x in from..to.min(self.width) {
            if let Some(at) = self.at(x, y) {
                let before = cell_hash(at, &self.cells[at]);
                self.cells[at].bg = self.cells[at].bg.mix(rgb, alpha);
                self.hash = self
                    .hash
                    .wrapping_sub(before)
                    .wrapping_add(cell_hash(at, &self.cells[at]));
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
                for i in at..at + usize::from(cells) {
                    let before = cell_hash(i, &self.cells[i]);
                    self.cells[i].bg = self.cells[i].bg.mix(tint, strength * alpha);
                    self.hash = self
                        .hash
                        .wrapping_sub(before)
                        .wrapping_add(cell_hash(i, &self.cells[i]));
                }
            }
            let before = cell_hash(at, &self.cells[at]);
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
            self.hash = self
                .hash
                .wrapping_sub(before)
                .wrapping_add(cell_hash(at, &self.cells[at]));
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
            for x in from..to {
                if let Some(at) = self.at(x, y) {
                    let before = cell_hash(at, &self.cells[at]);
                    let cell = &mut self.cells[at];
                    std::mem::swap(&mut cell.fg, &mut cell.bg);
                    self.hash = self
                        .hash
                        .wrapping_sub(before)
                        .wrapping_add(cell_hash(at, &self.cells[at]));
                }
            }
        }
        self.blank = false;
    }

    /// The screen into ratatui's buffer, in the colours the terminal has.
    pub(crate) fn render(&self, buffer: &mut Buffer, depth: Depth) {
        let area = buffer.area;
        // Reused across cells so a glyph with trailing marks needs no fresh
        // String per cell; the common single-char case skips it entirely.
        let mut symbol = [0u8; 64];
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
                let mut modifier = Modifier::empty();
                modifier.set(Modifier::BOLD, cell.marks.bold);
                modifier.set(Modifier::ITALIC, cell.marks.italic);
                modifier.set(Modifier::UNDERLINED, cell.marks.underline);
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
                target.set_style(
                    Style::new()
                        .fg(depth.color(cell.fg))
                        .bg(depth.color(cell.bg))
                        .add_modifier(modifier),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Canvas, BG, INK};

    fn page() -> Canvas {
        let mut canvas = Canvas::new(8, 3);
        for (y, row) in ["abcdefgh", "ijklmnop", "qrstuvwx"].iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                let at = canvas.at(u16::try_from(x).unwrap_or(0), u16::try_from(y).unwrap_or(0));
                if let Some(at) = at {
                    canvas.cells[at].ch = ch;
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
