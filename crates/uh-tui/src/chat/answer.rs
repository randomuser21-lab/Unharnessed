use uh_types::acp::config_options::{ConfigValue, ModelPair, SessionConfigOption};
use uh_types::acp::types::AcpStopReason;

use super::wire;
use super::{
    clean, history, models, screened, why, Asked, Chat, Item, Kind, Message, Preview, Set, Tone,
    Turn, TurnState, Value, LONG_AGO,
};

impl Chat {
    pub(super) fn answered(&mut self, now: f64, frame: &Value) {
        let Some(id) = frame.get("id").and_then(Value::as_i64) else {
            return;
        };
        let Some(asked) = self.asked.remove(&id) else {
            self.others(now, id, frame);
            return;
        };
        let result = frame.get("result");
        match asked {
            Asked::Session => self.opened(now, frame),
            // Neither fills a screen: the launch's lookup of the conversation
            // the agent holds is the stage machine's (`Stage::Finding`), and a
            // prompt that never went — it always does, `sent` replaces its
            // marker with `Prompt` — started no turn to end.
            Asked::Held | Asked::Side => {}
            Asked::Prompt(turn) => {
                // The answer ends the last turn of the request.
                let turn = self.sent_turn.unwrap_or(turn);
                let state = if frame.get("error").is_some() {
                    TurnState::Failed(why(frame, "The turn failed."))
                } else {
                    let stop =
                        result
                            .and_then(|result| result.get("stopReason"))
                            .and_then(|stop| {
                                serde_json::from_value::<AcpStopReason>(stop.clone()).ok()
                            });
                    match stop {
                        Some(AcpStopReason::Cancelled) => TurnState::Cancelled,
                        _ => TurnState::Done,
                    }
                };
                self.end(now, turn, state);
            }
            Asked::Steer => {
                // Refused: the turn is over, or the message cannot join one.
                let refused = (self.steering.iter()).position(|(request, _)| *request == id);
                if let (Some(_), Some(at)) = (frame.get("error"), refused) {
                    self.back.push(self.steering.remove(at).1);
                }
            }
            Asked::Option(before) => self.set_to(now, frame, *before),
            Asked::History => {
                self.history_error = result
                    .is_none()
                    .then(|| screened(&why(frame, "The conversations could not be listed.")));
                if let Some(result) = result {
                    self.history = Some(history::listed(result));
                }
            }
            Asked::Forget(session) => {
                self.history_error = (result.is_none())
                    .then(|| screened(&why(frame, "It was not deleted.")));
                if let (Some(_), Some(saved)) = (result, &mut self.history) {
                    saved.retain(|chat| chat.id != session);
                }
            }
            Asked::Rewind(turn) => {
                self.rewound = Some(match result {
                    Some(_) => {
                        self.forget(turn);
                        Ok(turn)
                    }
                    None => Err(why(frame, "the agent did not say why")),
                });
            }
            // Stopped, or already ended: its list says which. The answer
            // always carries `killed`: anything but `true` (refused, or
            // still running when the agent looked) means it runs on, and
            // the panel must show so instead of a stop that never was.
            Asked::Kill(command) => {
                let killed = result
                    .and_then(|result| result.get("killed"))
                    .and_then(Value::as_bool)
                    == Some(true);
                if !killed {
                    self.kernel.unstopped(&command);
                }
            }
            Asked::Tail(command) => {
                match result
                    .and_then(|result| result.get("tail"))
                    .and_then(Value::as_str)
                {
                    Some(tail) => {
                        self.tail_backoff.remove(&command);
                        self.kernel.tail(now, &command, tail);
                    }
                    // No lines (refused, or the kernel wedged): say so
                    // once and ask again less and less often (`wanted`
                    // holds the command back until then), instead of
                    // frozen lines under requests every second for ever.
                    None => {
                        let failures = self
                            .tail_backoff
                            .get(&command)
                            .map_or(1, |(failures, _)| failures + 1);
                        let wait = (1u64 << failures.min(5)) as f64;
                        self.tail_backoff
                            .insert(command.clone(), (failures, now + wait.min(30.0)));
                        if failures == 1 {
                            let text = format!(
                                "The last lines of {command} could not be read: {}",
                                why(frame, "no lines came back")
                            );
                            self.line(now, vec![(Tone::Warning, text)]);
                        }
                    }
                }
            }
            Asked::Preview(name) => {
                let preview = match result {
                    Some(result) => Ok(Preview {
                        text: screened(&clean(
                            result
                                .get("preview")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        )),
                        code: result.get("style").and_then(Value::as_str) == Some("code"),
                        truncated: result.get("truncated").and_then(Value::as_bool) == Some(true),
                    }),
                    // Why it was refused: `busy` while a cell runs, else the kernel's words.
                    None => Err(why(frame, "The value could not be shown.")),
                };
                self.kernel.previewed(&name, preview);
            }
        }
    }

