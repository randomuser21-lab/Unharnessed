//! What the user set on the screen: the messages that wait, the images the
//! message carries, the message being changed, and the menus over the message box.

use std::sync::Arc;

use crate::connect::{Connect, Spot};
use crate::draft::Draft;
use crate::fold::{Fold, Folds};
use crate::history::History;
use crate::mention::{Paths, Word};
use crate::message::Attached;
use crate::message::Message;
use crate::past::Past;
use crate::pick::Pick;
use crate::slash::{self, Slash};

/// The files offered for the `@` word being written in the message box.
#[derive(Clone)]
pub(crate) struct Menu {
    pub word: Word,
    /// The files that match what is typed of it, best first.
    pub found: Vec<String>,
    /// The one Enter picks, and the first one in view.
    pub at: usize,
    pub top: usize,
}

/// What the message box holds to be changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Edited {
    /// The message turn `turn` starts with.
    Turn(usize),
    /// A message that waits, by its number.
    Waiting(u64),
}

/// A message being changed in the message box: one sent before, or one
/// that waits.
#[derive(Clone)]
pub(crate) struct Editing {
    pub of: Edited,
    /// What was in the message box before, which comes back after.
    pub saved: Message,
}

impl Editing {
    /// The turn whose message it is, when it is one sent before.
    #[must_use]
    pub(crate) fn turn(&self) -> Option<usize> {
        match self.of {
            Edited::Turn(turn) => Some(turn),
            Edited::Waiting(_) => None,
        }
    }
}

/// The messages that wait, on top of the message box.
#[derive(Clone, Copy)]
pub(crate) struct Queue {
    /// How many were ever put in line: the last one's number.
    pub given: u64,
    /// Folded to their head; when they last opened or closed.
    pub shut: bool,
    pub at: f64,
    /// A stop left them waiting: none goes by itself.
    pub paused: bool,
}

impl Default for Queue {
    fn default() -> Queue {
        Queue {
            given: 0,
            shut: false,
            at: f64::NEG_INFINITY,
            paused: false,
        }
    }
}

/// A message written while the agent works: it waits its turn.
#[derive(Clone, Debug)]
pub(crate) struct Waiting {
    /// Its number, which a click names it by.
    pub id: u64,
    pub message: Message,
    /// When it joined the line, on the screen's clock.
    pub at: f64,
    /// Back in the message box to be changed: the line waits at it.
    pub held: bool,
}

/// What the user set on the screen.
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Ui {
    /// The messages written while the agent works, in the order they go,
    /// and how they show.
    pub waiting: Vec<Waiting>,
    pub queue: Queue,
    /// The messages for the running turn that have not gone into it yet;
    /// they go before the ones that wait.
    pub rushed: Vec<Message>,
    /// The images the message being written carries, and what was last
    /// said of them (one refused, and why) with when.
    pub images: Vec<Attached>,
    pub said: Option<(f64, String)>,
    /// The earlier message being changed, while one is; and whether one
    /// can be: the agent is there, and does not work.
    pub editing: Option<Editing>,
    pub editable: bool,
    /// The messages sent before, for Up and Down to bring back.
    pub past: Past,
    /// The session's folder as the `@` menu lists it, once listed, and how
    /// many times the list changed.
    pub files: Option<Arc<Paths>>,
    pub listed: u64,
    /// The files offered, while the caret is in an `@` word; what a menu
    /// over the message box was dismissed on (the text; while a command's
    /// text is written, the command), which keeps it shut until that changes.
    pub menu: Option<Menu>,
    pub shut: Option<String>,
    /// What a `/` at the start of the message offers: the agent's
    /// commands, prompts and skills, then the screen's own.
    pub commands: Arc<Vec<slash::Command>>,
    pub slash: Option<Slash>,
    /// What is open: the cells with their code and output, the reasoning.
    pub folds: Folds,
    /// The message being written.
    pub draft: Draft,
    /// The kernel's panel is open (else a rail at the screen's edge
    /// stands for it), when the screen is wide enough; when it last
    /// opened or closed; its first row in view, when it has more rows
    /// than the screen.
    pub panel: bool,
    pub panel_at: f64,
    pub panel_top: usize,
    /// The conversation's first row in view; `None` follows its end.
    pub top: Option<usize>,
    /// The fold under the pointer.
    pub hover: Option<Fold>,
    /// The providers' screen, while it takes the conversation's place.
    pub connect: Option<Connect>,
    /// The saved conversations' screen, while it does.
    pub history: Option<History>,
    /// The menu open over the message box: the models, or the reasoning effort.
    pub pick: Option<Pick>,
    /// The read-only plan panel is open over the conversation (`/todo`, Ctrl+Y).
    pub todo: bool,
    /// When the effort's track last moved, and the level it moved from
    /// (`None`: it opened, and fills from nothing).
    pub slid: Option<(f64, Option<usize>)>,
    /// The screen is a live session's: an `@` in the message box opens the
    /// folder's files, the session's options can be set (the bar's model
    /// and effort open their menus), and its conversation left for another
    /// (the wordmark's row leads to a new one and to the saved ones).
    pub live: bool,
    /// What the pointer is on, of what a click acts on.
    pub over: Option<Spot>,
    /// The screen's own clock, in seconds: what the user moves follows it.
    pub wall: f64,
    /// The time it is, in seconds since 1970: a saved conversation's age counts from it.
    pub clock: i64,
}

impl Default for Ui {
    fn default() -> Ui {
        Ui {
            waiting: Vec::new(),
            queue: Queue::default(),
            rushed: Vec::new(),
            images: Vec::new(),
            said: None,
            editing: None,
            editable: false,
            past: Past::default(),
            files: None,
            listed: 0,
            menu: None,
            shut: None,
            commands: Arc::default(),
            slash: None,
            folds: Folds::default(),
            draft: Draft::default(),
            panel: true,
            panel_at: f64::NEG_INFINITY,
            panel_top: 0,
            top: None,
            hover: None,
            connect: None,
            history: None,
            pick: None,
            todo: false,
            slid: None,
            live: false,
            over: None,
            wall: 0.0,
            clock: 0,
        }
    }
}

impl Ui {
    /// `message` waits its turn, last in line.
    pub(crate) fn wait(&mut self, message: Message) {
        let waiting = self.waiting_of(message);
        self.waiting.push(waiting);
    }

    /// `messages` wait, first in line, in their order.
    pub(crate) fn wait_first(&mut self, messages: Vec<Message>) {
        let first: Vec<Waiting> = (messages.into_iter())
            .map(|message| self.waiting_of(message))
            .collect();
        self.waiting.splice(0..0, first);
    }

    fn waiting_of(&mut self, message: Message) -> Waiting {
        self.queue.given += 1;
        Waiting {
            id: self.queue.given,
            message,
            at: self.wall,
            held: false,
        }
    }

    /// The messages that wait open on top of the message box, or fold to their head.
    pub(crate) fn toggle_queue(&mut self) {
        self.queue.shut = !self.queue.shut;
        self.queue.at = self.wall;
    }
}
