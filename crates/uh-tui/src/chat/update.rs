use super::{
    clean, slash, Arc, Chat, Item, Kind, Ran, Stream, ToolStatus, Turn, TurnState, Usage, Value,
};

impl Ran {
    /// What a call ran, from the wire's own fields: the daemon titles
    /// `ipython` a `Python cell` (its code is what ran), and gives every call
    /// its ACP `kind`, which is `execute` for a command (`bash`) and
    /// something else for a file read or written, or an MCP tool.
    fn of(title: &str, kind: Option<&str>) -> Ran {
        if title == "Python cell" {
            Ran::Python
        } else if kind == Some("execute") {
            Ran::Command
        } else {
            Ran::Other
        }
    }
}

impl Chat {
    pub(super) fn update(&mut self, now: f64, update: &Value) {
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
                compact_at: usage.get("compactAt").and_then(Value::as_u64),
                cost: usage.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                cache_saved: usage
                    .get("cacheSaved")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0),
                avg_ttft_ms: usage.get("avgTtftMs").and_then(Value::as_f64),
                avg_tokens_per_sec: usage.get("avgTokensPerSec").and_then(Value::as_f64),
            });
            return;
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
                let title = clean(text("title").unwrap_or("Tool"));
                let ran = Ran::of(&title, text("kind"));
                self.push(
                    now,
                    turn,
                    Kind::Tool {
                        id: text("toolCallId").unwrap_or_default().to_string(),
                        title,
                        ran,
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
        // A side question (`/btw`): its turn is the one we just sent; the
        // agent's updates stream into it, shown as a transient follow-up.
        if let (Some("side"), Some(sent)) = (origin, ours) {
            self.ids.insert(agent_turn, sent);
            self.live = Some(sent);
            self.turns[sent].began = now;
            return;
        }
        let wake = match start.get("wake").and_then(Value::as_str) {
            Some("bash") => Some("a background command ended"),
            Some("ipython") => Some("a background Python job finished"),
            Some("quota") => Some("the usage limit reset"),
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
            side: false,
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
            side: false,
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
