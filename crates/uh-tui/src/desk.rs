//! The terminal as the conversation's screen for a live session: raw mode,
//! the alternate screen and the pastes; the mouse, unless it is handed back
//! (`UH_MOUSE=0`: only `0` gives it up, so unset, empty, `1`, `yes` all keep
//! it), and the terminal's own selection — tmux's included — reached by
//! Shift+drag either way;
//! what the user writes in the message box (with the files an `@` offers,
//! the commands a `/` offers, the messages sent before, and an earlier
//! message brought back to be changed), what they scroll (the conversation, or
//! the kernel's panel under the pointer) and open; and the
//! frames, of which only one that differs from the last reaches the
//! terminal.

use std::io;

use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyCode,
    KeyEvent, KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::crossterm::ExecutableCommand;

use crate::canvas::Canvas;
use crate::chat::Chat;
use crate::connect::Spot;
use crate::draft::Draft;
use crate::fold::{Fold, Folds};
use crate::mention::{self, mentions};
use crate::message::Message;
use crate::motion::{FADE_IN, FOLD, LANDS};
use crate::past::Past;
use crate::slash::{self, Kind, Slash};
use crate::theme::Depth;
use crate::view::{self, Edited, Editing, Kept, Menu, Screen, Ui, MENU_ROWS};

/// How many rows a notch of the wheel scrolls.
const WHEEL: usize = 3;
/// The frames' pace while something moves, and the least time between two
/// when the user acts (a pointer on its way must not hurry them), in ms. Ten
/// frames a second is the calm pace: animations still read, at a third of the
/// frame rate's CPU.
pub(crate) const FRAME: u64 = 100;
pub(crate) const FRAME_LEAST: u64 = 16;

/// Whether the application takes the mouse, for `UH_MOUSE`'s value:
/// only `0` gives it back to the terminal. By default the mouse is
/// taken (clicks, wheel, drag selection); to select and copy with the
/// terminal or tmux instead, hold Shift while dragging — Shift bypasses
/// the capture — or set `UH_MOUSE=0` to hand the mouse over for good.
fn capture_mouse(value: Option<&str>) -> bool {
    value != Some("0")
}

/// Takes the terminal: raw mode, the alternate screen and the pastes
/// marked; the mouse is taken by default (clicks, wheel, drag) and
/// `UH_MOUSE=0` hands it back to the terminal — Shift+drag then stays
/// available either way for the terminal's own selection to copy.
/// A panic gives it back too (the process ends with the screen: the hook
/// stays).
///
/// # Errors
///
/// The terminal refused the mouse or the pastes: it is given back first.
pub(crate) fn enter() -> io::Result<ratatui::DefaultTerminal> {
    // The screen is the application's own: its surfaces are colours, so they
    // are drawn even where NO_COLOR asks command output to stay plain.
    ratatui::crossterm::style::force_color_output(true);
    let terminal = ratatui::init();
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        release();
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

/// Gives the terminal back as it was.
pub(crate) fn leave() {
    release();
    ratatui::restore();
}

/// The terminal stops reporting the mouse and marking the pastes.
fn release() {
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
    /// A run of cells was selected and let go of: its text, to be copied.
    Copy(String),
}

/// What a dismissal of the menu over the message box holds for, the
/// message being `text`: the text; while a command's text is written
/// (`written` bytes of it, at the end), the command, whatever is written
/// for it.
fn dismissal(text: &str, written: Option<usize>) -> &str {
    &text[..text.len() - written.unwrap_or(0).min(text.len())]
}

/// A key that edits `draft`: what is typed is written, the arrows move the
/// caret. A message takes line breaks (`lines`); a field is one line.
/// Answers whether the key was one of them.
pub(crate) fn edit(draft: &mut Draft, key: KeyEvent, lines: bool) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Home => draft.home(),
        KeyCode::End => draft.end(),
        KeyCode::Char('a') if ctrl => draft.home(),
        KeyCode::Char('e') if ctrl => draft.end(),
        KeyCode::Left if alt || ctrl => draft.word_left(),
        KeyCode::Right if alt || ctrl => draft.word_right(),
        KeyCode::Char('b') if alt => draft.word_left(),
        KeyCode::Char('f') if alt => draft.word_right(),
        KeyCode::Left => draft.left(),
        KeyCode::Right => draft.right(),
        KeyCode::Backspace if alt => draft.delete_word(),
        KeyCode::Char('w') if ctrl => draft.delete_word(),
        KeyCode::Char('u') if ctrl => draft.delete_to_start(),
        KeyCode::Backspace => draft.backspace(),
        KeyCode::Char('h') if ctrl => draft.backspace(),
        KeyCode::Delete => draft.delete(),
        KeyCode::Char('d') if ctrl => draft.delete(),
        // A line break in the message.
        KeyCode::Enter if lines && (alt || shift) => draft.insert("\n"),
        KeyCode::Char('j') if lines && ctrl => draft.insert("\n"),
        KeyCode::Char(ch) if !ctrl && !alt => draft.insert(ch.encode_utf8(&mut [0; 4])),
        _ => return false,
    }
    true
}

