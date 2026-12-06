//! The failover backoff schedule: the per-provider retry policy the loop derives
//! from the failover settings, and the jittered delay one retry waits for.

use super::policy::ProviderFailoverPolicy;
use crate::session_engine::provider_retry::{
    provider_retry_delay_jittered, ProviderRetryDelay, ProviderRetryPolicy,
};

/// The per-provider retry policy the failover loop derives from the failover
/// schedule plus the TS server-requested-wait cap. The `enabled` flag and the
/// wall-clock budget come from the quick-retry policy: a turn with retries
/// turned off never walks the failover chain either.
fn per_provider_policy(
    failover: &ProviderFailoverPolicy,
    quick_policy: &ProviderRetryPolicy,
) -> ProviderRetryPolicy {
    ProviderRetryPolicy {
        enabled: quick_policy.enabled,
        max_retries: failover.max_retries,
        base_delay_ms: failover.base_delay_ms,
        max_retry_delay_ms: quick_policy.max_retry_delay_ms,
        max_delay_ms: failover.max_delay_ms,
        max_total_retry_ms: quick_policy.max_total_retry_ms,
    }
}

/// Jittered backoff delay before retry `attempt` (1-based) on one provider:
/// `base_delay_ms` doubling each retry, capped at `max_delay_ms`, jittered by
/// `rand01` (the exponential only), then floored by a server-requested wait
/// (`Retry-After`) so a retry never lands before the server's deadline.
#[must_use]
pub fn failover_retry_delay_jittered(
    attempt: u32,
    retry_after_ms: Option<u64>,
    failover: &ProviderFailoverPolicy,
    quick_policy: &ProviderRetryPolicy,
    rand01: f64,
) -> ProviderRetryDelay {
    provider_retry_delay_jittered(
        attempt,
        retry_after_ms,
        &per_provider_policy(failover, quick_policy),
        rand01,
    )
}
