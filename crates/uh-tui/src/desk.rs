//! The terminal as the conversation's screen for a live session: raw mode,
//! the alternate screen and the pastes; the mouse, unless it is handed back
//! (`UH_MOUSE=0`: only `0` gives it up, so unset, empty, `1`, `yes` all keep
//! it), and the terminal's own selection — tmux's included — reached by
//! Shift+drag either way;
//! what the user writes in the message box (with the files an `@` offers,
//! the commands a `/` offers, the messages sent before, and an earlier
//! message brought back to be changed), what they scroll (the conversation, or
//! the kernel's panel under the pointer) and open; and the frames.

use std::io;
use std::sync::Arc;

use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyCode,
    KeyEvent, KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, BeginSynchronizedUpdate, EndSynchronizedUpdate,
    EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::crossterm::ExecutableCommand;

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::Spot;
use crate::draft::Draft;
use crate::fold::{Fold, Folds};
use crate::mention::{self, mentions, Mention, Paths};
use crate::message::Message;
use crate::motion::{FADE_IN, FOLD, LANDS};
use crate::past::Past;
use crate::slash::{self, Kind, Slash};
use crate::theme::Depth;
use crate::view::{self, Edited, Editing, Kept, Menu, Screen, Ui, MENU_ROWS};

/// How many rows a notch of the wheel scrolls.
const WHEEL: usize = 3;
/// The most layouts one frame may take to settle (the place and what the
/// pointer is over, read off the page just drawn, moving the page once
/// more): past it the last page laid out is the one written, rather than
/// the terminal waiting on a layout that cannot make up its mind.
const MAX_PASSES: usize = 8;
/// The most cells a frame may hold: a winsize past it (a terminal gone
/// wrong reporting 60000 by 60000) is refused before a page of that many
/// cells is allocated, scratch and terminal buffer alike.
const MAX_CELLS: u32 = 4_000_000;

/// Whether a terminal of `width` by `height` cells is one to lay a page
/// out for.
fn fits(width: u16, height: u16) -> bool {
    u32::from(width) * u32::from(height) <= MAX_CELLS
}
/// The frames' pace while something moves, and the least time between two
/// when the user acts (a pointer on its way must not hurry them), in ms. Ten
/// frames a second is the calm pace: animations still read, at a third of the
/// frame rate's CPU.
pub(crate) const FRAME: u64 = 100;
pub(crate) const FRAME_LEAST: u64 = 16;

/// Whether the application takes the mouse, for `UH_MOUSE`'s value:
/// only `0` gives it back to the terminal. By default the mouse is
/// taken (clicks, wheel); to select and copy with the
/// terminal or tmux instead, hold Shift while dragging — Shift bypasses
/// the capture — or set `UH_MOUSE=0` to hand the mouse over for good.
fn capture_mouse(value: Option<&str>) -> bool {
    value != Some("0")
}

/// Takes the terminal: raw mode, the alternate screen and the pastes
/// marked; the mouse is taken by default (clicks, wheel) and
/// `UH_MOUSE=0` hands it back to the terminal — Shift+drag then stays
/// available either way for the terminal's own selection to copy.
/// A panic on this thread gives it back too (the process ends with the
/// screen: the hook stays); a panic on another thread does not, so a
/// session still playing keeps the terminal it is drawing and reading on.
///
/// # Errors
///
/// The terminal refused the mouse or the pastes: it is given back first.
/// The signal that ended the session, 0 while none has: recorded by a
/// handler that only sets a flag (the safe `signal-hook` registration),
/// read by the screen's loop, which then leaves by the ordinary way out
/// — the terminal given back, the agent closed on purpose — instead of
/// the process dying where it stands with the terminal in raw mode, the
/// alternate screen up and the mouse captured.
#[cfg(unix)]
static SIGNALLED: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicUsize>> =
    std::sync::OnceLock::new();

#[cfg(unix)]
static SIGNAL_IDS: std::sync::OnceLock<std::sync::Mutex<Vec<signal_hook::SigId>>> =
    std::sync::OnceLock::new();

#[cfg(unix)]
fn signal_ids() -> &'static std::sync::Mutex<Vec<signal_hook::SigId>> {
    SIGNAL_IDS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(unix)]
fn watch_signals() {
    use std::sync::atomic::AtomicUsize;

    let flag = SIGNALLED.get_or_init(|| std::sync::Arc::new(AtomicUsize::new(0)));
    let mut ids = signal_ids()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !ids.is_empty() {
        return;
    }
    // A session taken again starts by no signal: the last one's is spent,
    // and `signalled` after it was read where the caller reads it.
    flag.store(0, std::sync::atomic::Ordering::Relaxed);
    for signal in [
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
        signal_hook::consts::SIGINT,
    ] {
        match signal_hook::flag::register_usize(
            signal,
            std::sync::Arc::clone(flag),
            signal as usize,
        ) {
            Ok(id) => ids.push(id),
            Err(_) => {}
        }
    }
}

/// The signal handlers taken in `enter` are given back, as `leave` gives
/// the terminal back: past it, a signal takes its usual course again (a
/// user who has left by Ctrl-C and presses it again while the agent is
/// being waited for is not pressing on a flag nobody reads any more),
/// while the signal that ended the session stays recorded for the caller
/// to read after `leave`.
#[cfg(unix)]
fn unwatch_signals() {
    if let Some(ids) = SIGNAL_IDS.get() {
        let mut ids = ids.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

/// The signal that ended the session, 0 while none has.
#[must_use]
pub(crate) fn signalled() -> i32 {
    #[cfg(unix)]
    {
        SIGNALLED.get().map_or(0, |flag| {
            flag.load(std::sync::atomic::Ordering::Relaxed) as i32
        })
    }
    #[cfg(not(unix))]
    {
        0
    }
}

pub(crate) fn enter() -> io::Result<ratatui::DefaultTerminal> {
    #[cfg(unix)]
    watch_signals();
    // The screen is the application's own: its surfaces are colours, so they
    // are drawn even where NO_COLOR asks command output to stay plain.
    ratatui::crossterm::style::force_color_output(true);
    // What `ratatui::try_init` does, step by step, so a refusal on any of
    // them is the caller's `Err` and not a panic out of `ratatui::init`,
    // and without the panic hook `try_init` would install: that hook
    // restores the terminal for a panic on any thread, so a reader or
    // agent thread that panicked would give the terminal back under a
    // session still living on it, drawing on the main screen in cooked
    // mode. Ours (below) gives it back only for the thread that took it.
    let terminal = match take_terminal() {
        Ok(terminal) => terminal,
        Err(error) => {
            #[cfg(unix)]
            unwatch_signals();
            return Err(error);
        }
    };
    let main = std::thread::current().id();
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // A panic on the thread that plays the session ends it: the
        // terminal is given back first, as before, for the message to
        // land on the main screen. On any other thread the session
        // goes on: the terminal stays as it is, raw and alternate, and
        // the panic is only told, where the hook it chains always told
        // it.
        if panic_on_main_thread(main, std::thread::current().id()) {
            release();
            let _ = ratatui::try_restore();
        }
        restore(info);
    }));
    // A paste comes whole, its line ends not taken for Enter. The mouse
    // is taken by default; `UH_MOUSE=0` hands it back to the terminal
    // (or tmux around it), whose Shift+drag selection copies either way.
    let taken = if capture_mouse(std::env::var("UH_MOUSE").ok().as_deref()) {
        io::stdout()
            .execute(EnableMouseCapture)
            .and_then(|out| out.execute(EnableBracketedPaste))
            .map(|_| ())
    } else {
        io::stdout().execute(EnableBracketedPaste).map(|_| ())
    };
    if let Err(error) = taken {
        leave();
        return Err(error);
    }
    // Enter with Ctrl or Shift told apart from Enter, where the terminal
    // can (the kitty keyboard protocol); the others take no notice.
    let _ = io::stdout().execute(PushKeyboardEnhancementFlags(
        KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES,
    ));
    Ok(terminal)
}

/// Raw mode and the alternate screen, as a terminal to draw on: a step
/// that is refused puts back what the steps before it took, and answers
/// the refusal.
fn take_terminal() -> io::Result<ratatui::DefaultTerminal> {
    enable_raw_mode()?;
    if let Err(error) = io::stdout().execute(EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(error);
    }
    match ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout())) {
        Ok(terminal) => Ok(terminal),
        Err(error) => {
            let _ = io::stdout().execute(LeaveAlternateScreen);
            let _ = disable_raw_mode();
            Err(error)
        }
    }
}