/// A run of cells the user is selecting: where it began, and the pointer now.
#[derive(Clone, Copy)]
struct Selection {
    from: (u16, u16),
    to: (u16, u16),
}

/// The screen as the user drives it.
pub(crate) struct Desk {
    pub ui: Ui,
    /// What the terminal shows, and where the pointer is on it.
    screen: Screen,
    pointer: Option<(u16, u16)>,
    /// The terminal's rows.
    height: u16,
    /// The frame the terminal shows.
    shown: Option<Canvas>,
    /// The page painted anew each frame, swapped with `shown` when it differs.
    scratch: Canvas,
    /// What the last frame laid out, for the next.
    kept: Kept,
    depth: Depth,
    /// The line opened in the view's last rows, while what it opens grows.
    revealing: Option<Reveal>,
    /// Where the left button went down, and whether a drag is selecting.
    press: Option<(u16, u16)>,
    dragging: bool,
    /// The cells the user is selecting, kept lit until the next click.
    select: Option<Selection>,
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
}

impl Desk {
    #[must_use]
    pub(crate) fn new(ui: Ui) -> Desk {
        Desk {
            ui,
            screen: Screen::default(),
            pointer: None,
            height: 0,
            shown: None,
            scratch: Canvas::new(0, 0),
            kept: Kept::default(),
            depth: Depth::detect(),
            revealing: None,
            press: None,
            dragging: false,
            select: None,
        }
    }

    /// Another conversation takes the screen: nothing of what the user
    /// set on the one before stays, but what is being written.
    pub(crate) fn fresh(&mut self) {
        self.keep();
        self.kept = Kept::default();
        self.revealing = None;
        let ui = &mut self.ui;
        ui.folds = Folds::default();
        ui.past = Past::default();
        ui.waiting.clear();
        ui.rushed.clear();
        (ui.top, ui.hover, ui.history, ui.pick) = (None, None, None, None);
        ui.panel_top = 0;
    }

