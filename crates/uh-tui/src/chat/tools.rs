use uh_types::acp::meta::{
    UnharnessedCompactionMeta, UnharnessedContextCompactionRequestMeta, UnharnessedContextFoldMeta,
    UnharnessedContextNudgeMeta, UnharnessedEventPhase, UnharnessedOutcome, UnharnessedSessionMeta,
};
use uh_types::acp::types::{AcpToolStatus, ToolCallContent};

use super::wire;
use super::{
    clean, compacts, Asked, Chat, Kind, Ran, Stream, Tone, ToolStatus, TurnState, Value, WAVE_KEEP,
};

impl Chat {
    pub(super) fn tool_done(
        &mut self,
        turn: usize,
        tool_call_id: &str,
        status: Option<AcpToolStatus>,
        content: Option<&[ToolCallContent]>,
        meta: &UnharnessedSessionMeta,
    ) {
        let Some(Kind::Tool {
            status: call_status,
            ran,
            output,
            error,
            images,
            ..
        }) = self.turns[turn]
            .items
            .iter_mut()
            .map(|item| &mut item.kind)
            .find(|kind| matches!(kind, Kind::Tool { id, .. } if id == tool_call_id))
        else {
            return;
        };
        match status {
            Some(AcpToolStatus::Completed) => *call_status = ToolStatus::Done,
            Some(AcpToolStatus::Failed) => *call_status = ToolStatus::Failed,
            _ => {}
        }
        if let Some(blocks) = content {
            let text: Vec<&str> = blocks
                .iter()
                .map(|block| block.content.text.as_str())
                .collect();
            *output = Some(clean(&text.join("\n")));
        }
        // The rich kernel output rides `_meta.ipython`: what the cell put into
        // context, and the exception it raised.
        if let Some(ipython) = &meta.ipython {
            *images = ipython.attachments.len();
            // A cell that raised ran to its end for the agent (its traceback is
            // its result); here it failed.
            if let Some(name) = &ipython.error_ename {
                *error = Some(clean(name));
                *call_status = ToolStatus::Failed;
            }
        }
        let python = *ran == Ran::Python;
        self.turns[turn].touch();
        // The plan is written from a Python cell (`todo.*` host requests) and
        // from nowhere else: a cell that ended may have written it.
        if python {
            self.plan.changed();
        }
    }

