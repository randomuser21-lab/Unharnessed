//! Cooperative abort signal for kernel operations.
//!
//! Port of the TypeScript `AbortSignal` usage: aborting a cell interrupts the
//! kernel out-of-band, aborting a start cancels the wait, and an already
//! aborted signal short-circuits the operation.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

/// Retires the per-source relays of [`AbortSignal::any`] once the merged
/// signal is dropped: an abandoned merge (nobody aborts it and no source
/// ever fires) must not park one task per source forever.
#[derive(Debug)]
struct RelayGuard(tokio::sync::watch::Sender<bool>);

impl Drop for RelayGuard {
    fn drop(&mut self) {
        // Level-triggered: a relay observes the retirement whenever it
        // starts waiting, not only if it was already parked.
        let _ = self.0.send(true);
    }
}

/// Clonable, awaitable abort signal.
#[derive(Debug, Clone, Default)]
pub struct AbortSignal {
    token: CancellationToken,
    /// Set by [`AbortSignal::any`]; the relays hold no clone of the signal,
    /// so this is what retires them.
    _relays: Option<Arc<RelayGuard>>,
}

impl AbortSignal {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Wrap a raw cancellation token.
    #[must_use]
    pub fn from_token(token: tokio_util::sync::CancellationToken) -> Self {
        Self {
            token,
            _relays: None,
        }
    }

    /// Signal wrapping an already aborted state.
    #[must_use]
    pub fn aborted() -> Self {
        let signal = Self::new();
        signal.token.cancel();
        signal
    }

    /// A signal that fires after `delay`, and ends early if anyone aborts it.
    /// One timer task per call; it exits as soon as either side fires, so a
    /// caller that aborts the signal first leaves no task parked.
    #[must_use]
    pub fn after(delay: std::time::Duration) -> Self {
        let signal = Self::new();
        let timer = signal.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(delay) => timer.abort(),
                () = timer.cancelled() => {}
            }
        });
        signal
    }

    /// Trigger the signal.
    pub fn abort(&self) {
        self.token.cancel();
    }

    /// True once aborted.
    #[must_use]
    pub fn is_aborted(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Resolve when the signal fires (immediately when already aborted).
    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    /// Combine several signals: the merged signal fires when any source fires.
    #[must_use]
    pub fn any(sources: Vec<Option<AbortSignal>>) -> Option<AbortSignal> {
        let live: Vec<CancellationToken> = sources.into_iter().flatten().map(|s| s.token).collect();
        if live.is_empty() {
            return None;
        }
        let merged = AbortSignal::new();
        let (retired, retirement) = tokio::sync::watch::channel(false);
        let merged_token = merged.token.clone();
        for token in live {
            let merged_token = merged_token.clone();
            let mut retirement = retirement.clone();
            // Each relay also ends once the merged signal fired (any source,
            // or the owner aborting it when done) or the merged signal was
            // dropped without firing: no task outlives it.
            tokio::spawn(async move {
                tokio::select! {
                    () = token.cancelled() => merged_token.cancel(),
                    () = merged_token.cancelled() => {}
                    () = async { let _ = retirement.changed().await; } => {}
                }
            });
        }
        Some(AbortSignal {
            token: merged.token,
            _relays: Some(Arc::new(RelayGuard(retired))),
        })
    }
}

/// Merge an optional caller signal with an optional internal timeout signal.
pub(crate) fn merge_signals(
    caller: Option<&AbortSignal>,
    timeout: Option<AbortSignal>,
) -> Option<AbortSignal> {
    match (caller, timeout) {
        (None, None) => None,
        (Some(c), None) => Some(c.clone()),
        (None, Some(t)) => Some(t),
        (Some(c), Some(t)) => {
            if c.is_aborted() {
                return Some(c.clone());
            }
            if t.is_aborted() {
                return Some(t);
            }
            AbortSignal::any(vec![Some(c.clone()), Some(t)])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn aborted_signal_short_circuits() {
        let signal = AbortSignal::aborted();
        assert!(signal.is_aborted());
        signal.cancelled().await;
    }

    #[tokio::test]
    async fn any_merges_sources() {
        let a = AbortSignal::new();
        let merged = AbortSignal::any(vec![Some(a.clone()), Some(AbortSignal::new())]).unwrap();
        assert!(!merged.is_aborted());
        a.abort();
        // merged fires via the spawned listener
        tokio::time::timeout(std::time::Duration::from_secs(1), merged.cancelled())
            .await
            .expect("merged signal should fire");
    }
}
