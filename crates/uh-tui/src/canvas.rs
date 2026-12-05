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

pub(crate) struct Canvas {
    pub width: u16,
    pub height: u16,
    cells: Vec<Cell>,
    /// Whether every cell is still the blank page: lets `reset` skip a
    /// redundant full-grid fill when nothing was drawn since the last one.
    blank: bool,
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
            self.cells[at - 1] = Cell::blank(bg);
        }
        if self.at(x + 1, y).is_some_and(|next| self.cells[next].tail) {
            let bg = self.cells[at + 1].bg;
            self.cells[at + 1] = Cell::blank(bg);
        }
        let bg = self.cells[at].bg;
        self.cells[at] = Cell::blank(bg);
    }

    /// Cells `from..to` of row `y` come back blank, the page behind them:
    /// what is drawn there next lies over what was.
    pub(crate) fn wipe(&mut self, y: u16, from: u16, to: u16) {
        self.blank = false;
        for x in from..to.min(self.width) {
            self.clear(x, y);
            if let Some(at) = self.at(x, y) {
                self.cells[at] = Cell::blank(BG);
            }
        }
    }

    /// Cells `from..to` of row `y` take `rgb` behind them, at `alpha` over what was there.
    pub(crate) fn fill(&mut self, y: u16, from: u16, to: u16, rgb: Rgb, alpha: f32) {
        self.blank = false;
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
            let cell = &mut self.cells[at];
            cell.ch = glyph.ch;
            cell.more.clone_from(&glyph.more);
            cell.fg = cell.bg.mix(glyph.ink.rgb, glyph.ink.alpha * alpha);
            cell.marks = Marks {
                bold: glyph.ink.bold,
                italic: glyph.ink.italic,
                underline: glyph.ink.underline,
            };
            if cells == 2 {
                self.cells[at + 1].tail = true;
            }
            x += cells;
        }
    }

    /// The text in the rectangle `x1..=x2`, `y1..=y2`, row by row: trailing
    /// spaces dropped, a wide glyph's second cell skipped, blank edge lines gone.
    #[must_use]
    pub(crate) fn text(&self, x1: u16, y1: u16, x2: u16, y2: u16) -> String {
        let (x1, x2) = (x1.min(x2), x1.max(x2));
        let (y1, y2) = (y1.min(y2), y1.max(y2));
        let (last_x, last_y) = (self.width.saturating_sub(1), self.height.saturating_sub(1));
        let mut lines: Vec<String> = Vec::new();
        for y in y1..=y2.min(last_y) {
            let mut row = String::new();
            for x in x1..=x2.min(last_x) {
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

    /// The rectangle `x1..=x2`, `y1..=y2` is marked as selected: each cell's
    /// colours are swapped, so the text reads on a lit band.
    pub(crate) fn highlight(&mut self, x1: u16, y1: u16, x2: u16, y2: u16) {
        let (x1, x2) = (x1.min(x2), x1.max(x2));
        let (y1, y2) = (y1.min(y2), y1.max(y2));
        let (last_x, last_y) = (self.width.saturating_sub(1), self.height.saturating_sub(1));
        for y in y1..=y2.min(last_y) {
            for x in x1..=x2.min(last_x) {
                if let Some(at) = self.at(x, y) {
                    let cell = &mut self.cells[at];
                    std::mem::swap(&mut cell.fg, &mut cell.bg);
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
