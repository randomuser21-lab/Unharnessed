use super::{
    json, pick, providers, typed_query, KeyCode, KeyEvent, KeyModifiers, Models, Pick, Session,
    Spot, KILL,
};

impl Session {
    /// The models' menu opens over the message box, or closes.
    pub(super) fn models(&mut self) {
        let open = matches!(self.desk.ui.pick, Some(Pick::Models(_)));
        if open {
            self.desk.ui.pick = None;
            return;
        }
        // The catalog is re-read whether or not a menu can open: a
        // `models.toml` edited by hand — the only way to add a key or
        // a local model — is seen here, not only on the next
        // conversation, and an empty list is exactly when the re-read
        // matters. The agent is asked while there is one; the menu
        // follows its answer.
        if self.agent.is_some() {
            self.ask(providers::RELOAD, &json!({}));
        }
        let can = self.open().is_some() && !self.chat.models.is_empty();
        self.desk.ui.pick = can.then(|| Pick::Models(Models::on(&self.chat)));
        if !can {
            let text = if self.open().is_none() {
                "No session is open: /model needs one. /new starts a new chat."
            } else {
                "No models are listed yet: the providers are being re-read."
            };
            let ui = &mut self.desk.ui;
            ui.said = Some((ui.wall, text.to_string()));
        }
    }

    /// The reasoning effort's menu opens over the message box, or closes:
    /// a model with one level has nothing to choose.
    pub(super) fn effort(&mut self) {
        let open = matches!(self.desk.ui.pick, Some(Pick::Effort));
        if open {
            self.desk.ui.pick = None;
            self.effort_at = None;
            return;
        }
        let can = self.open().is_some() && self.chat.efforts.len() > 1;
        self.desk.ui.pick = can.then_some(Pick::Effort);
        if can {
            // Opening, its track fills from nothing, and the arrows'
            // walk starts at the level in use.
            self.desk.ui.slid = Some((self.desk.ui.wall, None));
            self.effort_at = (self.chat.effort.as_ref())
                .and_then(|current| self.chat.efforts.iter().position(|level| level == current));
        } else {
            self.effort_at = None;
            let text = if self.open().is_none() {
                "No session is open: the effort needs one. /new starts a new chat."
            } else {
                "This model has no effort levels to choose."
            };
            let ui = &mut self.desk.ui;
            ui.said = Some((ui.wall, text.to_string()));
        }
    }

    /// An option of the session is set: the agent answers what they all are then.
    pub(super) fn set(&mut self, option: &str, value: &str) {
        let Some(session) = self.open().map(ToOwned::to_owned) else {
            // Not silently: the menu that asked is closed, and the
            // box says nothing was set.
            self.desk.ui.pick = None;
            self.effort_at = None;
            let ui = &mut self.desk.ui;
            ui.said = Some((
                ui.wall,
                "The agent is gone: nothing was set. /new starts a new chat.".to_string(),
            ));
            return;
        };
        let params = json!({ "sessionId": &session, "configId": option, "value": value });
        self.ask("session/set_config_option", &params);
    }

    /// The model at place `at` of the menu becomes the session's; the menu
    /// closes.
    pub(super) fn choose(&mut self, at: usize) {
        // The row is read before the menu is taken: a list that
        // shrank under `at` (the row the screen clamps to) still
        // chooses its last row, and an empty one keeps the menu and
        // says so, rather than closing on nothing.
        let Some(Pick::Models(models)) = &self.desk.ui.pick else {
            return;
        };
        let shown = models.shown(&self.chat);
        let Some(model) = shown
            .get(at.min(shown.len().saturating_sub(1)))
            .filter(|_| !shown.is_empty())
            .map(|model| (*model).clone())
        else {
            let ui = &mut self.desk.ui;
            ui.said = Some((ui.wall, "No model to choose: none are listed.".to_string()));
            return;
        };
        self.desk.ui.pick = None;
        if Some(&model.value) != self.chat.chosen.as_ref() {
            let value = model.value;
            self.set("model", &value);
        }
    }

    /// The reasoning effort goes to the level at place `at` of the model's.
    pub(super) fn level(&mut self, at: usize) {
        let Some(level) = self.chat.efforts.get(at).cloned() else {
            return;
        };
        // The walk is kept here, ahead of the agent's answer:
        // repeated arrows step from the last level chosen, not from
        // the one the agent has confirmed, so they neither repeat
        // one request nor lose steps between answers.
        let from = self.effort_at.or_else(|| {
            (self.chat.effort.as_ref())
                .and_then(|current| self.chat.efforts.iter().position(|level| level == current))
        });
        self.effort_at = Some(at);
        if Some(&level) != self.chat.effort.as_ref() {
            self.desk.ui.slid = Some((self.desk.ui.wall, from));
            self.set("thought_level", &level);
        }
    }

