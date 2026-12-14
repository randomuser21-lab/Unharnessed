use super::{
    clipboard, message, Attached, Came, Clip, Edited, Editing, Instant, Job, KeyCode, KeyEvent,
    KeyModifiers, Message, Session, Stage, CLIP_STALE, MOST,
};

impl Session {
    /// A key; answers whether the session goes on. Enter sends (with
    /// Ctrl, into the running turn), Esc stops the agent; Ctrl+C empties
    /// the message box, else stops the agent, else leaves, as Ctrl+D does
    /// on an empty box and Ctrl+Q always. While a menu of the files or of
    /// the commands is open, the arrows, Enter, Tab and Esc are its own.
    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        // Cmd/Meta chords are this screen's own (paste the clipboard
        // image) or nothing: a letter of one must not be written as
        // if it were typed, in the box or in any menu's search.
        if key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::META)
        {
            if key.code == KeyCode::Char('v') {
                self.clip(None);
            }
            return true;
        }
        if self.desk.ui.history.is_some() {
            return self.history_key(key);
        }
        // Step through earlier messages to change, menu or no menu:
        // the menus take the plain arrows for their rows.
        let shift = key.modifiers == KeyModifiers::SHIFT;
        if shift && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            self.edit_step(if key.code == KeyCode::Up { -1 } else { 1 });
            return true;
        }
        if self.desk.ui.pick.is_some() {
            return self.pick_key(key);
        }
        if self.desk.ui.skills && self.skills_key(key) {
            return true;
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
        let plain = !key.modifiers.intersects(
            KeyModifiers::ALT
                | KeyModifiers::SHIFT
                | KeyModifiers::CONTROL
                | KeyModifiers::SUPER
                | KeyModifiers::META,
        );
        let ui = &self.desk.ui;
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
                    self.attach_gen = self.attach_gen.wrapping_add(1);
                    self.desk.ui.draft.take();
                    self.desk.ui.images.clear();
                } else if self.chat.busy() || self.edit.is_some() {
                    // Nothing to stop when the line is only paused
                    // (nothing runs): a paused line alone must not
                    // make Ctrl+C a key that never leaves.
                    self.halt();
                } else {
                    return false;
                }
            }
            KeyCode::Esc => self.halt(),
            // The messages sent before, one by one, to change one.
            KeyCode::Up if shift => self.edit_step(-1),
            KeyCode::Down if shift => self.edit_step(1),
            KeyCode::Char('v') if ctrl => {
                self.clip(None);
            }
            // On an empty message, the last image goes.
            KeyCode::Backspace if empty && !ui.images.is_empty() => {
                self.desk.ui.images.pop();
            }
            KeyCode::Enter if plain => return self.submit(false),
            // Ctrl+Enter rushes, with Shift too; Alt/Cmd+Enter do not.
            KeyCode::Enter
                if ctrl
                    && !key.modifiers.intersects(
                        KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META,
                    ) =>
            {
                return self.submit(true)
            }
            KeyCode::Char('o') if ctrl => self.desk.ui.folds.toggle_all(),
            KeyCode::Char('t') if ctrl => self.effort(),
            _ => {
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SUPER | KeyModifiers::META)
                {
                    self.desk.write(key);
                }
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
        if self.save_editing(Edited::Turn(turn)) {
            self.desk.edit(Edited::Turn(turn), written);
        }
    }

    /// Before another message comes to be changed, the one being
    /// changed is not simply overwritten in the box. One that waits
    /// takes what was written into it (an emptied one leaves the
    /// line); one sent before keeps its changes only by sending or
    /// leaving them, so a change being made refuses the switch and
    /// says so, rather than losing it silently.
    /// Answers whether the switch may happen.
    fn save_editing(&mut self, to: Edited) -> bool {
        let Some(editing) = self.desk.ui.editing.as_ref().map(|editing| editing.of) else {
            return true;
        };
        if editing == to {
            // Re-coming to the same sent message: a change being
            // made to it stays in the box; there is nothing to switch.
            if let Edited::Turn(turn) = editing {
                let same = self.chat.turns.get(turn).is_some_and(|turn| {
                    turn.prompt.as_deref() == Some(self.desk.ui.draft.text())
                        && turn.images == self.desk.ui.images
                });
                if !same {
                    let ui = &mut self.desk.ui;
                    ui.said = Some((
                        ui.wall,
                        "This message is being changed: send it or leave it (Esc) before changing another."
                            .to_string(),
                    ));
                    return false;
                }
                return true;
            }
            // Re-coming to the same waiting message: its changes are
            // saved into what waits, then held again as saved.
            if let Edited::Waiting(id) = editing {
                if let Some(changed) = self.desk.keep() {
                    let ui = &mut self.desk.ui;
                    if changed.text.trim().is_empty() && changed.images.is_empty() {
                        ui.waiting.retain(|waiting| waiting.id != id);
                    } else if let Some(waiting) =
                        ui.waiting.iter_mut().find(|waiting| waiting.id == id)
                    {
                        waiting.message = changed;
                    }
                }
            }
            return true;
        }
        match editing {
            Edited::Waiting(id) => {
                if let Some(changed) = self.desk.keep() {
                    let ui = &mut self.desk.ui;
                    if changed.text.trim().is_empty() && changed.images.is_empty() {
                        ui.waiting.retain(|waiting| waiting.id != id);
                    } else if let Some(waiting) =
                        ui.waiting.iter_mut().find(|waiting| waiting.id == id)
                    {
                        waiting.message = changed;
                    }
                }
                true
            }
            Edited::Turn(turn) => {
                let unchanged = self.chat.turns.get(turn).is_some_and(|turn| {
                    turn.prompt.as_deref() == Some(self.desk.ui.draft.text().trim())
                        && turn.images.len() == self.desk.ui.images.len()
                });
                if unchanged
                    || self
                        .chat
                        .turns
                        .get(turn)
                        .is_some_and(|turn| turn.prompt.is_none())
                {
                    self.desk.keep();
                    return true;
                }
                // Compare against the untrimmed original too: the box
                // holds the message as sent, changed or not.
                let same = self.chat.turns.get(turn).is_some_and(|turn| {
                    turn.prompt.as_deref() == Some(self.desk.ui.draft.text())
                        && turn.images == self.desk.ui.images
                });
                if same {
                    self.desk.keep();
                    return true;
                }
                let ui = &mut self.desk.ui;
                ui.said = Some((
                    ui.wall,
                    "This message is being changed: send it or leave it (Esc) before changing another."
                        .to_string(),
                ));
                false
            }
        }
    }

    /// The message that waits numbered `id` comes back to the message box
    /// to be changed; the line waits at it.
    pub(super) fn hold(&mut self, id: u64) {
        // Saving first may remove or rewrite the waiting message
        // being come to only when it is the one being changed and
        // was emptied; then there is nothing to hold.
        if !self.save_editing(Edited::Waiting(id)) {
            return;
        }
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
    pub(super) fn attach(&mut self, found: Vec<Result<Attached, String>>, gen: u64) {
        // A read that finished for a draft since sent, cleared or
        // left behind by another conversation attaches nowhere, and
        // says so: neither silently into the next message nor while
        // a conversation waits for its agent.
        if gen != self.attach_gen || self.stage == Stage::Waiting {
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "Images finished reading after their message was sent or left behind, so they were not attached; paste them again."
                    .to_string(),
            ));
            return;
        }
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
        let gen = self.attach_gen;
        self.reading.clip_at = Some(at);
        let tell = self.tell.clone();
        std::thread::spawn(move || {
            let _ = tell.send(Came::Clip(clipboard::image(), asked, at, gen));
        });
    }

    /// The clipboard was read; `at` is when the read that asked for it began.
    pub(super) fn clipped(
        &mut self,
        read: Result<Clip, String>,
        asked: Option<String>,
        at: Instant,
        gen: u64,
    ) {
        // A late answer from a read that was forgotten must not clear the flag
        // of the one that replaced it.
        if self.reading.clip_at != Some(at) {
            return;
        }
        self.reading.clipboard = false;
        self.reading.clip_at = None;
        if gen != self.attach_gen || self.stage == Stage::Waiting {
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "The clipboard finished reading after its message was sent or left behind, so it was not attached; paste it again."
                    .to_string(),
            ));
            return;
        }
        let shrinks = self.shrinks();
        // The file (or the bytes) are read and coded on the thread that does
        // that, as a paste's are: a screenshot is not small.
        let job = match (read, asked) {
            (Ok(Clip::File(path)), Some(text))
                if path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy() == text) =>
            {
                Job::Paths(vec![path], shrinks, gen)
            }
            (_, Some(text)) => {
                self.desk.paste(&text);
                return;
            }
            (Ok(Clip::File(path)), None) => Job::Paths(vec![path], shrinks, gen),
            (Ok(Clip::Image(bytes)), None) => {
                let name = message::unnamed(&self.desk.ui.images);
                Job::Bytes(name, bytes, shrinks, gen)
            }
            (Err(why), None) => {
                self.attach(vec![Err(why)], gen);
                return;
            }
        };
        if !self.read_images(job) {
            let now = self.now();
            self.chat.told(
                now,
                "Too many images are waiting to be read: this one was not attached.",
            );
        }
    }
}
