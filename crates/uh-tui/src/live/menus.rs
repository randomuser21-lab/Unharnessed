use super::{
    connect, copy, desk, json, pick, providers, typed_query, Act, Connect, Key, KeyCode, KeyEvent,
    KeyModifiers, Mode, Models, Pick, Session, Spot, Stage, KILL,
};

impl Session {
    /// The models' menu opens over the message box, or closes.
    pub(super) fn models(&mut self) {
        let open = matches!(self.desk.ui.pick, Some(Pick::Models(_)));
        let can = self.open().is_some() && !self.chat.models.is_empty();
        self.desk.ui.pick = (!open && can).then(|| Pick::Models(Models::on(&self.chat)));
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

    /// The model at place `at` of the menu becomes the session's; the menu closes.
    pub(super) fn choose(&mut self, at: usize) {
        let Some(Pick::Models(models)) = &self.desk.ui.pick else {
            return;
        };
        let value = (models.shown(&self.chat).get(at)).map(|model| model.value.clone());
        self.desk.ui.pick = None;
        if let Some(value) = value.filter(|value| Some(value) != self.chat.chosen.as_ref()) {
            self.set("model", &value);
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
                    KeyCode::Char('p') if ctrl => self.desk.ui.pick = None,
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

    /// The providers' screen opens, on what the agent now says of them.
    pub(super) fn connect(&mut self) {
        if self.stage == Stage::Over {
            return;
        }
        self.desk.ui.connect = Some(Connect::default());
        self.ask(providers::LIST, &json!({}));
    }

    /// The providers' screen gives the conversation its place back.
    pub(super) fn leave(&mut self) {
        self.desk.ui.connect = None;
        self.desk.ui.over = None;
    }

    /// The providers' screen follows what the agent said of them.
    pub(super) fn follow(&mut self) {
        if let Some(connect) = &mut self.desk.ui.connect {
            connect.follow(&self.chat.providers);
        }
    }

    /// A step back on the providers' screen: out of a sign-in (it stops, or
    /// its failure is left), else out of the open form, else the filter
    /// empties, else the conversation comes back. `whole`: straight back to
    /// the conversation from the list.
    pub(super) fn back(&mut self, whole: bool) {
        if let Some(sign_in) = &self.chat.providers.sign_in {
            if sign_in.error.is_some() {
                self.chat.providers.dismiss();
                self.follow();
            } else {
                self.notify(providers::LOGIN_CANCEL, &json!({}));
            }
            return;
        }
        let Some(connect) = &mut self.desk.ui.connect else {
            return;
        };
        if whole {
            self.leave();
        } else if connect.form.is_some() {
            connect.close();
        } else if !connect.query.is_empty() {
            connect.query.take();
        } else {
            self.leave();
        }
    }

    /// A key on the providers' screen; answers whether the session goes on.
    /// The arrows choose a row, Enter opens it or presses the form's
    /// button, Tab goes round the buttons, Esc steps back; what is typed
    /// goes to the open field, else filters the rows.
    pub(super) fn page_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let page = self.desk.page();
        let providers = &self.chat.providers;
        let Some(connect) = &mut self.desk.ui.connect else {
            return true;
        };
        match key.code {
            KeyCode::Char('q') if ctrl => return false,
            KeyCode::Char('c') if ctrl => {
                match connect.field(providers).filter(|field| !field.is_empty()) {
                    Some(field) => {
                        field.take();
                    }
                    None => self.back(false),
                }
            }
            KeyCode::Esc => self.back(false),
            KeyCode::Enter => self.enter(),
            KeyCode::Tab => connect.tab(1, providers),
            KeyCode::BackTab => connect.tab(-1, providers),
            KeyCode::Up => connect.step(-1, providers),
            KeyCode::Down => connect.step(1, providers),
            KeyCode::PageUp => self.desk.scroll(-page),
            KeyCode::PageDown => self.desk.scroll(page),
            _ => {
                // An unbound key edits nothing: it must not reset the view.
                let filters = connect.form.is_none() && providers.sign_in.is_none();
                if connect
                    .target(providers)
                    .is_some_and(|field| desk::edit(field, key, false))
                    && filters
                {
                    connect.filtered();
                }
            }
        }
        true
    }

    /// Enter on the providers' screen: the button it is on; on the list,
    /// the chosen row, or the first of those the filter leaves.
    pub(super) fn enter(&mut self) {
        let providers = &self.chat.providers;
        let Some(connect) = &self.desk.ui.connect else {
            return;
        };
        let acts = connect::acts(providers, connect);
        if let Some(act) = acts.get(connect.focus.min(acts.len().saturating_sub(1))) {
            return self.act(*act);
        }
        let Some(list) = &providers.list else {
            return;
        };
        let query = connect.query.text();
        let first = (!query.trim().is_empty())
            .then(|| connect::groups(list, query).into_iter().next())
            .flatten()
            .and_then(|group| group.rows.first().map(|row| row.key.clone()));
        if let Some(key) = connect.chosen.clone().or(first) {
            self.activate(key);
        }
    }

    /// A row of the list opens: on its key, on the question before a
    /// sign-in that replaces a credential, or straight on its sign-in.
    /// Open already, it closes.
    pub(super) fn activate(&mut self, key: Key) {
        let providers = &self.chat.providers;
        let (Some(row), Some(connect)) = (providers.row(&key), &mut self.desk.ui.connect) else {
            return;
        };
        let open = (connect.form.as_ref()).is_some_and(|form| form.row == key);
        if open {
            connect.close();
        } else if row.local.is_some() {
            connect.open(key, Mode::Leave, providers);
        } else if !row.browser {
            connect.open(key, Mode::Key, providers);
        } else if row.connected || providers.other(&key).is_some() {
            connect.open(key, Mode::SignIn, providers);
        } else {
            connect.chosen = Some(key.clone());
            self.sign_in(&key.id);
        }
    }

    /// A browser sign-in starts, unless one is under way.
    pub(super) fn sign_in(&mut self, provider: &str) {
        if self.chat.providers.signing_in() {
            return;
        }
        if let Some(connect) = &mut self.desk.ui.connect {
            connect.close();
        }
        self.ask(providers::LOGIN, &json!({ "providerId": provider }));
    }

    /// A button of the providers' screen.
    pub(super) fn act(&mut self, act: Act) {
        let providers = &self.chat.providers;
        let Some(connect) = &mut self.desk.ui.connect else {
            return;
        };
        let sign_in = providers.sign_in.as_ref();
        match act {
            Act::Cancel => connect.close(),
            Act::Leave => {
                if let Some(form) = &mut connect.form {
                    form.mode = Mode::Leave;
                    form.tried = false;
                }
                connect.focus = 0;
            }
            Act::Save | Act::Remove | Act::SignIn => {
                let Some(form) = &mut connect.form else {
                    return;
                };
                let id = form.row.id.clone();
                if act == Act::SignIn {
                    return self.sign_in(&id);
                }
                let key = form.field.text().trim().to_string();
                if providers.busy || (act == Act::Save && key.is_empty()) {
                    return;
                }
                form.tried = true;
                let local = (providers.row(&form.row)).is_some_and(|row| row.local.is_some());
                match (act, local) {
                    (Act::Save, _) => self.ask(
                        providers::SET_API_KEY,
                        &json!({ "providerId": id, "apiKey": key }),
                    ),
                    (_, true) => self.ask(providers::LOCAL_REMOVE, &json!({ "providerId": id })),
                    (_, false) => self.ask(providers::LOGOUT, &json!({ "providerId": id })),
                };
            }
            Act::Open | Act::Copy => {
                let Some(sign_in) = sign_in else {
                    return;
                };
                // The code goes with the page it is entered on.
                let text = match (connect::code(sign_in), act) {
                    (Some(code), _) => Some(code),
                    (None, Act::Copy) => sign_in.url.as_deref(),
                    (None, _) => None,
                };
                if let Some(text) = text {
                    copy(text);
                    connect.copied = Some(self.desk.ui.wall);
                }
                if act == Act::Open {
                    self.ask(providers::LOGIN_OPEN, &json!({}));
                }
            }
            Act::Other => {
                connect.other = true;
                let acts = connect::acts(providers, connect);
                connect.focus = (acts.iter())
                    .position(|act| *act == Act::Continue)
                    .unwrap_or(0);
            }
            Act::Continue => {
                let Some(prompt) = sign_in.and_then(|sign_in| connect::asking(sign_in, connect))
                else {
                    return;
                };
                let value = connect.answer.text().trim().to_string();
                if value.is_empty() && !prompt.allow_empty {
                    return;
                }
                let answer =
                    json!({ "promptId": prompt.id, "answer": { "kind": "text", "value": value } });
                self.ask(providers::LOGIN_ANSWER, &answer);
                self.follow();
            }
            Act::Stop => {
                if providers.signing_in() {
                    self.notify(providers::LOGIN_CANCEL, &json!({}));
                }
            }
            Act::Retry => {
                let Some(provider) = sign_in.map(|sign_in| sign_in.provider.clone()) else {
                    return;
                };
                self.chat.providers.dismiss();
                self.sign_in(&provider);
            }
            Act::Close => {
                self.chat.providers.dismiss();
                self.follow();
            }
        }
    }

    /// A click on what acts: a row or a button of a screen, what leads to
    /// one, a row of a menu. Answers whether the session goes on: a click
    /// on `/quit` leaves.
    pub(super) fn spot(&mut self, spot: Spot) -> bool {
        match spot {
            Spot::Connect => self.connect(),
            Spot::Back if self.desk.ui.connect.is_some() => self.back(true),
            Spot::Back => self.desk.ui.history = None,
            Spot::Detach(at) => {
                let images = &mut self.desk.ui.images;
                if at < images.len() {
                    images.remove(at);
                }
            }
            Spot::Keep => {
                self.desk.keep();
            }
            Spot::Queue => self.desk.ui.toggle_queue(),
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
            Spot::Row(key) => self.activate(key),
            Spot::Leave(key) => {
                let providers = &self.chat.providers;
                let Some(connect) = &mut self.desk.ui.connect else {
                    return true;
                };
                let open = (connect.form.as_ref())
                    .is_some_and(|form| form.row == key && form.mode == Mode::Leave);
                if open {
                    connect.close();
                } else {
                    connect.open(key, Mode::Leave, providers);
                }
            }
            Spot::Do(act) => self.act(act),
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
            // The desk opens and closes the panel itself.
            Spot::Panel => self.desk.toggle_panel(),
            Spot::Play => self.resume_goal(),
            Spot::EndGoal => self.end_goal(),
        }
        true
    }
}
