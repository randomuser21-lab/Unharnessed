use super::{
    clean, compacts, Asked, Chat, Kind, Ran, Stream, Tone, ToolStatus, TurnState, Value, WAVE_KEEP,
};

impl Chat {
    pub(super) fn tool_done(&mut self, turn: usize, update: &Value, meta: &Value) {
        let call = update.get("toolCallId").and_then(Value::as_str);
        let Some(Kind::Tool {
            status,
            ran,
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
        // The plan is written from a Python cell (`todo.*` host requests) and
        // from nowhere else: a cell that ended may have written it.
        if *ran == Ran::Python {
            self.plan.changed();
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
        // The journal's own events ride the `_meta` namespace (the ACP wire
        // never grows a root-level kind for a non-standard field): a block
        // that was just journaled, and the active set that says which of the
        // blocks on screen were unfolded since.
        if let Some(fold) = meta.get("context_fold").filter(|value| !value.is_null()) {
            self.folded(now, turn, fold);
        }
        // What the dynamic compaction decided on this turn's own context: a
        // nudge armed for the next request, and the forced compaction turn it
        // can escalate to. Both leave no trace otherwise, and the turn they
        // cause lands with no word of why.
        if let Some(nudge) = meta.get("context_nudge").filter(|value| !value.is_null()) {
            self.nudged(now, turn, nudge);
        }
        if let Some(request) = meta
            .get("context_compaction_request")
            .filter(|value| !value.is_null())
        {
            self.forced(now, turn, request);
        }
        self.context_seen(meta);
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

    /// One compression block of the dynamic journal reached the screen: its
    /// id, the refs it folds, what that saved (the `context_fold` event of the
    /// `_meta.unharnessed` namespace).
    ///
    /// A block is ONE item for its whole life: a second update for the same
    /// `blockId` rewrites that item instead of adding a second block. An
    /// update that names no block is dropped: the screen must not invent a
    /// fold the journal does not have.
    pub(super) fn folded(&mut self, now: f64, turn: usize, update: &Value) {
        let Some(block_id) = update.get("blockId").and_then(Value::as_str) else {
            return;
        };
        let block_id = clean(block_id);
        if block_id.is_empty() {
            return;
        }
        let tokens_before = update.get("tokensBefore").and_then(Value::as_u64);
        let tokens_after = update.get("tokensAfter").and_then(Value::as_u64);
        let gain = update.get("gain").and_then(Value::as_u64);
        let summary = update
            .get("summary")
            .and_then(Value::as_str)
            .map(clean)
            .filter(|summary| !summary.trim().is_empty());
        let expanded = update.get("expanded").and_then(Value::as_bool) == Some(true);
        let refs = (update.get("refs"))
            .or_else(|| update.get("coverageRefs"))
            .map_or_else(String::new, fold_refs);
        // A resume replay may carry less than the live event did: keep what
        // the screen already knows rather than blanking it.
        if let Some(item) = (self.turns.iter_mut())
            .flat_map(|turn| turn.items.iter_mut())
            .find(|item| {
                matches!(&item.kind, Kind::ContextFold { block_id: known, .. } if *known == block_id)
            })
        {
            let Kind::ContextFold {
                refs: known_refs,
                tokens_before: known_before,
                tokens_after: known_after,
                summary: known_summary,
                expanded: known_expanded,
                ..
            } = &mut item.kind
            else {
                return;
            };
            if !refs.is_empty() {
                *known_refs = refs;
            }
            if let Some(before) = tokens_before {
                *known_before = before;
            }
            if let Some(after) = tokens_after {
                *known_after = after;
            }
            if summary.is_some() {
                *known_summary = summary;
            }
            *known_expanded |= expanded;
            return;
        }
        self.push(
            now,
            turn,
            Kind::ContextFold {
                block_id,
                refs,
                tokens_before: tokens_before.unwrap_or(0).max(gain.unwrap_or(0)),
                tokens_after: tokens_after.unwrap_or(0),
                summary,
                expanded,
            },
        );
    }

    /// The active block set of a served context (`_meta.unharnessed.context`):
    /// a block on screen whose id is no longer active was unfolded (by
    /// `/decompress`, or by the model's own `decompress` call), so it reads as
    /// unfolded from here on. No block is created from this: it names ids and
    /// an aggregate saving, never one block's refs, and the screen must not
    /// invent a coverage the journal did not name.
    pub(super) fn context_seen(&mut self, meta: &Value) {
        let Some(blocks) = meta.pointer("/context/blocks").and_then(Value::as_array) else {
            return;
        };
        let active: Vec<&str> = blocks.iter().filter_map(Value::as_str).collect();
        for item in (self.turns.iter_mut()).flat_map(|turn| turn.items.iter_mut()) {
            if let Kind::ContextFold {
                block_id, expanded, ..
            } = &mut item.kind
            {
                *expanded = !active.contains(&block_id.as_str());
            }
        }
    }

    /// A nudge was armed for the next request (`_meta.unharnessed.context_nudge`):
    /// the band it fired in (`45`, `75`, `95`: the threshold, never the fill)
    /// and the exact text that request's tail will carry. Said when it is
    /// armed, and not again for the same one: the agent publishes a nudge as
    /// long as it stands.
    pub(super) fn nudged(&mut self, now: f64, turn: usize, nudge: &Value) {
        let Some(band) = nudge.get("band").and_then(Value::as_u64) else {
            return;
        };
        let text = clean(
            nudge
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        if self.nudged.as_ref() == Some(&(band, text.clone())) {
            return;
        }
        self.nudged = Some((band, text));
        self.notice(
            now,
            turn,
            Tone::Info,
            format!(
                "The context passed {band}%: the next request carries a nudge to fold what it no longer needs."
            ),
        );
    }

    /// The forced compaction turn was admitted (`_meta.unharnessed.context_compaction_request`):
    /// the band it was issued in (absent below every band, for a `/compact`)
    /// and whether the engine escalated to it or the user asked for it. Said
    /// when it is admitted, and not again for the same one.
    pub(super) fn forced(&mut self, now: f64, turn: usize, request: &Value) {
        let band = request.get("band").and_then(Value::as_u64);
        let escalation = request.get("escalation").and_then(Value::as_bool) == Some(true);
        if self.forced == Some((band, escalation)) {
            return;
        }
        self.forced = Some((band, escalation));
        let (tone, text) = match (escalation, band) {
            // Nobody asked for this turn: the engine escalated the threshold
            // into a compaction of its own.
            (true, Some(band)) => (
                Tone::Warning,
                format!("The context passed {band}%: a compaction turn started on its own."),
            ),
            (true, None) => (
                Tone::Warning,
                "A compaction turn started on its own.".to_string(),
            ),
            // The user's own `/compact`: the prompt is on screen already.
            (false, _) => (
                Tone::Info,
                "A compaction turn started for your /compact.".to_string(),
            ),
        };
        self.notice(now, turn, tone, text);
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
        // A steer is answered only while the turn it joins runs: past its end
        // no answer can come, so the record would be kept for the life of the
        // agent and never consumed.
        self.asked.retain(|_, asked| !matches!(asked, Asked::Steer));
        // A turn settling closes what a cell of it may have left unread, and
        // a rewind reloads the plan from the branch the conversation went back to.
        self.plan.changed();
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

/// The covered refs an update names, as the model's fold header renders them:
/// a list of `mNNNNN` becomes contiguous spans (`m00012–m00019`), a string is
/// taken as it came. Any token that is not a ref is kept verbatim, so a wire
/// change can never silently drop a covered row from the screen.
fn fold_refs(value: &Value) -> String {
    let tokens: Vec<&str> = match value {
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        Value::String(text) => return clean(text),
        _ => return String::new(),
    };
    let ordinals: Option<Vec<u64>> = tokens
        .iter()
        .map(|token| token.strip_prefix('m')?.parse().ok())
        .collect();
    let Some(mut ordinals) = ordinals else {
        return tokens.join(",");
    };
    ordinals.sort_unstable();
    ordinals.dedup();
    if ordinals.is_empty() {
        return String::new();
    }
    let mut spans: Vec<String> = Vec::new();
    let (mut start, mut end) = (ordinals[0], ordinals[0]);
    for &ordinal in &ordinals[1..] {
        if ordinal == end + 1 {
            end = ordinal;
            continue;
        }
        spans.push(ref_span(start, end));
        start = ordinal;
        end = ordinal;
    }
    spans.push(ref_span(start, end));
    spans.join(",")
}

fn ref_span(start: u64, end: u64) -> String {
    if start == end {
        format!("m{start:05}")
    } else {
        format!("m{start:05}\u{2013}m{end:05}")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{Chat, Kind, Turn, TurnState};
    use super::fold_refs;

    // The failure list these cover (see the module's sibling `update`):
    // - contiguous refs are read one per token (`m00012,m00013`) instead of
    //   the span the header shows, or a gap is swallowed into one span;
    // - a wire that sends a string loses it, or a token that is not a ref is
    //   dropped from the coverage;
    // - a second update for one block adds a second block;
    // - an `expanded` transition blanks the refs the live event gave;
    // - an update with no block id invents a block;
    // - an unfolded block keeps reading as folded after the active set
    //   dropped it (the screen must follow `_meta.context.blocks`).
    fn chat() -> Chat {
        let mut chat = Chat::default();
        chat.turns.push(Turn {
            prompt: Some("go".to_string()),
            images: Vec::new(),
            rewind: None,
            wake: None,
            state: TurnState::Running,
            items: Vec::new(),
            at: 0.0,
            began: 0.0,
            ended: None,
            side: false,
            replayed: false,
        });
        chat
    }

    fn folds(chat: &Chat) -> Vec<(&str, &str, u64, u64, bool)> {
        (chat.turns[0].items.iter())
            .filter_map(|item| {
                let Kind::ContextFold {
                    block_id,
                    refs,
                    tokens_before,
                    tokens_after,
                    expanded,
                    ..
                } = &item.kind
                else {
                    return None;
                };
                Some((
                    block_id.as_str(),
                    refs.as_str(),
                    *tokens_before,
                    *tokens_after,
                    *expanded,
                ))
            })
            .collect()
    }

    #[test]
    fn refs_render_as_the_header_spans() {
        assert_eq!(
            fold_refs(&json!(["m00012", "m00013", "m00014", "m00020"])),
            "m00012\u{2013}m00014,m00020"
        );
        // Any order, duplicates collapsed.
        assert_eq!(
            fold_refs(&json!(["m00020", "m00012", "m00013", "m00012"])),
            "m00012\u{2013}m00013,m00020"
        );
        // A string is taken as it came; junk tokens are kept, never dropped.
        assert_eq!(
            fold_refs(&json!("m00012\u{2013}m00014")),
            "m00012\u{2013}m00014"
        );
        assert_eq!(fold_refs(&json!(["m00012", "x"])), "m00012,x");
        assert_eq!(fold_refs(&json!([])), "");
        assert_eq!(fold_refs(&json!(null)), "");
    }

    #[test]
    fn a_block_is_one_item_for_its_whole_life() {
        let mut chat = chat();
        chat.folded(
            0.0,
            0,
            &json!({
                "blockId": "b1",
                "refs": ["m00012", "m00013"],
                "tokensBefore": 6000,
                "tokensAfter": 200,
                "summary": "They greeted each other.",
                "expanded": false,
            }),
        );
        assert_eq!(
            folds(&chat),
            [("b1", "m00012\u{2013}m00013", 6000, 200, false)]
        );

        // The `expanded` transition carries no refs or summary: it must not
        // blank what the live event gave, and must not add a second block.
        chat.folded(1.0, 0, &json!({ "blockId": "b1", "expanded": true }));
        assert_eq!(
            folds(&chat),
            [("b1", "m00012\u{2013}m00013", 6000, 200, true)]
        );
        // The summary survives, so the opened block still reads.
        assert!(matches!(
            &chat.turns[0].items[0].kind,
            Kind::ContextFold { summary: Some(summary), .. } if summary == "They greeted each other."
        ));

        // A different block is its own item, and a nameless update is nothing.
        chat.folded(2.0, 0, &json!({ "blockId": "b2", "gain": 900 }));
        chat.folded(3.0, 0, &json!({ "refs": ["m00030"] }));
        assert_eq!(
            folds(&chat),
            [
                ("b1", "m00012\u{2013}m00013", 6000, 200, true),
                ("b2", "", 900, 0, false),
            ]
        );
    }

    #[test]
    fn the_active_set_unfolds_a_block_without_inventing_any() {
        let mut chat = chat();
        chat.folded(
            0.0,
            0,
            &json!({ "blockId": "b1", "refs": ["m00012"], "gain": 900 }),
        );
        chat.folded(
            1.0,
            0,
            &json!({ "blockId": "b2", "refs": ["m00020"], "gain": 300 }),
        );
        // b1 left the active set: it reads as unfolded. b2 is still folded.
        chat.context_seen(&json!({ "context": { "blocks": ["b2"] } }));
        assert_eq!(
            folds(&chat),
            [
                ("b1", "m00012", 900, 0, true),
                ("b2", "m00020", 300, 0, false),
            ]
        );
        // No active block at all: everything on screen is unfolded.
        chat.context_seen(&json!({ "context": { "blocks": [] } }));
        assert!(folds(&chat).iter().all(|fold| fold.4));
        // A meta without a context names no set: nothing changes, and no block
        // appears.
        chat.context_seen(&json!({ "command": { "text": "hi" } }));
        assert_eq!(folds(&chat).len(), 2);
    }
}