    /// A key while a menu is open over the message box; answers whether
    /// the session goes on. On the models: the arrows choose one, Enter
    /// picks it, what is typed searches them. On the effort: the arrows
    /// set it. Esc closes the menu.
    pub(super) fn pick_key(&mut self, key: KeyEvent) -> bool {
        // Ctrl/Cmd+V in a menu pastes as it does in the box (the
        // image joins the message being written behind the menu).
        if key.code == KeyCode::Char('v')
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER | KeyModifiers::META)
        {
            self.clip(None);
            return true;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let efforts = self.chat.efforts.len();
        let level = self.effort_at.or_else(|| {
            (self.chat.effort.as_ref())
                .and_then(|current| self.chat.efforts.iter().position(|level| level == current))
        });
        let Some(pick) = &mut self.desk.ui.pick else {
            return true;
        };
        match (pick, key.code) {
            (_, KeyCode::Char('q')) if ctrl => return false,
            (_, KeyCode::Esc) => {
                self.desk.ui.pick = None;
                self.effort_at = None;
            }
            (Pick::Models(models), code) => {
                let count = models.shown(&self.chat).len();
                let page = pick::ROWS.cast_signed() - 1;
                match code {
                    KeyCode::Char('c') if ctrl && models.query.is_empty() => {
                        self.desk.ui.pick = None;
                    }
                    KeyCode::Char('c') if ctrl => {
                        models.query.take();
                        models.searched();
                    }
                    KeyCode::Enter
                        if !key.modifiers.intersects(
                            KeyModifiers::ALT
                                | KeyModifiers::SHIFT
                                | KeyModifiers::CONTROL
                                | KeyModifiers::SUPER
                                | KeyModifiers::META,
                        ) =>
                    {
                        let at = models.at;
                        self.choose(at);
                    }
                    KeyCode::Up => models.step(-1, count),
                    KeyCode::Down => models.step(1, count),
                    KeyCode::PageUp => models.step(-page.min(models.at.cast_signed()), count),
                    KeyCode::PageDown => {
                        let left = count.saturating_sub(models.at + 1).cast_signed();
                        models.step(page.min(left), count);
                    }
                    _ => {
                        if !key
                            .modifiers
                            .intersects(KeyModifiers::SUPER | KeyModifiers::META)
                            && typed_query(&mut models.query, key)
                        {
                            models.searched();
                        }
                    }
                }
            }
            (Pick::Effort, code) => {
                let to = match code {
                    KeyCode::Left | KeyCode::Down => level.map(|level| level.saturating_sub(1)),
                    KeyCode::Right | KeyCode::Up => level.map(|level| level + 1),
                    KeyCode::Home => Some(0),
                    KeyCode::End => Some(efforts),
                    _ => None,
                };
                match (to, code) {
                    (Some(to), _) => self.level(to.min(efforts.saturating_sub(1))),
                    (None, KeyCode::Enter) => {
                        self.desk.ui.pick = None;
                        self.effort_at = None;
                    }
                    (None, KeyCode::Char('c' | 't')) if ctrl => {
                        self.desk.ui.pick = None;
                        self.effort_at = None;
                    }
                    // What is typed is for the message: the menu closes on it.
                    (None, KeyCode::Char(_)) if !ctrl => {
                        self.desk.ui.pick = None;
                        self.effort_at = None;
                        return self.key(key);
                    }
                    // Other keys are the box's too (Backspace deletes
                    // there, PageUp scrolls): the menu closes and the
                    // key is replayed there, not swallowed here.
                    (None, _) => {
                        self.desk.ui.pick = None;
                        self.effort_at = None;
                        return self.key(key);
                    }
                }
            }
        }
        true
    }

    /// A click on what acts: what leads to a screen, a row of a menu.
    /// Answers whether the session goes on: a click on `/quit` leaves.
    pub(super) fn spot(&mut self, spot: Spot) -> bool {
        match spot {
            Spot::Back => (self.desk.ui.history, self.desk.ui.skills) = (None, false),
            Spot::Skill(path) => self.act_skill(&path),
            Spot::Detach(at) => {
                let images = &mut self.desk.ui.images;
                if at < images.len() {
                    images.remove(at);
                }
            }
            Spot::Keep => {
                self.desk.keep();
            }
            Spot::Resume => self.desk.ui.queue.paused = false,
            Spot::Waiting(id) | Spot::Hold(id) => self.hold(id),
            Spot::Rush(id) => self.rush(id),
            Spot::Unqueue(id) => {
                // A held row leaves the line too: what is being
                // changed is left as it was (the saved draft back in
                // the box), and the row goes, as Enter on an emptied
                // held message leaves it.
                let held = self
                    .desk
                    .ui
                    .waiting
                    .iter()
                    .any(|waiting| waiting.id == id && waiting.held);
                if held {
                    self.desk.keep();
                }
                self.desk.ui.waiting.retain(|waiting| waiting.id != id);
            }
            Spot::Model => self.models(),
            Spot::Effort => self.effort(),
            Spot::Choice(at) => self.choose(at),
            Spot::Level(at) => self.level(at),
            Spot::New => self.new_chat(),
            Spot::History => self.history(),
            Spot::Chat(id) => self.resume(&id),
            Spot::Forget(id) => self.forget(&id),
            Spot::Pick(at) => {
                if self.desk.pick(at) {
                    return self.submit(false);
                }
            }
            Spot::Kill(id) => {
                if let Some(session) = self.open() {
                    self.ask(KILL, &json!({ "sessionId": session, "id": id }));
                }
            }
            Spot::Port(port) => (self.start.open)(&format!("http://localhost:{port}/")),
            // The desk's click runs these itself, before it asks here.
            Spot::Queue | Spot::Panel => {}
        }
        true
    }
}
