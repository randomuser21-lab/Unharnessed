use super::{
    json, pick, providers, typed_query, KeyCode, KeyEvent, KeyModifiers, Models, Pick, Session,
    Spot, KILL,
};

impl Session {
    /// The models' menu opens over the message box, or closes.
    pub(super) fn models(&mut self) {
        let open = matches!(self.desk.ui.pick, Some(Pick::Models(_)));
        let can = self.open().is_some() && !self.chat.models.is_empty();
        self.desk.ui.pick = (!open && can).then(|| Pick::Models(Models::on(&self.chat)));
        // The catalog is re-read as the menu opens, and the menu follows the
        // answer: a `models.toml` edited by hand — the only way to add a key or
        // a local model — is seen here, not only on the next conversation.
        if !open && can {
            self.ask(providers::RELOAD, &json!({}));
        }
    }

    /// The reasoning effort's menu opens over the message box, or closes:
    /// a model with one level has nothing to choose.
    pub(super) fn effort(&mut self) {
        let open = matches!(self.desk.ui.pick, Some(Pick::Effort));
        let can = self.open().is_some() && self.chat.efforts.len() > 1;
        self.desk.ui.pick = (!open && can).then_some(Pick::Effort);
        // Opening, its track fills from nothing.
        if self.desk.ui.pick.is_some() {
            self.desk.ui.slid = Some((self.desk.ui.wall, None));
        }
    }

    /// An option of the session is set: the agent answers what they all are then.
    pub(super) fn set(&mut self, option: &str, value: &str) {
        if let Some(session) = self.open() {
            let params = json!({ "sessionId": session, "configId": option, "value": value });
            self.ask("session/set_config_option", &params);
        }
    }

    /// The model at place `at` of the menu becomes the session's, or is
    /// written to the setting the menu was opened for; the menu closes.
    pub(super) fn choose(&mut self, at: usize) {
        let Some(pick) = self.desk.ui.pick.take() else {
            return;
        };
        let models = match &pick {
            Pick::Models(models) | Pick::Setting { models, .. } => models,
            Pick::Effort => return,
        };
        let model = (models.shown(&self.chat).get(at)).map(|model| (*model).clone());
        match pick {
            Pick::Models(_) => {
                let value = model.map(|model| model.value);
                if let Some(value) = value.filter(|value| Some(value) != self.chat.chosen.as_ref())
                {
                    self.set("model", &value);
                }
            }
            // A setting names a model as `provider/model-id`, not as the
            // option's JSON pair: written as the pair, the agent would take
            // it (it checks that a model reference is not empty) and never
            // load it.
            Pick::Setting { key, .. } => {
                if let Some(model) = model {
                    self.write(&key, &json!(crate::models::reference(&model)));
                }
            }
            Pick::Effort => {}
        }
    }

    /// The reasoning effort goes to the level at place `at` of the model's.
    pub(super) fn level(&mut self, at: usize) {
        let level = self.chat.efforts.get(at).cloned();
        if let Some(level) = level.filter(|level| Some(level) != self.chat.effort.as_ref()) {
            let from = (self.chat.effort.as_ref())
                .and_then(|current| self.chat.efforts.iter().position(|level| level == current));
            self.desk.ui.slid = Some((self.desk.ui.wall, from));
            self.set("thought_level", &level);
        }
    }

    /// A key while a menu is open over the message box; answers whether
    /// the session goes on. On the models: the arrows choose one, Enter
    /// picks it, what is typed searches them. On the effort: the arrows
    /// set it. Esc closes the menu.
    pub(super) fn pick_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let efforts = self.chat.efforts.len();
        let level = (self.chat.effort.as_ref())
            .and_then(|current| self.chat.efforts.iter().position(|level| level == current));
        let Some(pick) = &mut self.desk.ui.pick else {
            return true;
        };
        match (pick, key.code) {
            (_, KeyCode::Char('q')) if ctrl => return false,
            (_, KeyCode::Esc) => self.desk.ui.pick = None,
            (Pick::Models(models) | Pick::Setting { models, .. }, code) => {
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
                    KeyCode::Enter => {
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
                        if typed_query(&mut models.query, key) {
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
                    (None, KeyCode::Enter) => self.desk.ui.pick = None,
                    (None, KeyCode::Char('c' | 't')) if ctrl => self.desk.ui.pick = None,
                    // What is typed is for the message: the menu closes on it.
                    (None, KeyCode::Char(_)) if !ctrl => {
                        self.desk.ui.pick = None;
                        return self.key(key);
                    }
                    _ => {}
                }
            }
        }
        true
    }

    /// A click on what acts: what leads to a screen, a row of a menu.
    /// Answers whether the session goes on: a click on `/quit` leaves.
    pub(super) fn spot(&mut self, spot: Spot) -> bool {
        match spot {
            Spot::Back => {
                (
                    self.desk.ui.history,
                    self.desk.ui.sheet,
                    self.desk.ui.skills,
                ) = (None, None, None);
            }
            Spot::Setting(key) => {
                self.act(&key);
            }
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
                let ui = &mut self.desk.ui;
                ui.waiting
                    .retain(|waiting| waiting.id != id || waiting.held);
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
