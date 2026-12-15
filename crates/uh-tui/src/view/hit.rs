//! What was drawn, for what the user does next on it: the rows a click folds,
//! the cells it lands on, and where the mark that stops the agent is.

use crate::connect::Spot;
use crate::fold::Fold;

/// A row a click acts on: cells `from..to` of row `y` head `fold`.
pub(crate) struct Hit {
    pub(super) y: u16,
    pub(super) from: u16,
    pub(super) to: u16,
    pub(super) fold: Fold,
}

/// Cells `from..to` of row `y`: a click there lands on `spot`.
pub(crate) struct Area {
    pub y: u16,
    pub from: u16,
    pub to: u16,
    pub spot: Spot,
}

/// What was drawn, for what the user does next on it.
#[derive(Default)]
pub(crate) struct Screen {
    /// How many rows the conversation can scroll, its first row in view,
    /// and how many rows it has.
    pub most: usize,
    pub first: usize,
    pub length: usize,
    /// How wide the message box's text runs: Up and Down move the caret by its rows.
    pub draft: usize,
    pub(super) hits: Vec<Hit>,
    /// Where the mark that stops the agent is, while it works: its row and its cell.
    pub(super) stop: Option<(u16, u16)>,
    /// The message's rows in its box: their first cell, how wide they run, how many they are.
    pub(super) field: Option<(u16, u16, u16, u16)>,
    /// What else a click acts on: a page screen's rows, what leads to one.
    pub(super) spots: Vec<Area>,
    /// The kernel's panel, while it shows: its first cell, and how many rows it can scroll.
    pub panel: Option<(u16, usize)>,
    /// How many rows of the conversation show, and each turn's first row in it.
    pub rows: usize,
    pub turns: Vec<(usize, usize)>,
}

impl Screen {
    /// A screen that is no conversation: its rows scroll, and a click acts on `spots`.
    #[must_use]
    pub(crate) fn page(most: usize, first: usize, spots: Vec<Area>) -> Screen {
        Screen {
            most,
            first,
            spots,
            ..Screen::default()
        }
    }

    /// What a click at cell `x` of row `y` lands on, other than a fold.
    #[must_use]
    pub(crate) fn spot_at(&self, x: u16, y: u16) -> Option<&Spot> {
        self.spots
            .iter()
            .find(|area| area.y == y && (area.from..area.to).contains(&x))
            .map(|area| &area.spot)
    }

    /// The fold whose line is at cell `x` of row `y`.
    #[must_use]
    pub(crate) fn fold_at(&self, x: u16, y: u16) -> Option<Fold> {
        self.hits
            .iter()
            .find(|hit| hit.y == y && (hit.from..hit.to).contains(&x))
            .map(|hit| hit.fold)
    }

    /// The row of the message box a click at cell `x` of row `y` lands on,
    /// and its cell there; a click beside a row lands on its nearest end.
    #[must_use]
    pub(crate) fn field_at(&self, x: u16, y: u16) -> Option<(usize, usize)> {
        let (left, top, wide, rows) = self.field?;
        // Counted in u32: field edges near the u16 limit must not wrap
        // around and admit a click on the far side of the page.
        let inside = (u32::from(top)..u32::from(top) + u32::from(rows)).contains(&u32::from(y))
            && (u32::from(left.saturating_sub(2))..u32::from(left) + u32::from(wide) + 2)
                .contains(&u32::from(x));
        inside.then(|| (usize::from(y - top), usize::from(x.saturating_sub(left))))
    }

    /// The mark that stops the agent is at cell `x` of row `y`, or beside it.
    #[must_use]
    pub(crate) fn stop_at(&self, x: u16, y: u16) -> bool {
        self.stop
            .is_some_and(|(row, cell)| y == row && x.abs_diff(cell) <= 1)
    }
}
