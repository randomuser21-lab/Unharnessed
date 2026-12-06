//! The memoized startup latch: every `ensure()` caller joins one boot and
//! reads one settled result out of it.

use std::sync::Arc;

use anyhow::anyhow;

use crate::kernel::cancellation::AbortSignal;

use super::ProvisionerInner;

/// Why and how long the last startup failed, kept so `ensure()` callers see
/// the full cause instead of a bare "kernel startup failed".
#[derive(Clone)]
pub(crate) struct StartupFailure {
    /// Full error chain (`{:#}` formatting).
    pub(crate) message: String,
    pub(crate) duration_ms: u64,
}

/// A one-shot latch for the memoized startup, mirroring the manager's
/// `MemoSlot`/`start_memo` (`manager/mod.rs`). Every `ensure()` caller awaits
/// this latch before reading `manager` / `last_startup_failure`, so concurrent
/// callers join one boot and see one settled result. An abort abandons only
/// the wait; the boot keeps running for the other callers.
pub(crate) struct StartupSlot {
    settled: tokio::sync::watch::Sender<bool>,
}

impl StartupSlot {
    pub(crate) fn new() -> Arc<Self> {
        let (settled, _receiver) = tokio::sync::watch::channel(false);
        Arc::new(Self { settled })
    }

    pub(crate) async fn wait_or_abort(
        &self,
        signal: Option<&AbortSignal>,
        message: &str,
    ) -> anyhow::Result<()> {
        let mut receiver = self.settled.subscribe();
        // `wait_for` checks the current value before waiting, so a caller
        // arriving after `finish()` settles immediately (no lost wakeup).
        let wait = async {
            let _ = receiver.wait_for(|settled| *settled).await;
        };
        match signal {
            None => {
                wait.await;
                Ok(())
            }
            Some(signal) => {
                if signal.is_aborted() {
                    return Err(anyhow!("{message}"));
                }
                tokio::select! {
                    () = wait => Ok(()),
                    () = signal.cancelled() => Err(anyhow!("{message}")),
                }
            }
        }
    }

    pub(crate) fn finish(&self) {
        // `true` stays visible to late subscribers; a repeated finish (e.g.
        // from the unwind guard below) is harmless.
        let _ = self.settled.send_replace(true);
    }
}

/// Finishes the latch and releases the memo on *any* exit — including an
/// unwind through a user callback — so joined `ensure()` callers can neither
/// wait on a dead boot forever nor find a stale, permanently-latched memo.
pub(crate) struct FinishStartupSlot {
    pub(crate) inner: Arc<ProvisionerInner>,
    pub(crate) slot: Arc<StartupSlot>,
}

impl Drop for FinishStartupSlot {
    fn drop(&mut self) {
        // Publish the settled state before releasing the memo: a caller that
        // saw the memo while the boot was live cannot miss the wakeup.
        self.slot.finish();
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only evict our own memo — a stale boot must never clear a newer
        // one, and `stop_kernel` may have taken this one in the meantime.
        if matches!(state.startup.as_ref(), Some(current) if Arc::ptr_eq(current, &self.slot)) {
            state.startup = None;
        }
    }
}
