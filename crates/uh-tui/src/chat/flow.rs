use uh_types::acp::config_options::SessionConfigOption;
use uh_types::acp::meta::UnharnessedSavedMeta;
use uh_types::acp::types::{SetConfigOptionParams, TextBlock};

use super::wire;
use super::{
    clean, history, image, message, why, without_links, Asked, Chat, Kind, Message, Tone, Turn,
    TurnState, Value, KILL, LONG_AGO, REWIND, STEER, UNNAMED,
};

impl Chat {
    // The two requests that ask `session/list` mean different things, and the
    // method alone cannot say which: the caller that makes the request says it
    // here, with the id the request was given, so the answer is routed by this
    // record — never by the presence of a field in the request.

    /// The launch's `session/list`: which conversation the agent holds.
    pub(crate) fn holding(&mut self, id: i64) {
        self.asked.insert(id, Asked::Held);
    }

    /// The history screen's `session/list`: the folder's saved conversations.
    pub(crate) fn listing(&mut self, id: i64) {
        // A new read is on: what the last one said no longer stands.
        self.history_error = None;
        self.asked.insert(id, Asked::History);
    }

    /// The prompt being sent is a side question (`/btw`): it leaves no row in
    /// the log. The frame carries that for the agent to read; the screen keeps
    /// its own reason here, and `sent` takes it from here.
    pub(crate) fn siding(&mut self, id: i64) {
        self.asked.insert(id, Asked::Side);
    }

