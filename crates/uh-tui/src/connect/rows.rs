//! The rows a page shows (`connect::page`): a line and the spots a
//! click on it acts on, wrapped text, and a field to write in. The
//! providers' rows that lived here were removed with the login
//! surface; the saved conversations' screen shares what is left.

use crate::draft::Draft;
use crate::line::Line;
use crate::text::{fit, glyphs, wrap, Ink};
use crate::theme::RAISED;
use crate::view::{caret, with_caret};

use super::Spot;

pub(crate) struct Row {
    pub line: Line,
    pub spots: Vec<(usize, usize, Spot)>,
}

impl Row {
    #[must_use]
    pub(crate) fn of(line: Line) -> Row {
        Row {
            line,
            spots: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn blank() -> Row {
        Row::of(Line::blank())
    }

    #[must_use]
    pub(crate) fn on(mut self, from: usize, to: usize, spot: Spot) -> Row {
        self.spots.push((from, to, spot));
        self
    }
}

/// `text` in rows of at least 8 cells (the narrowest a column gets), set in by `x`.
pub(crate) fn words(text: &str, ink: Ink, x: usize, inner: usize) -> impl Iterator<Item = Row> {
    wrap(glyphs(text, ink, 0), inner.max(8))
        .into_iter()
        .map(move |row| Row::of(Line::at(x, row)))
}

/// A field, `inner` cells wide from cell `x`: a surface three rows high,
/// what is written on its middle row (what it asks for, while nothing is).
/// The caret shows while what is typed goes to it.
pub(crate) fn field(
    draft: &Draft,
    asks: &str,
    live: bool,
    x: usize,
    inner: usize,
) -> Vec<Row> {
    let surface = || Line::surface(RAISED, x, x + inner);
    let laid = draft.lay(inner.saturating_sub(4), 1, Ink::text());
    let row = laid.rows.into_iter().next().unwrap_or_default();
    let row = if draft.is_empty() {
        let mut ask = fit(glyphs(asks, Ink::faint(), 0), inner.saturating_sub(4));
        if live {
            match ask.first_mut() {
                Some(first) => first.ink = caret(RAISED),
                None => ask = glyphs(" ", caret(RAISED), 0),
            }
        }
        ask
    } else if live {
        with_caret(row, laid.caret.1, caret(RAISED))
    } else {
        row
    };
    vec![
        Row::of(surface()),
        Row::of(Line::at(x + 2, row).on(RAISED, x, x + inner)),
        Row::of(surface()),
    ]
}
