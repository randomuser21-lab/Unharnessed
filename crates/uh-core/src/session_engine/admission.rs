use std::sync::atomic::Ordering;

use super::slash_commands::parse_session_command;
use super::{
    session_message_to_loop, user_prompt_message, AgentSession, PromptOptions, PromptOutcome,
    SessionAgentMessage, SessionSlashCommand, StreamingBehavior,
};

impl AgentSession {
    /// Submit a prompt. Session commands (`/compact`)
    /// are recognized before admission and never reach the model.
    ///
    /// # Errors
    ///
    /// Returns the underlying prompt admission error (see
    /// [`AgentSession::prompt_with_images`]).
    pub async fn prompt(
        &self,
        text: &str,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        self.prompt_with_images(text, Vec::new(), options).await
    }

    /// Admit an injected custom message as the turn's prompt (TS
    /// `_promptInjectedMessage` -> `_createPreparedTurnAction(..., {
    /// message })` -> `agent.prompt([customMessage])`): the loop context
    /// and the transcript hold ONE representation of the turn — the
    /// custom row itself, appended by the loop's `message_end` — while
    /// the provider request carries its user-role view (the loop-boundary
    /// `convert_to_llm` conversion, TS `convertToLlm`). The injected
    /// content is never template-expanded or command-parsed (TS injected
    /// turns skip `_normalizeSubmission`).
    ///
    /// # Errors
    ///
    /// Returns an error when the session is already busy, when the pending
    /// digest row cannot be captured, or when the agent rejects the
    /// injected prompt.
    pub async fn prompt_injected_message(
        &self,
        message: &uh_types::session::CustomMessage,
    ) -> anyhow::Result<PromptOutcome> {
        self.prompt_injected_messages(std::slice::from_ref(message))
            .await
    }

    /// Admit several injected custom messages as one turn's prompt (the
    /// `bash()` notices that came due together), in order.
    ///
    /// # Errors
    ///
    /// The same as [`AgentSession::prompt_injected_message`].
    pub async fn prompt_injected_messages(
        &self,
        messages: &[uh_types::session::CustomMessage],
    ) -> anyhow::Result<PromptOutcome> {
        // Like a normal prompt, an injected turn first clears any side
        // lane left by a `/btw`: without this the injected turn's rows
        // would be appended under a still-suppressed persistence lane
        // and a later cleanup would truncate them away with the side
        // rows.
        self.side_cleanup().await;
        let busy = self.agent.is_streaming().await;
        if busy {
            anyhow::bail!(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
            );
        }
        // The dispatch-time routing decision fires for every dispatched
        // turn (TS `_startPreparedTurnActions` runs it per prepared turn
        // action): an injected row never carries images, so it clears a
        // route left behind by the previous dispatched turn. Routing runs
        // BEFORE the pending rows are drained, so a routing failure
        // leaves them queued for the next admitted turn.
        if let Err(error) = self.apply_image_model_routing(&[]).await {
            return Err(error);
        }
        let pending_rows = self.take_next_turn_custom_rows();
        let mut prompt_messages = Vec::with_capacity(pending_rows.len() + messages.len());
        for row in &pending_rows {
            match session_message_to_loop(&SessionAgentMessage::Custom(row.clone())) {
                Some(message) => prompt_messages.push(message),
                None => tracing::warn!(
                    custom_type = %row.custom_type,
                    "pending next-turn row does not convert to a loop message; dropping it"
                ),
            }
        }
        for message in messages {
            match session_message_to_loop(&SessionAgentMessage::Custom(message.clone())) {
                Some(loop_message) => prompt_messages.push(loop_message),
                None => {
                    // The injected row itself is refused; the pending
                    // rows were only drained for this attempt and go
                    // back to the front of the queue.
                    self.requeue_next_turn_rows(pending_rows);
                    anyhow::bail!("injected custom message conversion failed");
                }
            }
        }
        if let Err(error) = self
            .agent
            .prompt(uh_agent::agent::AgentPromptInput::Messages(prompt_messages))
            .await
        {
            self.requeue_next_turn_rows(pending_rows);
            return Err(error);
        }
        Ok(PromptOutcome::Prompt)
    }