    /// A message, `written`, comes back to the message box to be changed:
    /// one sent before, whose turn comes into view, or one that waits,
    /// at which the line then waits. What was being written there is kept
    /// for after.
    pub(crate) fn edit(&mut self, of: Edited, written: Message) {
        let ui = &mut self.ui;
        // From one message to another, what is kept is still what was being written.
        let saved = match ui.editing.take() {
            Some(editing) => editing.saved,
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
        if let Some(sheet) = &mut self.ui.sheet {
            sheet.show(to);
            return;
        }
        if let Some(skills) = &mut self.ui.skills {
            skills.show(to);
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
                    .and_then(|files| {
                        (mentions(ui.draft.text(), |path| files.knows(path)).into_iter())
                            .find(|mention| mention.end == ui.draft.caret())
                    });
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
        let Some(menu) = self.ui.menu.take() else {
            return false;
        };
        let Some(path) = menu.found.get(at) else {
            return false;
        };
        let draft = &mut self.ui.draft;
        let rest = &draft.text()[menu.word.end.min(draft.text().len())..];
        let spaces = rest.len() - rest.trim_start_matches(' ').len();
        draft.cut(menu.word.start, menu.word.end + spaces);
        draft.insert(&format!("{} ", mention::written(path)));
        self.ui.past.leave();
        self.suggest();
        false
    }

    /// The message becomes the command at place `at` of the `/` menu, a
    /// space after its name: what it takes is written next.
    fn complete(&mut self, at: usize) {
        let Some(slash) = self.ui.slash.take() else {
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
            MouseEventKind::Down(MouseButton::Left) => {
                // A press starts a possible drag; the click itself waits for the
                // release, so a drag that selects is not taken for a click too.
                self.press = Some((mouse.column, mouse.row));
                self.dragging = false;
                self.select = None;
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(from) = self.press {
                    let to = (mouse.column, mouse.row);
                    if self.dragging {
                        if let Some(select) = &mut self.select {
                            select.to = to;
                        }
                    } else if to != from {
                        self.dragging = true;
                        self.select = Some(Selection { from, to });
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let press = self.press.take();
                if self.dragging {
                    self.dragging = false;
                    let text = self.select.map_or_else(String::new, |select| {
                        self.scratch
                            .text(select.from.0, select.from.1, select.to.0, select.to.1)
                    });
                    return Some(Click::Copy(text));
                }
                return press.and_then(|(column, row)| self.click(column, row));
            }
            MouseEventKind::ScrollUp => self.wheel(mouse.column, -WHEEL.cast_signed()),
            MouseEventKind::ScrollDown => self.wheel(mouse.column, WHEEL.cast_signed()),
            _ => {}
        }
        None
    }

    /// A click at cell `column` of row `row`: what it opens, closes or changes.
    fn click(&mut self, column: u16, row: u16) -> Option<Click> {
        // While a menu is open over the message box, a click is on
        // one of its rows, or closes it.
        if self.ui.pick.is_some() {
            let spot = self.screen.spot_at(column, row);
            return Some(match spot {
                Some(spot @ (Spot::Choice(_) | Spot::Level(_))) => Click::Spot(spot.clone()),
                _ => Click::Away,
            });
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
        // The line clicked stays where it is: what it folds over
        // opens under it, and the conversation waits there. In the
        // view's last rows, it rises to show what opens.
        let first = self.screen.first;
        if self.ui.top.is_none() {
            self.ui.top = Some(first);
        }
        let opens = !self.ui.folds.open(fold);
        self.ui.folds.toggle(fold, self.ui.wall);
        let at = usize::from(row.saturating_sub(view::TOP));
        let under = self.screen.rows.saturating_sub(at + 1);
        self.revealing = (opens && under < REVEAL).then_some(Reveal {
            line: first + at,
            first,
            length: self.screen.length,
        });
        Some(Click::Fold(fold))
    }

    /// The wheel, with the pointer at cell `x`: over the kernel's panel it
    /// scrolls the panel's rows, when it has more than the screen;
    /// elsewhere, the conversation.
    fn wheel(&mut self, x: u16, rows: isize) {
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
        // The panel's rows left, or closed: it shows no further than its last.
        let most = self.screen.panel.map_or(0, |(_, most)| most);
        self.ui.panel_top = self.ui.panel_top.min(most);
        let top = self.ui.top;
        self.reveal();
        // Back at the conversation's end once a fold has settled, it follows again.
        if !self.moving() && self.ui.top.is_some_and(|top| top >= self.screen.most) {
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
        // Dragging a selection: the rows it lights are not the rows to paint
        // again, and the page is cheap enough to lay out whole while it lasts.
        if self.select.is_some() {
            return false;
        }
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
        let size = terminal.size()?;
        self.height = size.height;
        let (width, height) = (size.width, size.height);
        // The line under the pointer, the screen's place and the panel's rows
        // are read off the screen and the page laid out; only a frame that
        // actually moves them is laid out a second time, and the page is
        // written to the terminal once, after it has settled.
        let mut again = false;
        for pass in 0..2 {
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
            // The cells the user is selecting stay lit over the frame.
            if let Some(select) = self.select {
                self.scratch
                    .highlight(select.from.0, select.from.1, select.to.0, select.to.1);
            }
            // Did the page just drawn leave the place, or what the pointer is
            // over, elsewhere than what it was drawn with? Then it is laid out
            // once more; a pointer that only moved to another line is not.
            again = self.read_screen(true);
        }
        // Only a frame that differs from the last goes to the terminal, and
        // then whole: the page it replaces is the scratch for the next one.
        if self
            .shown
            .as_ref()
            .is_none_or(|shown| !shown.same_as(&self.scratch))
        {
            io::stdout().execute(BeginSynchronizedUpdate)?;
            // The page the terminal already shows: only the rows this frame
            // changed are written into its buffer.
            let shown = self.shown.as_ref();
            terminal.draw(|frame| self.scratch.render(shown, frame.buffer_mut(), self.depth))?;
            io::stdout().execute(EndSynchronizedUpdate)?;
            // Keep the drawn page as what the terminal shows; the page it
            // replaces becomes the scratch for the next frame, already sized.
            let shown = self.shown.get_or_insert_with(|| Canvas::new(width, height));
            std::mem::swap(&mut self.scratch, shown);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::chat::{Chat, Item, Kind, Ran, Stream, ToolStatus, Turn, TurnState};
    use crate::view::{self, Ui};

    use super::{capture_mouse, Desk};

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
            });
        }
        chat
    }

    /// A frame, as `draw` lays one out (the terminal left out): answers how
    /// many times the page was laid out.
    fn frame(desk: &mut Desk, chat: &mut Chat, now: f64) -> usize {
        let mut passes = 0;
        let mut again = false;
        for pass in 0..2 {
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
}
