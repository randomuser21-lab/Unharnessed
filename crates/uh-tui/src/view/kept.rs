//! What a turn that no longer moves drew, kept from one frame to the next: a
//! long conversation is then laid out once, not at every frame.

use std::collections::HashMap;

use crate::chat::Turn;
use crate::fold::Fold;
use crate::line::Line;
use crate::view::Ui;

/// How long after a turn ended nothing of it moves any more: what came in
/// is in, what folded is folded.
const CALM: f64 = 2.0;

/// A row the pointer can lift, as a pass drew it: its cell, its row, the width
/// it was drawn in, and the row itself.
pub(crate) type Head = (u16, u16, u16, Line);

/// What a turn that no longer moves drew, kept from one frame to the next:
/// how many rows it takes, and the rows themselves while they are in view.
/// A long conversation is then laid out once, not at every frame.
#[derive(Default)]
pub(crate) struct Kept {
    pub(super) turns: HashMap<usize, KeptTurn>,
    /// What the rows were drawn with, beside each turn's own: the list of
    /// the folder's files (a mention is marked by it), whether a message
    /// can be changed, and the one that is being.
    pub(super) with: (u64, bool, Option<usize>),
    /// Every row of the page the pointer can lift, as the last pass drew it:
    /// its cell, its row, the width it was drawn in, and the row itself, as
    /// it was drawn unlifted. A frame that only moves the pointer paints
    /// these again rather than laying the page out a second time.
    pub(super) heads: Vec<Head>,
    /// The first row of the conversation something else was drawn over (the
    /// plan panel, a menu): the rows from there down are not its to repaint.
    pub(super) covered: Option<u16>,
}

/// What a turn's rows were drawn from: they are kept while it stays the same.
/// The turn's epoch is in it: a write in place (a cell's late output, a
/// fold block rewritten) changes no count or time the rest of the key reads.
pub(super) type Key = (usize, u64, (usize, u64, u64, u64));

/// The key of turn `index` drawn `width` cells wide.
pub(super) fn key(turn: &Turn, index: usize, ui: &Ui, width: usize) -> Key {
    let ended = turn.ended.map_or(0, f64::to_bits);
    (
        width,
        ui.folds.print(index),
        (turn.items.len(), turn.at.to_bits(), ended, turn.epoch),
    )
}

pub(super) struct KeptTurn {
    /// What the rows were drawn from: they are kept while it stays the same.
    pub(super) from: Key,
    pub(super) rows: usize,
    pub(super) lines: Option<Vec<Line>>,
}

impl Kept {
    /// The rows kept of turn `index`, laid out again by `lay` if they were let go of.
    pub(super) fn lines(
        &mut self,
        index: usize,
        from: Key,
        lay: impl FnOnce() -> Vec<Line>,
    ) -> &[Line] {
        if self
            .turns
            .get(&index)
            .is_none_or(|turn| turn.lines.is_none())
        {
            // A turn let go of and laid out again is a new one: what it was drawn
            // from is not what it was before, so it is laid out again at once.
            let lines = lay();
            self.turns.insert(
                index,
                KeptTurn {
                    from,
                    rows: lines.len(),
                    lines: Some(lines),
                },
            );
        }
        self.turns
            .get(&index)
            .and_then(|turn| turn.lines.as_deref())
            .unwrap_or(&[])
    }

    /// The rows the pointer left and the rows it reached, as the last pass drew
    /// them: `None` when one of them is not the page's to paint again, where a
    /// menu or the plan panel lies over it.
    pub(crate) fn lifting(&self, was: Option<Fold>, now: Option<Fold>) -> Option<Vec<Head>> {
        // What the pointer reaches must be a row this pass drew: a fold with
        // none is not on the page, or went under something else.
        if let Some(now) = now {
            let drawn = (self.heads.iter()).any(|(.., line)| line.fold == Some(now));
            if !drawn {
                return None;
            }
        }
        let rows: Vec<Head> = (self.heads.iter())
            .filter(|(.., line)| line.fold.is_some() && (line.fold == was || line.fold == now))
            .cloned()
            .collect();
        let covered = self
            .covered
            .is_some_and(|covered| (rows.iter()).any(|(_, y, _, _)| *y >= covered));
        (!covered).then_some(rows)
    }

    /// Turn `index` is out of view: its rows are let go of, their count kept.
    pub(super) fn rest(&mut self, index: usize) {
        if let Some(turn) = self.turns.get_mut(&index) {
            turn.lines = None;
        }
    }
}

/// Nothing of the turn moves at `now`: it ended a while ago, and no fold of it
/// is on its way. The pointer being on it is not one of these: a fold it rests
/// on is lifted when the row is painted, so its rows are the same either way.
pub(super) fn still(turn: &Turn, index: usize, ui: &Ui, now: f64, folds_moving: bool) -> bool {
    turn.ended.is_some_and(|ended| now - ended > CALM)
        && now - turn.at > CALM
        // When no fold is on its way anywhere, none is on its way in this turn:
        // the whole set is then looked at once a frame, not once a turn.
        && (!folds_moving || !ui.folds.moving_in(index, ui.wall))
}

#[cfg(test)]
mod tests {
    use super::{key, still};
    use crate::chat::{Turn, TurnState};
    use crate::view::Ui;

    // How a still turn's kept rows can go stale: rewritten in place with
    // no new item and no new time (a cell's late output, a fold block's
    // second update), the key must move; untouched, it must not.
    #[test]
    fn a_rewritten_turn_has_another_key() {
        let ui = Ui::default();
        let mut turn = Turn::new(0.0, TurnState::Done);
        turn.ended = Some(1.0);
        let before = key(&turn, 0, &ui, 80);
        assert_eq!(key(&turn, 0, &ui, 80), before);
        turn.touch();
        assert_ne!(key(&turn, 0, &ui, 80), before, "written in place");
        let rewritten = key(&turn, 0, &ui, 80);
        assert_eq!(key(&turn, 0, &ui, 80), rewritten, "then kept again");
        assert_ne!(key(&turn, 0, &ui, 81), rewritten, "another width");
        assert!(still(&turn, 0, &ui, 10.0, false));
    }
}
