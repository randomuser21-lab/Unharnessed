//! A panel over the conversation's last rows: the plan's, and the side
//! question's. They are the one floating surface, and they are set in the
//! one way.

use crate::canvas::Canvas;
use crate::line::{cells, Line};
use crate::text::{fit, glyphs, Glyph, Ink};
use crate::theme::{INK, RAISED_2};

/// One row of the panel: its glyphs, and whether it heads a group.
pub(crate) struct Row {
    pub(crate) glyphs: Vec<Glyph>,
    pub(crate) head: bool,
}

impl Row {
    /// A row of `text` in `ink`, cut to `wide` cells.
    pub(crate) fn new(text: &str, ink: Ink, wide: usize, head: bool) -> Row {
        Row {
            glyphs: fit(glyphs(text, ink, 0), wide),
            head,
        }
    }

    /// A row of glyphs built elsewhere, not a heading.
    pub(crate) fn plain(glyphs: Vec<Glyph>) -> Row {
        Row {
            glyphs,
            head: false,
        }
    }
}

/// The panel over the last rows of the column `area` gives (its left, its
/// first row, the row it ends before, its width), `wide` cells across: a row
/// of `rows` each bottom up, set in by two cells, a heading over a step of
/// the ink, and a row of its surface under them. Answers the first row it
/// covers; `None` when there is no row to show.
pub(crate) fn panel(
    canvas: &mut Canvas,
    area: (u16, u16, u16, u16),
    wide: usize,
    rows: &[Row],
) -> Option<u16> {
    let (x, _, bottom, column) = area;
    if rows.is_empty() {
        return None;
    }
    let first = bottom - cells(rows.len()) - 2;
    canvas.wipe(first - 1, x, x + column);
    for y in first..bottom {
        canvas.wipe(y, x, x + column);
        canvas.line(x, y, column, &Line::surface(RAISED_2, 0, wide));
    }
    let end = x + cells(wide);
    for (at, row) in rows.iter().enumerate() {
        let y = first + 1 + cells(at);
        if row.head {
            canvas.fill(y, x, end, INK, 0.06);
        }
        canvas.put(x + 2, y, end, &row.glyphs, 1.0);
    }
    Some(first - 1)
}