    /// An answer to one of the requests that are not a conversation's: the
    /// settings, the skills and the providers each take what is theirs
    /// (`flow::other` sent them). A write is the screen's to show — its row
    /// redrawn from the answer, its refusal kept for the key or the skill it
    /// was made of — and only the settings' own could not be read leaves a
    /// line in the conversation.
    fn others(&mut self, now: f64, id: i64, frame: &Value) {
        match self.settings.answered(id, frame) {
            Some(false) => {
                let why = (self.settings.unread.clone())
                    .unwrap_or_else(|| "The agent's settings could not be read.".to_string());
                self.line(now, vec![(Tone::Warning, why)]);
            }
            Some(true) => {}
            None => {
                let theirs = self.skills.answered(id, frame).is_some()
                    || self.skills.wrote(id, frame).is_some();
                // The agent's provider rows say which providers have a key:
                // the bar says it again of the model in use.
                if !theirs && self.providers.answered(id, frame) {
                    self.remark();
                }
            }
        }
    }

    /// The session's pickers, as the agent gives them whole: the models
    /// and the one in use, the reasoning efforts and the one in use (a
    /// model that takes none has no such option).
    pub(super) fn options(&mut self, options: &[SessionConfigOption]) {
        let option = |id: &str| options.iter().find(|option| option.id == id);
        if let Some(model) = option(wire::OPTION_MODEL) {
            if !model.options.is_empty() {
                // `models::listed` is the menu's own module and still reads its
                // option as JSON; the typed option serializes back to the wire
                // shape it came from.
                let wire = serde_json::to_value(model).unwrap_or(Value::Null);
                self.models = models::listed(&wire, &self.models);
            }
            let ConfigValue::Select(current) = &model.current_value;
            self.choose(current);
        }
        let effort = option(wire::OPTION_THOUGHT_LEVEL);
        self.effort = effort.map(|effort| {
            let ConfigValue::Select(current) = &effort.current_value;
            clean(current)
        });
        self.efforts = effort.map_or_else(Vec::new, |effort| {
            effort
                .options
                .iter()
                .map(|level| clean(&level.value))
                .collect()
        });
    }

    /// The agent's answer to an option set: what they all are now; or,
    /// refused, the screen shows again what is still in use (`before`),
    /// and why.
    pub(super) fn set_to(&mut self, now: f64, frame: &Value, before: Set) {
        if let Some(options) = frame
            .get("result")
            .and_then(|result| result.get("configOptions"))
            .and_then(|options| {
                serde_json::from_value::<Vec<SessionConfigOption>>(options.clone()).ok()
            })
        {
            return self.options(&options);
        }
        let Set {
            chosen,
            model,
            maker,
            effort,
        } = before;
        (self.chosen, self.model, self.maker, self.effort) = (chosen, model, maker, effort);
        self.remark();
        let why = why(frame, "the agent did not say why");
        let text = format!("The session was not changed: {why}");
        self.line(now, vec![(Tone::Error, text)]);
    }

    /// The model of value `value` is the one in use. A value no listed
    /// model has is still a pair (`["provider", "model"]` on the wire):
    /// read it as one, so the bar names the model and its provider
    /// instead of showing the pair as written.
    pub(super) fn choose(&mut self, value: &str) {
        let found = self.models.iter().find(|model| model.value == value);
        let (maker, name) = match found {
            Some(model) => (Some(model.provider.clone()), screened(&model.name)),
            None => match ModelPair::from_wire(value) {
                Some(pair) => (Some(pair.provider), screened(&pair.model)),
                None => (None, screened(&clean(value))),
            },
        };
        self.maker = maker;
        self.model = Some(name);
        self.chosen = Some(value.to_string());
        self.remark();
    }

    /// The model in use, named as the bar under the message box gives it: its
    /// own name, and — while the agent's list says its provider has no
    /// credential configured — that too. The bar is where the model in use
    /// stands, so it says what a send would be refused for before the send
    /// is made, and says it again when a key is added or the list comes.
    /// Nothing is said of a model whose provider the list does not hold, nor
    /// while there is no list: unknown is not the same as broken.
    fn remark(&mut self) {
        let named = (self.chosen.as_deref())
            .and_then(|chosen| self.models.iter().find(|model| model.value == chosen))
            .map(|model| {
                if models::connected(self.providers.list.as_deref(), &model.provider) == Some(false)
                {
                    format!("{}{}", screened(&model.name), models::NO_KEY)
                } else {
                    screened(&model.name)
                }
            });
        if let Some(named) = named {
            self.model = Some(named);
        }
    }

    /// The session's options as the screen shows them.
    pub(super) fn set(&self) -> Set {
        Set {
            chosen: self.chosen.clone(),
            model: self.model.clone(),
            maker: self.maker.clone(),
            effort: self.effort.clone(),
        }
    }

