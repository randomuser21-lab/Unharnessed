//! What folds on the screen (a turn's work, cells in a row, a cell, the
//! reasoning) and which of them the user opened or closed. A fold moves
//! over the screen's own clock.

use std::collections::{BTreeMap, HashMap};

use crate::motion::{progress, FOLD};

/// Something that folds, by its place in the conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Fold {
    /// What a turn did before its answer.
    Work(usize),
    /// Cells in a row: the turn, and the first of them.
    Run(usize, usize),
    /// A cell or the reasoning: the turn, and its place there.
    Item(usize, usize),
    /// The message a turn starts with. It folds nothing: a click on it
    /// brings it back to the message box, to be changed.
    Prompt(usize),
    /// On the kernel's panel, a command's last lines and the start of a
    /// variable's value: the row's own number.
    Command(usize),
    Variable(usize),
}

impl Fold {
    /// The turn it is in, when it is in the conversation.
    #[must_use]
    pub(crate) fn turn(self) -> Option<usize> {
        match self {
            Fold::Work(turn) | Fold::Run(turn, _) | Fold::Item(turn, _) | Fold::Prompt(turn) => {
                Some(turn)
            }
            Fold::Command(_) | Fold::Variable(_) => None,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Folds {
    /// Everything in the conversation is open, but what the user set since.
    all: bool,
    /// What the user set: open or closed, when, and how open it was
    /// then. `None` for the amount is a fold decided while it sat on
    /// its default: it starts from wherever the caller's `otherwise`
    /// has it, which only the caller knows (see [`amount`](Folds::amount)).
    set: HashMap<Fold, (bool, f64, Option<f64>)>,
    /// Each turn's [`print`](Folds::print), kept beside the set it is read
    /// from, so the key a frame asks for costs a lookup rather than a walk of
    /// every fold ever set.
    prints: HashMap<usize, u64>,
    /// The number `prints` last gave a turn: always new, so a turn's key
    /// changed whenever a fold of it is set again.
    last: u64,
    /// How often everything was opened or shut: folded into every
    /// turn's key alike, so a turn nothing was set on moves with it
    /// too and never comes back to a key it had.
    all_gen: u64,
    /// How often the conversation went back to before each turn:
    /// folded into the keys of the turns it went back past, seen or
    /// unseen, so a turn that takes a place left behind never reuses
    /// the key of the turn that left it.
    forgets: BTreeMap<usize, u64>,
    /// The latest time anything was set: whether some fold is still on its
    /// way is read from it, without walking the set once a frame.
    newest: Option<f64>,
    /// Each turn's latest time one of its folds was set, beside the set:
    /// whether a fold of a given turn is still on its way is read from
    /// its own entry, without walking every fold ever set, once a turn
    /// a frame.
    turn_newest: HashMap<usize, f64>,
}

/// The turns the folds in `keys` are in, each once: a turn with three
/// folds set is still one turn, bumped once.
fn unique_turns<'a>(keys: impl Iterator<Item = &'a Fold>) -> Vec<usize> {
    let mut turns: Vec<usize> = keys.filter_map(|fold| fold.turn()).collect();
    turns.sort_unstable();
    turns.dedup();
    turns
}

impl Folds {
    /// Opening everything is for the conversation: the panel's rows open one by one.
    fn all_for(&self, fold: Fold) -> bool {
        self.all && !matches!(fold, Fold::Command(_) | Fold::Variable(_))
    }

    #[must_use]
    pub(crate) fn open(&self, fold: Fold) -> bool {
        self.set
            .get(&fold)
            .map_or_else(|| self.all_for(fold), |set| set.0)
    }

    /// The user decided for this fold: it no longer follows the conversation.
    #[must_use]
    pub(crate) fn held(&self, fold: Fold) -> bool {
        self.all_for(fold) || self.set.contains_key(&fold)
    }

    /// How open the fold is at `wall`, 0 to 1; `otherwise` where the user
    /// decided nothing.
    /// How far a set fold has got at `wall`: from the amount it was
    /// set at (`otherwise` where it was set on its default) toward
    /// open or shut over [`FOLD`].
    fn amount_of(entry: &(bool, f64, Option<f64>), wall: f64, otherwise: f64) -> f64 {
        let base = entry.2.unwrap_or(otherwise);
        let p = progress(wall, entry.1, FOLD);
        if entry.0 {
            base + (1.0 - base) * p
        } else {
            base * (1.0 - p)
        }
    }

    #[must_use]
    pub(crate) fn amount(&self, fold: Fold, wall: f64, otherwise: f64) -> f64 {
        match self.set.get(&fold) {
            Some(entry) => Self::amount_of(entry, wall, otherwise),
            None if self.all_for(fold) => 1.0,
            None => otherwise,
        }
    }

    pub(crate) fn toggle(&mut self, fold: Fold, wall: f64) {
        let open = self.open(fold);
        // Where the fold stands now, so the move continues from
        // there: a fold already set is measured off its own entry
        // (its `otherwise` at this moment is the caller's to know,
        // and is 0 for every fold but the ones closing on their
        // default, whose first deciding keeps the `None` below).
        let from = match self.set.get(&fold) {
            Some(entry) => Some(Self::amount_of(entry, wall, 0.0)),
            None if self.all_for(fold) => Some(1.0),
            None => None,
        };
        self.set.insert(fold, (!open, wall, from));
        self.newest = Some(self.newest.map_or(wall, |newest| newest.max(wall)));
        if let Some(turn) = fold.turn() {
            let newest = self.turn_newest.entry(turn).or_insert(wall);
            *newest = newest.max(wall);
            self.bump(turn);
        }
    }

    /// The folds of the panel are dropped, or none is left: `newest` is read
    /// off what the set still holds, which only a change here makes wrong.
    fn read_newest(&mut self) {
        self.newest = (self.set.values())
            .map(|&(_, since, _)| since)
            .fold(None, |newest: Option<f64>, since| {
                Some(newest.map_or(since, |newest| newest.max(since)))
            });
    }

    /// Everything in the conversation opens, or closes; the panel's rows stay as they are.
    /// Every turn's print follows `all`, which [`print`](Folds::print) mixes in.
    pub(crate) fn toggle_all(&mut self) {
        self.all = !self.all;
        self.all_gen += 1;
        // What the user had set in the conversation goes: the turns it was set
        // on are another page from here, whether or not `all` moves again.
        let gone: Vec<usize> = unique_turns(self.set.keys());
        self.set
            .retain(|fold, _| matches!(fold, Fold::Command(_) | Fold::Variable(_)));
        self.turn_newest.clear();
        self.read_newest();
        for turn in gone {
            self.bump(turn);
        }
    }

    /// Turn `turn`'s print is a number it has never had: its key changes.
    fn bump(&mut self, turn: usize) {
        self.last += 1;
        self.prints.insert(turn, self.last);
    }

    /// A fold of turn `turn` is on its way at `wall`: its own newest is
    /// the only one that can still be on its way, as with
    /// [`moving`](Folds::moving) for the whole set.
    #[must_use]
    pub(crate) fn moving_in(&self, turn: usize, wall: f64) -> bool {
        self.turn_newest
            .get(&turn)
            .is_some_and(|since| wall - since < FOLD)
    }

    /// What is set for turn `turn`'s folds, as one number: the same while none
    /// of them changes, another as soon as one does. Nothing of the set is
    /// walked: each turn's number was taken when it changed.
    #[must_use]
    pub(crate) fn print(&self, turn: usize) -> u64 {
        // What was set on this turn, how often everything moved, and
        // how often the conversation went back past it: each only
        // ever grows, so this turn's key moves with each of them
        // (a turn nothing was set on included) and never returns to
        // a key it had. `all` moves every turn's key as well.
        let set = self.prints.get(&turn).copied().unwrap_or(0);
        let forgotten: u64 = self.forgets.range(..=turn).map(|(_, count)| *count).sum();
        let print = set + self.all_gen + forgotten;
        (print << 1) | u64::from(self.all)
    }

    /// The conversation went back to before turn `turn`: what was set for
    /// that turn and the ones after is forgotten, others take their place.
    pub(crate) fn forget_from(&mut self, turn: usize) {
        let gone: Vec<usize> = unique_turns(self.set.keys())
            .into_iter()
            .filter(|of| *of >= turn)
            .collect();
        *self.forgets.entry(turn).or_insert(0) += 1;
        self.set
            .retain(|fold, _| fold.turn().is_none_or(|of| of < turn));
        self.turn_newest.retain(|of, _| *of < turn);
        self.read_newest();
        // What a turn had set is gone with the turns it was set on; a turn that
        // comes back at that place is a new one, and its key must differ.
        self.prints.retain(|of, _| *of < turn);
        for of in gone {
            self.bump(of);
        }
    }

    /// A fold is on its way at `wall`.
    #[must_use]
    pub(crate) fn moving(&self, wall: f64) -> bool {
        // The newest fold set is the only one that can still be on its way: no
        // walk of the set, which a long session makes long.
        self.newest.is_some_and(|since| wall - since < FOLD)
    }
}

#[cfg(test)]
mod tests {
    use super::{Fold, Folds};

    /// The key a turn's kept rows are drawn from must change when, and only
    /// when, what is set for that turn changes: a key that stays the same
    /// keeps rows that are no longer right (a fold shown open, shut), and one
    /// that changes for nothing lays a turn out again every frame.
    #[test]
    fn a_turn_s_key_is_its_own_folds() {
        let mut folds = Folds::default();
        let (mine, other) = (Fold::Item(1, 0), Fold::Item(2, 0));
        let untouched = folds.print(1);
        // Nothing set: nothing to tell apart, and no walk to tell it with.
        assert_eq!(folds.print(1), untouched);
        assert_eq!(folds.print(2), untouched);

        // A fold of this turn: this turn's key changes, the next one's does not.
        folds.toggle(mine, 0.0);
        assert_ne!(folds.print(1), untouched, "a fold set on the turn it is in");
        assert_eq!(folds.print(2), untouched, "a fold of another turn");

        // Closed again: another key again, not the one it had when it was open
        // first. A key that came back would keep the rows of that first state.
        let open = folds.print(1);
        folds.toggle(mine, 1.0);
        assert_ne!(folds.print(1), open, "closed again");

        // The panel's rows are not a turn's: setting them moves no key.
        let before = folds.print(1);
        folds.toggle(Fold::Command(1), 2.0);
        folds.toggle(Fold::Variable(1), 3.0);
        assert_eq!(folds.print(1), before, "the panel's rows");

        // Everything opens: every turn's key follows, what is in the panel does not.
        let before = (folds.print(1), folds.print(2));
        folds.toggle_all();
        assert_ne!(folds.print(1), before.0);
        assert_ne!(folds.print(2), before.1);
        // Open everything, then shut it again: `all` is back where it started
        // and what the user had set is gone with the first opening, so the
        // folds are not: the key must not come back to what it was.
        folds.toggle_all();
        assert_ne!(
            folds.print(1),
            before.0,
            "back where it was, it is not the same key"
        );

        // The conversation goes back to before turn 2: what turn 2 had is gone
        // with it, and a turn that comes back there is not the one that left.
        folds.toggle(other, 4.0);
        let left = folds.print(2);
        folds.forget_from(2);
        assert_ne!(folds.print(2), left, "the turn after it");
        let before_turn_one = folds.print(1);
        assert_eq!(folds.print(1), before_turn_one, "the turns before it");
    }

    /// Whether a fold is still on its way is read without walking the set the
    /// session has been setting folds in for hours: the answer must not depend
    /// on which of them was set last.
    #[test]
    fn a_fold_on_its_way_is_the_newest_one_set() {
        let mut folds = Folds::default();
        assert!(!folds.moving(0.0), "nothing was ever set");
        folds.toggle(Fold::Item(1, 0), 10.0);
        assert!(folds.moving(10.0), "it was just set");
        assert!(!folds.moving(10.0 + super::FOLD * 2.0), "it has settled");

        // An older fold set again is the newest, whatever else the set holds.
        folds.toggle(Fold::Item(1, 1), 100.0);
        assert!(folds.moving(100.0));
        assert!(folds.moving(100.0 + super::FOLD / 2.0));
        assert!(!folds.moving(100.0 + super::FOLD * 2.0));

        // What the set loses, it no longer answers for: the only fold set is
        // forgotten, so nothing is on its way any more.
        folds.forget_from(0);
        assert!(!folds.moving(100.0), "the fold it was set on is gone");
    }

    // Whether a fold of one turn is on its way must be that turn's own
    // newest, not any turn's: a fold set on another turn, then forgotten
    // with its turn, answers for neither.
    #[test]
    fn a_fold_on_its_way_in_a_turn_is_that_turns_own_newest() {
        let mut folds = Folds::default();
        assert!(!folds.moving_in(1, 0.0));
        folds.toggle(Fold::Item(1, 0), 10.0);
        assert!(folds.moving_in(1, 10.0));
        assert!(!folds.moving_in(2, 10.0), "another turn's fold");
        folds.toggle(Fold::Item(2, 0), 100.0);
        assert!(folds.moving_in(2, 100.0));
        assert!(!folds.moving_in(1, 100.0), "turn 1 settled long before");
        folds.forget_from(2);
        assert!(!folds.moving_in(2, 100.0), "forgotten with its turn");
        folds.toggle(Fold::Item(1, 1), 200.0);
        folds.toggle_all();
        assert!(!folds.moving_in(1, 200.0), "the set went with toggle_all");
    }

    // Finding (11): toggling a fold in the middle of its animation
    // continues from the amount it has reached; it does not snap back
    // to the endpoint the new direction starts from.
    #[test]
    fn toggling_mid_animation_continues_from_where_it_is() {
        let mut folds = Folds::default();
        let fold = Fold::Item(1, 0);
        folds.toggle(fold, 0.0);
        let mid = folds.amount(fold, super::FOLD / 2.0, 0.0);
        assert!(mid > 0.5 && mid < 1.0, "mid-animation: {mid}");
        folds.toggle(fold, super::FOLD / 2.0);
        let after = folds.amount(fold, super::FOLD / 2.0, 0.0);
        assert!((after - mid).abs() < 1e-9, "snapped {mid} -> {after}");
        assert_eq!(
            folds.amount(fold, super::FOLD / 2.0 + super::FOLD, 0.0),
            0.0
        );
        // And back again, mid-way down.
        let down = folds.amount(fold, super::FOLD, 0.0);
        folds.toggle(fold, super::FOLD);
        assert!((folds.amount(fold, super::FOLD, 0.0) - down).abs() < 1e-9);
        assert_eq!(folds.amount(fold, super::FOLD * 2.0, 0.0), 1.0);
    }

    // Finding (12): a Work fold still closing on its default (the
    // caller's `otherwise`) reads open to the eye while `open` says
    // closed; deciding it must continue from that closing amount,
    // not restart from shut.
    #[test]
    fn deciding_a_still_closing_work_fold_does_not_snap() {
        let mut folds = Folds::default();
        let fold = Fold::Work(0);
        folds.toggle(fold, 10.0);
        let at = folds.amount(fold, 10.0, 0.97);
        assert!((at - 0.97).abs() < 1e-9, "snapped to {at}");
        assert_eq!(folds.amount(fold, 10.0 + super::FOLD, 0.0), 1.0);
    }

    // Finding (13): the key of a turn nothing was ever set on must
    // still move when everything was opened and shut again, and when
    // the conversation went back past it.
    #[test]
    fn an_untouched_turns_key_moves_with_toggle_all_and_forget() {
        let mut folds = Folds::default();
        let fresh = folds.print(5);
        folds.toggle_all();
        let once = folds.print(5);
        assert_ne!(once, fresh, "opened with everything");
        folds.toggle_all();
        assert_ne!(folds.print(5), fresh, "and shut again: not the same key");
        assert_ne!(folds.print(5), once);

        let mut folds = Folds::default();
        let untouched = folds.print(3);
        let before = folds.print(1);
        folds.forget_from(3);
        assert_ne!(folds.print(3), untouched, "a new turn takes its place");
        assert_eq!(folds.print(1), before, "the turns before it do not move");
    }
}