    /// A frame the client sent at `now`.
    pub(crate) fn sent(&mut self, now: f64, frame: &Value) {
        let method = wire::field(frame, "method");
        let Some(id) = frame.get("id").and_then(Value::as_i64) else {
            // A turn the agent started answers no request: stopped, it ends here.
            if method == Some(wire::SESSION_CANCEL) {
                if let Some(live) = self.live.filter(|live| Some(*live) != self.sent_turn) {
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
            Some(wire::SET_CONFIG_OPTION) => {
                let set = SetConfigOptionParams::parse(params.unwrap_or(&Value::Null));
                let before = self.set();
                match (set.config_id.as_str(), set.value.as_str()) {
                    (wire::OPTION_MODEL, Some(value)) => self.choose(value),
                    (wire::OPTION_THOUGHT_LEVEL, Some(level)) => self.effort = Some(clean(level)),
                    _ => {}
                }
                self.asked.insert(id, Asked::Option(Box::new(before)));
            }
            Some(history::DELETE) => {
                if let Some(session) = said("sessionId") {
                    self.asked.insert(id, Asked::Forget(session.to_string()));
                }
            }
            Some(method @ (wire::SESSION_NEW | wire::SESSION_LOAD)) => {
                // A conversation begins here, on the frame that opens one, and
                // not on the handshake that said hello: what the screen held of
                // another one goes before the turns a loaded session replays
                // (which come before its answer, and must start from nothing).
                self.anew();
                self.loading = method == wire::SESSION_LOAD;
                self.asked.insert(id, Asked::Session);
            }
            Some(STEER) => {
                self.steering.push((id, message(params)));
                self.asked.insert(id, Asked::Steer);
            }
            Some(wire::SESSION_PROMPT) => {
                // A side question said so when it was sent (`Chat::siding`):
                // the frame's `_meta` is what the agent reads, not the screen.
                let side = matches!(self.asked.remove(&id), Some(Asked::Side));
                self.prompted(now, id, side, params);
            }
            Some(wire::KERNEL_TAIL) => {
                if let Some(command) = params.and_then(|params| wire::field(params, "id")) {
                    self.asked.insert(id, Asked::Tail(command.to_string()));
                }
            }
            Some(KILL) => {
                if let Some(command) = said("id") {
                    self.kernel.stop(now, command);
                    self.asked.insert(id, Asked::Kill(command.to_string()));
                }
            }
            Some(wire::KERNEL_PREVIEW) => {
                if let Some(name) = params.and_then(|params| wire::field(params, "name")) {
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
            // Two frames the screen records nothing for. `initialize` says who
            // the client is and nothing of the conversation: a conversation is
            // reset where one begins (`anew`, and `Session::begin` for a fresh
            // agent), so a handshake sent again — a reconnect, a reload — no
            // longer wipes what the agent still holds. And `session/list` asks
            // two things — which conversation the agent holds (the launch's) and
            // the folder's saved ones (the history screen) — which its method
            // says no more than its fields do: each caller records what its own
            // request means with the id it was given (`Chat::holding`,
            // `Chat::listing`), and the answer is routed by that record alone.
            Some(wire::INITIALIZE | wire::SESSION_LIST) | None => {}
            Some(method) => self.other(id, method, params.unwrap_or(&Value::Null)),
        }
    }

    /// Our prompt, sent at `now` as request `id`: its turn starts.
    pub(super) fn prompted(&mut self, now: f64, id: i64, side: bool, params: Option<&Value>) {
        let Message { text, images } = message(params);
        let mut turn = Turn::new(now, TurnState::Running);
        turn.prompt = Some(text);
        turn.images = images;
        turn.side = side;
        self.turns.push(turn);
        let turn = self.turns.len() - 1;
        self.sent_turn = Some(turn);
        self.asked.insert(id, Asked::Prompt(turn));
    }

    /// A request about the settings, the skills or the providers.
    pub(super) fn other(&mut self, id: i64, method: &str, params: &Value) {
        if self.settings.sent(id, method, params) {
            return;
        }
        if self.skills.sent(id, method, params) {
            return;
        }
        self.providers.sent(id, method);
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
        self.session = wire::field(result, "sessionId").map(str::to_string);
        self.saved = (wire::raw_meta(result).get("saved"))
            .and_then(|saved| serde_json::from_value::<UnharnessedSavedMeta>(saved.clone()).ok())
            .and_then(|saved| saved.path.map(|path| (saved.session_id, path)));
        let options = result.get("configOptions").and_then(|options| {
            serde_json::from_value::<Vec<SessionConfigOption>>(options.clone()).ok()
        });
        if let Some(options) = options {
            self.options(&options);
        }
    }

    /// A block of a replayed prompt: its text, or one of its images.
    pub(super) fn replayed(&mut self, turn: usize, content: &Value) {
        let Some(turn) = self.turns.get_mut(turn) else {
            return;
        };
        // A prompt block is the user's own JSON (`UserMessageChunk.content` is
        // a raw value in the contract), so it is read as it came.
        let content = Some(content);
        if let Some(image) = content.and_then(|block| image(block, UNNAMED)) {
            // A message of images alone is one all the same.
            turn.prompt.get_or_insert_with(String::new);
            turn.images.push(image);
        }
        let text = content.and_then(|block| {
            serde_json::from_value::<TextBlock>(block.clone())
                .ok()
                .map(|block| block.text)
        });
        if let Some(text) = text {
            // As it was written, links aside: the links of its mentions
            // are the agent's, the rest is the user's own text, kept
            // verbatim for the same reason `message` keeps it.
            let text = without_links(&text).to_string();
            match &mut turn.prompt {
                Some(prompt) if !prompt.is_empty() => {
                    prompt.push('\n');
                    prompt.push_str(&text);
                }
                _ => turn.prompt = Some(text),
            }
        }
        turn.touch();
    }

    /// A frame the agent sent at `now`.
    pub(crate) fn received(&mut self, now: f64, frame: &Value) {
        let params = frame.get("params").unwrap_or(&Value::Null);
        match wire::field(frame, "method") {
            Some(wire::SESSION_UPDATE) => {
                if let Some(update) = params.get("update") {
                    // A frame of a session this screen no longer holds
                    // (stale after `anew` and a new session opened) makes
                    // no turn here: once the held session is known, a
                    // different `sessionId` on the frame is not ours.
                    // Before it is known (a load replaying) all are read.
                    let stale = matches!(
                        (self.session.as_deref(), wire::field(params, "sessionId")),
                        (Some(held), Some(frame)) if held != frame
                    );
                    if !stale {
                        self.update(now, update);
                    }
                }
            }
            Some(wire::KERNEL_CHANGED) => {
                // The variables a restored kernel came back with were there before.
                let listed = params.get("variables").is_some();
                let at = if listed && std::mem::take(&mut self.restored) {
                    now - LONG_AGO
                } else {
                    now
                };
                self.kernel.changed(at, params);
            }
            Some(wire::KERNEL_RESTORED) => {
                let restored = params.get("restored").and_then(Value::as_bool) == Some(true);
                self.restored = restored;
                // It lands now, also in a conversation coming back.
                self.lines(now, vec![Kind::Kernel { restored }]);
            }
            Some(_) => {}
            None => self.answered(now, frame),
        }
    }
}