    /// When what comes at `now` happened: long ago, for a saved conversation coming back.
    pub(super) fn dated(&self, now: f64) -> f64 {
        if self.loading {
            now - LONG_AGO
        } else {
            now
        }
    }

    /// A line of the conversation that is no turn of the agent's: what
    /// happened to its kernel, or to its process.
    pub(super) fn line(&mut self, now: f64, notices: Vec<(Tone, String)>) {
        let kinds = notices
            .into_iter()
            .map(|(tone, text)| Kind::Notice {
                tone,
                text: screened(&text),
            });
        self.lines(now, kinds.collect());
    }

    pub(super) fn lines(&mut self, now: f64, kinds: Vec<Kind>) {
        let mut turn = Turn::new(now, TurnState::Done);
        turn.items = (kinds.into_iter())
            .map(|kind| Item { at: now, kind })
            .collect();
        turn.ended = Some(now);
        self.turns.push(turn);
    }

    /// A word of the client's own in the conversation's place: what it
    /// waits for before the agent is there.
    pub(crate) fn told(&mut self, now: f64, text: &str) {
        self.line(now, vec![(Tone::Info, text.to_string())]);
    }

    /// The agent works: on our prompt, or on a turn it started.
    #[must_use]
    pub(crate) fn busy(&self) -> bool {
        self.sent_turn.is_some() || self.live.is_some()
    }

    /// The agent's id for the turn running, once it said it started: a
    /// message can be sent into it.
    #[must_use]
    pub(crate) fn joinable(&self) -> Option<i64> {
        let live = self.live.filter(|live| self.turns[*live].running())?;
        (self.ids.iter())
            .find(|(_, turn)| **turn == live)
            .map(|(id, _)| *id)
    }

    /// The messages sent into the running turn that it has not taken yet.
    pub(crate) fn steering(&self) -> impl Iterator<Item = &Message> {
        self.steering.iter().map(|(_, message)| message)
    }

    /// The messages the turn did not take, for the client to send again:
    /// they are no longer kept here.
    pub(crate) fn returned(&mut self) -> Vec<Message> {
        std::mem::take(&mut self.back)
    }

    /// The messages sent into the running turn are the client's again,
    /// with the ones it already gave back: the user stopped the turn.
    pub(crate) fn unsteer(&mut self) -> Vec<Message> {
        let mut all = std::mem::take(&mut self.back);
        all.extend(self.steering.drain(..).map(|(_, text)| text));
        all
    }

    /// The agent's process ended, `how` (and what it last wrote, `said`):
    /// what ran did not finish, and nothing more comes until a new chat
    /// starts one.
    pub(crate) fn stopped(&mut self, now: f64, how: &str, said: &[String]) {
        self.loading = false;
        self.gone = true;
        // Nothing will answer a request the agent never answered: a dead agent
        // leaves no reply behind, and the records would outlive the reason for
        // them.
        self.asked.clear();
        for turn in [self.sent_turn, self.live].into_iter().flatten() {
            self.end(
                now,
                turn,
                TurnState::Failed("The agent stopped.".to_string()),
            );
        }
        self.kernel.gone(now);
        self.providers.stopped();
        // What ends the dead end: without an agent nothing can be sent, and
        // the one action that works is a new chat's.
        let how = screened(&clean(how));
        let how = if how.ends_with(['.', '!', '?']) {
            format!("{how} /new starts a new chat.")
        } else {
            format!("{how}. /new starts a new chat.")
        };
        let mut notices = vec![(Tone::Error, how)];
        if !said.is_empty() {
            notices.push((Tone::Info, screened(&clean(&said.join("\n")))));
        }
        self.line(now, notices);
    }

    /// The next going back (`REWIND`) is to before turn `turn`: what it
    /// cuts the conversation at, once the agent went back.
    pub(crate) fn rewinding(&mut self, turn: usize) {
        self.cut = Some(turn);
    }

    /// The conversation went back to before turn `turn`: that turn and
    /// what came after it are no longer in it.
    pub(super) fn forget(&mut self, turn: usize) {
        // Going back reloads the plan from the branch the conversation returns
        // to (`TodoDriver::reload_from_branch`): what the panel holds is the
        // abandoned branch's.
        self.plan.changed();
        self.truncate_after(turn);
    }

    /// `message` was to take the place of an earlier one, and the agent
    /// could not go back to it (`why`): it shows as a turn that failed.
    pub(crate) fn unsent(&mut self, now: f64, message: Message, why: &str) {
        let mut turn = Turn::new(
            now,
            TurnState::Failed(screened(&format!(
                "It could not go back to the message: {why}"
            ))),
        );
        turn.prompt = Some(message.text);
        turn.images = message.images;
        turn.ended = Some(now);
        self.turns.push(turn);
    }
}