/// A panic gives the terminal back only when it is the session's own
/// thread that panics; another thread's panic (the reader's, an agent's,
/// one that reads images) leaves a living session its terminal.
fn panic_on_main_thread(main: std::thread::ThreadId, panicking: std::thread::ThreadId) -> bool {
    main == panicking
}

/// Gives the terminal back as it was, and the signal handlers with it.
pub(crate) fn leave() {
    release();
    ratatui::restore();
    #[cfg(unix)]
    unwatch_signals();
}

/// A frame's drawing is finished, successfully or not: the terminal
/// must not be left holding its screen for the end of a synchronized
/// update that never comes (a draw that failed, a panic half way
/// through one), frozen until it times out or is reset.
fn finish(drawn: io::Result<()>, ended: io::Result<()>) -> io::Result<()> {
    // The draw's own refusal is the one to answer; the end's matters
    // only where the draw got through.
    drawn?;
    ended
}

/// The terminal stops reporting the mouse and marking the pastes.
fn release() {
    let _ = io::stdout().execute(EndSynchronizedUpdate);
    let _ = io::stdout().execute(PopKeyboardEnhancementFlags);
    let _ = io::stdout().execute(DisableMouseCapture);
    let _ = io::stdout().execute(DisableBracketedPaste);
}

/// What a click landed on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Click {
    /// A line that folds: it opened, or closed.
    Fold(Fold),
    /// The message of that turn: it is to be changed.
    Edit(usize),
    /// The mark that stops the agent.
    Stop,
    /// A row or a button of a screen, what leads to one, or a row of a
    /// menu over the message box.
    Spot(Spot),
    /// Beside the menu open over the message box: it closes.
    Away,
}

/// What a dismissal of the menu over the message box holds for, the
/// message being `text`: the text; while a command's text is written
/// (`written` bytes of it, at the end), the command, whatever is written
/// for it.
fn dismissal(text: &str, written: Option<usize>) -> &str {
    &text[..text.len() - written.unwrap_or(0).min(text.len())]
}

/// The mention ending at `caret` in `text`, when the files know it: the
/// one a plain backspace deletes whole. No `@` before the caret means
/// there is none to find, and the whole text is not walked for it (a
/// draft being emptied by a held backspace, repetition after repetition);
/// with one there, the text is walked as it always was.
fn trailing_mention(text: &str, caret: usize, files: &Paths) -> Option<Mention> {
    let head = text.get(..caret)?;
    head.contains('@')
        .then(|| {
            mentions(text, |path| files.knows(path))
                .into_iter()
                .find(|mention| mention.end == caret)
        })
        .flatten()
}

/// A key that edits `draft`: what is typed is written, the arrows move the
/// caret. A message takes line breaks (`lines`); a field is one line.
/// Answers whether the key was one of them. The letter keys below match
/// either case: a terminal that tells Shift apart (the kitty protocol)
/// sends Ctrl+Shift+letter as the capital letter with CONTROL and SHIFT,
/// and it is the same key as without the Shift.
pub(crate) fn edit(draft: &mut Draft, key: KeyEvent, lines: bool) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Home => draft.home(),
        KeyCode::End => draft.end(),
        KeyCode::Char('a' | 'A') if ctrl => draft.home(),
        KeyCode::Char('e' | 'E') if ctrl => draft.end(),
        KeyCode::Left if alt || ctrl => draft.word_left(),
        KeyCode::Right if alt || ctrl => draft.word_right(),
        KeyCode::Char('b' | 'B') if alt => draft.word_left(),
        KeyCode::Char('f' | 'F') if alt => draft.word_right(),
        KeyCode::Left => draft.left(),
        KeyCode::Right => draft.right(),
        KeyCode::Backspace if alt => draft.delete_word(),
        KeyCode::Char('w' | 'W') if ctrl => draft.delete_word(),
        KeyCode::Char('u' | 'U') if ctrl => draft.delete_to_start(),
        KeyCode::Backspace => draft.backspace(),
        KeyCode::Char('h' | 'H') if ctrl => draft.backspace(),
        KeyCode::Delete => draft.delete(),
        KeyCode::Char('d' | 'D') if ctrl => draft.delete(),
        // A line break in the message.
        KeyCode::Enter if lines && (alt || shift) => draft.insert("\n"),
        KeyCode::Char('j' | 'J') if lines && ctrl => draft.insert("\n"),
        KeyCode::Char(ch) if !ctrl && !alt => draft.insert(ch.encode_utf8(&mut [0; 4])),
        _ => return false,
    }
    true
}

/// The screen as the user drives it.
pub(crate) struct Desk {
    pub ui: Ui,
    /// What the terminal shows, and where the pointer is on it.
    screen: Screen,
    pointer: Option<(u16, u16)>,
    /// The terminal's size, as the last frame read it.
    width: u16,
    height: u16,
    /// The page painted anew each frame.
    scratch: Canvas,
    /// What the last frame laid out, for the next.
    kept: Kept,
    depth: Depth,
    /// The line opened in the view's last rows, while what it opens grows.
    revealing: Option<Reveal>,
    /// Where the left button went down and what was under it then, for
    /// the click its release may make.
    press: Option<(u16, u16, Option<Target>)>,
}

/// How few rows of the view under a line clicked open let it rise to show
/// what it opens.
const REVEAL: usize = 4;

/// A line clicked open where what it opens would not show: its row in the
/// conversation, the first row in view then, and how many rows the
/// conversation had.
#[derive(Clone, Copy)]
struct Reveal {
    line: usize,
    first: usize,
    length: usize,
    /// The fold opened, and what its turn's folds printed then: a fold
    /// set again since (by `toggle_all` directly on the folds, which
    /// never passes here) changes the print, and the indices above are
    /// no longer this fold's place.
    fold: Fold,
    print: u64,
    /// The rows in view when it was clicked: another count is another
    /// geometry than the indices were read off.
    rows: usize,
}

/// What a press landed on, for the release to answer to the same thing.
#[derive(Clone, PartialEq, Eq)]
enum Target {
    Stop,
    Spot(Spot),
    Fold(Fold),
    /// In the message box: the cell matters, and is the release's.
    Field,
    /// Beside the menu open over the message box.
    Away,
}

/// A fold of the conversation (a panel fold, command or variable, is not
/// one): clicking it may move the conversation's place, a panel fold's
/// may not.
fn in_conversation(fold: Fold) -> bool {
    fold.turn().is_some()
}

impl Desk {
    #[must_use]
    pub(crate) fn new(ui: Ui) -> Desk {
        Desk {
            ui,
            screen: Screen::default(),
            pointer: None,
            width: 0,
            height: 0,
            scratch: Canvas::new(0, 0),
            kept: Kept::default(),
            depth: Depth::detect(),
            revealing: None,
            press: None,
        }
    }

    /// Another conversation takes the screen: nothing of what the user
    /// set on the one before stays, but what is being written.
    pub(crate) fn fresh(&mut self) {
        self.keep();
        self.kept = Kept::default();
        self.revealing = None;
        // What the last page laid out (where a queued click or key would
        // have acted) and a press still down go with the conversation.
        self.screen = Screen::default();
        self.press = None;
        let ui = &mut self.ui;
        ui.folds = Folds::default();
        ui.past = Past::default();
        ui.waiting.clear();
        ui.rushed.clear();
        ui.queue.shut = false;
        ui.queue.paused = false;
        ui.queue.at = f64::NEG_INFINITY;
        (ui.top, ui.hover, ui.history, ui.pick, ui.skills) = (None, None, None, None, false);
        ui.panel_top = 0;
        // The plan panel, the menus over the box (and what shut one), what
        // was said over it, and what the pointer was on: none of it is this
        // conversation's. The commands offered are the new agent's to list
        // again; until it does, only the screen's own are offered, so a
        // click queued from the last menu cannot pick one of the old
        // agent's in this one. What is written in the box stays, and the
        // line's numbers (`queue.given`) with it.
        ui.todo = false;
        (ui.menu, ui.slash, ui.shut, ui.said, ui.over) = (None, None, None, None, None);
        ui.commands = Arc::new(slash::with_own(&[]));
    }

