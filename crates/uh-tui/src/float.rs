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
    let (first, spots) = pick::frame(canvas, area, wide, rows, TINT)?;
    // The spots are this panel's to drop: neither caller of the plan's and
    // the side question's panels acts on them, and a spot a future caller
    // set would be lost silently here, where `pick::frame` would have
    // handed it back.
    debug_assert!(
        spots.is_empty(),
        "float::panel drops spots; a panel whose rows act needs pick::frame"
    );
    Some(first)
}

#[cfg(test)]
mod tests {
    use super::panel;
    use crate::canvas::Canvas;
    use crate::float::Row;
    use crate::text::glyphs;

    #[test]
    fn a_panel_shows_its_rows_over_the_last_rows_of_the_area() {
        let mut canvas = Canvas::new(20, 10);
        let rows = vec![Row::of(glyphs("a plan", crate::text::Ink::text(), 0))];
        // One row, with the surface's rows over and under it.
        assert_eq!(panel(&mut canvas, (0, 0, 10, 20), 10, &rows), Some(6));
        // No row to show, no panel.
        assert_eq!(panel(&mut canvas, (0, 0, 10, 20), 10, &[]), None);
    }
}
