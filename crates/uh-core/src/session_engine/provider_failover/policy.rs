//! The failover policy and its built-in schedule (settings `retry.failover`).

/// The provider-failover policy: per-provider retry budget and backoff
/// schedule for the failover loop (settings `retry.failover`).
///
/// When the current provider's quick-retry budget is spent and another
/// configured provider serves the same model, the failover schedule takes
/// over: exponential backoff starting at `base_delay_ms`, doubling each
/// retry, capped at `max_delay_ms`, with up to `max_retries` retries per
/// provider before switching to the next one. With no failover candidate
/// the TS quick-retry policy alone governs the turn (byte-identical
/// surfacing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderFailoverPolicy {
    pub enabled: bool,
    /// Retries per provider before switching to the next provider.
    pub max_retries: u32,
    /// First backoff delay (doubles each retry).
    pub base_delay_ms: u64,
    /// Backoff ceiling per retry.
    pub max_delay_ms: u64,
}

/// Default failover schedule: 4 retries per provider (matching the quick-retry
/// `maxRetries` default), 15s doubling backoff capped at 30s, before switching
/// to the next provider serving the model. The 15s/15s/30s/30s ladder is the
/// rate-limit schedule: a provider that answers `429 retry in 15s` is not
/// re-hit after 1-2s, and the turn gets four tries to outlast it. (SANCTIONED
/// DIVERGENCE, operator ruling 2026-09-23 "30 retries is a lot for provider
/// failures": this was 5 at a 1s base, which walked a multi-provider chain
/// into ~30 attempts; the whole-episode ceiling below still caps the chain.)
pub const DEFAULT_PROVIDER_FAILOVER_POLICY: ProviderFailoverPolicy = ProviderFailoverPolicy {
    enabled: true,
    max_retries: 4,
    base_delay_ms: 15000,
    max_delay_ms: 30000,
};

/// The whole-episode retry ceiling (SANCTIONED DIVERGENCE, operator ruling
/// 2026-09-23): the per-provider budget alone let a chain of N candidate
/// providers stack 5xN retries (the observed "Retry failed after 30
/// attempts"). The operator's standard band tops at 8 — the same anchor as
/// TS's own provider-wait `maxParks: 8` — so the chain gives up after 8
/// retries no matter how many candidates it could walk.
pub const MAX_TOTAL_PROVIDER_RETRIES: u32 = 8;
