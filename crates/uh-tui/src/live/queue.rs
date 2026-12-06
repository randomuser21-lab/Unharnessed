use super::{json, merge_images, Edit, Edited, Editing, Message, Session, Stage};

impl Session {
    /// Enter: the message goes, or waits its turn while the agent works;
    /// `now`, it goes into the turn that runs. On an empty message box,
    /// the first message that waits goes into it. What names something of
    /// the screen's own does that instead. Answers whether the session
    /// goes on.
    pub(super) fn submit(&mut self, now: bool) -> bool {
        // `/btw <question>` (alias `/side`): a side question the agent answers
        // without adding it to the session.
        let raw = self.desk.ui.draft.text().trim().to_string();
        if let Some(question) = side_question(&raw) {
            return self.ask_side(question);
        }
        // A normal message replaces any side question on screen.
        self.chat.dismiss_side();
        let own = matches!(
            self.desk.ui.draft.text().trim(),
            "/quit"
                | "/exit"
                | "/login"
                | "/new"
                | "/resume"
                | "/history"
                | "/model"
                | "/effort"
                | "/todo"
        );
        // Without an agent there is no one to send a message to: it stays written.
        if self.stage == Stage::Over && !own {
            return true;
        }
        let text = self.desk.ui.draft.take();
        let text = text.trim();
        match text {
            "/quit" | "/exit" => return false,
            "/login" => self.connect(),
            "/new" => self.new_chat(),
            "/resume" | "/history" => self.history(),
            "/model" => self.models(),
            "/effort" => self.effort(),
            "/todo" => self.toggle_todo(),
            _ => {}
        }
        if own {
            return true;
        }
        let ui = &mut self.desk.ui;
        if text.is_empty() && ui.images.is_empty() {
            if self.chat.busy() && !ui.waiting.is_empty() && ui.editing.is_none() {
                ui.rushed.push(ui.waiting.remove(0).message);
            }
            return true;
        }
        ui.past.keep(text);
        let message = Message {
            text: text.to_string(),
            images: std::mem::take(&mut ui.images),
        };
        ui.said = None;
        // It takes the place of a message that waits, in the line.
        if let Some(Edited::Waiting(id)) = ui.editing.as_ref().map(|editing| editing.of) {
            self.desk.keep();
            let ui = &mut self.desk.ui;
            match ui.waiting.iter_mut().find(|waiting| waiting.id == id) {
                Some(waiting) => waiting.message = message,
                None => ui.wait(message),
            }
            return true;
        }
        // It takes an earlier message's place: the agent goes back to
        // before that one first, and what was being written comes back.
        if let Some(turn) = ui.editing.as_ref().and_then(Editing::turn) {
            self.desk.keep();
            let to = (self.chat.turns.get(turn)).and_then(|turn| turn.rewind.clone());
            if let Some(to) = to {
                self.edit = Some(Edit {
                    turn,
                    to,
                    message,
                    asked: false,
                });
                self.desk.ui.top = None;
                return true;
            }
        }
        let ui = &mut self.desk.ui;
        // While the ones that wait are paused, a message sent goes at once.
        if now || (ui.queue.paused && !self.chat.busy()) {
            ui.rushed.push(message);
        } else {
            ui.wait(message);
        }
        ui.top = None;
        true
    }

    /// The messages that waited come back to the message box, before what
    /// is written there: first the ones the running turn had not taken.
    pub(super) fn unqueue(&mut self) {
        // A message that waits being changed: it is as the box has it.
        let held = (self.desk.ui.waiting.iter()).position(|waiting| waiting.held);
        if let Some(at) = held {
            if let Some(changed) = self.desk.keep() {
                if changed.text.trim().is_empty() && changed.images.is_empty() {
                    self.desk.ui.waiting.remove(at);
                } else {
                    self.desk.ui.waiting[at].message = changed;
                }
            }
        }
        let ui = &mut self.desk.ui;
        ui.queue.paused = false;
        let mut parts = self.chat.unsteer();
        // The message that waited to take an earlier one's place comes back as one more.
        parts.extend(self.edit.take().map(|edit| edit.message));
        parts.append(&mut ui.rushed);
        parts.extend(ui.waiting.drain(..).map(|waiting| waiting.message));
        if parts.is_empty() {
            return;
        }
        let mut texts = Vec::new();
        let mut images = Vec::new();
        for message in parts {
            texts.extend((!message.text.is_empty()).then_some(message.text));
            images.extend(message.images);
        }
        let written = ui.draft.take();
        texts.extend((!written.is_empty()).then_some(written));
        ui.draft.insert(&texts.join("\n\n"));
        // Their images with them, before the ones of what is written.
        merge_images(images, ui);
    }

    /// The running turn stops; what waited for its end no longer goes by
    /// itself: it waits on the message box, first what was sent into the
    /// turn and not taken, until one of it is sent or they play again.
    pub(super) fn stop(&mut self) {
        self.pause();
        if let Some(session) = self.open().filter(|_| self.chat.busy()) {
            self.notify("session/cancel", &json!({ "sessionId": session }));
        }
    }

    /// What waited for the running turn, or was on its way into it, waits
    /// until the user sends it. The message that waited to take an earlier
    /// one's place comes back to the message box, before what is written.
    pub(super) fn pause(&mut self) {
        let mut first = self.chat.unsteer();
        let ui = &mut self.desk.ui;
        first.append(&mut ui.rushed);
        ui.wait_first(first);
        ui.queue.paused = !ui.waiting.is_empty();
        if let Some(edit) = self.edit.take() {
            let ui = &mut self.desk.ui;
            let written = ui.draft.take();
            let texts = [edit.message.text, written];
            let texts: Vec<_> = texts.into_iter().filter(|text| !text.is_empty()).collect();
            ui.draft.insert(&texts.join("\n\n"));
            merge_images(edit.message.images, ui);
        }
    }

    /// Esc, or the mark at the box's right: the running turn stops.
    pub(super) fn halt(&mut self) {
        self.stop();
    }

    /// Send a side question (`/btw`): the agent answers it off to the side,
    /// leaving the session untouched. The answer shows as a transient follow-up;
    /// Esc returns. Answers whether the session goes on.
    fn ask_side(&mut self, question: String) -> bool {
        self.desk.ui.draft.take();
        if question.is_empty() {
            let ui = &mut self.desk.ui;
            ui.said = Some((ui.wall, "Ask a side question: /btw <question>".to_string()));
            return true;
        }
        if self.chat.busy() {
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "Let the agent finish, then ask a side question.".to_string(),
            ));
            return true;
        }
        let Some(session) = self.open().map(ToOwned::to_owned) else {
            return true;
        };
        self.chat.dismiss_side();
        self.side(&session, &question);
        true
    }
}

/// The question of a `/btw` (alias `/side`) line, when it is one.
fn side_question(text: &str) -> Option<String> {
    let rest = text.strip_prefix('/')?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim()),
        None => (rest, ""),
    };
    (name == "btw" || name == "side").then(|| args.to_string())
}
