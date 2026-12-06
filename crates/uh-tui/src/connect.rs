//! The providers' screen: every provider the agent knows, in groups
//! (connected, the servers of this machine, API keys), a
//! row opening on its key or on a question before its credential changes;
//! and the screen of a browser sign-in under way. It takes the place of the
//! conversation. This file holds what the user set on it and how it is
//! drawn; what the agent says of its providers is in `providers`.

use std::cell::Cell;

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::draft::Draft;
use crate::line::{cells, Line};
use crate::motion::spinner;
use crate::providers::{Key, Prompt, Provider, Providers, SignIn};
use crate::text::{fit, glyphs, width, width_of, wrap, wrap_hard, Glyph, Ink};
use crate::theme::{ACCENT, DANGER, INK, RAISED};
use crate::view::{caret, with_caret, Area, Screen, Ui, MARGIN};

/// The widest the screen's column runs.
mod rows;

pub(crate) use self::rows::{field, words, Row};
use self::rows::{list_rows, sign_in_rows, Buttons};

const PAGE_MAX: u16 = 80;
/// From this many providers on, a field filters them.
const SEARCH_FROM: usize = 9;
/// How long a copy says it was made, in seconds.
const COPIED: f64 = 1.2;
/// The widest a provider's name is given before what is said of it.
const NAME_MAX: usize = 40;

/// What a row is open on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Its key, to write.
    Key,
    /// The question before a sign-in that replaces a credential.
    SignIn,
    /// The question before its credential is removed.
    Leave,
}

/// What a button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Act {
    /// On a row's form: the key is saved, the sign-in starts, the question
    /// before a removal comes, the credential is removed, the form closes.
    Save,
    SignIn,
    Leave,
    Remove,
    Cancel,
    /// On a sign-in: its page opens, its address or its code is copied, its
    /// other way opens, what was written goes, it stops.
    Open,
    Copy,
    Other,
    Continue,
    Stop,
    /// On a sign-in that failed: once more, or back to the list.
    Retry,
    Close,
}

/// What a click lands on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Spot {
    /// The screen's title: back to the conversation, or out of the sign-in.
    Back,
    /// A provider's row, and what removes its credential.
    Row(Key),
    Leave(Key),
    Do(Act),
    /// Under the message box, what leads to this screen.
    Connect,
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
    /// A saved conversation, by its id, and what deletes it.
    Chat(String),
    Forget(String),
    /// On the kernel's panel: what stops a command the agent left running,
    /// by its id, and a port it listens on, which opens in the browser.
    Kill(String),
    Port(u64),
    /// The kernel's panel: what closes it, and its rail, which opens it.
    Panel,
    /// On the message box, while the conversation has a goal: what lets a
    /// goal that waits go on, and what ends it.
    Play,
    EndGoal,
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

/// A row's form.
#[derive(Clone)]
pub(crate) struct Form {
    pub row: Key,
    pub mode: Mode,
    /// The key being written.
    pub field: Draft,
    /// It asked for its change: why that failed shows on it.
    pub tried: bool,
    /// How many changes had gone through when it opened: the next closes it.
    seen: u32,
}

/// The providers' screen as the user left it.
#[derive(Clone, Default)]
pub(crate) struct Connect {
    /// What the rows are filtered by.
    pub query: Draft,
    /// The row the arrows chose.
    pub chosen: Option<Key>,
    pub form: Option<Form>,
    /// The button Enter presses, among those the screen shows.
    pub focus: usize,
    /// What is written for what a sign-in asks, and which prompt it is for.
    pub answer: Draft,
    asked: Option<u64>,
    /// The sign-in's other way is open.
    pub other: bool,
    /// When the sign-in's address or code was last copied.
    pub copied: Option<f64>,
    /// The first row in view, and whether the chosen row is to be brought into it.
    top: Cell<usize>,
    reveal: Cell<bool>,
}

/// The rows of a group, under its name.
pub(crate) struct Group<'a> {
    pub label: &'static str,
    pub rows: Vec<&'a Provider>,
}