    /// Classify a prompt as a session command without admitting it: the
    /// same expansion-plus-grammar parse `prompt` applies. Host turn loops
    /// use this to keep their pre-turn compaction arms off the
    /// session-command path (TS session commands never reach
    /// `_prepareForCommit`, so `_runPreTurnCompaction` never fires for
    /// them).
    pub fn classify_session_command(&self, text: &str) -> Option<SessionSlashCommand> {
        let normalized = crate::skills::expand_prompt_template(text, &self.prompt_templates);
        parse_session_command(&self.slash_commands, &normalized)
    }

    /// Prompt with images attached (the ACP prompt-capability path). Busy
    /// sessions queue the text and images together as one follow-up batch,
    /// so an admitted prompt never loses its images to a queue race.
    ///
    /// # Errors
    ///
    /// Returns an error when the prompt fails validation, the session is
    /// busy under its admission rule, or the agent rejects the turn.
    pub async fn prompt_with_images(
        &self,
        text: &str,
        images: Vec<uh_agent::types::ImageContent>,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        // A normal turn first clears any side lane left by a `/btw`, so the
        // side question never rides the main context.
        self.side_cleanup().await;
        self.prompt_with_images_inner(text, images, options, false)
            .await
    }

    /// A side question (`/btw`): the agent answers it, but the turn leaves the
    /// session log and the live context unchanged. The persistence listener is
    /// muted for the turn and the live transcript is truncated back to the mark
    /// taken here, so the main conversation is byte-for-byte as it was. The
    /// caller streams the answer as a transient follow-up; nothing is recorded.
    ///
    /// # Errors
    ///
    /// The same as [`Self::prompt_with_images`].
    pub async fn side_prompt(
        &self,
        text: &str,
        images: Vec<uh_agent::types::ImageContent>,
        options: PromptOptions,
    ) -> anyhow::Result<PromptOutcome> {
        // The busy check comes BEFORE `side_enter`: entering the side
        // lane mutes persistence and records a truncation mark, so a
        // side prompt admitted as a queued follow-up of a busy main turn
        // would leave the lane suppressed while the main turn appends
        // its rows past the mark — and the next cleanup would
        // truncate those main-turn rows out of the live context (and
        // they were never persisted). When busy, the inner admission
        // applies its normal streaming behavior and no side lane is
        // entered; the question then runs (and persists) as an ordinary
        // follow-up instead of being silently muted.
        if self.agent.is_streaming().await {
            return self
                .prompt_with_images_inner(text, images, options, false)
                .await;
        }
        self.side_enter().await;
        let result = self
            .prompt_with_images_inner(text, images, options, true)
            .await;
        match &result {
            // Admitted as a side turn: the lane stays in place while it
            // streams; the next normal/injected prompt cleans it up.
            Ok(PromptOutcome::Prompt) => result,
            // A session command or a refused admission never ran a side
            // turn, so nothing may stay muted or marked.
            _ => {
                self.side_cleanup().await;
                result
            }
        }
    }

    /// Mute persistence and mark where the live context stands, so the side
    /// turn's rows can be dropped afterwards. A previous side lane is cleaned
    /// first (back-to-back `/btw`).
    async fn side_enter(&self) {
        self.side_cleanup().await;
        let mut len = 0;
        self.agent
            .mutate_messages(|messages| len = messages.len())
            .await;
        *self
            .side
            .mark
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(len);
        self.side.suppress.store(true, Ordering::Relaxed);
    }

    /// Drop the side lane's rows from the live context and unmute persistence.
    /// A no-op when no side turn is outstanding.
    async fn side_cleanup(&self) {
        let mark = self
            .side
            .mark
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        self.side.suppress.store(false, Ordering::Relaxed);
        if let Some(mark) = mark {
            self.agent
                .mutate_messages(|messages| messages.truncate(mark))
                .await;
        }
    }

