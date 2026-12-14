use uh_types::acp::meta::{turn_origin, UnharnessedSessionMeta, UnharnessedTurnStartMeta};
use uh_types::acp::types::{AcpSessionUpdate, AcpToolKind};

use super::wire;
use super::{
    clean, slash, Arc, Chat, Item, Kind, Ran, Stream, ToolStatus, Turn, TurnState, Usage, Value,
};

impl Ran {
    /// What a call ran, from the wire's own fields: the daemon titles
    /// `ipython` a `Python cell` (its code is what ran), and gives every call
    /// its ACP `kind`, which is `execute` for a command (`bash`) and
    /// something else for a file read or written, or any other tool.
    fn of(title: &str, kind: AcpToolKind) -> Ran {
        if title == "Python cell" {
            Ran::Python
        } else if kind == AcpToolKind::Execute {
            Ran::Command
        } else {
            Ran::Other
        }
    }
}

impl Chat {
    pub(super) fn update(&mut self, now: f64, update: &Value) {
        let now = self.dated(now);
        // One frame, one read: the body becomes the contract's own variant, and
        // its `_meta` the contract's own payload.
        let raw = wire::raw_meta(update);
        let meta =
            serde_json::from_value::<UnharnessedSessionMeta>(raw.clone()).unwrap_or_default();
        let body = serde_json::from_value::<AcpSessionUpdate>(update.clone()).ok();
        // What the agent itself answers with, before any turn is looked up: the
        // two updates that are not part of a turn. The commands list is handed
        // to its own reader as the body came (a command's `_meta` is the slash
        // module's to read, and an entry it cannot use is one it skips).
        if wire::field(update, "sessionUpdate") == Some(wire::AVAILABLE_COMMANDS_UPDATE) {
            self.commands = Arc::new(slash::listed(update));
            return;
        }
        if let Some(AcpSessionUpdate::ConfigOptionUpdate { config_options }) = &body {
            self.options(config_options);
            return;
        }
        if let Some(usage) = &meta.usage {
            if usage.compacting {
                self.mark(now);
            }
            self.usage = Some(Usage {
                tokens: usage.tokens,
                window: usage.window,
                compact_at: usage.compact_at,
                cost: usage.cost,
                cache_saved: usage.cache_saved,
                avg_ttft_ms: usage.avg_ttft_ms,
                avg_tokens_per_sec: usage.avg_tokens_per_sec,
            });
            return;
        }
        let agent_turn = meta
            .prompt_turn_id
            .map_or(0, |id| i64::try_from(id).unwrap_or(0));
        if let Some(start) = &meta.turn_start {
            self.begin(now, agent_turn, start);
            return;
        }
        let Some(turn) = self.ids.get(&agent_turn).copied().or(self.live) else {
            return;
        };
        // A body this client has no variant for (a `sessionUpdate` a future
        // agent adds) is no news for the screen: its `_meta` was read above.
        let Some(body) = body else {
            return;
        };
        match body {
            AcpSessionUpdate::UserMessageChunk { content, .. } => self.replayed(turn, &content),
            AcpSessionUpdate::AgentThoughtChunk {
                message_id,
                content,
            } => self.stream(now, turn, true, &message_id, &content.text),
            AcpSessionUpdate::AgentMessageChunk {
                message_id,
                content,
            } => self.stream(now, turn, false, &message_id, &content.text),
            AcpSessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                raw_input,
                ..
            } => {
                let input = match wire::field(&raw_input, "code") {
                    Some(code) => clean(code),
                    None => clean(&serde_json::to_string_pretty(&raw_input).unwrap_or_default()),
                };
                let title = clean(&title);
                let ran = Ran::of(&title, kind);
                self.push(
                    now,
                    turn,
                    Kind::Tool {
                        id: tool_call_id,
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
            AcpSessionUpdate::ToolCallUpdate {
                tool_call_id,
                status,
                content,
                ..
            } => self.tool_done(turn, &tool_call_id, status, content.as_deref(), &meta),
            AcpSessionUpdate::SessionInfoUpdate { .. } => self.info(now, turn, &meta, raw),
            // The two answered before a turn was looked up.
            AcpSessionUpdate::AvailableCommandsUpdate { .. }
            | AcpSessionUpdate::ConfigOptionUpdate { .. } => {}
        }
    }

    /// What started a turn comes first in it: our prompt, or a wake.
    pub(super) fn begin(&mut self, now: f64, agent_turn: i64, start: &UnharnessedTurnStartMeta) {
        let origin = start.origin.as_str();
        let rewind = start.rewind_to.clone();
        // A turn of the conversation the agent replays: its prompt follows.
        let ours = if self.loading { None } else { self.sent_turn };
        if origin == uh_types::acp::meta::turn_origin::STEER && !self.loading {
            return self.joined(now, agent_turn, rewind);
        }
        if origin == turn_origin::PROMPT {
            if let Some(sent) = ours {
                self.ids.insert(agent_turn, sent);
                self.live = Some(sent);
                // It may have waited for a turn the agent started.
                self.turns[sent].began = now;
                self.turns[sent].rewind = rewind;
                self.turns[sent].touch();
                return;
            }
        }
        // A side question (`/btw`): its turn is the one we just sent; the
        // agent's updates stream into it, shown as a transient follow-up.
        if origin == turn_origin::SIDE {
            if let Some(sent) = ours {
                self.ids.insert(agent_turn, sent);
                self.live = Some(sent);
                self.turns[sent].began = now;
                self.turns[sent].touch();
                return;
            }
        }
        let wake = match start.wake.as_deref() {
            Some(wire::WAKE_BASH) => Some("a background command ended"),
            Some(wire::WAKE_IPYTHON) => Some("a background Python job finished"),
            Some(wire::WAKE_QUOTA) => Some("the usage limit reset"),
            _ => None,
        };
        let mut turn = Turn::new(now, TurnState::Running);
        turn.rewind = rewind;
        turn.wake = wake.map(str::to_string);
        turn.replayed = self.loading;
        self.turns.push(turn);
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
            self.turns[before].touch();
        }
        let mut turn = Turn::new(now, TurnState::Running);
        turn.prompt = prompt;
        turn.images = images;
        turn.rewind = rewind;
        self.turns.push(turn);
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
            let streamed = match self.turns[turn].items.last_mut().map(|item| &mut item.kind) {
                Some(Kind::Thought { stream, .. }) if thought => {
                    stream.push(now, text);
                    true
                }
                Some(Kind::Text(stream)) if !thought => {
                    stream.push(now, text);
                    true
                }
                _ => false,
            };
            if streamed {
                self.turns[turn].touch();
                return;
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
        let mut ended_now = false;
        if let Some(Kind::Thought { ended, .. }) = self.turns[turn]
            .items
            .get_mut(at)
            .map(|item| &mut item.kind)
        {
            if ended.is_none() {
                *ended = Some(now);
                ended_now = true;
            }
        }
        if ended_now {
            self.turns[turn].touch();
        }
    }

    pub(super) fn push(&mut self, now: f64, turn: usize, kind: Kind) {
        // Whatever comes next, the reasoning before it is over.
        self.settle(now);
        self.turns[turn].touch();
        self.turns[turn].items.push(Item { at: now, kind });
        self.streaming = None;
    }
}
