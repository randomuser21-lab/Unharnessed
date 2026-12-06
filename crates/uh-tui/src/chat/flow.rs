use super::{
    clean, history, image, message, providers, why, without_links, Asked, Chat, Kind, Message,
    Tone, Turn, TurnState, Value, KILL, LONG_AGO, QUIET, REWIND, STEER, UNNAMED,
};

impl Chat {
    /// A frame the client sent at `now`.
    pub(crate) fn sent(&mut self, now: f64, frame: &Value) {
        let method = frame.get("method").and_then(Value::as_str);
        let Some(id) = frame.get("id").and_then(Value::as_i64) else {
            // A turn the agent started answers no request: stopped, it ends here.
            if let (Some("session/cancel"), Some(live)) = (method, self.live) {
                if Some(live) != self.sent_turn {
                    self.end(now, live, TurnState::Cancelled);
                }
            }
            return;
        };
        let params = frame.get("params");
        let said = |key: &str| {
            params
                .and_then(|params| params.get(key))
                .and_then(Value::as_str)
        };
        match method {
            // A new agent: its conversation starts from nothing.
            Some("initialize") => *self = Chat::default(),
            Some("session/set_config_option") => {
                let before = self.set();
                match (said("configId"), said("value")) {
                    (Some("model"), Some(value)) => self.choose(value),
                    (Some("thought_level"), Some(level)) => self.effort = Some(clean(level)),
                    _ => {}
                }
                self.asked.insert(id, Asked::Option(Box::new(before)));
            }
            // The one that looks for the conversation the agent holds names no folder.
            Some("session/list") if said("cwd").is_some() => {
                self.asked.insert(id, Asked::History);
            }
            Some(history::DELETE) => {
                if let Some(session) = said("sessionId") {
                    self.asked.insert(id, Asked::Forget(session.to_string()));
                }
            }
            Some(method @ ("session/new" | "session/load")) => {
                // A loaded session's turns come before its answer.
                self.loading = method == "session/load";
                self.asked.insert(id, Asked::Session);
            }
            Some(STEER) => {
                self.steering.push((id, message(params)));
                self.asked.insert(id, Asked::Steer);
            }
            Some("session/prompt") => {
                let quiet = frame.pointer(QUIET) == Some(&Value::Bool(true));
                let side = params
                    .and_then(|params| params.pointer("/_meta/unharnessedTui/side"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.prompted(now, id, quiet, side, params);
            }
            Some("_unharnessed/kernel/tail") => {
                if let Some(command) = params
                    .and_then(|params| params.get("id"))
                    .and_then(Value::as_str)
                {
                    self.asked.insert(id, Asked::Tail(command.to_string()));
                }
            }
            Some(KILL) => {
                if let Some(command) = said("id") {
                    self.kernel.stop(now, command);
                    self.asked.insert(id, Asked::Kill(command.to_string()));
                }
            }
            Some("_unharnessed/kernel/preview") => {
                if let Some(name) = params
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                {
                    self.asked.insert(id, Asked::Preview(clean(name)));
                }
            }
            Some(REWIND) => {
                // The turn the screen named; a recording names it by where it goes back to.
                let to = said("to");
                let found = || (self.turns.iter()).position(|turn| turn.rewind.as_deref() == to);
                if let Some(turn) = self.cut.take().or_else(found) {
                    self.asked.insert(id, Asked::Rewind(turn));
                }
            }
            Some(method) => self.other(id, method, params.unwrap_or(&Value::Null)),
            None => {}
        }
    }

    /// Our prompt, sent at `now` as request `id`: its turn starts. `quiet`:
    /// the user did not write it, and it shows no message.
    pub(super) fn prompted(
        &mut self,
        now: f64,
        id: i64,
        quiet: bool,
        side: bool,
        params: Option<&Value>,
    ) {
        let Message { text, images } = message(params);
        self.turns.push(Turn {
            prompt: (!quiet).then_some(text),
            images,
            rewind: None,
            wake: None,
            state: TurnState::Running,
            items: Vec::new(),
            at: now,
            began: now,
            ended: None,
            side,
            replayed: false,
        });
        let turn = self.turns.len() - 1;
        self.sent_turn = Some(turn);
        self.asked.insert(id, Asked::Prompt(turn));
    }

    /// A request about the settings, or about the providers.
    pub(super) fn other(&mut self, id: i64, method: &str, params: &Value) {
        if self.settings.sent(id, method, params) {
            return;
        }
        self.providers.sent(id, method, params);
        // A sign-in to an MCP server (`mcp:<id>`) goes by the server's name.
        let sign_in = (self.providers.sign_in.as_mut()).filter(|_| method == providers::LOGIN);
        if let Some(sign_in) = sign_in {
            if let Some(id) = sign_in.provider.strip_prefix("mcp:") {
                let server = self.settings.server(id);
                sign_in.name = server.map_or_else(|| clean(id), |server| server.label.clone());
            }
        }
    }

    /// The answer to `session/new` or `session/load`: the session, the
    /// conversation it writes to, its options.
    pub(super) fn opened(&mut self, now: f64, frame: &Value) {
        self.loading = false;
        let Some(result) = frame.get("result") else {
            let why = why(frame, "it did not say why");
            let text = format!("The session could not open: {why}");
            self.line(now, vec![(Tone::Error, text)]);
            return;
        };
        self.session = result
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let saved = |key: &str| {
            result
                .pointer(&format!("/_meta/unharnessed/saved/{key}"))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        self.saved = saved("sessionId").zip(saved("path"));
        if let Some(options) = result.get("configOptions") {
            self.options(options);
        }
    }

    /// A block of a replayed prompt: its text, or one of its images.
    pub(super) fn replayed(&mut self, turn: usize, update: &Value) {
        let Some(turn) = self.turns.get_mut(turn) else {
            return;
        };
        if let Some(image) = (update.get("content")).and_then(|block| image(block, UNNAMED)) {
            // A message of images alone is one all the same.
            turn.prompt.get_or_insert_with(String::new);
            turn.images.push(image);
        }
        if let Some(text) = update.pointer("/content/text").and_then(Value::as_str) {
            // As it was written: the links of its mentions are the agent's.
            let text = clean(without_links(text));
            match &mut turn.prompt {
                Some(prompt) if !prompt.is_empty() => {
                    prompt.push('\n');
                    prompt.push_str(&text);
                }
                _ => turn.prompt = Some(text),
            }
        }
    }

    /// A frame the agent sent at `now`.
    pub(crate) fn received(&mut self, now: f64, frame: &Value) {
        let params = frame.get("params").unwrap_or(&Value::Null);
        match frame.get("method").and_then(Value::as_str) {
            Some("session/update") => {
                if let Some(update) = params.get("update") {
                    self.update(now, update);
                }
            }
            Some("_unharnessed/kernel/changed") => {
                // The variables a restored kernel came back with were there before.
                let listed = params.get("variables").is_some();
                let at = if listed && std::mem::take(&mut self.restored) {
                    now - LONG_AGO
                } else {
                    now
                };
                self.kernel.changed(at, params);
            }
            Some("_unharnessed/kernel/restored") => {
                let restored = params.get("restored").and_then(Value::as_bool) == Some(true);
                self.restored = restored;
                // It lands now, also in a conversation coming back.
                self.lines(now, vec![Kind::Kernel { restored }]);
            }
            Some(providers::LOGIN_UPDATE) => self.providers.update(params),
            Some(_) => {}
            None => self.answered(now, frame),
        }
    }
}
