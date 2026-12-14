//! A row of a view before it is on the screen: its glyphs, where they
//! start, the surface behind them, and the fold a click on it opens.

use crate::canvas::Canvas;
use crate::fold::Fold;
use crate::text::Glyph;
use crate::theme::Rgb;

/// A surface behind a row, over its cells `from..to`. Surfaces are whole
/// cells: their corners are square in every terminal.
#[derive(Clone, Debug)]
pub(crate) struct Fill {
    pub rgb: Rgb,
    pub from: u16,
    pub to: u16,
}

/// How a row takes the pointer resting on the fold it heads.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Lift {
    /// Its first `n` glyphs, brighter: a head line can end in a rule that
    /// nothing lifts.
    Words(usize),
    /// Its surface, lighter: the colour it turns under the pointer.
    Surface(Rgb),
}

#[derive(Clone, Debug)]
pub(crate) struct Line {
    /// Where the glyphs start.
    pub x: u16,
    pub glyphs: Vec<Glyph>,
    pub fill: Option<Fill>,
    /// Scales the row whole: something coming in, or leaving.
    pub alpha: f32,
    /// The fold this row heads.
    pub fold: Option<Fold>,
    /// What the pointer on that fold does to the row, when it does anything.
    pub lift: Option<Lift>,
}

impl Line {
    #[must_use]
    pub(crate) fn blank() -> Line {
        Line::at(0, Vec::new())
    }

    #[must_use]
    pub(crate) fn of(glyphs: Vec<Glyph>) -> Line {
        Line::at(0, glyphs)
    }

    #[must_use]
    pub(crate) fn at(x: usize, glyphs: Vec<Glyph>) -> Line {
        Line {
            x: cells(x),
            glyphs,
            fill: None,
            alpha: 1.0,
            fold: None,
            lift: None,
        }
    }

    #[must_use]
    pub(crate) fn on(mut self, rgb: Rgb, from: usize, to: usize) -> Line {
        self.fill = Some(Fill {
            rgb,
            from: cells(from),
            to: cells(to),
        });
        self
    }

    /// An empty row of a surface over cells `from..to`.
    #[must_use]
    pub(crate) fn surface(rgb: Rgb, from: usize, to: usize) -> Line {
        Line::blank().on(rgb, from, to)
    }

    #[must_use]
    pub(crate) fn faded(mut self, alpha: f64) -> Line {
        self.alpha *= alpha as f32;
        self
    }

    /// A click on the row opens or closes `fold`.
    #[must_use]
    pub(crate) fn heads(mut self, fold: Fold) -> Line {
        self.fold = Some(fold);
        self
    }

    /// The pointer resting on this row's fold lifts it this much; which fold
    /// it is is [`heads`](Line::heads)'s, and where the pointer is is the
    /// paint's, so the rows a turn drew do not depend on it.
    #[must_use]
    pub(crate) fn lifts(mut self, lift: Lift) -> Line {
        self.lift = Some(lift);
        self
    }

    /// The row as the pointer leaves it: the same glyphs and surface, lifted
    /// when it heads the fold the pointer rests on.
    #[must_use]
    pub(crate) fn under(&self, hover: Option<Fold>) -> Line {
        let mut line = self.clone();
        if line.fold.is_none() || line.fold != hover {
            return line;
        }
        match line.lift {
            None => {}
            Some(Lift::Words(n)) => {
                for glyph in line.glyphs.iter_mut().take(n) {
                    glyph.ink.alpha += (1.0 - glyph.ink.alpha) * 0.7;
                }
            }
            Some(Lift::Surface(rgb)) => {
                if let Some(fill) = &mut line.fill {
                    fill.rgb = rgb;
                }
            }
        }
        line
    }

    /// The row moved `by` cells to the right.
    #[must_use]
    pub(crate) fn shifted(mut self, by: usize) -> Line {
        let by = cells(by);
        // Saturating, as `Canvas::line` adds: a row already at the edge
        // stays there instead of wrapping past it (or panicking in debug).
        self.x = self.x.saturating_add(by);
        if let Some(fill) = &mut self.fill {
            fill.from = fill.from.saturating_add(by);
            fill.to = fill.to.saturating_add(by);
        }
        self
    }
}

/// A count of cells as the screen's coordinates take it.
#[must_use]
pub(crate) fn cells(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

impl Canvas {
    /// `line` on row `y` of the column that starts at `x` and is `width` cells wide.
    pub(crate) fn line(&mut self, x: u16, y: u16, width: u16, line: &Line) {
        let end = x.saturating_add(width);
        if let Some(fill) = &line.fill {
            let from = x.saturating_add(fill.from).min(end);
            let to = x.saturating_add(fill.to).min(end);
            self.fill(y, from, to, fill.rgb, line.alpha);
        }
        self.put(x.saturating_add(line.x), y, end, &line.glyphs, line.alpha);
    }
}

#[cfg(test)]
mod tests {
    use super::{cells, Line};
    use crate::theme::INK;

    #[test]
    fn shifting_past_the_last_cell_stays_at_the_edge() {
        let line = Line::at(usize::MAX, Vec::new())
            .on(INK, usize::MAX, usize::MAX)
            .shifted(2);
        assert_eq!(line.x, u16::MAX);
        let fill = line.fill.unwrap();
        assert_eq!((fill.from, fill.to), (u16::MAX, u16::MAX));
        let line = Line::at(3, Vec::new()).on(INK, 2, 5).shifted(4);
        assert_eq!(line.x, cells(7));
        let fill = line.fill.unwrap();
        assert_eq!((fill.from, fill.to), (cells(6), cells(9)));
    }
}