    /// Reasoning opening and closing, a command's answer, a cut answer; the
    /// end of a turn the agent started.
    pub(super) fn info(
        &mut self,
        now: f64,
        turn: usize,
        meta: &UnharnessedSessionMeta,
        raw: &Value,
    ) {
        if let Some(end) = &meta.turn_end {
            let state = match end.state.as_str() {
                wire::TURN_CANCELLED => TurnState::Cancelled,
                wire::TURN_FAILED => {
                    TurnState::Failed(clean(end.error.as_deref().unwrap_or("The turn failed.")))
                }
                _ => TurnState::Done,
            };
            self.end(now, turn, state);
            return;
        }
        if let Some(thinking) = &meta.thinking {
            match thinking.state.as_str() {
                wire::THINKING_START => {
                    // It shows at once, before its words (if they ever come).
                    self.push(
                        now,
                        turn,
                        Kind::Thought {
                            stream: Stream::default(),
                            started: now,
                            ended: None,
                        },
                    );
                    self.streaming = Some((true, thinking.message_id.clone()));
                    self.thinking = Some((turn, self.turns[turn].items.len() - 1));
                }
                wire::THINKING_END => self.settle(now),
                _ => {}
            }
        }
        if meta.output_limit == Some(true) {
            self.push(
                now,
                turn,
                Kind::Notice {
                    tone: Tone::Info,
                    text: "The answer hit the output limit; the agent went on.".to_string(),
                },
            );
        }
        if let Some(command) = &meta.command {
            let tone = match command.severity.as_str() {
                wire::SEVERITY_ERROR => Tone::Error,
                wire::SEVERITY_WARNING => Tone::Warning,
                _ => Tone::Info,
            };
            let text = clean(&command.text);
            self.notice(now, turn, tone, text);
        }
        if let Some(compaction) = &meta.compaction {
            self.compacted(now, turn, compaction);
        }
        // The journal's own events ride the `_meta` namespace (the ACP wire
        // never grows a root-level kind for a non-standard field): a block
        // that was just journaled, and the active set that says which of the
        // blocks on screen were unfolded since.
        if let Some(fold) = wire::fold_value(raw) {
            self.folded(now, turn, fold);
        }
        // What the dynamic compaction decided on this turn's own context: a
        // nudge armed for the next request, and the forced compaction turn it
        // can escalate to. Both leave no trace otherwise, and the turn they
        // cause lands with no word of why.
        if let Some(nudge) = &meta.context_nudge {
            self.nudged(now, turn, nudge);
        }
        if let Some(request) = &meta.context_compaction_request {
            self.forced(now, turn, request);
        }
        self.context_seen(raw);
        // Our prompt ends with its answer; a turn the agent started, here.
        if meta.phase == Some(UnharnessedEventPhase::ResponseBoundary)
            && Some(turn) != self.sent_turn
        {
            let state = if meta.outcome == Some(UnharnessedOutcome::Error) {
                let error = meta.error.as_deref();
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
    pub(super) fn compacted(
        &mut self,
        now: f64,
        turn: usize,
        compaction: &UnharnessedCompactionMeta,
    ) {
        let Some(tokens) = compaction.tokens_before else {
            return self.unmark();
        };
        let summary = (compaction.summary.as_deref())
            .map(clean)
            .filter(|summary| !summary.trim().is_empty());
        let marked = self.compacting.take().and_then(|(turn, at)| {
            let item = self.turns.get_mut(turn)?.items.get_mut(at)?;
            matches!(item.kind, Kind::Compaction { ended: None, .. }).then_some((turn, item))
        });
        let mut rewritten = None;
        if let Some((marked_turn, item)) = marked {
            let auto = matches!(item.kind, Kind::Compaction { auto: true, .. });
            item.kind = Kind::Compaction {
                auto,
                ended: Some(now),
                tokens,
                summary: summary.clone(),
            };
            rewritten = Some(marked_turn);
        }
        if let Some(marked_turn) = rewritten {
            self.turns[marked_turn].touch();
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
            self.turns[turn].touch();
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
        // The event, once into the contract's struct, which defaults the counts
        // a partial one leaves out. A `refs` list written as a string is the
        // one shape it does not have, and is read as it came.
        let typed = serde_json::from_value::<UnharnessedContextFoldMeta>(update.clone()).ok();
        let Some(block_id) = typed
            .as_ref()
            .map(|fold| fold.block_id.as_str())
            .or_else(|| wire::field(update, "blockId"))
        else {
            return;
        };
        let block_id = clean(block_id);
        if block_id.is_empty() {
            return;
        }
        // The counts are read by presence, not by value: the contract defaults
        // them, and a later event that names only what changed must not zero
        // what the one before it gave.
        let before = wire::count(update, "tokensBefore");
        let tokens_after = wire::count(update, "tokensAfter");
        let gain = wire::count(update, "gain");
        let summary = typed
            .as_ref()
            .and_then(|fold| fold.summary.as_deref())
            .map(clean)
            .filter(|summary| !summary.trim().is_empty());
        let expanded = typed
            .as_ref()
            .and_then(|fold| fold.expanded)
            .unwrap_or_else(|| wire::flag(update, "expanded"));
        let refs = match &typed {
            Some(fold) if !fold.refs.is_empty() => ref_spans(&fold.refs),
            Some(fold) if !fold.coverage_refs.is_empty() => ref_spans(&fold.coverage_refs),
            _ => (update.get("refs"))
                .or_else(|| update.get("coverageRefs"))
                .map_or_else(String::new, fold_refs),
        };
        // A resume replay may carry less than the live event did: keep what
        // the screen already knows rather than blanking it.
        let found = (self.turns.iter_mut().enumerate()).find_map(|(index, turn)| {
            turn.items
                .iter_mut()
                .find(|item| {
                    matches!(&item.kind, Kind::ContextFold { block_id: known, .. } if *known == block_id)
                })
                .map(|item| (index, item))
        });
        if let Some((index, item)) = found {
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
            if let Some(before) = before {
                *known_before = before;
            }
            if let Some(after) = tokens_after {
                *known_after = after;
            }
            if summary.is_some() {
                *known_summary = summary;
            }
            *known_expanded |= expanded;
            self.turns[index].touch();
            return;
        }
        self.push(
            now,
            turn,
            Kind::ContextFold {
                block_id,
                refs,
                tokens_before: before.unwrap_or(0).max(gain.unwrap_or(0)),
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
        // The active set as it came: the contract's context payload carries
        // every count beside the blocks, and an event that names only them is
        // legitimate (`UnharnessedContextMeta` would reject it).
        let Some(blocks) = meta
            .get("context")
            .and_then(|context| context.get("blocks"))
        else {
            return;
        };
        let Ok(active) = serde_json::from_value::<Vec<String>>(blocks.clone()) else {
            return;
        };
        for item in (self.turns.iter_mut()).flat_map(|turn| turn.items.iter_mut()) {
            if let Kind::ContextFold {
                block_id, expanded, ..
            } = &mut item.kind
            {
                *expanded = !active.contains(block_id);
            }
        }
    }

    /// A nudge was armed for the next request (`_meta.unharnessed.context_nudge`):
    /// the band it fired in (`45`, `75`, `95`: the threshold, never the fill)
    /// and the exact text that request's tail will carry. Said when it is
    /// armed, and not again for the same one: the agent publishes a nudge as
    /// long as it stands.
    pub(super) fn nudged(&mut self, now: f64, turn: usize, nudge: &UnharnessedContextNudgeMeta) {
        let band = nudge.band;
        let text = clean(&nudge.text);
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
    pub(super) fn forced(
        &mut self,
        now: f64,
        turn: usize,
        request: &UnharnessedContextCompactionRequestMeta,
    ) {
        let band = request.band;
        let escalation = request.escalation;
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
            ending.touch();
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
    let tokens: Vec<String> = match value {
        Value::Array(values) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Value::String(text) => return clean(text),
        _ => return String::new(),
    };
    ref_spans(&tokens)
}

/// The spans those refs name, in order, duplicates collapsed.
fn ref_spans(refs: &[String]) -> String {
    let tokens: Vec<&str> = refs.iter().map(String::as_str).collect();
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
        uh_types::session::entry_ref(start)
    } else {
        format!(
            "{}\u{2013}{}",
            uh_types::session::entry_ref(start),
            uh_types::session::entry_ref(end)
        )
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
            ..Turn::new(0.0, TurnState::Running)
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
