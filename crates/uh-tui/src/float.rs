//! A panel over the conversation's last rows: the plan's, and the side
//! question's. They are the one floating surface, and they are set in the
//! one way: `pick::frame`'s.

use crate::canvas::Canvas;
use crate::pick;
pub(crate) use crate::pick::Entry as Row;

/// A heading row's tint: a step under a menu's, whose rows lie on a surface
/// of their own.
pub(crate) const TINT: f32 = 0.06;

/// The panel over the last rows of the column `area` gives (its left, its
/// first row, the row it ends before, its width), `wide` cells across.
/// Answers the first row it covers; `None` when it has no row to show.
pub(crate) fn panel(
    canvas: &mut Canvas,
    area: (u16, u16, u16, u16),
    wide: usize,
    rows: &[Row],
) -> Option<u16> {
    pick::frame(canvas, area, wide, rows, TINT).map(|(first, _)| first)
}