    /// A message, `written`, comes back to the message box to be changed:
    /// one sent before, whose turn comes into view, or one that waits,
    /// at which the line then waits. What was being written there is kept
    /// for after.
    pub(crate) fn edit(&mut self, of: Edited, written: Message) {
        // The message already being changed is in the box, changes and
        // all: taking it again (its pencil clicked once more) keeps them.
        if self
            .ui
            .editing
            .as_ref()
            .is_some_and(|editing| editing.of == of)
        {
            return;
        }
        let ui = &mut self.ui;
        // From one message to another, what is kept is still what was being written.
        let saved = match ui.editing.take() {
            Some(editing) => {
                if let Edited::Waiting(id) = editing.of {
                    // A waiting message left for another: what was made of
                    // it in the box goes back into its line (gone, when
                    // nothing of it is left), instead of falling back to
                    // what it queued with. A turn's message has nowhere
                    // to go back to: it is the conversation's own.
                    let changed = Message {
                        text: ui.draft.take(),
                        images: std::mem::take(&mut ui.images),
                    };
                    match ui.waiting.iter().position(|waiting| waiting.id == id) {
                        Some(at) if changed.text.trim().is_empty() && changed.images.is_empty() => {
                            ui.waiting.remove(at);
                        }
                        Some(at) => ui.waiting[at].message = changed,
                        None => {}
                    }
                }
                editing.saved
            }
            None => Message {
                text: ui.draft.take(),
                images: std::mem::take(&mut ui.images),
            },
        };
        for waiting in &mut ui.waiting {
            waiting.held = of == Edited::Waiting(waiting.id);
        }
        ui.draft = Draft::holding(&written.text);
        ui.images = written.images;
        ui.editing = Some(Editing { of, saved });
        ui.past.leave();
        let Edited::Turn(turn) = of else {
            self.suggest();
            return;
        };
        let row = (self.screen.turns.iter()).find(|(index, _)| *index == turn);
        if let Some((_, row)) = row {
            let first = self.screen.first;
            if *row < first || *row + 3 > first + self.screen.rows {
                self.show(row.saturating_sub(1));
            }
        }
        self.suggest();
    }

    /// The message being changed is left as it was: what was being
    /// written before comes back to the message box, the line no longer
    /// waits at it. Answers the message that was in the box, when one was
    /// being changed.
    pub(crate) fn keep(&mut self) -> Option<Message> {
        let ui = &mut self.ui;
        let editing = ui.editing.take()?;
        for waiting in &mut ui.waiting {
            waiting.held = false;
        }
        let written = Message {
            text: ui.draft.take(),
            images: std::mem::replace(&mut ui.images, editing.saved.images),
        };
        ui.draft = Draft::holding(&editing.saved.text);
        ui.past.leave();
        self.suggest();
        Some(written)
    }

    /// The conversation went back to before turn `turn`: nothing set on
    /// that turn and the ones after stays.
    pub(crate) fn forget_from(&mut self, turn: usize) {
        self.kept = Kept::default();
        self.ui.folds.forget_from(turn);
        // The page laid out for the conversation as it was (its turns,
        // folds to click, its length and place) and a reveal still
        // running on it are not the shorter one's: a key or a click
        // already queued must not act on them before the next frame.
        self.screen = Screen::default();
        self.revealing = None;
        self.press = None;
    }

    /// The conversation's row `to` comes first in view, or that of the
    /// screen in its place.
    fn show(&mut self, to: usize) {
        self.revealing = None;
        let to = to.min(self.screen.most);
        // Several moves may come before the next frame: each starts from the last.
        self.screen.first = to;
        if let Some(history) = &mut self.ui.history {
            history.show(to);
            return;
        }
        // At its end, it follows what comes.
        self.ui.top = (to < self.screen.most).then_some(to);
    }

    /// The conversation `rows` down (up, when negative) from where it shows.
    pub(crate) fn scroll(&mut self, rows: isize) {
        self.show(self.screen.first.saturating_add_signed(rows));
    }

    /// A key for the message box or the conversation's place: what is typed
    /// is written, the arrows move the caret, bring back the messages sent
    /// before, or scroll.
    pub(crate) fn write(&mut self, key: KeyEvent) {
        let page = self.page();
        let width = self.screen.draft;
        let ui = &mut self.ui;
        match key.code {
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::PageDown => self.scroll(page),
            // In a message of several rows the arrows move its caret; from
            // its first row Up goes back through the messages sent before,
            // and Down returns; with none sent, they scroll the conversation.
            KeyCode::Up => {
                if ui.draft.vertical(-1, width) {
                } else if ui.past.is_empty() {
                    self.scroll(-1);
                } else if let Some(before) = ui.past.older(ui.draft.text()) {
                    ui.draft = Draft::holding(before);
                }
            }
            KeyCode::Down => {
                if ui.draft.vertical(1, width) {
                } else if ui.past.is_empty() {
                    self.scroll(1);
                } else if let Some(after) = ui.past.newer() {
                    ui.draft = Draft::holding(&after);
                }
            }
            KeyCode::Home if ui.draft.is_empty() => self.show(0),
            KeyCode::End if ui.draft.is_empty() => self.show(usize::MAX),
            _ => {
                let was = ui.draft.text().len();
                // A mention goes whole: one backspace right after it.
                let whole = (key.code == KeyCode::Backspace && key.modifiers.is_empty())
                    .then_some(ui.files.as_deref())
                    .flatten()
                    .and_then(|files| trailing_mention(ui.draft.text(), ui.draft.caret(), files));
                match whole {
                    Some(mention) => ui.draft.cut(mention.start, mention.end),
                    None => {
                        edit(&mut ui.draft, key, true);
                    }
                }
                // A message brought back and changed is the one being written.
                if ui.draft.text().len() != was {
                    ui.past.leave();
                }
            }
        }
    }

    /// What was pasted goes into the message.
    pub(crate) fn paste(&mut self, text: &str) {
        self.ui.draft.insert(text);
        self.ui.past.leave();
        self.suggest();
    }

    /// The menus over the message box follow the message. One that starts
    /// with a `/` opens the commands, prompts and skills that match what
    /// is typed; once a space follows a command's name, its row stays
    /// alone. The `@` word the caret is in opens the files that match what
    /// is typed of it, also in a command's text. A menu the user dismissed
    /// stays shut until the message changes; a message brought back is
    /// not one being written, and opens none of the commands.
    pub(crate) fn suggest(&mut self) {
        let ui = &mut self.ui;
        let text = ui.draft.text();
        let offer = (!ui.past.browsing())
            .then(|| slash::offer(text, &ui.commands))
            .flatten();
        let listing = offer.as_ref().is_some_and(|offer| offer.written.is_none());
        let word = (!listing)
            .then(|| mention::word_at(text, ui.draft.caret()))
            .flatten();
        let written = offer.as_ref().and_then(|offer| offer.written);
        let key = dismissal(text, written.filter(|_| word.is_none()));
        if ui.shut.as_deref().is_some_and(|shut| shut != key) {
            ui.shut = None;
        }
        if ui.shut.is_some() {
            (ui.menu, ui.slash) = (None, None);
            return;
        }
        ui.slash = offer.filter(|_| word.is_none()).map(|offer| {
            // The same offer keeps its place; another starts at its first command.
            let same = (ui.slash.as_ref()).filter(|slash| slash.found == offer.found);
            let (at, top) = same.map_or((0, 0), |slash| (slash.at, slash.top));
            Slash {
                found: offer.found,
                written: offer.written,
                at,
                top,
            }
        });
        ui.menu = word.map(|word| {
            let found = (ui.files.as_ref()).map_or_else(Vec::new, |files| files.find(&word.query));
            // The same offer keeps its place; another starts at its first file.
            let same = (ui.menu.as_ref()).filter(|menu| menu.word == word && menu.found == found);
            let (at, top) = same.map_or((0, 0), |menu| (menu.at, menu.top));
            Menu {
                word,
                found,
                at,
                top,
            }
        });
    }

