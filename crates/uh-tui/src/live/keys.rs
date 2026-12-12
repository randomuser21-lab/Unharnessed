use super::{
    clipboard, message, Attached, Came, Clip, Edited, Editing, Instant, KeyCode, KeyEvent,
    KeyModifiers, Message, Session, CLIP_STALE, MOST,
};

impl Session {
    /// A key; answers whether the session goes on. Enter sends (with
    /// Ctrl, into the running turn), Esc stops the agent; Ctrl+C empties
    /// the message box, else stops the agent, else leaves, as Ctrl+D does
    /// on an empty box and Ctrl+Q always. While a menu of the files or of
    /// the commands is open, the arrows, Enter, Tab and Esc are its own.
    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        if self.desk.ui.history.is_some() {
            return self.history_key(key);
        }
        if self.desk.ui.pick.is_some() {
            return self.pick_key(key);
        }
        let offered = self.desk.ui.menu.is_some();
        let goes_on = self.desk.menu_key(key) || self.box_key(key);
        self.desk.suggest();
        // Each time the menu opens, on the folder as it now is.
        if !offered && self.desk.ui.menu.is_some() {
            self.list();
        }
        goes_on
    }

    /// A key for the message box and the conversation.
    pub(super) fn box_key(&mut self, key: KeyEvent) -> bool {
        // Esc closes the plan panel before anything else it might do.
        if key.code == KeyCode::Esc && self.desk.ui.todo {
            self.desk.ui.todo = false;
            return true;
        }
        // Esc returns from a side question (`/btw`) to the main conversation.
        if key.code == KeyCode::Esc && self.chat.side_turn().is_some() {
            self.chat.dismiss_side();
            return true;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT | KeyModifiers::CONTROL);
        let ui = &self.desk.ui;
        let working = self.chat.busy()
            || !ui.waiting.is_empty()
            || !ui.rushed.is_empty()
            || self.edit.is_some();
        let (editing, empty) = (ui.editing.is_some(), ui.draft.is_empty());
        let shift = key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Char('q') if ctrl => return false,
            KeyCode::Char('d') if ctrl && empty && ui.images.is_empty() => return false,
            // The earlier message is left as it was, before anything else.
            KeyCode::Esc | KeyCode::Char('c') if editing && (key.code == KeyCode::Esc || ctrl) => {
                self.desk.keep();
            }
            KeyCode::Char('c') if ctrl => {
                if !empty || !ui.images.is_empty() {
                    self.desk.ui.draft.take();
                    self.desk.ui.images.clear();
                } else if working {
                    self.halt();
                } else {
                    return false;
                }
            }
            KeyCode::Esc => self.halt(),
            // The messages sent before, one by one, to change one.
            KeyCode::Up if shift => self.edit_step(-1),
            KeyCode::Down if shift => self.edit_step(1),
            KeyCode::Char('v') if ctrl || key.modifiers.contains(KeyModifiers::SUPER) => {
                self.clip(None);
            }
            // The message's steps back and forward. A terminal that tells
            // Shift apart (the kitty protocol, asked for on entry) gives
            // Ctrl+Shift+Z its own key; one that does not sends Ctrl+Z, and
            // redo is then only Cmd+Shift+Z's.
            KeyCode::Char('z' | 'Z') if ctrl || key.modifiers.contains(KeyModifiers::SUPER) => {
                let draft = &mut self.desk.ui.draft;
                let stepped = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    draft.redo()
                } else {
                    draft.undo()
                };
                if stepped {
                    // What comes back is being written now: the messages sent
                    // before are left behind, as after any other edit.
                    self.desk.ui.past.leave();
                    self.desk.suggest();
                }
            }
            // On an empty message, the last image goes.
            KeyCode::Backspace if empty && !ui.images.is_empty() => {
                self.desk.ui.images.pop();
            }
            KeyCode::Enter if plain => return self.submit(false),
            KeyCode::Enter if key.modifiers == KeyModifiers::CONTROL => return self.submit(true),
            KeyCode::Char('o') if ctrl => self.desk.ui.folds.toggle_all(),
            KeyCode::Char('k') if ctrl => self.desk.toggle_panel(),
            KeyCode::Char('n') if ctrl => self.new_chat(),
            KeyCode::Char('r') if ctrl => self.history(),
            KeyCode::Char('p') if ctrl => self.models(),
            KeyCode::Char('t') if ctrl => self.effort(),
            KeyCode::Char('y') if ctrl => self.toggle_todo(),
            _ => {
                self.desk.write(key);
            }
        }
        true
    }

    /// The message of turn `turn` comes back to the message box to be
    /// changed, when the agent can go back to before it.
    pub(super) fn edit(&mut self, turn: usize) {
        if !self.desk.ui.editable {
            return;
        }
        let found = (self.chat.turns.get(turn)).filter(|turn| turn.rewind.is_some());
        let Some((text, images)) =
            found.and_then(|turn| Some((turn.prompt.clone()?, &turn.images)))
        else {
            return;
        };
        let written = Message {
            text,
            images: images.clone(),
        };
        self.desk.edit(Edited::Turn(turn), written);
    }

    /// The message that waits numbered `id` comes back to the message box
    /// to be changed; the line waits at it.
    pub(super) fn hold(&mut self, id: u64) {
        let found = (self.desk.ui.waiting.iter()).find(|waiting| waiting.id == id);
        if let Some(written) = found.map(|waiting| waiting.message.clone()) {
            self.desk.edit(Edited::Waiting(id), written);
        }
    }

    /// The message that waits numbered `id` goes into the running turn
    /// now, or first once nothing runs.
    pub(super) fn rush(&mut self, id: u64) {
        let ui = &mut self.desk.ui;
        let at = (ui.waiting.iter()).position(|waiting| waiting.id == id && !waiting.held);
        if let Some(at) = at {
            let message = ui.waiting.remove(at).message;
            ui.rushed.push(message);
        }
    }

    /// From the message being changed to the one sent before it (`by`
    /// -1) or after it (1), among those the agent can go back to; with
    /// none being changed, to the last one; past the last, the message
    /// box is as it was.
    pub(super) fn edit_step(&mut self, by: isize) {
        let can = |turn: &crate::chat::Turn| turn.prompt.is_some() && turn.rewind.is_some();
        let turns: Vec<usize> = (self.chat.turns.iter().enumerate())
            .filter(|(_, turn)| can(turn))
            .map(|(at, _)| at)
            .collect();
        let on = (self.desk.ui.editing.as_ref())
            .and_then(Editing::turn)
            .and_then(|editing| turns.iter().position(|turn| *turn == editing));
        let to = match (on, by < 0) {
            (None, true) => turns.len().checked_sub(1),
            (None, false) => None,
            (Some(on), true) => Some(on.saturating_sub(1)),
            (Some(on), false) => Some(on + 1),
        };
        match to.and_then(|to| turns.get(to)) {
            Some(turn) => self.edit(*turn),
            None => {
                self.desk.keep();
            }
        }
    }

    /// The images at `paths`, or what was read of the clipboard, join the
    /// message: as many as it still takes, each refused one said with why.
    pub(super) fn attach(&mut self, found: Vec<Result<Attached, String>>) {
        let settings = &self.chat.settings;
        let ui = &mut self.desk.ui;
        let mut said = None;
        if settings.on("images.blockImages") {
            said = Some(
                "Images are blocked: set “images.blockImages” to false in the settings file to send them."
                    .to_string(),
            );
        } else {
            for image in found {
                match image {
                    Ok(_) if ui.images.len() >= MOST => {
                        said = Some(format!("A message carries {MOST} images at most."));
                    }
                    Ok(image) => ui.images.push(image),
                    Err(why) => said = said.or(Some(why)),
                }
            }
        }
        ui.said = said.map(|said| (ui.wall, said));
    }

    /// Whether the agent expects large images shrunk: it refuses one past
    /// its limit then. Until it said, it does.
    pub(super) fn shrinks(&self) -> bool {
        self.chat.settings.view.is_none() || self.chat.settings.on("images.autoResize")
    }

    /// Ctrl+V, Cmd+V: the image on the clipboard joins the message. The
    /// system's tool is asked on a thread of its own: it takes a moment.
    /// `asked`: what was pasted, a file's name: the file joins it when the
    /// clipboard holds it, else the name is written.
    pub(super) fn clip(&mut self, asked: Option<String>) {
        // A reader that never answered must not swallow every later paste:
        // forget it past the wait, and let this one try again.
        let stale = (self.reading.clip_at).is_some_and(|at| at.elapsed() > CLIP_STALE);
        if std::mem::replace(&mut self.reading.clipboard, true) && !stale {
            if let Some(text) = asked {
                self.desk.paste(&text);
            }
            return;
        }
        if stale {
            self.desk.ui.said = Some((
                self.now(),
                "The clipboard read took too long; try pasting again.".to_string(),
            ));
        }
        let at = Instant::now();
        self.reading.clip_at = Some(at);
        let tell = self.tell.clone();
        std::thread::spawn(move || {
            let _ = tell.send(Came::Clip(clipboard::image(), asked, at));
        });
    }

    /// The clipboard was read; `at` is when the read that asked for it began.
    pub(super) fn clipped(
        &mut self,
        read: Result<Clip, String>,
        asked: Option<String>,
        at: Instant,
    ) {
        // A late answer from a read that was forgotten must not clear the flag
        // of the one that replaced it.
        if self.reading.clip_at != Some(at) {
            return;
        }
        self.reading.clipboard = false;
        self.reading.clip_at = None;
        let shrinks = self.shrinks();
        let image = match (read, asked) {
            (Ok(Clip::File(path)), Some(text))
                if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy() == text) =>
            {
                message::read(&path, shrinks)
            }
            (_, Some(text)) => {
                self.desk.paste(&text);
                return;
            }
            (Ok(Clip::File(path)), None) => message::read(&path, shrinks),
            (Ok(Clip::Image(bytes)), None) => {
                message::attach(&message::unnamed(&self.desk.ui.images), &bytes, shrinks)
            }
            (Err(why), None) => Err(why),
        };
        self.attach(vec![image]);
    }
}
