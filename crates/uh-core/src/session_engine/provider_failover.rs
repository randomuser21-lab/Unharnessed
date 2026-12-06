//! Provider failover: the resilience loop that keeps a turn alive across
//! configured providers serving the same model.
//!
//! The TS quick-retry loop (`provider-retry.ts`, ported in
//! [`super::auto_retry`]) re-issues a failed turn on the SAME provider and
//! gives up when the retries run out. When the model is served by more than
//! one configured provider, that give-up is premature: a whole provider
//! outage (the "GLM went down and everything broke" failure mode) kills
//! sessions a sibling provider could have finished. This module generalizes
//! the TS backup-model retry (`agent-session.ts`
//! `_handleBackupModelRetry`/`_restorePrimaryModelAfterBackup`): after the
//! per-provider retry budget is spent, the turn re-routes to the next
//! configured provider serving the same model id and retries there, walking
//! the candidate chain in catalog order. The event vocabulary is the TS
//! wire (`auto_retry_start` with `reason: "backup"` and `backupModel`, and
//! `auto_retry_end` with `restoredModel` on success), so the interactive
//! surface renders the progression without new event types.
//!
//! The decision logic is pure and clock-free; the caller owns the actual
//! sleep/attempt cycle and the model switch (the session loop re-binds the
//! agent's model, thinking level, and session-log row).
//!
//! Divergences from TS (operator ruling 2026-09-23, documented per the #289
//! precedent): (1) the whole episode is capped at
//! [`MAX_TOTAL_PROVIDER_RETRIES`] retries (TS has no failover chain at all;
//! its provider-wait loop's 30-attempt class is the "30 retries" the
//! operator ruled too many — this port's chain gives up inside the
//! operator's 5-8 band, anchored like TS's own wait `maxParks: 8`);
//! (2) the default per-provider budget is the TS quick-retry `maxRetries`
//! (3), down from 5; (3) the retry waits carry ±20% jitter
//! (TS `providerRetryDelay` has none) so a fleet of retried sessions
//! spreads off the same exponential-ladder ticks; the jittered value is
//! both waited and reported, keeping the countdown honest.

mod delay;
mod driver;
mod policy;

pub use delay::failover_retry_delay_jittered;
pub use driver::run_turn_with_provider_failover;
pub use policy::{
    ProviderFailoverPolicy, DEFAULT_PROVIDER_FAILOVER_POLICY, MAX_TOTAL_PROVIDER_RETRIES,
};

#[cfg(test)]
mod tests;
