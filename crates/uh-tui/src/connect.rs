//! The page a screen takes the conversation's place with: its title
//! under the wordmark and its rows in a column — the saved
//! conversations' screen (`history`), which shares this scaffolding.
//! The providers' screen that lived here was removed with the login
//! surface: no key form and no sign-in remain.

use std::cell::Cell;

use crate::canvas::Canvas;
use crate::line::cells;
use crate::text::{fit, glyphs, width, Ink};
use crate::view::{Area, Screen, Ui, MARGIN};

mod rows;

pub(crate) use self::rows::{field, words, Row};

/// The widest a page's column runs.
const PAGE_MAX: u16 = 80;

/// What a click lands on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Spot {
    /// The screen's title: back to the conversation.
    Back,
    /// A file the `@` menu offers, by its place.
    Pick(usize),
    /// Under the message box, the model and the reasoning effort: each
    /// opens its menu. In them, a model by its place among those shown,
    /// and a level by its place among the model's.
    Model,
    Effort,
    Choice(usize),
    Level(usize),
    /// Beside the wordmark: a new conversation, and the saved ones.
    New,
    History,
    /// A skill, by its file: the row becomes the one the arrows are on, and
    /// it is turned on or off through the agent.
    Skill(String),
    /// A saved conversation, by its id, and what deletes it.
    Chat(String),
    Forget(String),
    /// On the kernel's panel: what stops a command the agent left running,
    /// by its id, and a port it listens on, which opens in the browser.
    Kill(String),
    Port(u64),
    /// The kernel's panel: what closes it, and its rail, which opens it.
    Panel,
    /// On the message box: what takes an image off the message, by its
    /// place; and, while an earlier message is being changed, what leaves
    /// it as it was.
    Detach(usize),
    Keep,
    /// On top of the message box, the messages that wait: their head,
    /// which folds them or opens them; a message's row, which brings it
    /// back to the box to be changed, as its pencil does; what sends it
    /// into the running turn now; what takes it out of the line. Each by
    /// its number. Once a stop paused them, what plays them again.
    Queue,
    Resume,
    Waiting(u64),
    Rush(u64),
    Hold(u64),
    Unqueue(u64),
}

/// How wide a page's column runs on `canvas`.
#[must_use]
pub(crate) fn column(canvas: &Canvas) -> u16 {
    // A terminal narrower than the margins has no column to give: saturate
    // (the draw path does the same) rather than wrap past u16.
    canvas.width.saturating_sub(2 * MARGIN).min(PAGE_MAX)
}

/// A page under the wordmark, in the conversation's place: its title
/// `name`, a click on which leaves it, then its `rows`, as many as the
/// screen holds from the first in view (`place`: that row, and whether the
/// rows `seen`, just chosen, are to be brought into view).
pub(crate) fn page(
    canvas: &mut Canvas,
    ui: &Ui,
    name: &str,
    rows: Vec<Row>,
    seen: Option<(usize, usize)>,
    place: (&Cell<usize>, &Cell<bool>),
) -> Screen {
    let h = canvas.height;
    let column = column(canvas);
    let inner = usize::from(column);
    let (top_row, reveal) = place;
    let mut spots = Vec::new();
    let back = ui.over == Some(Spot::Back);
    let mut title = glyphs(
        "\u{2190} ",
        if back { Ink::text() } else { Ink::muted() },
        0,
    );
    title.extend(glyphs(name, Ink::text().bold(), 0));
    let title = fit(title, inner);
    canvas.put(MARGIN, 2, MARGIN + column, &title, 1.0);
    spots.push(Area {
        y: 2,
        from: MARGIN,
        to: MARGIN + cells(width(&title)),
        spot: Spot::Back,
    });
    let top = 4;
    let room = usize::from(h.saturating_sub(top + 1));
    let most = rows.len().saturating_sub(room);
    let mut first = top_row.get().min(most);
    // The chosen row comes into view when it was just chosen, with what it opened on.
    if let (true, Some((from, to))) = (reveal.take(), seen) {
        if from < first {
            first = from;
        } else if to > first + room {
            first = (to - room).min(from);
        }
    }
    let first = first.min(most);
    top_row.set(first);
    for (at, row) in rows.into_iter().enumerate().skip(first).take(room) {
        let y = top + cells(at - first);
        canvas.line(MARGIN, y, column, &row.line);
        spots.extend(row.spots.into_iter().map(|(from, to, spot)| Area {
            y,
            from: MARGIN + cells(from),
            to: MARGIN + cells(to),
            spot,
        }));
    }
    Screen::page(most, first, spots)
}