    /// A key for the menu open over the message box, of the files or of
    /// the commands: the arrows choose a row, Enter and Tab pick it, Esc
    /// dismisses the menu. Answers whether the key was the menu's: Enter
    /// on a command that goes at once (`pick`) is still to send it.
    pub(crate) fn menu_key(&mut self, key: KeyEvent) -> bool {
        let ui = &mut self.ui;
        let (count, at) = match (&ui.slash, &ui.menu) {
            (Some(slash), _) => (slash.count(), slash.at),
            (None, Some(menu)) => (menu.found.len(), menu.at),
            (None, None) => return false,
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                let written = ui.slash.as_ref().and_then(|slash| slash.written);
                ui.shut = Some(dismissal(ui.draft.text(), written).to_string());
                (ui.menu, ui.slash) = (None, None);
            }
            KeyCode::Up | KeyCode::Down if count > 0 => {
                let down = key.code == KeyCode::Down;
                if let Some(slash) = &mut ui.slash {
                    slash.step(down);
                } else if let Some(menu) = &mut ui.menu {
                    menu.at = (menu.at + if down { 1 } else { count - 1 }) % count;
                    menu.top = (menu.top)
                        .min(menu.at)
                        .max((menu.at + 1).saturating_sub(MENU_ROWS));
                }
            }
            // Tab only completes: the command's name, and a space for what it takes.
            KeyCode::Tab if count > 0 && plain && ui.slash.is_some() => self.complete(at),
            KeyCode::Enter | KeyCode::Tab if count > 0 && plain => return !self.pick(at),
            _ => return false,
        }
        true
    }

    /// The row at place `at` of the menu open over the message box is
    /// picked. The `@` word under the caret becomes the mention of that
    /// file, a space after it. A command is written whole, a space after
    /// it for what it takes; one that takes nothing more (`Slash::goes`)
    /// is written as it runs. Answers whether the message is to go at once.
    pub(crate) fn pick(&mut self, at: usize) -> bool {
        if let Some(slash) = &self.ui.slash {
            let Some(command) = slash.found.get(at).filter(|_| slash.written.is_none()) else {
                // Stale (`at` from a menu since replaced): the offer as it
                // now stands is put back, not taken away.
                self.suggest();
                return false;
            };
            if !Slash::goes(command, self.ui.draft.text()) {
                self.complete(at);
                return false;
            }
            // One of the screen's own goes by its name, however it was found.
            if command.kind == Kind::Own {
                self.ui.draft = Draft::holding(&format!("/{}", command.name));
            }
            self.ui.slash = None;
            return true;
        }
        // Validated before anything is taken: a click from the menu as it
        // was drawn, on a list that has since shrunk, leaves the offer as
        // it now stands (put back by `suggest`) rather than none at all
        // until the next key.
        let Some(menu) = self.ui.menu.clone() else {
            return false;
        };
        let Some(path) = menu.found.get(at).cloned() else {
            self.suggest();
            return false;
        };
        let draft = &mut self.ui.draft;
        let rest = &draft.text()[menu.word.end.min(draft.text().len())..];
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        draft.cut(menu.word.start, menu.word.end + spaces);
        draft.insert(&format!("{} ", mention::written(&path)));
        self.ui.past.leave();
        self.suggest();
        false
    }

    /// The message becomes the command at place `at` of the `/` menu, a
    /// space after its name: what it takes is written next.
    fn complete(&mut self, at: usize) {
        // As in `pick`: the row is checked against the offer as it stands
        // before anything is taken from it, and a stale row puts the
        // offer back (`suggest`) instead of leaving none.
        let Some(slash) = self.ui.slash.clone() else {
            return;
        };
        if let Some(command) = slash.found.get(at) {
            self.ui.draft = Draft::holding(&format!("/{} ", command.name));
            self.ui.past.leave();
        }
        self.suggest();
    }

    /// How many rows a page key moves the screen by.
    #[must_use]
    pub(crate) fn page(&self) -> isize {
        isize::from(self.height.saturating_sub(10).max(1).cast_signed())
    }

    /// The mouse: the wheel scrolls, a click opens or closes the line it is
    /// on. Answers what was clicked.
    pub(crate) fn mouse(&mut self, mouse: MouseEvent) -> Option<Click> {
        self.pointer = Some((mouse.column, mouse.row));
        match mouse.kind {
            // The click waits for the release, and answers to what the
            // press landed on: released on another thing (dragged away
            // to copy, or the page moved under it meanwhile), no click.
            MouseEventKind::Down(MouseButton::Left) => {
                let target = self.target_at(mouse.column, mouse.row);
                self.press = Some((mouse.column, mouse.row, target));
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some((_, _, was)) = self.press.take() else {
                    return None;
                };
                if was.is_some() && was == self.target_at(mouse.column, mouse.row) {
                    return self.click(mouse.column, mouse.row);
                }
                return None;
            }
            MouseEventKind::ScrollUp => self.wheel(mouse.column, -WHEEL.cast_signed()),
            MouseEventKind::ScrollDown => self.wheel(mouse.column, WHEEL.cast_signed()),
            _ => {}
        }
        None
    }

    /// What a press or a release at cell `x` of row `y` lands on, as the
    /// screen stands: the same reading `click` acts on, without acting.
    fn target_at(&self, x: u16, y: u16) -> Option<Target> {
        if self.ui.pick.is_some() {
            return Some(match self.screen.spot_at(x, y) {
                Some(spot @ (Spot::Choice(_) | Spot::Level(_))) => Target::Spot(spot.clone()),
                _ => Target::Away,
            });
        }
        if self.screen.stop_at(x, y) {
            return Some(Target::Stop);
        }
        if let Some(spot) = self.screen.spot_at(x, y) {
            return Some(Target::Spot(spot.clone()));
        }
        if self.screen.field_at(x, y).is_some() {
            return Some(Target::Field);
        }
        self.screen.fold_at(x, y).map(Target::Fold)
    }

    /// A click at cell `column` of row `row`: what it opens, closes or changes.
    fn click(&mut self, column: u16, row: u16) -> Option<Click> {
        // While a menu is open over the message box, a click is on
        // one of its rows, or closes it.
        if self.ui.pick.is_some() {
            // A row of the menu itself chooses; anything else the click
            // lands on is acted on (the stop mark stops, the panel
            // toggle toggles), with the menu closed or, for the model
            // and effort buttons, left for their own toggling to close.
            // Only what is none of those is `Away`, beside the menu.
            // The menu's own rows without a spot (the models' search
            // field, its blank row) are not told apart from beside it
            // here: the screen carries no surface for the menu to say
            // so with.
            if self.screen.stop_at(column, row) {
                self.ui.pick = None;
                return Some(Click::Stop);
            }
            if let Some(spot) = self.screen.spot_at(column, row).cloned() {
                return Some(match spot {
                    Spot::Choice(_) | Spot::Level(_) | Spot::Model | Spot::Effort => {
                        Click::Spot(spot)
                    }
                    Spot::Panel => {
                        self.ui.pick = None;
                        self.toggle_panel();
                        return None;
                    }
                    Spot::Queue => {
                        self.ui.pick = None;
                        self.ui.toggle_queue();
                        return None;
                    }
                    _ => {
                        self.ui.pick = None;
                        Click::Spot(spot)
                    }
                });
            }
            return Some(Click::Away);
        }
        if self.screen.stop_at(column, row) {
            return Some(Click::Stop);
        }
        if let Some(spot) = self.screen.spot_at(column, row) {
            match spot {
                Spot::Panel => self.toggle_panel(),
                Spot::Queue => self.ui.toggle_queue(),
                _ => return Some(Click::Spot(spot.clone())),
            }
            return None;
        }
        if let Some((line, cell)) = self.screen.field_at(column, row) {
            self.ui.draft.point(line, cell, self.screen.draft);
            self.suggest();
            return None;
        }
        let fold = self.screen.fold_at(column, row)?;
        if let Fold::Prompt(turn) = fold {
            return Some(Click::Edit(turn));
        }
        let opens = !self.ui.folds.open(fold);
        self.ui.folds.toggle(fold, self.ui.wall);
        if in_conversation(fold) {
            // The line clicked stays where it is: what it folds over
            // opens under it, and the conversation waits there. In the
            // view's last rows, it rises to show what opens. A fold of
            // the kernel's panel opens on the panel: the conversation's
            // place is not the panel's to freeze.
            let first = self.screen.first;
            if self.ui.top.is_none() {
                self.ui.top = Some(first);
            }
            let at = usize::from(row.saturating_sub(view::TOP));
            let under = self.screen.rows.saturating_sub(at + 1);
            let print = fold.turn().map_or(0, |turn| self.ui.folds.print(turn));
            self.revealing = (opens && under < REVEAL).then_some(Reveal {
                line: first + at,
                first,
                length: self.screen.length,
                fold,
                print,
                rows: self.screen.rows,
            });
        }
        Some(Click::Fold(fold))
    }

    /// The wheel, with the pointer at cell `x`: over the kernel's panel it
    /// scrolls the panel's rows, when it has more than the screen;
    /// elsewhere, the conversation.
    fn wheel(&mut self, x: u16, rows: isize) {
        // The page moves under a press still down: its release is no
        // longer the click it pressed.
        self.press = None;
        match self.screen.panel {
            Some((from, most)) if x >= from => {
                // Several moves may come before the next frame: each starts from the last.
                let top = self.ui.panel_top.min(most);
                self.ui.panel_top = top.saturating_add_signed(rows).min(most);
            }
            _ => self.scroll(rows),
        }
    }

    /// A line opened in the view's last rows, where what it opens would
    /// not show: it rises as that grows, to the view's middle at the most.
    fn reveal(&mut self) {
        let Some(reveal) = self.revealing else {
            return;
        };
        // Indices read off another geometry (the screen resized, the
        // history screen in their place, the fold itself set again by a
        // way that never came through here) are no longer a place to
        // rise to.
        let stale = self.ui.history.is_some()
            || self.screen.rows != reveal.rows
            || !self.ui.folds.open(reveal.fold)
            || reveal
                .fold
                .turn()
                .is_some_and(|turn| self.ui.folds.print(turn) != reveal.print);
        if stale {
            self.revealing = None;
            return;
        }
        let grown = self.screen.length.saturating_sub(reveal.length);
        let rise = (reveal.line - reveal.first).saturating_sub(self.screen.rows / 2);
        self.ui.top = Some(reveal.first + grown.min(rise));
        if !self.ui.folds.moving(self.ui.wall) {
            self.revealing = None;
        }
    }

    /// The kernel's panel opens, or closes to its rail.
    pub(crate) fn toggle_panel(&mut self) {
        self.ui.panel = !self.ui.panel;
        self.ui.panel_at = self.ui.wall;
        self.ui.panel_top = 0;
    }

    /// A fold the user set is on its way, or the panel, the messages that
    /// wait, or the effort's track.
    #[must_use]
    pub(crate) fn moving(&self) -> bool {
        let wall = self.ui.wall;
        self.ui.folds.moving(wall)
            || wall - self.ui.panel_at < FADE_IN
            || wall - self.ui.queue.at < FOLD
            || (self.ui.slid).is_some_and(|(at, _)| wall - at < LANDS)
    }

    /// The line under the pointer, what it is over, and the screen's place,
    /// read off `self.screen`; answers whether they moved from what `ui` held,
    /// and the page must be laid out again.
    ///
    /// `drawn` says the page in `self.scratch` was just laid out from
    /// `self.screen`: a pointer that only moved to another line then needs no
    /// new page, since a fold's lift is painted on its row rather than laid
    /// out with it — those rows, and only those, are painted again.
    fn read_screen(&mut self, drawn: bool) -> bool {
        // The panel's rows left: it shows no further than its last. No
        // panel on this screen (the history page, a too-small window, the
        // rail) says nothing about its rows: its place is kept for its
        // return, as the conversation's is below.
        if let Some((_, most)) = self.screen.panel {
            self.ui.panel_top = self.ui.panel_top.min(most);
        }
        let top = self.ui.top;
        self.reveal();
        // Back at the conversation's end once a fold has settled, it
        // follows again. On a screen that is no conversation (the history
        // page, whose `most` counts its own rows, a too-small window,
        // whose screen counts nothing) that says nothing about the
        // conversation's place, which is kept until it is shown again.
        let conversation = self.ui.history.is_none() && self.screen.rows > 0;
        if conversation && !self.moving() && self.ui.top.is_some_and(|top| top >= self.screen.most)
        {
            self.ui.top = None;
        }
        // The line under the pointer, as the screen now is.
        let hover = self.pointer.and_then(|(x, y)| self.screen.fold_at(x, y));
        let over = (self.pointer)
            .and_then(|(x, y)| self.screen.spot_at(x, y))
            .cloned();
        // Only the pointer's ink moved: the rows it left and the rows it
        // reached are painted again, and the page is not laid out once more.
        let relaid = drawn
            && self.ui.top == top
            && over == self.ui.over
            && hover != self.ui.hover
            && self.relift(self.ui.hover, hover);
        let moved =
            (hover != self.ui.hover && !relaid) || over != self.ui.over || self.ui.top != top;
        self.ui.hover = hover;
        self.ui.over = over;
        moved
    }

    /// The rows the pointer left and the rows it reached are painted again,
    /// lifted or not, from the rows the last pass drew: answers whether the
    /// page is settled without being laid out again.
    fn relift(&mut self, was: Option<Fold>, now: Option<Fold>) -> bool {
        // Rows under the plan panel or a menu are not the conversation's to
        // paint: laying the page out again is then what keeps it right.
        let Some(rows) = self.kept.lifting(was, now) else {
            return false;
        };
        for (x, y, width, line) in rows {
            self.scratch.line(x, y, width, &line.under(now));
        }
        true
    }

    /// The conversation at `now`, on the terminal.
    ///
    /// # Errors
    ///
    /// The terminal could not be written.
    pub(crate) fn draw(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
        chat: &mut Chat,
        now: f64,
    ) -> io::Result<()> {
        let mut size = terminal.size()?;
        let refuse = |size: ratatui::layout::Size| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the terminal reports {} by {} cells, more than a page can hold",
                    size.width, size.height
                ),
            )
        };
        if !fits(size.width, size.height) {
            return Err(refuse(size));
        }
        // The size is read once and the page laid out for it, but
        // `terminal.draw` reads it again in between: a size that changed
        // under the layout is laid out again (twice at most, for a
        // terminal still being dragged), so the frame written is for the
        // size it is written at, not clipped to the smaller of the two
        // with the rest of the buffer at the default style. A size that
        // changed resets what was read off the old geometry with it: a
        // press still down, a reveal still running.
        let mut restarts = 0;
        loop {
            if (size.width, size.height) != (self.width, self.height) {
                self.press = None;
                self.revealing = None;
            }
            self.width = size.width;
            self.height = size.height;
            let (width, height) = (size.width, size.height);
            // The line under the pointer, the screen's place and the panel's rows
            // are read off the screen and the page laid out; only a frame that
            // actually moves them is laid out again, and the page is
            // written to the terminal once, after it has settled.
            let mut again = false;
            for pass in 0..MAX_PASSES {
                if pass > 0 && !again {
                    break;
                }
                // The first pass reads the pointer and place off the screen as it
                // stands; a pass after it reads them off the page it just drew.
                if pass == 0 {
                    self.read_screen(false);
                }
                self.scratch.reset(width, height);
                self.screen = view::draw(&mut self.scratch, chat, &self.ui, now, &mut self.kept);
                // Did the page just drawn leave the place, or what the pointer is
                // over, elsewhere than what it was drawn with? Then it is laid out
                // once more; a pointer that only moved to another line is not.
                again = self.read_screen(true);
            }
            let now_size = terminal.size()?;
            if (now_size.width, now_size.height) == (size.width, size.height) || restarts >= 2 {
                break;
            }
            size = now_size;
            restarts += 1;
            if !fits(size.width, size.height) {
                return Err(refuse(size));
            }
            self.press = None;
            self.revealing = None;
        }
        // The size at the moment of writing, once more: past every
        // restart a terminal reporting absurd cells is still refused
        // here, before `terminal.draw` resizes its buffer to it.
        let written_size = terminal.size()?;
        if !fits(written_size.width, written_size.height) {
            return Err(refuse(written_size));
        }
        io::stdout().execute(BeginSynchronizedUpdate)?;
        // The page the terminal already shows: only the rows this frame
        // changed are written into its buffer. The synchronized update
        // is ended whether the write got through or not (`finish`).
        let drawn = terminal
            .draw(|frame| self.scratch.render(frame.buffer_mut(), self.depth))
            .map(|_| ());
        let ended = io::stdout().execute(EndSynchronizedUpdate).map(|_| ());
        finish(drawn, ended)
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    use crate::chat::{Chat, Item, Kind, Ran, Stream, ToolStatus, Turn, TurnState};
    use crate::connect::Spot;
    use crate::draft::Draft;
    use crate::fold::Fold;
    use crate::history::History;
    use crate::mention::{Paths, Word};
    use crate::message::Message;
    use crate::pick::Pick;
    use crate::slash::{self, Command, Kind as SlashKind, Slash};
    use crate::view::{self, Edited, Menu, Screen, Ui};

    use super::{
        capture_mouse, edit as edit_key, finish, fits, in_conversation, panic_on_main_thread,
        trailing_mention, Click, Desk, Reveal,
    };

    const W: u16 = 120;
    const H: u16 = 40;

    /// A conversation of `turns` turns that ended a while ago, each one cell
    /// and then words: the work line a pointer can rest on.
    fn conversation(turns: usize) -> Chat {
        let mut chat = Chat::default();
        for index in 0..turns {
            let at = index as f64 * 10.0;
            let mut stream = Stream::default();
            stream.text = "the page is laid out once and the rows are kept beside it ".repeat(20);
            chat.turns.push(Turn {
                prompt: Some(format!("question {index}")),
                images: Vec::new(),
                rewind: Some(format!("rewind-{index}")),
                wake: None,
                state: TurnState::Done,
                items: vec![
                    Item {
                        at,
                        kind: Kind::Tool {
                            id: "call-1".to_string(),
                            title: "Python cell".to_string(),
                            ran: Ran::Python,
                            status: ToolStatus::Done,
                            input: "print(1)".to_string(),
                            output: Some("1".to_string()),
                            error: None,
                            images: 0,
                        },
                    },
                    Item {
                        at,
                        kind: Kind::Text(stream),
                    },
                ],
                at,
                began: at,
                ended: Some(at + 5.0),
                replayed: false,
                side: false,
                epoch: 0,
            });
        }
        chat
    }

    /// A frame, as `draw` lays one out (the terminal left out): answers how
    /// many times the page was laid out.
    fn frame(desk: &mut Desk, chat: &mut Chat, now: f64) -> usize {
        let mut passes = 0;
        let mut again = false;
        for pass in 0..super::MAX_PASSES {
            if pass > 0 && !again {
                break;
            }
            if pass == 0 {
                desk.read_screen(false);
            }
            desk.scratch.reset(W, H);
            desk.screen = view::draw(&mut desk.scratch, chat, &desk.ui, now, &mut desk.kept);
            passes += 1;
            again = desk.read_screen(true);
        }
        passes
    }

    /// Where the page drawn has a fold under the pointer.
    fn fold_cell(desk: &Desk) -> Option<(u16, u16)> {
        for y in 0..H {
            for x in 0..W {
                if desk.screen.fold_at(x, y).is_some() {
                    return Some((x, y));
                }
            }
        }
        None
    }

    /// A conversation at rest with the pointer on a fold, as a fresh screen
    /// lays it out: `top` is the place it shows, and `pointer` where it rests.
    fn laid_out(
        chat: &mut Chat,
        ui: &Ui,
        top: Option<usize>,
        pointer: Option<(u16, u16)>,
        now: f64,
    ) -> Desk {
        let mut desk = Desk::new(ui.clone());
        // The place and the pointer are set once the page has been laid out
        // once: until then the screen knows neither.
        for _ in 0..3 {
            frame(&mut desk, chat, now);
        }
        desk.ui.top = top;
        desk.pointer = pointer;
        for _ in 0..2 {
            frame(&mut desk, chat, now);
        }
        desk
    }

    // The pointer's ink is put on the row as it is painted, not laid out with
    // it, so a frame where the page moves under the pointer paints those rows
    // again instead of laying the page out a second time. Woe to it if that
    // page is not the one a full layout would have drawn: the fold under the
    // pointer would read as the one it left.
    #[test]
    fn a_page_that_moves_under_the_pointer_is_drawn_once_and_is_the_same_page() {
        let now = 1000.0;
        let ui = Ui {
            wall: now,
            editable: true,
            ..Ui::default()
        };
        // A fresh conversation at rest, the pointer on a fold, then scrolled:
        // the page moves under a pointer that stays where it is.
        let mut chat = conversation(4);
        let mut moved = laid_out(&mut chat, &ui, None, None, now);
        moved.show(moved.screen.most / 2);
        frame(&mut moved, &mut chat, now);
        let cell = fold_cell(&moved).expect("a fold in view");
        moved.pointer = Some(cell);
        frame(&mut moved, &mut chat, now);
        let before = moved.ui.hover;
        assert!(before.is_some(), "the pointer rests on a fold");
        // Scrolling until the page under the pointer is another fold.
        let (passes, after) = loop {
            let top = moved.ui.top;
            moved.scroll(-1);
            assert!(moved.ui.top != top, "the conversation does not scroll");
            let passes = frame(&mut moved, &mut chat, now);
            // Another fold under the pointer, not nothing: the lift must show.
            if moved.ui.hover.is_some_and(|now| Some(now) != before) {
                break (passes, moved.ui.hover);
            }
        };
        assert_eq!(
            passes, 1,
            "the page moved under the pointer, and is laid out once"
        );
        // What a full layout makes of that page: the same place, the same fold
        // under the pointer, drawn from nothing (so it settles in two passes).
        let reference = laid_out(&mut chat, &ui, moved.ui.top, Some(cell), now);
        assert_eq!(reference.ui.hover, after, "the same fold under the pointer");
        assert!(
            reference.scratch.same_as(&moved.scratch),
            "a row painted again must be the row a full layout would have drawn"
        );
        // And the lift is worth getting right: without it the page differs.
        let plain = laid_out(&mut chat, &ui, moved.ui.top, None, now);
        assert!(
            !plain.scratch.same_as(&moved.scratch),
            "the fold under the pointer is lifted at all"
        );
    }

    // How the mouse can be taken when it should not be: unset in tmux (the
    // terminal then cannot select to copy), or set to a value that is not
    // the one that asks for it read as asking.
    #[test]
    fn the_mouse_is_taken_unless_handed_back() {
        // Capture on by default; only an explicit `UH_MOUSE=0` hands the
        // mouse to the terminal. Shift+drag reaches the terminal either way.
        assert!(capture_mouse(None));
        assert!(capture_mouse(Some("1")));
        assert!(!capture_mouse(Some("0")));
        assert!(capture_mouse(Some("")));
        assert!(capture_mouse(Some("true")));
        assert!(capture_mouse(Some("yes")));
    }
    /// A mouse event of `kind` at a cell, no modifiers held.
    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    /// A press and a release, as the mouse sends them.
    fn press_release(desk: &mut Desk, press: (u16, u16), release: (u16, u16)) -> Option<Click> {
        assert_eq!(
            desk.mouse(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                press.0,
                press.1
            )),
            None
        );
        desk.mouse(mouse_event(
            MouseEventKind::Up(MouseButton::Left),
            release.0,
            release.1,
        ))
    }

    /// A fold of the conversation in view (not a prompt, which a click
    /// answers by editing): its fold and a cell of its line.
    fn conversation_fold(desk: &Desk) -> (Fold, (u16, u16)) {
        for y in 0..H {
            for x in 0..W {
                if let Some(fold @ (Fold::Work(_) | Fold::Run(_, _) | Fold::Item(_, _))) =
                    desk.screen.fold_at(x, y)
                {
                    return (fold, (x, y));
                }
            }
        }
        panic!("a fold of the conversation in view");
    }

    fn laid_out_at_rest(turns: usize) -> Desk {
        let now = 1000.0;
        let ui = Ui {
            wall: now,
            editable: true,
            ..Ui::default()
        };
        let mut chat = conversation(turns);
        laid_out(&mut chat, &ui, None, None, now)
    }

    // The findings of the audit this wave answers, each as it was found:
    // a long conversation scrolled up, then a screen that is no
    // conversation (history, a too-small window) must not move the
    // conversation's place or the panel's rows; on the conversation
    // itself, being back at its end still follows it again.
    #[test]
    fn a_place_scrolled_up_survives_screens_that_are_no_conversation() {
        let mut desk = laid_out_at_rest(4);
        desk.ui.top = Some(9);
        desk.ui.panel_top = 7;
        desk.screen = Screen::page(3, 0, Vec::new());
        desk.ui.history = Some(History::default());
        desk.read_screen(false);
        assert_eq!(desk.ui.top, Some(9), "the history page keeps the place");
        assert_eq!(desk.ui.panel_top, 7, "and the panel's rows");

        let mut screen = Screen::default();
        screen.most = 3;
        screen.length = 20;
        screen.rows = 10;
        desk.ui.history = None;
        desk.screen = screen;
        desk.read_screen(false);
        assert_eq!(desk.ui.top, None, "back at the conversation's end");

        desk.screen.panel = Some((90, 2));
        desk.ui.panel_top = 7;
        desk.read_screen(false);
        assert_eq!(desk.ui.panel_top, 2, "the panel's rows, clamped");
    }

    // The handlers are registered for the session and given back on
    // leave, the signal that ended it kept for the caller: a second
    // signal after leaving is no longer swallowed into a flag.
    #[cfg(unix)]
    #[test]
    fn the_signal_handlers_are_given_back_and_the_number_kept() {
        super::watch_signals();
        {
            let ids = super::signal_ids()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(ids.len(), 3, "SIGTERM, SIGHUP and SIGINT");
        }
        super::SIGNALLED
            .get()
            .expect("watched")
            .store(2, std::sync::atomic::Ordering::Relaxed);
        super::unwatch_signals();
        let ids = super::signal_ids()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(ids.is_empty(), "given back on leave");
        assert_eq!(super::signalled(), 2, "the signal, kept");
    }

    #[test]
    fn only_the_session_threads_panic_gives_the_terminal_back() {
        let main = std::thread::current().id();
        let other = std::thread::spawn(|| std::thread::current().id())
            .join()
            .expect("the other thread");
        assert!(panic_on_main_thread(main, main));
        assert!(!panic_on_main_thread(main, other));
    }

    // A draw that failed still ends the synchronized update, and its
    // refusal is the one answered.
    #[test]
    fn finish_answers_the_draws_refusal_and_ends_the_update() {
        let drawn =
            finish(Err(std::io::Error::other("drawn")), Ok(())).expect_err("the draw failed");
        assert!(drawn.to_string().contains("drawn"), "{drawn}");
        let ended =
            finish(Ok(()), Err(std::io::Error::other("ended"))).expect_err("the end failed");
        assert!(ended.to_string().contains("ended"), "{ended}");
        let both = finish(
            Err(std::io::Error::other("drawn")),
            Err(std::io::Error::other("ended")),
        )
        .expect_err("both failed");
        assert!(both.to_string().contains("drawn"), "{both}");
        assert!(finish(Ok(()), Ok(())).is_ok());
    }

    // A winsize gone wrong is refused before a page is allocated for it.
    #[test]
    fn a_terminal_reporting_absurd_cells_is_refused() {
        assert!(fits(44, 12));
        assert!(fits(2000, 2000));
        assert!(!fits(2000, 2001));
        assert!(!fits(60000, 60000));
        assert!(!fits(u16::MAX, u16::MAX));
    }

    // Another conversation takes the screen whole: what the user set on
    // the last (plan panel, menus, a dismissal, what was said, the
    // queue's own state, the last page laid out, a press) goes, the
    // writing in the box and the line's numbers stay, and the old
    // agent's commands are no longer offered.
    #[test]
    fn fresh_takes_the_screen_whole_but_the_writing_stays() {
        let old_agent = || Command {
            name: "oldagent".to_string(),
            kind: SlashKind::Command,
            takes: None,
            about: String::new(),
        };
        let mut ui = Ui {
            wall: 10.0,
            commands: std::sync::Arc::new(vec![old_agent()]),
            ..Ui::default()
        };
        ui.todo = true;
        ui.shut = Some("/oldagent".to_string());
        ui.said = Some((1.0, "said before".to_string()));
        ui.queue.shut = true;
        ui.queue.paused = true;
        ui.queue.at = 3.0;
        ui.queue.given = 7;
        ui.menu = Some(Menu {
            word: Word {
                start: 0,
                end: 2,
                query: "a".to_string(),
            },
            found: vec!["a.rs".to_string()],
            at: 0,
            top: 0,
        });
        ui.slash = Some(Slash {
            found: vec![old_agent()],
            written: None,
            at: 0,
            top: 0,
        });
        ui.draft = Draft::holding("being written");
        ui.top = Some(4);
        ui.panel_top = 5;
        ui.over = Some(Spot::Model);
        let mut desk = Desk::new(ui);
        desk.screen.most = 9;
        desk.screen.turns = vec![(0, 2)];
        desk.press = Some((1, 1, None));

        desk.fresh();

        assert_eq!(desk.ui.draft.text(), "being written");
        assert!(!desk.ui.todo);
        assert!(desk.ui.menu.is_none() && desk.ui.slash.is_none());
        assert!(desk.ui.shut.is_none() && desk.ui.said.is_none() && desk.ui.over.is_none());
        assert!(!desk.ui.queue.shut && !desk.ui.queue.paused);
        assert_eq!(desk.ui.queue.at, f64::NEG_INFINITY);
        assert_eq!(desk.ui.queue.given, 7);
        assert_eq!(desk.ui.top, None);
        assert_eq!(desk.ui.panel_top, 0);
        assert_eq!(desk.screen.most, 0);
        assert!(desk.screen.turns.is_empty());
        assert!(desk.press.is_none());
        assert!(
            !desk
                .ui
                .commands
                .iter()
                .any(|command| command.name == "oldagent"),
            "the old agent's commands are gone"
        );
        assert!(
            desk.ui
                .commands
                .iter()
                .all(|command| command.kind == SlashKind::Own),
            "only the screen's own until the new agent lists"
        );
    }

    // After a rewind, nothing set on the turns gone (or the page laid
    // out for them) stays to act on: folds of earlier turns do.
    #[test]
    fn forgetting_from_a_turn_forgets_its_page_with_it() {
        let mut desk = laid_out_at_rest(4);
        desk.ui.folds.toggle(Fold::Item(5, 0), desk.ui.wall);
        desk.ui.folds.toggle(Fold::Item(1, 0), desk.ui.wall);
        let mut screen = Screen::default();
        screen.most = 9;
        screen.length = 30;
        screen.first = 4;
        screen.turns = vec![(5, 20)];
        desk.screen = screen;
        desk.revealing = Some(Reveal {
            line: 24,
            first: 4,
            length: 30,
            fold: Fold::Item(5, 0),
            print: desk.ui.folds.print(5),
            rows: 10,
        });
        desk.press = Some((1, 1, None));

        desk.forget_from(3);

        assert_eq!(desk.screen.most, 0);
        assert_eq!(desk.screen.length, 0);
        assert_eq!(desk.screen.first, 0);
        assert!(desk.screen.turns.is_empty());
        assert!(desk.revealing.is_none());
        assert!(desk.press.is_none());
        assert!(
            !desk.ui.folds.open(Fold::Item(5, 0)),
            "a fold its turn had set"
        );
        assert!(
            desk.ui.folds.open(Fold::Item(1, 0)),
            "a fold of a turn kept"
        );
    }

    // A click is press and release on the same thing: dragged away, it
    // does nothing; after the wheel moved the page under it, nothing;
    // released elsewhere on the same line it folds, folds.
    #[test]
    fn a_click_is_answered_at_its_release_and_to_its_press() {
        let mut desk = laid_out_at_rest(4);
        let (fold, cell) = conversation_fold(&desk);
        let was_open = desk.ui.folds.open(fold);

        assert_eq!(press_release(&mut desk, cell, (0, 0)), None);
        assert_eq!(desk.ui.folds.open(fold), was_open, "dragged away");

        assert_eq!(
            desk.mouse(mouse_event(
                MouseEventKind::Down(MouseButton::Left),
                cell.0,
                cell.1
            )),
            None
        );
        desk.mouse(mouse_event(MouseEventKind::ScrollDown, cell.0, cell.1));
        assert_eq!(
            desk.mouse(mouse_event(
                MouseEventKind::Up(MouseButton::Left),
                cell.0,
                cell.1
            )),
            None,
            "the wheel moved the page"
        );
        assert_eq!(desk.ui.folds.open(fold), was_open);

        let other = (cell.0 + 1..W)
            .find(|x| desk.screen.fold_at(*x, cell.1) == Some(fold))
            .map(|x| (x, cell.1))
            .expect("the fold's line runs on");
        assert_eq!(
            press_release(&mut desk, cell, other),
            Some(Click::Fold(fold))
        );
        assert_ne!(desk.ui.folds.open(fold), was_open, "and folds");
    }

    // With a menu open over the box, its stop mark stops (one click, the
    // menu closed) instead of only closing the menu, and another control
    // the click lands on is acted on rather than answered `Away`.
    #[test]
    fn a_click_on_a_control_with_a_menu_open_acts_on_it() {
        let now = 1000.0;
        let ui = Ui {
            wall: now,
            editable: true,
            ..Ui::default()
        };
        let mut chat = conversation(2);
        chat.sent(
            now,
            &serde_json::json!({
                "id": 9,
                "method": "session/prompt",
                "params": {"prompt": [{"type": "text", "text": "working"}]},
            }),
        );
        assert!(chat.busy(), "the prompt sent is running");
        let mut desk = laid_out(&mut chat, &ui, None, None, now);
        let stop = (0..H)
            .flat_map(|y| (0..W).map(move |x| (x, y)))
            .find(|(x, y)| desk.screen.stop_at(*x, *y))
            .expect("the stop mark, while the agent works");

        desk.ui.pick = Some(Pick::Effort);
        assert_eq!(press_release(&mut desk, stop, stop), Some(Click::Stop));
        assert!(desk.ui.pick.is_none(), "the menu closed with it");

        let control = (0..H)
            .flat_map(|y| (0..W).map(move |x| (x, y)))
            .find_map(|(x, y)| {
                desk.screen
                    .spot_at(x, y)
                    .filter(|spot| !matches!(spot, Spot::Choice(_) | Spot::Level(_)))
                    .map(|spot| ((x, y), spot.clone()))
            })
            .expect("a control beside the menu");
        desk.ui.pick = Some(Pick::Effort);
        let clicked = press_release(&mut desk, control.0, control.0);
        match control.1 {
            // The desk's own two: acted on here, nothing answered.
            Spot::Panel | Spot::Queue => {
                assert_eq!(clicked, None);
                assert!(desk.ui.pick.is_none());
            }
            spot => assert_eq!(clicked, Some(Click::Spot(spot))),
        }
    }

    // A fold of the kernel's panel opens on the panel: it does not hold
    // the conversation's place nor set it rising.
    #[test]
    fn a_panel_fold_is_no_conversation_fold() {
        assert!(in_conversation(Fold::Work(0)));
        assert!(in_conversation(Fold::Run(1, 2)));
        assert!(in_conversation(Fold::Item(1, 2)));
        assert!(!in_conversation(Fold::Command(0)));
        assert!(!in_conversation(Fold::Variable(0)));
    }

    /// A desk with a fold of the conversation clicked open in its last
    /// rows, revealing running: answers the desk, the fold.
    fn revealing_desk() -> (Desk, Fold, Reveal) {
        let mut desk = laid_out_at_rest(6);
        let (fold, _cell) = conversation_fold(&desk);
        desk.ui.folds.toggle(fold, desk.ui.wall);
        let first = desk.screen.first;
        let reveal = Reveal {
            line: first + desk.screen.rows / 2 + 3,
            first,
            length: desk.screen.length,
            fold,
            print: desk
                .ui
                .folds
                .print(fold.turn().expect("a fold of the conversation")),
            rows: desk.screen.rows,
        };
        desk.revealing = Some(reveal);
        (desk, fold, reveal)
    }

    // A reveal read off its indices (the place, the length then, the rows
    // in view, what the fold's turn printed) rising only while they hold:
    // a resize, the history screen, or the folds set again by a way that
    // bypasses the desk (`toggle_all`) each stop it where it stands.
    #[test]
    fn a_reveal_rises_only_while_its_indices_hold() {
        let (mut desk, _fold, reveal) = revealing_desk();
        let (row, first) = (reveal.line, reveal.first);
        desk.screen.length = reveal.length + 2;
        desk.reveal();
        let rise = (row - first).saturating_sub(desk.screen.rows / 2);
        assert_eq!(desk.ui.top, Some(first + 2.min(rise)));
        assert!(desk.revealing.is_some(), "still on its way");

        let (mut desk, fold, mut reveal) = revealing_desk();
        reveal.rows += 1;
        desk.revealing = Some(reveal);
        let top = desk.ui.top;
        desk.reveal();
        assert!(desk.revealing.is_none(), "resized");
        assert_eq!(desk.ui.top, top);
        let _ = fold;

        let (mut desk, _fold, _reveal) = revealing_desk();
        desk.ui.history = Some(History::default());
        let top = desk.ui.top;
        desk.reveal();
        assert!(desk.revealing.is_none(), "the history screen");
        assert_eq!(desk.ui.top, top);

        let (mut desk, _fold, _reveal) = revealing_desk();
        desk.ui.folds.toggle_all();
        let top = desk.ui.top;
        desk.reveal();
        assert!(desk.revealing.is_none(), "the folds set again");
        assert_eq!(desk.ui.top, top);
    }

    // Backspace deletes a mention whole, and only the mention its caret
    // ends: with no `@` before the caret there is nothing to walk the
    // text for, one just after it is not its end, and a quoted path with
    // a space in it is still one mention.
    #[test]
    fn a_trailing_mention_is_the_one_the_caret_ends() {
        let files = Paths::of(vec!["a.rs".to_string(), "dir/b.rs".to_string()]);
        let whole = trailing_mention("hello @a.rs", 11, &files).expect("a.rs");
        assert_eq!(
            (whole.start, whole.end, whole.path.as_str()),
            (6, 11, "a.rs")
        );
        assert!(trailing_mention("hello", 5, &files).is_none());
        assert!(trailing_mention("@a.rs later", 0, &files).is_none());
        assert!(trailing_mention("@a.rs", 3, &files).is_none());
        assert!(trailing_mention("@unknown.rs", 11, &files).is_none());
        let quoted = trailing_mention("@\"dir/b.rs\"", 11, &files).expect("quoted");
        assert_eq!((quoted.start, quoted.end), (0, 11));
    }

    // A pick from a menu since replaced (its row no longer there) puts
    // the offer as it now stands back, instead of losing the menu until
    // the next key; a row that is there completes as it always did.
    #[test]
    fn a_stale_pick_puts_the_offer_back() {
        let mut ui = Ui::default();
        ui.files = Some(std::sync::Arc::new(Paths::of(vec!["a.rs".to_string()])));
        ui.draft = Draft::holding("@a");
        ui.menu = Some(Menu {
            word: Word {
                start: 0,
                end: 2,
                query: "a".to_string(),
            },
            found: vec!["a.rs".to_string()],
            at: 0,
            top: 0,
        });
        let mut desk = Desk::new(ui);
        assert!(!desk.pick(9), "no such row");
        let menu = desk.ui.menu.as_ref().expect("put back");
        assert!(
            menu.found.iter().any(|path| path == "a.rs"),
            "the offer put back"
        );
        assert!(!desk.pick(0));
        assert_eq!(desk.ui.draft.text(), "@a.rs ");

        let zebra = Command {
            name: "zebra".to_string(),
            kind: SlashKind::Prompt,
            takes: None,
            about: String::new(),
        };
        let mut ui = Ui {
            commands: std::sync::Arc::new(slash::with_own(std::slice::from_ref(&zebra))),
            ..Ui::default()
        };
        ui.draft = Draft::holding("/z");
        ui.slash = Some(Slash {
            found: vec![zebra],
            written: None,
            at: 0,
            top: 0,
        });
        let mut desk = Desk::new(ui);
        desk.complete(9);
        assert!(desk.ui.slash.is_some(), "put back");
        desk.complete(0);
        assert_eq!(desk.ui.draft.text(), "/zebra ");
    }

    // From one waiting message to another, what was made of the first
    // in the box goes back into its line; the pencil of the message
    // already being changed leaves its changes be; what was being
    // written before any of it is still what comes back after.
    #[test]
    fn leaving_one_waiting_edit_for_another_keeps_both() {
        let mut desk = Desk::new(Ui::default());
        desk.ui.wait(Message::of("first"));
        desk.ui.wait(Message::of("second"));
        let (first, second) = (desk.ui.waiting[0].id, desk.ui.waiting[1].id);
        desk.ui.draft = Draft::holding("new draft");

        desk.edit(Edited::Waiting(first), Message::of("first"));
        desk.ui.draft.insert(" edited");
        desk.edit(Edited::Waiting(first), Message::of("first"));
        assert_eq!(desk.ui.draft.text(), "first edited", "taken again");

        desk.edit(Edited::Waiting(second), Message::of("second"));
        assert_eq!(desk.ui.waiting[0].message.text, "first edited");
        assert!(!desk.ui.waiting[0].held);
        assert!(desk.ui.waiting[1].held);
        assert_eq!(desk.ui.draft.text(), "second");

        let kept = desk.keep().expect("being changed");
        assert_eq!(kept.text, "second");
        assert_eq!(desk.ui.draft.text(), "new draft");
    }

    // Ctrl+Shift+letter, as a terminal that tells Shift apart sends it
    // (the capital with CONTROL and SHIFT), is the same key as
    // Ctrl+letter; a plain capital still types as one.
    #[test]
    fn ctrl_and_alt_shift_letter_are_the_letter_keys() {
        let mut draft = Draft::holding("hello world");
        let key = |ch: char, modifiers: KeyModifiers| KeyEvent::new(KeyCode::Char(ch), modifiers);
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert!(edit_key(&mut draft, key('A', ctrl_shift), true));
        assert_eq!(draft.caret(), 0, "home");
        assert!(edit_key(&mut draft, key('E', ctrl_shift), true));
        assert_eq!(draft.caret(), draft.text().len(), "end");
        assert!(edit_key(&mut draft, key('W', ctrl_shift), true));
        assert!(draft.text().starts_with("hello"), "{}", draft.text());
        assert_ne!(draft.text(), "hello world");

        let mut draft = Draft::holding("hello world");
        assert!(edit_key(
            &mut draft,
            key('B', KeyModifiers::ALT | KeyModifiers::SHIFT),
            true
        ));
        assert!(draft.caret() < draft.text().len(), "word left");

        let mut draft = Draft::default();
        assert!(edit_key(&mut draft, key('A', KeyModifiers::SHIFT), true));
        assert_eq!(draft.text(), "A", "typed as itself");
    }
}