/// The providers in their groups, those whose name or id holds `query`.
#[must_use]
pub(crate) fn groups<'a>(list: &'a [Provider], query: &str) -> Vec<Group<'a>> {
    let words = query.trim().to_lowercase();
    let shown: Vec<&Provider> = list
        .iter()
        .filter(|row| {
            words.is_empty()
                || format!("{} {}", row.name, row.key.id)
                    .to_lowercase()
                    .contains(&words)
        })
        .collect();
    let group = |label, keep: &dyn Fn(&Provider) -> bool| Group {
        label,
        rows: shown.iter().copied().filter(|row| keep(row)).collect(),
    };
    let mut groups = vec![
        group("Connected", &|row| row.local.is_none() && row.connected),
        group("Local", &|row| row.local.is_some()),
        group("API keys", &|row| row.local.is_none() && !row.connected),
    ];
    groups.retain(|group| !group.rows.is_empty());
    groups
}

/// The prompt whose field shows: one the sign-in cannot go on without, or
/// its other way once the user opened it.
#[must_use]
pub(crate) fn asking<'a>(sign_in: &'a SignIn, connect: &Connect) -> Option<&'a Prompt> {
    let prompt = sign_in.prompt.as_ref()?;
    (!beside(sign_in) || connect.other).then_some(prompt)
}

/// What the sign-in asks is another way than its page, running beside it.
fn beside(sign_in: &SignIn) -> bool {
    sign_in.url.is_some() && (sign_in.prompt.as_ref()).is_some_and(|prompt| prompt.optional)
}

/// The code a device sign-in gives to enter on its page.
#[must_use]
pub(crate) fn code(sign_in: &SignIn) -> Option<&str> {
    let code = (sign_in.instructions.as_deref()?)
        .strip_prefix("Enter code:")?
        .trim();
    (!code.is_empty() && !code.contains(char::is_whitespace)).then_some(code)
}

/// The buttons the screen shows, in the order Tab goes through them.
#[must_use]
pub(crate) fn acts(providers: &Providers, connect: &Connect) -> Vec<Act> {
    if let Some(sign_in) = &providers.sign_in {
        if sign_in.error.is_some() {
            return vec![Act::Retry, Act::Close];
        }
        let mut acts = Vec::new();
        if sign_in.url.is_some() {
            acts.extend([Act::Open, Act::Copy]);
        }
        if asking(sign_in, connect).is_some() {
            acts.push(Act::Continue);
        } else if beside(sign_in) {
            acts.push(Act::Other);
        }
        acts.push(Act::Stop);
        return acts;
    }
    let Some(form) = &connect.form else {
        return Vec::new();
    };
    let removable = (providers.row(&form.row)).is_some_and(|row| row.removable);
    let first = match form.mode {
        Mode::Key => Act::Save,
        Mode::SignIn => Act::SignIn,
        Mode::Leave => return vec![Act::Remove, Act::Cancel],
    };
    if removable {
        vec![first, Act::Leave, Act::Cancel]
    } else {
        vec![first, Act::Cancel]
    }
}

impl Connect {
    /// A row's form opens.
    pub(crate) fn open(&mut self, row: Key, mode: Mode, providers: &Providers) {
        // A login the screen starts: the provider id, never what is typed.
        if mode == Mode::SignIn {
            tracing::info!(
                event = "auth_login",
                provider = %row.id,
            );
        }
        self.chosen = Some(row.clone());
        self.form = Some(Form {
            row,
            mode,
            field: Draft::default(),
            tried: false,
            seen: providers.changes,
        });
        self.focus = 0;
        self.reveal.set(true);
    }

    /// The form closes.
    pub(crate) fn close(&mut self) {
        self.form = None;
        self.focus = 0;
    }

    /// The screen follows what the agent said: a form closes once what it
    /// asked for went through, what was written for a prompt goes with it,
    /// and a sign-in that is over leaves nothing set.
    pub(crate) fn follow(&mut self, providers: &Providers) {
        if (self.form.as_ref()).is_some_and(|form| form.seen != providers.changes) {
            self.close();
            // The list is in view from its start, where what is connected is; a
            // row that no longer is went back down among the others.
            self.top.set(0);
            let connected = |key: &Key| providers.row(key).is_some_and(|row| row.connected);
            self.chosen = self.chosen.take().filter(connected);
        }
        let asked = (providers.sign_in.as_ref())
            .and_then(|sign_in| sign_in.prompt.as_ref())
            .map(|prompt| prompt.id);
        if asked != self.asked {
            self.asked = asked;
            self.answer = Draft::default();
        }
        if providers.sign_in.is_none() {
            self.other = false;
            self.copied = None;
        }
    }

