use uh_types::acp::types::JsonRpcError;

use super::{
    chat, files, history, json, mention, providers, settings, slash, Arc, Attached, Came, Duration,
    Message, Path, PathBuf, Paths, Session, Stage, Value, REWIND, STEER, TAIL_LINES, UNNAMED,
};

impl Session {
    pub(super) fn frame(&mut self, frame: &Value) {
        let now = self.now();
        let answers = frame.get("id").and_then(Value::as_i64);
        match self.stage {
            Stage::Starting(id) if answers == Some(id) => {
                if let Some(error) = frame.get("error") {
                    // The error member is the contract's; a frame whose error it
                    // cannot read is a refusal that did not say why.
                    let message = (serde_json::from_value::<JsonRpcError>(error.clone()).ok())
                        .map(|error| error.message);
                    let why = format!(
                        "The agent refused to start: {}",
                        message.as_deref().unwrap_or("it did not say why")
                    );
                    self.chat.stopped(now, &why, &[]);
                    self.stage = Stage::Over;
                    return;
                }
                self.ask(providers::LIST, &json!({}));
                // What this agent started with, and how it takes images.
                self.read_settings();
                if self.start.resumes {
                    // Whatever folder it was started in: a file given by its path may be from another.
                    let id = self.ask("session/list", &json!({}));
                    // What it asks: which conversation the agent holds — not
                    // the folder's saved ones, whatever the request carries.
                    self.chat.holding(id);
                    self.stage = Stage::Finding(id);
                } else {
                    self.open_session(None);
                }
            }
            Stage::Finding(id) if answers == Some(id) => {
                // The conversation the agent holds, once something was asked in it:
                // the same rows the conversations' screen reads.
                let held = (frame.get("result").map_or_default(history::rows))
                    .into_iter()
                    .find(|row| (row.meta.as_ref()).is_some_and(|meta| meta.unharnessed.current))
                    .map(|row| row.session_id);
                self.open_session(held.as_deref());
            }
            _ => {
                // A `session/new` or `session/load` the agent refused leaves no session
                // to write to: the conversation is over, as an agent that would not start.
                if let Stage::Opening(id) = self.stage {
                    if answers == Some(id) {
                        if let Some(error) = frame.get("error") {
                            let message = (serde_json::from_value::<JsonRpcError>(error.clone())
                                .ok())
                            .map(|error| error.message);
                            let why = format!(
                                "The session could not open: {}",
                                message.as_deref().unwrap_or("it did not say why")
                            );
                            self.chat.stopped(now, &why, &[]);
                            self.stage = Stage::Over;
                            return;
                        }
                    }
                }
                self.chat.received(now, frame);
                // A write the screen made was taken: what the agent now has
                // is read from it, not from what the screen hoped.
                if self.chat.settings.takes_reread() {
                    self.read_settings();
                }
                self.offer();
                self.rewound(now);
                if matches!(self.stage, Stage::Opening(_)) {
                    if let Some(session) = self.chat.session.as_deref() {
                        self.stage = Stage::Open;
                        tracing::info!(event = "tui_attach", acp_session_id = session);
                    }
                    if std::mem::take(&mut self.owed) {
                        self.relist();
                    }
                    // The messages of a conversation that came back are there to bring back.
                    for turn in &self.chat.turns {
                        self.desk
                            .ui
                            .past
                            .keep(turn.prompt.as_deref().unwrap_or_default());
                    }
                }
                // What the turn did not take goes first of what waits.
                let untaken = self.chat.returned();
                self.desk.ui.wait_first(untaken);
            }
        }
    }

    /// The agent went back to before an earlier message, or refused to:
    /// the message that takes its place goes, or shows with why it did not.
    pub(super) fn rewound(&mut self, now: f64) {
        let Some(rewound) = self.chat.rewound.take() else {
            return;
        };
        let Some(edit) = self.edit.take() else {
            return;
        };
        match (rewound, self.open().map(ToOwned::to_owned)) {
            (Ok(turn), Some(session)) => {
                self.desk.forget_from(turn);
                self.prompt(&session, &edit.message);
            }
            (Ok(_), None) => {}
            (Err(why), _) => self.chat.unsent(now, edit.message, &why),
        }
    }

