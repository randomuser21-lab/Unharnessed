//! Cooperative abort signal for kernel operations.
//!
//! Port of the TypeScript `AbortSignal` usage: aborting a cell interrupts the
//! kernel out-of-band, aborting a start cancels the wait, and an already
//! aborted signal short-circuits the operation.

use std::sync::Arc;

use tokio_util::sync::CancellationToken;

/// Owns the helper tasks behind a signal (the timer of
/// [`AbortSignal::after`], the per-source relays of [`AbortSignal::any`])
/// and retires them once the merged/timer signal is dropped: an abandoned
/// signal (nobody aborts it and no source ever fires) must not park one
/// task per helper forever. The tasks hold only cancellation tokens, never
/// a clone of the signal, so this guard is the last owner and dropping it
/// really does end them. Source guards are retained by a merged signal:
/// `any` extracts the sources' tokens, and dropping a source signal must
/// not abort the timer/relays its token is still being listened to.
#[derive(Debug)]
struct RelayGuard {
    /// `Some` only for the relays of `any`; `None` for a lone timer.
    retired: Option<tokio::sync::watch::Sender<bool>>,
    tasks: Vec<tokio::task::AbortHandle>,
    sources: Vec<Arc<RelayGuard>>,
}

impl Drop for RelayGuard {
    fn drop(&mut self) {
        if let Some(retired) = &self.retired {
            // Level-triggered: a relay observes the retirement whenever it
            // starts waiting, not only if it was already parked.
            let _ = retired.send(true);
        }
        for task in &self.tasks {
            task.abort();
        }
        // Drop the retained source guards explicitly, after this signal's
        // own tasks: aborting any source timer/relays whose last other
        // owner is also gone.
        drop(std::mem::take(&mut self.sources));
    }
}

/// Clonable, awaitable abort signal.
#[derive(Debug, Clone, Default)]
pub struct AbortSignal {
    token: CancellationToken,
    /// Set by [`AbortSignal::after`]/[`AbortSignal::any`]; the helper tasks
    /// hold no clone of the signal, so this is what retires them.
    relays: Option<Arc<RelayGuard>>,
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
            relays: None,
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
    /// One timer task per call; it exits as soon as either side fires, and
    /// the returned signal owns its abort handle (via [`RelayGuard`]), so a
    /// caller that drops the signal first leaves no task parked either.
    #[must_use]
    pub fn after(delay: std::time::Duration) -> Self {
        let signal = Self::new();
        // The timer holds the bare token, not a clone of the signal: a
        // signal clone would keep the guard (and its abort handle) alive
        // from inside the task, defeating abort-on-drop.
        let timer = signal.token.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(delay) => timer.cancel(),
                () = timer.cancelled() => {}
            }
        });
        Self {
            token: signal.token,
            relays: Some(Arc::new(RelayGuard {
                retired: None,
                tasks: vec![task.abort_handle()],
                sources: Vec::new(),
            })),
        }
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
        // Retain each source's guard alongside its token: dropping the
        // source signal here must not abort a source timer (or retire a
        // source merge's relays) while a relay below still listens to
        // its token.
        let mut live: Vec<CancellationToken> = Vec::new();
        let mut source_guards: Vec<Arc<RelayGuard>> = Vec::new();
        for source in sources.into_iter().flatten() {
            if let Some(guard) = &source.relays {
                source_guards.push(Arc::clone(guard));
            }
            live.push(source.token);
        }
        if live.is_empty() {
            return None;
        }
        let merged = AbortSignal::new();
        let (retired, retirement) = tokio::sync::watch::channel(false);
        let merged_token = merged.token.clone();
        let mut tasks: Vec<tokio::task::AbortHandle> = Vec::with_capacity(live.len());
        for token in live {
            let merged_token = merged_token.clone();
            let mut retirement = retirement.clone();
            // Each relay also ends once the merged signal fired (any source,
            // or the owner aborting it when done) or the merged signal was
            // dropped without firing: no task outlives it.
            let task = tokio::spawn(async move {
                tokio::select! {
                    () = token.cancelled() => merged_token.cancel(),
                    () = merged_token.cancelled() => {}
                    () = async { let _ = retirement.changed().await; } => {}
                }
            });
            tasks.push(task.abort_handle());
        }
        Some(AbortSignal {
            token: merged.token,
            relays: Some(Arc::new(RelayGuard {
                retired: Some(retired),
                tasks,
                sources: source_guards,
            })),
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
