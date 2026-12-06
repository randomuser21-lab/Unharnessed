use super::{clean, compacts, Chat, Kind, Stream, Tone, ToolStatus, TurnState, Value, WAVE_KEEP};

impl Chat {
    pub(super) fn tool_done(&mut self, turn: usize, update: &Value, meta: &Value) {
        let call = update.get("toolCallId").and_then(Value::as_str);
        let Some(Kind::Tool {
            status,
            output,
            error,
            images,
            ..
        }) = self.turns[turn]
            .items
            .iter_mut()
            .map(|item| &mut item.kind)
            .find(|kind| matches!(kind, Kind::Tool { id, .. } if Some(id.as_str()) == call))
        else {
            return;
        };
        match update.get("status").and_then(Value::as_str) {
            Some("completed") => *status = ToolStatus::Done,
            Some("failed") => *status = ToolStatus::Failed,
            _ => {}
        }
        if let Some(blocks) = update.get("content").and_then(Value::as_array) {
            let text: Vec<&str> = blocks
                .iter()
                .map(|block| {
                    block
                        .pointer("/content/text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                })
                .collect();
            *output = Some(clean(&text.join("\n")));
        }
        if let Some(loaded) = (meta.pointer("/ipython/attachments")).and_then(Value::as_array) {
            *images = loaded.len();
        }
        // A cell that raised ran to its end for the agent (its traceback is its result); here it failed.
        if let Some(name) = meta.pointer("/ipython/errorEname").and_then(Value::as_str) {
            *error = Some(clean(name));
            *status = ToolStatus::Failed;
        }
    }

    /// Reasoning opening and closing, a command's answer, a cut answer; the
    /// end of a turn the agent started.
    pub(super) fn info(&mut self, now: f64, turn: usize, meta: &Value) {
        if let Some(end) = meta.get("turnEnd") {
            let state = match end.get("state").and_then(Value::as_str) {
                Some("cancelled") => TurnState::Cancelled,
                Some("failed") => {
                    let error = end.get("error").and_then(Value::as_str);
                    TurnState::Failed(clean(error.unwrap_or("The turn failed.")))
                }
                _ => TurnState::Done,
            };
            self.end(now, turn, state);
            return;
        }
        match meta.pointer("/thinking/state").and_then(Value::as_str) {
            Some("start") => {
                // It shows at once, before its words (if they ever come).
                let message = meta
                    .pointer("/thinking/messageId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.push(
                    now,
                    turn,
                    Kind::Thought {
                        stream: Stream::default(),
                        started: now,
                        ended: None,
                    },
                );
                self.streaming = Some((true, message.to_string()));
                self.thinking = Some((turn, self.turns[turn].items.len() - 1));
            }
            Some("end") => self.settle(now),
            _ => {}
        }
        if meta.get("outputLimit").and_then(Value::as_bool) == Some(true) {
            self.push(
                now,
                turn,
                Kind::Notice {
                    tone: Tone::Info,
                    text: "The answer hit the output limit; the agent went on.".to_string(),
                },
            );
        }
        if let Some(text) = meta.pointer("/command/text").and_then(Value::as_str) {
            let tone = match meta.pointer("/command/severity").and_then(Value::as_str) {
                Some("error") => Tone::Error,
                Some("warning") => Tone::Warning,
                _ => Tone::Info,
            };
            self.notice(now, turn, tone, clean(text));
        }
        if let Some(compaction) = meta.get("compaction").filter(|value| !value.is_null()) {
            self.compacted(now, turn, compaction);
        }
        // Our prompt ends with its answer; a turn the agent started, here.
        if meta.get("phase").and_then(Value::as_str) == Some("responseBoundary")
            && Some(turn) != self.sent_turn
        {
            let failed = meta.get("outcome").and_then(Value::as_str) == Some("error");
            let state = if failed {
                let error = meta.get("error").and_then(Value::as_str);
                TurnState::Failed(clean(error.unwrap_or("The turn failed.")))
            } else {
                TurnState::Done
            };
            self.end(now, turn, state);
        }
    }

    /// A compaction starts: it shows in the running turn, at its end.
    pub(super) fn mark(&mut self, now: f64) {
        let Some(turn) = self.live.or(self.sent_turn) else {
            return;
        };
        if self.compacting.is_some() {
            return;
        }
        let auto = !compacts(&self.turns[turn]);
        let kind = Kind::Compaction {
            auto,
            ended: None,
            tokens: 0,
            summary: None,
        };
        self.push(now, turn, kind);
        self.compacting = Some((turn, self.turns[turn].items.len() - 1));
    }

    /// A compaction ended: one that ran says how much it summarized, and
    /// into what; one that did not (skipped, failed, stopped) leaves. One
    /// of a conversation coming back comes over already.
    pub(super) fn compacted(&mut self, now: f64, turn: usize, compaction: &Value) {
        let Some(tokens) = compaction.get("tokensBefore").and_then(Value::as_u64) else {
            return self.unmark();
        };
        let summary = (compaction.get("summary").and_then(Value::as_str))
            .map(clean)
            .filter(|summary| !summary.trim().is_empty());
        let marked = self.compacting.take().and_then(|(turn, at)| {
            let item = self.turns.get_mut(turn)?.items.get_mut(at)?;
            matches!(item.kind, Kind::Compaction { ended: None, .. }).then_some(item)
        });
        if let Some(item) = marked {
            let auto = matches!(item.kind, Kind::Compaction { auto: true, .. });
            item.kind = Kind::Compaction {
                auto,
                ended: Some(now),
                tokens,
                summary,
            };
        } else {
            let kind = Kind::Compaction {
                auto: !compacts(&self.turns[turn]),
                ended: Some(now),
                tokens,
                summary,
            };
            self.push(now, turn, kind);
        }
    }

    /// The compaction under way leaves: it did not run.
    pub(super) fn unmark(&mut self) {
        let Some((turn, at)) = self.compacting.take() else {
            return;
        };
        let Some(items) = self.turns.get_mut(turn).map(|turn| &mut turn.items) else {
            return;
        };
        if matches!(
            items.get(at).map(|item| &item.kind),
            Some(Kind::Compaction { ended: None, .. })
        ) {
            items.remove(at);
            // What came after it moved up a place.
            if let Some((thinking, after)) = &mut self.thinking {
                if *thinking == turn && *after > at {
                    *after -= 1;
                }
            }
            self.streaming = None;
        }
    }

    /// Said once per turn.
    pub(super) fn notice(&mut self, now: f64, turn: usize, tone: Tone, text: String) {
        let said = (self.turns[turn].items.iter())
            .any(|item| matches!(&item.kind, Kind::Notice { text: before, .. } if *before == text));
        if !said {
            self.push(now, turn, Kind::Notice { tone, text });
        }
    }

    pub(super) fn end(&mut self, now: f64, turn: usize, state: TurnState) {
        if self.thinking.is_some_and(|(thinking, _)| thinking == turn) {
            self.settle(now);
        }
        // Its compaction never said how it ended.
        if self
            .compacting
            .is_some_and(|(compacting, _)| compacting == turn)
        {
            self.unmark();
        }
        let Some(ending) = self.turns.get_mut(turn) else {
            return;
        };
        if ending.running() {
            ending.state = state;
            ending.ended = Some(now);
        }
        if self.sent_turn == Some(turn) {
            self.sent_turn = None;
        }
        if self.live == Some(turn) {
            self.live = None;
        }
        self.streaming = None;
        // The turn is over: the agent let go of what it did not take.
        if !self.busy() {
            let untaken = self.steering.drain(..).map(|(_, text)| text);
            self.back.extend(untaken);
        }
    }

    /// The variables whose value the panel shows and does not have, and the
    /// running commands whose last lines it shows and are due: what to ask
    /// the agent now, `open` telling which rows are open.
    pub(crate) fn wanted(
        &mut self,
        now: f64,
        open: &crate::fold::Folds,
    ) -> (Vec<String>, Vec<String>) {
        self.kernel.wanted(now, open)
    }

    /// Time passed: what finished leaving goes, and the streams are cleaned
    /// once for the frame.
    pub(crate) fn tick(&mut self, now: f64) {
        self.kernel.tick(now);
        for turn in &mut self.turns {
            for item in &mut turn.items {
                match &mut item.kind {
                    Kind::Text(stream) | Kind::Thought { stream, .. } => {
                        stream.settle();
                        // Keep the waves from growing with every chunk: the
                        // front's history is bounded, the newest update kept.
                        stream.wave.prune(now, WAVE_KEEP);
                    }
                    _ => {}
                }
            }
        }
    }
}
