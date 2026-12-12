use super::{
    auxiliary_model, compaction, image_model_routing, ipython_state, provider_adapter, AgentSession,
};

impl AgentSession {
    /// Install the image-model routing host seam (the headless surfaces'
    /// settings + registry + pinned stream target); `None` keeps image
    /// turns on the session model.
    pub fn set_image_model_router(
        &mut self,
        router: Option<image_model_routing::ImageModelRouter>,
    ) {
        self.image_model_router = router;
    }

    /// The dispatch-time routing decision for one admitted batch (TS
    /// `_imageModelOverrideForTurns` at commit): when the batch attaches
    /// image blocks the session model cannot serve, the host's route
    /// takes the stream target and the agent's per-run override, so the
    /// run serves on the configured image model while the session model
    /// keeps identifying the session. The fresh decision of EVERY admitted
    /// batch (image-free included) re-evaluates the route, so retries and
    /// post-compaction continuations of a routed turn keep serving it and
    /// the next image-free batch returns to the session model. `Err` fails
    /// the turn with the actionable refusal.
    pub(super) async fn apply_image_model_routing(
        &self,
        images: &[uh_agent::types::ImageContent],
    ) -> anyhow::Result<()> {
        let Some(router) = self.image_model_router.as_ref() else {
            return Ok(());
        };
        // The prior episode never outlives this admission (TS
        // `_clearModelOverrideWhenIdle`: an explicit selection wins over
        // routing lingering from the last dispatched turn, and the next
        // dispatch re-evaluates against the new selection). The settle
        // runs only while no run streams — the winner of an admission
        // race keeps its own live serving target — and its still-routed
        // guard leaves a mid-idle model switch alone, so the capture this
        // batch's decision reads is always the live session model, never
        // one from before a switch.
        if !self.agent.is_streaming().await {
            (router.swap_target)(None);
            self.agent.set_model_override(None);
        }
        let carries_images = !images.is_empty();
        // The live thinking level (the agent state's, matching
        // `output_reserve`'s read) rides the decision: a mid-run
        // `/effort` or model switch must not route with the build-time
        // level.
        let live_level = provider_adapter::model_thinking_level(self.agent.thinking_level().await);
        let route = (router.decide)(carries_images, live_level).map_err(anyhow::Error::msg)?;
        let Some(resolved) = route.as_ref() else {
            (router.swap_target)(None);
            self.agent.set_model_override(None);
            return Ok(());
        };
        (router.swap_target)(Some(resolved));
        // Typed conversion is infallible (no wire-shape failure to unwind).
        let agent_model = uh_agent::types::Model::from(resolved.model.clone());
        self.agent
            .set_model_override(Some(uh_agent::agent::AgentModelOverride {
                model: agent_model,
                thinking_level: crate::session_engine::provider_adapter::map_thinking_level(
                    resolved.thinking_level,
                ),
            }));
        Ok(())
    }

    /// Override the compaction settings from the session's resolved
    /// settings (TS `getCompactionSettings`); the engine wiring calls this
    /// so `/compact` honors `compaction.keepRecentTokens`/`reserveTokens`
    /// like the TS product instead of the defaults.
    pub fn set_compaction_settings(&self, settings: compaction::CompactionSettings) {
        *self
            .compaction
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
    }

    /// Install the forcing policy (`compaction.agentDriven` / `forceTurn`) the
    /// turn boundaries read: agent-driven mode owns the nudges and the forced
    /// turn, `forceTurn = false` keeps the nudges and cuts the escalation.
    pub fn set_forcing_policy(&self, policy: super::compact_session::nudge::ForcingPolicy) {
        *self
            .forcing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = policy;
    }

    /// Adopt the nudge / escalation state the request-build seam already holds:
    /// the engine wiring builds it before the session exists (the transform
    /// closure needs it at agent construction), so the session takes that very
    /// `Arc` instead of its own. Both sides must share ONE state: the seam takes
    /// the pending nudge, the boundaries write it.
    pub fn adopt_nudge_state(
        &mut self,
        state: std::sync::Arc<tokio::sync::Mutex<super::compact_session::nudge::NudgeState>>,
    ) {
        self.nudge = state;
    }

    /// Install the auxiliary-model routing context (TS #2411's
    /// `_resolveAuxiliaryModel` settings/registry access); the engine
    /// wiring calls this so compaction summaries resolve through the
    /// `auxiliaryModel` setting. Without it every summarizer stays on the
    /// session model.
    pub fn set_auxiliary_model_context(&mut self, context: auxiliary_model::AuxiliaryModelContext) {
        self.auxiliary_model = Some(context);
    }

    /// Install the request-timing averages store the engine wiring owns
    /// (the store its instrumented stream seam feeds at each completed
    /// request), so the usage report reads the live session averages.
    pub fn set_timing_stats(
        &mut self,
        stats: std::sync::Arc<super::request_timing::RequestTimingStats>,
    ) {
        self.timing_stats = stats;
    }

    /// Install the skill inventory `/skill:<name>` submissions expand
    /// against (TS reads the resource loader at expansion time; the Rust
    /// session snapshots the engine's loaded list here).
    pub fn set_skills(&mut self, skills: Vec<crate::skills::Skill>) {
        self.skills = skills;
    }

    /// Install the engine's prompt builder, which a model switch calls.
    pub fn set_system_prompt_for(&mut self, prompt_for: Option<super::SystemPromptFor>) {
        self.system_prompt_for = prompt_for;
    }

    /// Bind the kernel-state probe behind the post-compaction
    /// `ipython_state` notice (the engine wiring hands over the session's
    /// kernel provisioner, TS `AgentSession._ipythonKernelProvisioner`).
    /// Without a probe no notice lands: sessions without a kernel keep
    /// the pre-notice compaction flow.
    pub fn set_kernel_state_probe(
        &mut self,
        probe: Option<std::sync::Arc<dyn ipython_state::CompactionKernelProbe>>,
    ) {
        self.kernel_state = probe;
    }

    /// Whether automatic compaction is enabled for this session (the TS
    /// `getCompactionSettings().enabled` gate the automatic arms check
    /// before any trigger).
    pub fn auto_compaction_enabled(&self) -> bool {
        self.compaction
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled
    }

    /// The resolved compaction settings (TS `getCompactionSettings`): the
    /// in-run continuation consult reads the threshold headroom without
    /// owning the session (a compaction in flight owns it across its
    /// model turn).
    pub fn compaction_settings(&self) -> compaction::CompactionSettings {
        *self
            .compaction
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
