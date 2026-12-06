//! The read surface: effective/global/project views, lifecycle (reload, overrides),
//! and the getters that mirror the TS settings semantics.

use anyhow::Result;

use super::{load_scope, merged_key_count, SettingsError, SettingsManager};

use super::super::merge::deep_merge;

use super::super::storage::SettingsScope;

use super::super::types::{QueueModeSetting, Settings, ThinkingLevelSetting};

impl SettingsManager {
    /// Effective (global + project) settings.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.merged
    }
    #[must_use]
    pub fn global_settings(&self) -> &Settings {
        &self.global
    }
    #[must_use]
    pub fn project_settings(&self) -> &Settings {
        &self.project
    }
    #[must_use]
    pub fn errors(&self) -> &[SettingsError] {
        &self.errors
    }
    /// Take and clear the recorded settings errors (warnings are printed once
    /// by the CLI commands that surface them).
    pub fn drain_errors(&mut self) -> Vec<SettingsError> {
        std::mem::take(&mut self.errors)
    }
    /// Reload both scopes from storage.
    ///
    /// # Errors
    ///
    /// The current implementation never returns `Err`; scope load problems
    /// are recorded as load errors on the manager instead.
    pub fn reload(&mut self) -> Result<()> {
        let mut errors = std::mem::take(&mut self.errors);
        let (global, global_load_error) =
            load_scope(self.storage.as_ref(), SettingsScope::Global, &mut errors);
        let (project, project_load_error) =
            load_scope(self.storage.as_ref(), SettingsScope::Project, &mut errors);
        self.global = global;
        self.project = project;
        self.global_load_error = global_load_error;
        self.project_load_error = project_load_error;
        self.errors = errors;
        self.merged = deep_merge(&self.global, &self.project);
        tracing::info!(
            event = "settings_reload",
            source = self.storage.source(),
            keys = merged_key_count(&self.merged),
            errors = self.errors.len(),
        );
        Ok(())
    }
    /// Runtime overrides layered on top (CLI flags); not persisted.
    pub fn apply_overrides(&mut self, overrides: &Settings) {
        self.merged = deep_merge(&self.merged, overrides);
        self.runtime_overrides = deep_merge(&self.runtime_overrides, overrides);
    }
    /// TS `getCompactionEnabled`: the auto-compaction toggle, on until the
    /// user opts out (the merged view, like every TS settings getter).
    #[must_use]
    pub fn get_compaction_enabled(&self) -> bool {
        self.merged
            .compaction
            .as_ref()
            .and_then(|compaction| compaction.enabled)
            .unwrap_or(true)
    }

    // -- getters with TS semantics ------------------------------------------

    #[must_use]
    pub fn get_default_provider(&self) -> Option<&str> {
        self.merged.default_provider.as_deref()
    }
    #[must_use]
    pub fn get_default_model(&self) -> Option<&str> {
        self.merged.default_model.as_deref()
    }
    #[must_use]
    pub fn get_auxiliary_model(&self) -> Option<&str> {
        self.merged.auxiliary_model.as_deref()
    }
    /// TS `getImageModel`: the "provider/model-id" (or bare id) reference
    /// that serves turns attaching images on session models without image
    /// input. Malformed values behave as unset and the image-turn refusal
    /// names the setting instead.
    #[must_use]
    pub fn get_image_model(&self) -> Option<String> {
        self.merged
            .image_model
            .as_ref()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
    }
    /// The daemon-level model allowlist (settings `allowedModels`): model
    /// patterns the daemon may resolve to, enforced at every daemon
    /// model resolution (`set_model`, RLM child-model resolution, the
    /// worker startup chain) — a model outside the allowlist fails loudly,
    /// never a fallback. Rust-only guardrail (no TS equivalent); `None` is
    /// unrestricted. Read from the global scope only, so a project cannot
    /// weaken a box-level pin.
    /// A list that trims to empty behaves as unset.
    #[must_use]
    pub fn get_allowed_models(&self) -> Option<Vec<String>> {
        let patterns = self.global.allowed_models.as_ref()?;
        let patterns: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.trim().to_string())
            .filter(|pattern| !pattern.is_empty())
            .collect();
        (!patterns.is_empty()).then_some(patterns)
    }
    /// Service tier a fresh session records as its preference (TS
    /// `getDefaultServiceTier`: the setting when present, else `default`).
    /// An unrecognized setting value falls back to the same `default`.
    #[must_use]
    pub fn get_default_service_tier(&self) -> uh_types::ai::ServiceTier {
        use uh_types::ai::ServiceTier;
        self.merged
            .default_service_tier
            .as_deref()
            .and_then(|value| match value.trim().to_lowercase().as_str() {
                "auto" => Some(ServiceTier::Auto),
                "flex" => Some(ServiceTier::Flex),
                "scale" => Some(ServiceTier::Scale),
                "priority" => Some(ServiceTier::Priority),
                "default" => Some(ServiceTier::Default),
                _ => None,
            })
            .unwrap_or(ServiceTier::Default)
    }
    /// The steering queue's delivery mode (TS `steeringMode`): `all`
    /// batches every queued steering message into ONE co-delivered turn
    /// at the next turn boundary; `one-at-a-time` delivers one per turn.
    /// The product default is `all`; both modes stay selectable through
    /// the setting surface.
    #[must_use]
    pub fn get_steering_mode(&self) -> QueueModeSetting {
        self.merged.steering_mode.unwrap_or(QueueModeSetting::All)
    }
    #[must_use]
    pub fn get_follow_up_mode(&self) -> QueueModeSetting {
        self.merged
            .follow_up_mode
            .unwrap_or(QueueModeSetting::OneAtATime)
    }
    #[must_use]
    pub fn get_default_thinking_level(&self) -> Option<ThinkingLevelSetting> {
        self.merged.default_thinking_level
    }
    /// The shared provider retry policy from settings, combining the TS
    /// `getRetrySettings` and `getProviderRetrySettings` reads: the
    /// `retry.enabled`, `retry.maxRetries`, and `retry.baseDelayMs` knobs
    /// plus the `retry.provider.maxRetryDelayMs` cap.
    #[must_use]
    pub fn get_provider_retry_policy(
        &self,
    ) -> crate::session_engine::provider_retry::ProviderRetryPolicy {
        crate::session_engine::provider_retry::ProviderRetryPolicy {
            enabled: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.enabled)
                .unwrap_or(true),
            max_retries: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.max_retries)
                .map_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .max_retries,
                    |retries| retries.min(u64::from(u32::MAX)) as u32,
                ),
            base_delay_ms: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.base_delay_ms)
                .unwrap_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .base_delay_ms,
                ),
            max_retry_delay_ms: self
                .merged
                .retry
                .as_ref()
                .and_then(|retry| retry.provider.as_ref())
                .and_then(|provider| provider.max_retry_delay_ms)
                .unwrap_or(
                    crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                        .max_retry_delay_ms,
                ),
            max_delay_ms: crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                .max_delay_ms,
            max_total_retry_ms:
                crate::session_engine::provider_retry::DEFAULT_PROVIDER_RETRY_POLICY
                    .max_total_retry_ms,
        }
    }

    /// The provider-failover policy from settings (`retry.failover`).
    #[must_use]
    pub fn get_provider_failover_policy(
        &self,
    ) -> crate::session_engine::provider_failover::ProviderFailoverPolicy {
        let defaults = crate::session_engine::provider_failover::DEFAULT_PROVIDER_FAILOVER_POLICY;
        let failover = self
            .merged
            .retry
            .as_ref()
            .and_then(|retry| retry.failover.as_ref());
        crate::session_engine::provider_failover::ProviderFailoverPolicy {
            enabled: failover
                .and_then(|failover| failover.enabled)
                .unwrap_or(defaults.enabled),
            max_retries: failover
                .and_then(|failover| failover.max_retries)
                .map_or(defaults.max_retries, |retries| {
                    retries.min(u64::from(u32::MAX)) as u32
                }),
            base_delay_ms: failover
                .and_then(|failover| failover.base_delay_ms)
                .unwrap_or(defaults.base_delay_ms),
            max_delay_ms: failover
                .and_then(|failover| failover.max_delay_ms)
                .unwrap_or(defaults.max_delay_ms),
        }
    }

    /// The quota-park policy from settings
    /// (`retry.provider.waitForUsage`; TS #2375): whether resets beyond
    /// the bounded wait park the session, the per-park ceiling (clamped
    /// to one week), and the per-episode park budget. Only the park keys
    /// have a consumer until a wait-for-usage port lands.
    #[must_use]
    pub fn get_provider_park_policy(
        &self,
    ) -> crate::session_engine::provider_park::ProviderParkPolicy {
        let defaults = crate::session_engine::provider_park::DEFAULT_PROVIDER_PARK_POLICY;
        let wait = self
            .merged
            .retry
            .as_ref()
            .and_then(|retry| retry.provider.as_ref())
            .and_then(|provider| provider.wait_for_usage.as_ref());
        crate::session_engine::provider_park::ProviderParkPolicy {
            pause_until_reset: wait
                .and_then(|wait| wait.pause_until_reset)
                .unwrap_or(defaults.pause_until_reset),
            max_pause_ms: wait
                .and_then(|wait| wait.max_pause_ms)
                .unwrap_or(defaults.max_pause_ms),
            max_parks: wait
                .and_then(|wait| wait.max_parks)
                .map_or(defaults.max_parks, |parks| {
                    parks.min(u64::from(u32::MAX)) as u32
                }),
        }
    }

    /// `requestTiming`: unset means OFF — the per-request timing timeline
    /// is opt-in, exactly the TS default (`getRequestTiming`).
    #[must_use]
    pub fn get_request_timing(&self) -> bool {
        self.merged.request_timing.unwrap_or(false)
    }
    #[must_use]
    pub fn get_session_dir(&self) -> Option<std::path::PathBuf> {
        let session_dir = self.merged.session_dir.as_ref()?;
        let home = uh_types::platform::home_dir()?;
        Some(if session_dir == "~" {
            home
        } else if let Some(rest) = session_dir.strip_prefix("~/") {
            home.join(rest)
        } else {
            session_dir.into()
        })
    }
}