    /// Where what is typed goes: the open form's key, what a sign-in asks,
    /// else the filter. Reading it changes nothing: a key that does not edit
    /// must leave the chosen row and the scroll as they are.
    pub(crate) fn target(&mut self, providers: &Providers) -> Option<&mut Draft> {
        if let Some(sign_in) = &providers.sign_in {
            return (sign_in.error.is_none() && asking(sign_in, self).is_some())
                .then_some(&mut self.answer);
        }
        match &mut self.form {
            Some(form) if form.mode == Mode::Key => Some(&mut form.field),
            Some(_) => None,
            None => Some(&mut self.query),
        }
    }

    /// The filter was edited, so the rows are about to change: none of them
    /// is chosen, and they show from the first.
    pub(crate) fn filtered(&mut self) {
        self.top.set(0);
        self.chosen = None;
    }

    /// Where what is typed goes, for an edit that actually changes it.
    pub(crate) fn field(&mut self, providers: &Providers) -> Option<&mut Draft> {
        if self.form.is_none() && providers.sign_in.is_none() {
            self.filtered();
        }
        self.target(providers)
    }

    /// The arrows: the chosen row moves `by` rows through the list.
    pub(crate) fn step(&mut self, by: isize, providers: &Providers) {
        if providers.sign_in.is_some() {
            return;
        }
        if self.form.is_some() {
            return;
        }
        let Some(list) = &providers.list else {
            return;
        };
        // One pass for the chosen row and its neighbour: the rows are not
        // gathered in a list of their keys.
        let (mut first, mut end) = (None, None);
        let (mut previous, mut neighbour) = (None, None);
        let mut chosen = false;
        let listed = groups(list, self.query.text());
        for row in listed.iter().flat_map(|group| group.rows.iter()) {
            first.get_or_insert(&row.key);
            end = Some(&row.key);
            if chosen {
                if by > 0 {
                    neighbour = Some(&row.key);
                }
                break;
            }
            if self.chosen.as_ref() == Some(&row.key) {
                chosen = true;
                if by < 0 {
                    neighbour = previous;
                }
            }
            previous = Some(&row.key);
        }
        let next = if chosen {
            neighbour.or(self.chosen.as_ref())
        } else if by > 0 {
            first
        } else {
            end
        };
        self.chosen = next.cloned();
        self.reveal.set(true);
    }

    /// The button Enter presses moves `by` places, round the screen's.
    pub(crate) fn tab(&mut self, by: isize, providers: &Providers) {
        let count = acts(providers, self).len();
        if count > 0 {
            let at = self.focus.min(count - 1).cast_signed() + by;
            self.focus = at.rem_euclid(count.cast_signed()).cast_unsigned();
        }
    }

    /// The screen's first row in view moves to `to`.
    pub(crate) fn show(&mut self, to: usize) {
        self.top.set(to);
    }
}

/// Draws the providers' screen under the wordmark: its title, a click on
/// which leaves it, then its rows, as many as the screen holds from the
/// first in view.
pub(crate) fn draw(
    canvas: &mut Canvas,
    chat: &Chat,
    ui: &Ui,
    connect: &Connect,
    now: f64,
) -> Screen {
    let inner = usize::from(column(canvas));
    let providers = &chat.providers;
    let buttons = Buttons {
        acts: acts(providers, connect),
        focus: connect.focus,
        over: ui.over.as_ref(),
    };
    let (name, rows, seen) = if let Some(sign_in) = &providers.sign_in {
        (
            sign_in.name.as_str(),
            sign_in_rows(sign_in, connect, &buttons, inner, now, ui.wall),
            None,
        )
    } else {
        let (rows, seen) = list_rows(providers, connect, &buttons, inner, now);
        ("Providers", rows, seen)
    };
    page(
        canvas,
        ui,
        name,
        rows,
        seen,
        (&connect.top, &connect.reveal),
    )
}

/// How wide a page's column runs on `canvas`.
#[must_use]
pub(crate) fn column(canvas: &Canvas) -> u16 {
    (canvas.width - 2 * MARGIN).min(PAGE_MAX)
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
    let mut title = glyphs("← ", if back { Ink::text() } else { Ink::muted() }, 0);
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