    /// The agent's effective settings are asked for: the image handling reads
    /// them.
    pub(super) fn read_settings(&mut self) {
        self.ask(settings::GET, &json!({}));
    }

    /// The skills the agent resolves are asked for: the skills screen shows
    /// them, and every toggle answers with them again.
    pub(super) fn read_skills(&mut self) {
        self.ask(crate::skills::LIST, &json!({}));
    }

    /// The `/` menu offers what the agent now lists, and the screen's own:
    /// a new agent lists its commands again.
    pub(super) fn offer(&mut self) {
        if Arc::ptr_eq(&self.commands, &self.chat.commands) {
            return;
        }
        self.commands = Arc::clone(&self.chat.commands);
        self.desk.ui.commands = Arc::new(slash::with_own(&self.commands));
        self.desk.suggest();
    }

    /// The session's folder is listed again, for the `@` menu and the
    /// mentions it marks: from a thread, a large folder takes a moment — the
    /// walk, and the ranking read off it both.
    pub(super) fn list(&mut self) {
        if std::mem::replace(&mut self.reading.folder, true) {
            return;
        }
        let (folder, tell) = (PathBuf::from(&self.start.cwd), self.tell.clone());
        std::thread::spawn(move || {
            let files = Paths::of(files::list(&folder));
            let _ = tell.send(Came::Files(Arc::new(files)));
        });
    }

    /// The folder's files, as just listed.
    pub(super) fn listed(&mut self, files: Arc<Paths>) {
        self.reading.folder = false;
        let ui = &mut self.desk.ui;
        // The same folder listed again keeps the listing it has: its ranking,
        // and the menu's place in it, are still good.
        if !ui.files.as_ref().is_some_and(|known| known.same_as(&files)) {
            ui.files = Some(files);
            ui.listed += 1;
        }
        self.desk.suggest();
    }

    /// The agent's output closed: it ended. Answers whether the session
    /// goes on: an agent that ended before any session opened leaves
    /// nothing to show but why, which the terminal keeps better.
    pub(super) fn closed(&mut self) -> bool {
        let Some(agent) = self.agent.take() else {
            return true;
        };
        let how = match agent.stop(Duration::from_secs(2)) {
            Some(status) => match status.code() {
                Some(code) => format!("The agent stopped (exit code {code})."),
                None => "The agent stopped (killed by a signal).".to_string(),
            },
            None => "The agent stopped.".to_string(),
        };
        let said = std::mem::take(&mut self.said);
        // The launch's own agent: one started since leaves the screen to say why.
        if !matches!(self.stage, Stage::Open | Stage::Over) && self.run == 1 {
            self.failed = Some(if said.is_empty() { vec![how] } else { said });
            return false;
        }
        self.stage = Stage::Over;
        let now = self.now();
        self.chat.stopped(now, &how, &said);
        self.unqueue();
        self.desk.ui.over = None;
        true
    }

