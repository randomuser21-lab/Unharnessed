use uh_types::acp::meta::{
    turn_origin, UnharnessedEventPhase, UnharnessedSessionMeta, UnharnessedTurnStartMeta,
};
use uh_types::acp::types::{AcpSessionUpdate, AcpToolKind};

use super::wire;
use super::{
    clean, screened, slash, Arc, Chat, Item, Kind, Ran, Stream, Tone, ToolStatus, Turn,
    TurnState, Usage, Value,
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
        let mut meta =
            serde_json::from_value::<UnharnessedSessionMeta>(raw.clone()).unwrap_or_default();
        // One bad field drops the whole typed meta; the two numbers routing
        // and gap detection stand on are still read as they came.
        if meta.prompt_turn_id.is_none() {
            meta.prompt_turn_id = wire::count(raw, "promptTurnId");
        }
        if meta.event_sequence.is_none() {
            meta.event_sequence = wire::count(raw, "eventSequence");
        }
        let body = serde_json::from_value::<AcpSessionUpdate>(update.clone()).ok();
        // A jump in the connection-wide sequence is a frame the producer
        // dropped (its queue is bounded): said below, where the turn it
        // belongs to is known, instead of passing in silence.
        let gap = matches!((self.seq, meta.event_sequence), (Some(prev), Some(seq)) if seq > prev + 1);
        if let Some(seq) = meta.event_sequence {
            self.seq = Some(seq);
        }
        // What the agent itself answers with, before any turn is looked up: the
        // two updates that are not part of a turn. The commands list is handed
        // to its own reader as the body came (a command's `_meta` is the slash
        // module's to read, and an entry it cannot use is one it skips).
        // None of these ends the reading of the frame: what it also carries
        // (usage beside a turn's end, a turn start beside its first chunk)
        // is read below too, not dropped with the first field found.
        if wire::field(update, "sessionUpdate") == Some(wire::AVAILABLE_COMMANDS_UPDATE) {
            self.commands = Arc::new(slash::listed(update));
        }
        if let Some(AcpSessionUpdate::ConfigOptionUpdate { config_options }) = &body {
            self.options(config_options);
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
        }
        // The agent's own turn id for this frame: `0` or absent is a
        // session-scoped frame (`prompt_turn_id`'s contract), which belongs
        // to no turn; a positive id we hold nothing for is a frame of a
        // turn whose start was lost, dismissed or already ended. Neither
        // may be appended to, or end, whatever turn happens to be live:
        // session-scoped frames join the live turn if there is one, frames
        // of an unheld turn are dropped as turn content below.
        let agent_turn = meta.prompt_turn_id.filter(|id| *id > 0);
        let turn_key = agent_turn.and_then(|id| i64::try_from(id).ok());
        if let Some(start) = &meta.turn_start {
            self.begin(now, turn_key, start);
        }
        let turn = turn_key
            .and_then(|id| self.ids.get(&id).copied())
            .or_else(|| if agent_turn.is_none() { self.live } else { None });
        if gap {
            let text = "Some of the agent's updates were lost on the way here; what it did in between may be missing.";
            match turn {
                Some(turn) => {
                    self.turns[turn].items.push(Item {
                        at: now,
                        kind: Kind::Notice {
                            tone: Tone::Warning,
                            text: screened(text),
                        },
                    });
                    self.turns[turn].touch();
                    self.streaming = None;
                }
                None => self.line(now, vec![(Tone::Warning, text.to_string())]),
            }
        }
        // A body this client has no variant for (a `sessionUpdate` a future
        // agent adds) is no news for the screen beyond what its `_meta`
        // already said: the active block set and a turn's end are read.
        let Some(body) = body else {
            if meta.turn_end.is_some()
                || meta.phase == Some(UnharnessedEventPhase::ResponseBoundary)
            {
                if let Some(turn) = turn {
                    self.info(now, turn, &meta, raw);
                    return;
                }
            }
            self.context_seen(raw);
            return;
        };
        match body {
            AcpSessionUpdate::UserMessageChunk { content, .. } => {
                if let Some(turn) = turn {
                    self.replayed(turn, &content);
                }
            }
            AcpSessionUpdate::AgentThoughtChunk {
                message_id,
                content,
            } => {
                if let Some(turn) = turn {
                    self.stream(now, turn, true, &message_id, &content.text);
                }
            }
            AcpSessionUpdate::AgentMessageChunk {
                message_id,
                content,
            } => {
                if let Some(turn) = turn {
                    self.stream(now, turn, false, &message_id, &content.text);
                }
            }
            AcpSessionUpdate::ToolCall {
                tool_call_id,
                title,
                kind,
                raw_input,
                ..
            } => {
                if let Some(turn) = turn {
                    // A call already on the turn is that call: a frame
                    // sent twice must not leave a second cell running
                    // for ever beside the one its update will finish.
                    let duplicate = self.turns[turn].items.iter().any(|item| {
                        matches!(&item.kind, Kind::Tool { id, .. } if *id == tool_call_id)
                    });
                    if !duplicate {
                        let input = match wire::field(&raw_input, "code") {
                            Some(code) => screened(&clean(code)),
                            None => screened(
                                &clean(&serde_json::to_string_pretty(&raw_input).unwrap_or_default()),
                            ),
                        };
                        let title = screened(&clean(&title));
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
                }
            }
            AcpSessionUpdate::ToolCallUpdate {
                tool_call_id,
                status,
                content,
                ..
            } => self.tool_done(turn, &tool_call_id, status, content.as_deref(), &meta),
            AcpSessionUpdate::SessionInfoUpdate { .. } => match turn {
                Some(turn) => self.info(now, turn, &meta, raw),
                None => {
                    // No turn it belongs to can be named: only what is
                    // true of the whole conversation is read (a block
                    // already on screen, the active set). A turn's end
                    // named here ends nothing.
                    if let Some(fold) = wire::fold_value(raw) {
                        self.folded(now, usize::MAX, fold);
                    }
                    self.context_seen(raw);
                }
            },
            // The two answered before a turn was looked up.
            AcpSessionUpdate::AvailableCommandsUpdate { .. }
            | AcpSessionUpdate::ConfigOptionUpdate { .. } => {}
        }
    }

    /// What started a turn comes first in it: our prompt, or a wake.
    pub(super) fn begin(&mut self, now: f64, agent_turn: Option<i64>, start: &UnharnessedTurnStartMeta) {
        let origin = start.origin.as_str();
        let rewind = start.rewind_to.clone();
        // A turn of the conversation the agent replays: its prompt follows.
        let ours = if self.loading { None } else { self.sent_turn };
        if origin == uh_types::acp::meta::turn_origin::STEER && !self.loading {
            return self.joined(now, agent_turn, rewind);
        }
        if origin == turn_origin::PROMPT {
            if let Some(sent) = ours {
                if let Some(id) = agent_turn {
                    self.ids.insert(id, sent);
                }
                self.live = Some(sent);
                // It may have waited for a turn the agent started.
                self.turns[sent].began = now;
                self.turns[sent].rewind = rewind;
                self.turns[sent].touch();
                return;
            }
            // The prompt turn we sent is no longer ours to open (it was
            // dismissed or cut away while its start was in flight):
            // opening a promptless turn here would pour this answer into
            // the main transcript with its question lost. Its frames
            // arrive unmapped and are dropped. A replayed conversation
            // (`loading`) is the one prompt start with no turn of ours.
            if !self.loading {
                return;
            }
        }
        // A side question (`/btw`): its turn is the one we just sent; the
        // agent's updates stream into it, shown as a transient follow-up.
        // No longer ours (dismissed in flight): dropped the same way.
        if origin == turn_origin::SIDE {
            if let Some(sent) = ours {
                if let Some(id) = agent_turn {
                    self.ids.insert(id, sent);
                }
                self.live = Some(sent);
                self.turns[sent].began = now;
                self.turns[sent].touch();
            }
            return;
        }
        let wake = match start.wake.as_deref() {
            Some(wire::WAKE_BASH) => Some("a background command ended"),
            Some(wire::WAKE_IPYTHON) => Some("a background Python job finished"),
            Some(wire::WAKE_QUOTA) => Some("the usage limit reset"),
            _ => None,
        };
        // One turn runs at a time: a live turn still running when the next
        // starts lost its end on the way (the gap above). Ending it here
        // keeps no turn spinning for ever; our own sent turn is never
        // ended by another turn's start.
        if !self.loading {
            if let Some(prev) = self
                .live
                .filter(|prev| self.turns[*prev].running() && Some(*prev) != self.sent_turn)
            {
                self.end(now, prev, TurnState::Done);
            }
        }
        let mut turn = Turn::new(now, TurnState::Running);
        turn.rewind = rewind;
        turn.wake = wake.map(str::to_string);
        turn.replayed = self.loading;
        self.turns.push(turn);
        let turn = self.turns.len() - 1;
        if let Some(id) = agent_turn {
            self.ids.insert(id, turn);
        }
        // A replayed turn says itself where it ends.
        if !self.loading {
            self.live = Some(turn);
        }
    }

    /// A message sent into the running turn joined it: what was done so
    /// far is done, what follows is the message's own turn, under it.
    pub(super) fn joined(&mut self, now: f64, agent_turn: Option<i64>, rewind: Option<String>) {
        let message = (!self.steering.is_empty()).then(|| self.steering.remove(0).1);
        let (prompt, images) = match message {
            Some(message) => (Some(message.text), message.images),
            None => (None, Vec::new()),
        };
        let before = agent_turn
            .and_then(|id| self.ids.get(&id).copied())
            .or(self.live);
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
            // Its compaction never ended here: unmark it with this turn,
            // or the pointer would block the next turn's mark and the old
            // turn's card would be rewritten by the next turn's outcome.
            if self.compacting.is_some_and(|(turn, _)| turn == before) {
                self.unmark();
            }
            self.forced = None;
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
        if let Some(id) = agent_turn {
            self.ids.insert(id, turn);
        }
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
                // An ended thought is closed: words for it after its
                // end are a new thought, not more of the folded one.
                Some(Kind::Thought { stream, ended, .. }) if thought && ended.is_none() => {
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
        if self.streaming.as_ref().is_some_and(|(thought, _)| *thought) {
            self.streaming = None;
        }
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
