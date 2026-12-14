//! The screen: the conversation on the left, the kernel's panel on the
//! right, the message box under the conversation. Its look: one page,
//! surfaces told apart by a step of lightness, the cyan for what is live.
//! Over the message box, while an `@` word is written, the
//! folder's files it may name; while the message starts with a `/`, the
//! commands, prompts and skills it may run (`slash`); or the menu the user
//! opened from the bar under it, of the models or of the reasoning effort
//! (`pick`). The message box shows the images the message carries, and
//! says when it holds an earlier message being changed; a message of the
//! conversation shows its images by their names, and a click on it brings
//! it back to be changed. The saved conversations (`history`) take
//! the conversation's place while they are open, with the models' menu
//! over them for a key that holds one; the plan and the skills open as
//! panels over the conversation (`todo`, `skills`). Everything drawn is a
//! function of the conversation, what the user set on the screen, and the
//! clocks.

mod draw;
mod hit;
mod kept;
mod state;

pub(crate) use draw::composer::{caret, effort_name, with_caret};
pub(crate) use draw::draw;
pub(crate) use hit::{Area, Screen};
pub(crate) use kept::Kept;
pub(crate) use state::{Edited, Editing, Menu, Ui};
/// The page's margin, left and right.
pub(crate) const MARGIN: u16 = 2;
/// The conversation's first row on the screen, under the wordmark's.
pub(crate) const TOP: u16 = 2;
/// The narrowest screen that shows the kernel's panel beside the conversation.
const PANEL_FROM: u16 = 100;
/// How wide the kernel's panel is once closed: a rail at the screen's
/// edge, a click on which opens it again.
const RAIL: u16 = 3;
/// What closes the kernel's panel, at its top right; and what opens it
/// again, on its rail.
const CLOSE_PANEL: &str = "»";
const OPEN_PANEL: &str = "«";
/// The shortest screen whose message box has air in it and a row under it.
const ROOMY_FROM: u16 = 20;
/// What a line that folds starts with, in cells: its mark (two cells) and a
/// space. What it folds over sits under its words.
const LEAD: usize = 3;
/// The reasoning's window: it grows to this many rows, then keeps the newest in view.
const THOUGHT_ROWS: usize = 4;
/// How long the answer may pause before the turn says again that it works.
const QUIET: f64 = 0.9;
/// The most rows an open cell shows of its code and of what it printed.
const CODE_ROWS: usize = 24;
const OUTPUT_ROWS: usize = 12;
/// What the message box asks for while nothing is written in it.
const PLACEHOLDER: &str = "Ask Unharnessed";
/// What the screen says once the agent is gone, over the message box and in
/// its placeholder: the one action that still works. Where the phrase does
/// not fit its row, both say only that action (`/new starts a new chat`).
pub(crate) const GONE: &str = "The agent is gone · /new starts a new chat";
/// The mark that stops the agent: a click on it does.
const STOP: char = '■';
const END: &str = "×";
/// The marks of an image a message carries, and of a message being changed.
const IMAGE: &str = "▣";
const EDIT: &str = "✎";
/// How long a word about the images stays on the message box, in seconds.
pub(crate) const SAID: f64 = 6.0;
/// How much of its ink the conversation keeps from the message being
/// changed on: sending it takes that away.
pub(crate) const LEAVES: f32 = 0.35;
/// The most files the `@` menu shows at once.
pub(crate) const MENU_ROWS: usize = 8;
/// The widest the `@` menu runs, and the narrowest.
const MENU_MAX: usize = 76;
const MENU_MIN: usize = 34;
/// The most rows the messages that wait take on the message box, each a
/// row; past them, how many more wait.
const QUEUE_ROWS: usize = 6;
/// What a message that waits does, at its row's end under the pointer,
/// each a button: it goes now, comes back to the message box to be
/// changed, leaves. A terminal draws a character no larger than its cell:
/// these are the heaviest of their kind, in bold.
const NOW: &str = "➤";
const CHANGE: &str = "✎";
const DROP: &str = "✖";
/// What plays the messages that wait again, once a stop paused them.
const RESUME: &str = "▶ Resume";