    /// What goes by itself once the agent can take it: the launch's
    /// message, the messages that waited, what the panel shows.
    pub(super) fn tick(&mut self) {
        let now = self.now();
        self.chat.tick(now);
        let idle = self.open().is_some() && !self.chat.busy() && self.edit.is_none();
        self.desk.ui.editable = idle;
        let Some(session) = self.open().map(ToOwned::to_owned) else {
            return;
        };
        let ui = &mut self.desk.ui;
        // Once none waits, the next ones open on the message box, and go by themselves.
        if ui.waiting.is_empty() && ui.rushed.is_empty() && self.chat.steering().next().is_none() {
            (ui.queue.shut, ui.queue.paused) = (false, false);
        }
        if let Some(edit) = &mut self.edit {
            // Nothing else goes before the message that takes an earlier
            // one's place: the agent goes back first, once nothing runs.
            if !edit.asked && !self.chat.busy() {
                edit.asked = true;
                let (turn, to) = (edit.turn, edit.to.clone());
                self.chat.rewinding(turn);
                self.ask(REWIND, &json!({ "sessionId": session, "to": to }));
            }
        } else if !self.chat.busy() {
            // Nothing runs: a side question that waited while the agent
            // worked goes first, unless the line is paused (the turn was
            // stopped: nothing goes by itself then). Then what was for
            // the turn, as a prompt; then the first that waits, unless
            // it is being changed.
            let queued_side = (!ui.queue.paused)
                .then(|| self.pending_side.take())
                .flatten();
            if let Some(question) = queued_side {
                self.send_side(&session, &question);
            } else if let Some(text) = self.start.first.take() {
                let images = std::mem::take(&mut self.start.images);
                let images = images.into_iter().map(|image| Attached {
                    name: UNNAMED.to_string(),
                    mime: image.mime,
                    data: image.data.into(),
                });
                let first = Message {
                    text,
                    images: images.collect(),
                };
                self.prompt(&session, &first);
            } else if !ui.rushed.is_empty() {
                let next = ui.rushed.remove(0);
                self.prompt(&session, &next);
            } else if !ui.queue.paused && ui.waiting.first().is_some_and(|waiting| !waiting.held) {
                let next = ui.waiting.remove(0).message;
                self.prompt(&session, &next);
            }
        } else if let Some(turn) = self.chat.joinable() {
            // Into the running turn, once the agent said it started: it
            // reads them before its next step.
            for message in std::mem::take(&mut ui.rushed) {
                let mut params = self.blocks(&message);
                params["sessionId"] = json!(session);
                params["turn"] = json!(turn);
                self.ask(STEER, &params);
            }
        }
        let (names, commands) = self.chat.wanted(now, &self.desk.ui.folds);
        for name in names {
            self.ask(
                "_unharnessed/kernel/preview",
                &json!({ "sessionId": session, "name": name }),
            );
        }
        for id in commands {
            self.ask(
                "_unharnessed/kernel/tail",
                &json!({ "sessionId": session, "id": id, "lines": TAIL_LINES }),
            );
        }
    }

    /// What goes to the agent for a message, as a request's parameters:
    /// its blocks (its text, a command under the name the agent knows it
    /// by; a link for each of its `@` mentions that names something in the
    /// folder; its images) and, beside them, its images' names.
    pub(super) fn blocks(&self, message: &Message) -> Value {
        let text = &slash::sent(&message.text, &self.desk.ui.commands);
        let mut blocks = vec![json!({ "type": "text", "text": text })];
        let links = mention::links(Path::new(&self.start.cwd), text);
        blocks.extend(
            (links.iter())
                .map(|(uri, name)| json!({ "type": "resource_link", "uri": uri, "name": name })),
        );
        blocks.extend(
            message.images.iter().map(
                |image| json!({ "type": "image", "mimeType": image.mime, "data": &*image.data }),
            ),
        );
        let mut params = json!({ "prompt": blocks });
        if !message.images.is_empty() {
            params["_meta"] = chat::named(&message.images);
        }
        params
    }

    /// Send a side question (`/btw`): the agent answers it without adding it to
    /// the session. The request is marked so the turn leaves no row in the log.
    pub(super) fn side(&mut self, session: &str, question: &str) {
        self.ask_prompt(
            &json!({
                "sessionId": session,
                "prompt": [{ "type": "text", "text": question }],
                "_meta": { "unharnessedTui": { "side": true } },
            }),
            true,
        );
        // The conversation follows what comes.
        self.desk.ui.top = None;
    }

    pub(super) fn prompt(&mut self, session: &str, message: &Message) {
        let mut params = self.blocks(message);
        params["sessionId"] = json!(session);
        self.ask_prompt(&params, false);
        // The conversation follows what comes.
        self.desk.ui.top = None;
    }

    /// Sends a prompt, stating with its id whether it is a side question: the
    /// frame says it too (the agent reads that), but the screen keeps the
    /// meaning it gave the request, so nothing is read back out of the frame.
    fn ask_prompt(&mut self, params: &Value, side: bool) -> i64 {
        self.asked += 1;
        let id = self.asked;
        if side {
            self.chat.siding(id);
        }
        let frame =
            json!({ "jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params });
        self.out(&frame);
        id
    }
}