    async fn prompt_with_images_inner(
        &self,
        text: &str,
        images: Vec<uh_agent::types::ImageContent>,
        options: PromptOptions,
        side: bool,
    ) -> anyhow::Result<PromptOutcome> {
        // TS `_finishSubmissionNormalization` order: skill commands expand
        // first (`/skill:<name>` into its `<skill>` block), prompt templates
        // second.
        let (skill_expanded, _) = crate::skills::expand_skill_command(text, &self.skills);
        let normalized =
            crate::skills::expand_prompt_template(&skill_expanded, &self.prompt_templates);

        if let Some(command) = parse_session_command(&self.slash_commands, &normalized) {
            return Ok(PromptOutcome::SessionCommand(command));
        }

        let busy = self.agent.is_streaming().await;
        // The admission decision in the shared log: a busy session that
        // steers or queues is the normal path, not a failure.
        tracing::debug!(
            event = "admission",
            outcome = if busy { "busy" } else { "admitted" },
            count = images.len(),
        );
        if busy && options.streaming_behavior.is_none() {
            anyhow::bail!(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
            );
        }
        if busy && side {
            // A side lane is already entered (or about to be queued):
            // a side question must never join the running main turn as
            // a steer/follow-up, because the lane's suppression and
            // truncation mark would then cover the main turn's rows.
            // This re-check closes the race between `side_prompt`'s
            // busy check and the admission decision here.
            anyhow::bail!(
                "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message."
            );
        }
        // User messages persist through the loop's `message_end` event (the
        // persistence subscription in `from_session_arc`), matching the TS
        // reference: `_processAgentEvent` is the only appendMessage path for
        // user prompts. Appending here as well would double-persist.

        if busy {
            let message = user_prompt_message(&normalized, &images);
            match options.streaming_behavior {
                Some(StreamingBehavior::Steer) => self.agent.steer(message),
                Some(StreamingBehavior::FollowUp) => self.agent.follow_up(message),
                None => unreachable!("busy without a streaming behavior errors above"),
            }
        } else {
            // The dispatch-time image-model routing decision (TS
            // `_imageModelOverrideForTurns` at commit): an image-attaching
            // batch routes to the host's configured image model or fails
            // with the actionable refusal, never silently downgrading the
            // images to placeholders.
            self.apply_image_model_routing(&images).await?;
            // The turn's prompt messages (TS preparedMessages). The
            // pending rows stay in hand until the prompt is admitted:
            // if `agent.prompt` refuses (a concurrent admission won the
            // run slot), they are requeued at the front — draining
            // them unconditionally here used to lose boot/restore rows
            // on exactly that failure.
            let pending_rows = self.take_next_turn_custom_rows();
            let mut prompt_messages = Vec::with_capacity(pending_rows.len() + 1);
            for row in &pending_rows {
                match session_message_to_loop(&SessionAgentMessage::Custom(row.clone())) {
                    Some(message) => prompt_messages.push(message),
                    None => tracing::warn!(
                        custom_type = %row.custom_type,
                        "pending next-turn row does not convert to a loop message; dropping it"
                    ),
                }
            }
            prompt_messages.push(user_prompt_message(&normalized, &images));
            if let Err(error) = self
                .agent
                .prompt(uh_agent::agent::AgentPromptInput::Messages(prompt_messages))
                .await
            {
                self.requeue_next_turn_rows(pending_rows);
                // A concurrent admission won the agent's run slot: this
                // prompt never started, so its route must not survive. The
                // unwind only happens while NO run streams - the winner's
                // live run keeps its own serving target (an idle slot means
                // our route never served a request; a streaming one belongs
                // to the winner). TS decides per prepared action inside the
                // same commit fence, so its single-threaded commit cannot
                // observe this race at all; the headless surfaces serialize
                // prompt admissions (one ACP prompt turn per session, the
                // print loop's sequential awaits) besides.
                if !self.agent.is_streaming().await {
                    if let Some(router) = self.image_model_router.as_ref() {
                        (router.swap_target)(None);
                        self.agent.set_model_override(None);
                    }
                }
                return Err(error);
            }
        }
        Ok(PromptOutcome::Prompt)
    }

