use super::{
    clean, slash, Arc, Chat, Goal, Item, Kind, Stream, Tone, ToolStatus, Turn, TurnState, Usage,
    Value,
};

impl Chat {
    pub(super) fn update(&mut self, now: f64, update: &Value) {
        // The goal's time counts from when it is told, also for a conversation coming back.
        let told = now;
        let now = self.dated(now);
        let meta = update.pointer("/_meta/unharnessed").unwrap_or(&Value::Null);
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "available_commands_update" {
            self.commands = Arc::new(slash::listed(update));
            return;
        }
        if kind == "config_option_update" {
            if let Some(options) = update.get("configOptions") {
                self.options(options);
            }
            return;
        }
        if let Some(usage) = meta.get("usage") {
            if usage.get("compacting") == Some(&Value::Bool(true)) {
                self.mark(now);
            }
            self.usage = Some(Usage {
                tokens: usage.get("tokens").and_then(Value::as_u64),
                window: usage.get("window").and_then(Value::as_u64).unwrap_or(0),
            });
            return;
        }
        // The goal, and whether it stands elsewhere than it did.
        let mut moved = false;
        if let Some(goal) = meta.get("goal") {
            self.goal = Goal::read(told, goal, self.goal.as_ref());
            let named = goal.get("status").and_then(Value::as_str);
            moved = named.is_some() && named != self.goal_named.as_deref();
            if moved {
                self.goal_named = named.map(str::to_string);
            }
        }
        let agent_turn = meta
            .get("promptTurnId")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if let Some(start) = meta.get("turnStart") {
            self.begin(now, agent_turn, start);
            return;
        }
        let Some(turn) = self.ids.get(&agent_turn).copied().or(self.live) else {
            return;
        };
        // The goal's change, once: a `/goal` command's answer says the same,
        // and says alone that it was cleared.
        if let Some(goal) = self.goal.as_ref().filter(|_| moved) {
            let text = format!("Goal {}: {}", goal.named, goal.objective);
            self.notice(now, turn, Tone::Info, text);
        }
        match kind {
            "user_message_chunk" => self.replayed(turn, update),
            "agent_thought_chunk" | "agent_message_chunk" => {
                let text = update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let message = update
                    .get("messageId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.stream(now, turn, kind == "agent_thought_chunk", message, text);
            }
            "tool_call" => {
                let text = |key: &str| update.get(key).and_then(Value::as_str);
                let input = match update.get("rawInput") {
                    Some(input) => match input.get("code").and_then(Value::as_str) {
                        Some(code) => clean(code),
                        None => clean(&serde_json::to_string_pretty(input).unwrap_or_default()),
                    },
                    None => String::new(),
                };
                self.push(
                    now,
                    turn,
                    Kind::Tool {
                        id: text("toolCallId").unwrap_or_default().to_string(),
                        title: clean(text("title").unwrap_or("Tool")),
                        status: ToolStatus::Running,
                        input,
                        output: None,
                        error: None,
                        images: 0,
                    },
                );
            }
            "tool_call_update" => self.tool_done(turn, update, meta),
            "session_info_update" => self.info(now, turn, meta),
            _ => {}
        }
    }

    /// What started a turn comes first in it: our prompt, or a wake.
    pub(super) fn begin(&mut self, now: f64, agent_turn: i64, start: &Value) {
        let origin = start.get("origin").and_then(Value::as_str);
        let rewind = (start.get("rewindTo").and_then(Value::as_str)).map(str::to_string);
        // A turn of the conversation the agent replays: its prompt follows.
        let ours = if self.loading { None } else { self.sent_turn };
        if origin == Some("steer") && !self.loading {
            return self.joined(now, agent_turn, rewind);
        }
        if let (Some("prompt"), Some(sent)) = (origin, ours) {
            self.ids.insert(agent_turn, sent);
            self.live = Some(sent);
            // It may have waited for a turn the agent started.
            self.turns[sent].began = now;
            self.turns[sent].rewind = rewind;
            return;
        }
        let wake = match start.get("wake").and_then(Value::as_str) {
            Some("bash") => Some("a background command ended"),
            Some("ipython") => Some("a background Python job finished"),
            Some("quota") => Some("the usage limit reset"),
            Some("goal") => Some("the goal's pause ended"),
            _ => None,
        };
        self.turns.push(Turn {
            prompt: None,
            images: Vec::new(),
            rewind,
            wake: wake.map(str::to_string),
            state: TurnState::Running,
            items: Vec::new(),
            at: now,
            began: now,
            ended: None,
            replayed: self.loading,
        });
        let turn = self.turns.len() - 1;
        self.ids.insert(agent_turn, turn);
        // A replayed turn says itself where it ends.
        if !self.loading {
            self.live = Some(turn);
        }
    }

    /// A message sent into the running turn joined it: what was done so
    /// far is done, what follows is the message's own turn, under it.
    pub(super) fn joined(&mut self, now: f64, agent_turn: i64, rewind: Option<String>) {
        let message = (!self.steering.is_empty()).then(|| self.steering.remove(0).1);
        let (prompt, images) = match message {
            Some(message) => (Some(message.text), message.images),
            None => (None, Vec::new()),
        };
        let before = self.ids.get(&agent_turn).copied().or(self.live);
        if let Some(before) = before.filter(|before| self.turns[*before].running()) {
            if self
                .thinking
                .is_some_and(|(thinking, _)| thinking == before)
            {
                self.settle(now);
            }
            self.turns[before].state = TurnState::Done;
            self.turns[before].ended = Some(now);
        }
        self.turns.push(Turn {
            prompt,
            images,
            rewind,
            wake: None,
            state: TurnState::Running,
            items: Vec::new(),
            at: now,
            began: now,
            ended: None,
            replayed: false,
        });
        let turn = self.turns.len() - 1;
        // The request's answer ends the turn that took it on.
        if self.sent_turn.is_some() && self.sent_turn == before {
            self.sent_turn = Some(turn);
        }
        self.ids.insert(agent_turn, turn);
        self.live = Some(turn);
        self.streaming = None;
    }

    pub(super) fn stream(
        &mut self,
        now: f64,
        turn: usize,
        thought: bool,
        message: &str,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        if self
            .streaming
            .as_ref()
            .is_some_and(|(was, said)| *was == thought && said == message)
        {
            match self.turns[turn].items.last_mut().map(|item| &mut item.kind) {
                Some(Kind::Thought { stream, .. }) if thought => return stream.push(now, text),
                Some(Kind::Text(stream)) if !thought => return stream.push(now, text),
                _ => {}
            }
        }
        let mut stream = Stream::default();
        stream.push(now, text);
        if thought {
            // Reasoning the agent did not say opened: timed from its first words.
            self.push(
                now,
                turn,
                Kind::Thought {
                    stream,
                    started: now,
                    ended: None,
                },
            );
            self.thinking = Some((turn, self.turns[turn].items.len() - 1));
        } else {
            self.push(now, turn, Kind::Text(stream));
        }
        self.streaming = Some((thought, message.to_string()));
    }

    /// The reasoning under way is over.
    pub(super) fn settle(&mut self, now: f64) {
        let Some((turn, at)) = self.thinking.take() else {
            return;
        };
        if let Some(Kind::Thought { ended, .. }) = self.turns[turn]
            .items
            .get_mut(at)
            .map(|item| &mut item.kind)
        {
            ended.get_or_insert(now);
        }
    }

    pub(super) fn push(&mut self, now: f64, turn: usize, kind: Kind) {
        // Whatever comes next, the reasoning before it is over.
        self.settle(now);
        self.turns[turn].items.push(Item { at: now, kind });
        self.streaming = None;
    }
}