    /// A message to steer the running run with (TS `steer`), normalized
    /// like a prompt: `Agent::steer` has it join the run before its next
    /// model call.
    ///
    /// # Errors
    ///
    /// A session command cannot join a run; neither can images the run's
    /// model cannot read (the image model serves a turn of their own).
    pub async fn steer_message(
        &self,
        text: &str,
        images: Vec<uh_agent::types::ImageContent>,
    ) -> anyhow::Result<uh_agent::types::AgentMessage> {
        let (skill_expanded, _) = crate::skills::expand_skill_command(text, &self.skills);
        let normalized =
            crate::skills::expand_prompt_template(&skill_expanded, &self.prompt_templates);
        if parse_session_command(&self.slash_commands, &normalized).is_some() {
            anyhow::bail!("A command cannot join a running turn.");
        }
        if let (false, Some(router)) = (images.is_empty(), self.image_model_router.as_ref()) {
            let level =
                super::provider_adapter::model_thinking_level(self.agent.thinking_level().await);
            if (router.decide)(true, level)
                .map_err(anyhow::Error::msg)?
                .is_some()
            {
                anyhow::bail!("This model cannot read images: they wait for a turn of their own.");
            }
        }
        Ok(user_prompt_message(&normalized, &images))
    }

    /// Queue one custom row for the next admitted turn (TS
    /// `_pendingNextTurnMessages.push`): the row rides the turn's prompt
    /// messages ahead of the prompt's own user row.
    pub fn queue_next_turn_row(&self, message: uh_types::session::CustomMessage) {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(message);
    }

    /// Adopt a shared next-turn mailbox (the engine's restore-notice
    /// seam): rows a kernel boot already parked before the session existed
    /// merge in, and later pushes land in the same queue the next admitted
    /// turn drains. The kernel provisioner outlives the construction order
    /// (its restore fires from a background boot), so the notice needs a
    /// mailbox shared across the build boundary rather than a callback
    /// bound to a session that does not exist yet.
    pub fn adopt_next_turn_rows(
        &mut self,
        shared: std::sync::Arc<std::sync::Mutex<Vec<uh_types::session::CustomMessage>>>,
    ) {
        let own_rows: Vec<_> = {
            let mut own = self
                .pending_next_turn_rows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            own.drain(..).collect()
        };
        {
            let mut next = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // The shared mailbox is authoritative: rows parked pre-build
            // (a restore that finished during construction) come first,
            // then anything this session queued before adoption.
            next.extend(own_rows);
        }
        self.pending_next_turn_rows = shared;
    }

    /// Drain the queued next-turn rows (TS `_takePendingNextTurnMessages`):
    /// the admitting turn owns them; an empty take leaves nothing for later
    /// turns. Admission paths that can still fail after draining use
    /// [`Self::take_next_turn_custom_rows`] / [`Self::requeue_next_turn_rows`]
    /// instead, so a refused prompt hands its pending rows back.
    pub fn take_next_turn_rows(
        &self,
    ) -> impl std::future::Future<Output = Vec<uh_agent::types::AgentMessage>> {
        let rows = self.take_next_turn_custom_rows();
        std::future::ready(
            rows.iter()
                .filter_map(|row| {
                    let converted =
                        session_message_to_loop(&SessionAgentMessage::Custom(row.clone()));
                    if converted.is_none() {
                        tracing::warn!(
                            custom_type = %row.custom_type,
                            "pending next-turn row does not convert to a loop message; dropping it"
                        );
                    }
                    converted
                })
                .collect(),
        )
    }

    /// Drain the queued pending custom rows without converting them, so
    /// the caller can hand them back verbatim if admission then fails.
    fn take_next_turn_custom_rows(&self) -> Vec<uh_types::session::CustomMessage> {
        self.pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    /// Put rows drained for a failed admission back at the FRONT of the
    /// pending queue (they are older than anything queued meanwhile), so
    /// the next admitted turn still carries them.
    fn requeue_next_turn_rows(&self, rows: Vec<uh_types::session::CustomMessage>) {
        if rows.is_empty() {
            return;
        }
        let mut pending = self
            .pending_next_turn_rows
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut restored = rows;
        restored.extend(pending.drain(..));
        *pending = restored;
    }
}
