//! The per-session kernel provisioner: owns one kernel manager, guards its
//! startup, revives the saved namespace before the runtime bootstrap, and
//! disposes/kills on demand.
//!
//! Teardown contract: the provisioner is the manager's strong owner, and the
//! manager's reader/watcher tasks hold only weak references — so dropping the
//! last provisioner handle tears the kernel PROCESS down synchronously
//! (`Inner::drop` sends the kill). An explicit `dispose()` is still the
//! product path (it flushes a final namespace snapshot first), but no kernel
//! can outlive the object graph that created it.
//!
//! Ported from `core/tools/ipython.ts` (`IpythonKernelProvisioner`) and
//! `core/kernel/boot-gate.ts`.
//!
//! Layout: the boot-concurrency gate in [`boot_gate`], the memoized startup
//! latch in [`startup_slot`], the boot sequence itself in [`startup`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;

use crate::kernel::bootstrap::{
    KernelBootstrapProgressHandler, KernelPythonSkill, UnavailablePythonSkills,
};
use crate::kernel::cancellation::AbortSignal;
use crate::kernel::manager::ReplKernelManager;
use crate::kernel::shared::{HostRequestHandlers, KernelShutdownOptions};
use crate::kernel::state_snapshot::RestoreResult;

mod boot_gate;
mod startup;
mod startup_slot;

pub(crate) use startup::run_startup;
pub(crate) use startup_slot::{FinishStartupSlot, StartupFailure, StartupSlot};

#[cfg(test)]
mod tests;

/// Publishes the restore outcome once the kernel is usable.
pub type RestoreCallback = Arc<dyn Fn(&RestoreResult) + Send + Sync>;

/// Publishes the skills that failed to import into a freshly started
/// kernel (import name -> import error), once the kernel is usable.
pub type UnavailableSkillsCallback = Arc<dyn Fn(&UnavailablePythonSkills) + Send + Sync>;

#[derive(Default, Clone)]
pub struct IpythonKernelProvisionerOptions {
    /// Python override. Must have unharnessed-runtime installed.
    pub python: Option<PathBuf>,
    pub env: HashMap<String, String>,
    /// Command prefix prepended to every kernel `bash()` invocation.
    pub command_prefix: Option<String>,
    /// Trusted shell path injected for kernel `bash()`; `None` on platforms
    /// without one, where the runtime's teaching error fires instead.
    pub shell_path: Option<PathBuf>,
    pub session_id: Option<String>,
    pub host_handlers: HostRequestHandlers,
    pub python_skills: Vec<KernelPythonSkill>,
    /// Artifact directory of a persistent session; the revivable snapshot and
    /// the stderr log live there. `None` for ephemeral sessions.
    pub snapshot_dir: Option<PathBuf>,
    /// Await (e.g. a previous provisioner's dispose) before reading the snapshot.
    pub ready_gate: Option<Arc<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>>,
    /// Publishes the restore outcome once the kernel is usable.
    pub on_restore: Option<RestoreCallback>,
    /// Fires when the kernel's last live background `bash()` handle
    /// settles, so owed continuations can resume (TS
    /// `IpythonToolOptions.onBackgroundWorkSettled`).
    pub on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    /// Fires once per kernel start when installed Python skills failed to
    /// import into the kernel (skill import name -> import error), so the
    /// session can tell the model before it wastes turns calling them
    /// (TS `IpythonToolOptions.onUnavailableSkills`).
    pub on_unavailable_skills: Option<UnavailableSkillsCallback>,
}

pub(crate) struct ProvisionerState {
    manager: Option<ReplKernelManager>,
    /// The memoized startup: a one-shot latch that stays in place until
    /// `run_startup` has published the manager (success) or the failure, so
    /// concurrent callers join one boot instead of spawning duplicates.
    startup: Option<Arc<StartupSlot>>,
    startup_listeners: Vec<KernelBootstrapProgressHandler>,
    last_startup_message: Option<String>,
    /// The most recent startup failure; surfaced by `ensure()` until a new
    /// start succeeds, so joining callers get the real cause and duration.
    last_startup_failure: Option<StartupFailure>,
    last_restore: Option<RestoreResult>,
    /// The last revive, until the host takes it to show.
    unreported_restore: Option<RestoreResult>,
    disposed: bool,
    /// A `kill()` landed while this startup was in flight: the boot's
    /// publish step must tear its kernel down instead of parking it.
    /// `kill()` is synchronous and cannot join the startup the way
    /// `dispose()` now does, so the request is recorded here and consumed
    /// exactly once by `run_startup` (publish or failure settlement).
    startup_kill_requested: bool,
    /// Snapshot policy of the dispose that aborted a startup, honored by
    /// the failed startup's own teardown.
    dispose_snapshot: bool,
    /// The in-flight `stop_kernel` shutdown (TS #2483's `pendingStop`): a
    /// revival boot waits for it to finish flushing its final snapshot
    /// before reading that snapshot back, so the two kernels never race
    /// over the same on-disk file. The receiver yields `true` once the
    /// recorded stop settles (a settled stop awaits instantly; a dead
    /// sender errs and unblocks the same way); each stop supersedes the
    /// previous.
    pending_stop: Option<tokio::sync::watch::Receiver<bool>>,
}

/// Owns one kernel for one session: lazily starts it, memoizes the startup so
/// concurrent callers join the same boot, revives the saved namespace before
/// the runtime bootstrap, and disposes/kill()s on demand.
///
/// Cloning shares the same kernel and startup state.
#[derive(Clone)]
pub struct IpythonKernelProvisioner {
    inner: Arc<ProvisionerInner>,
}

pub(crate) struct ProvisionerInner {
    cwd: PathBuf,
    options: IpythonKernelProvisionerOptions,
    state: Mutex<ProvisionerState>,
    dispose_signal: AbortSignal,
    /// The host's listener. Each kernel this provisioner starts forwards to
    /// it, so a listener set while a kernel is still starting (a prewarm)
    /// hears that kernel too.
    change_listener: Arc<Mutex<Option<crate::kernel::shared::KernelChangeListener>>>,
}

impl IpythonKernelProvisioner {
    /// Build an isolated child provisioner sharing the venv/skills but with a
    /// fresh session id, its own snapshot directory and no host callbacks.
    /// Children must not emit restore notices or background-work events for
    /// the parent session — the job registry owns their lifecycle instead.
    #[must_use]
    pub fn for_isolated_cell(&self, session_id: String, snapshot_dir: PathBuf) -> Self {
        let mut options = self.inner.options.clone();
        options.session_id = Some(session_id);
        options.snapshot_dir = Some(snapshot_dir);
        options.host_handlers = HostRequestHandlers::new();
        options.on_restore = None;
        options.on_background_work_settled = None;
        options.on_unavailable_skills = None;
        options.ready_gate = None;
        Self::new(self.inner.cwd.clone(), options)
    }

    pub fn new(cwd: impl Into<PathBuf>, options: IpythonKernelProvisionerOptions) -> Self {
        Self {
            inner: Arc::new(ProvisionerInner {
                cwd: cwd.into(),
                options,
                state: Mutex::new(ProvisionerState {
                    manager: None,
                    startup: None,
                    startup_listeners: Vec::new(),
                    last_startup_message: None,
                    last_startup_failure: None,
                    last_restore: None,
                    unreported_restore: None,
                    disposed: false,
                    startup_kill_requested: false,
                    dispose_snapshot: true,
                    pending_stop: None,
                }),
                dispose_signal: AbortSignal::new(),
                change_listener: Arc::new(Mutex::new(None)),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProvisionerState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The kernel manager, once a startup has completed successfully.
    #[must_use]
    pub fn manager(&self) -> Option<ReplKernelManager> {
        self.lock_state().manager.clone()
    }

    /// Hear what changes in this session's kernels: the running one, one
    /// still starting, and each one started later (`None` stops).
    pub fn set_change_listener(
        &self,
        listener: Option<crate::kernel::shared::KernelChangeListener>,
    ) {
        *self
            .inner
            .change_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = listener;
    }

    /// Forward a non-kernel change (a detached ipython job) to the panel's
    /// listener.
    pub fn notify_change(&self, change: crate::kernel::shared::KernelChange) {
        if let Some(listener) = self
            .inner
            .change_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            listener(change);
        }
    }

    /// Result of reviving a prior session's namespace on the last kernel start.
    #[must_use]
    pub fn last_restore(&self) -> Option<RestoreResult> {
        self.lock_state().last_restore.clone()
    }

    /// The last revive, once: each one is the host's to show a single time.
    #[must_use]
    pub fn take_unreported_restore(&self) -> Option<RestoreResult> {
        self.lock_state().unreported_restore.take()
    }

    /// Whether a kernel has finished starting and is currently running.
    #[must_use]
    pub fn has_running_kernel(&self) -> bool {
        self.manager().is_some_and(|m| m.is_running())
    }

    /// Start the kernel in the background. Failures are swallowed here and
    /// surface on the next `ensure()`.
    pub fn prewarm(&self) {
        let provisioner = self.clone();
        tokio::spawn(async move {
            let _ = provisioner.ensure(None, None).await;
        });
    }

    /// The kernel manager, starting it first when necessary. Concurrent
    /// callers join one startup; the current startup stage is replayed to
    /// listeners that attach mid-flight.
    ///
    /// # Errors
    ///
    /// Returns an error when the abort signal is already cancelled or fires
    /// during the wait, when the provisioner was disposed, or when the kernel
    /// startup fails (all joined callers see the same failure).
    pub async fn ensure(
        &self,
        on_progress: Option<KernelBootstrapProgressHandler>,
        signal: Option<AbortSignal>,
    ) -> anyhow::Result<ReplKernelManager> {
        if let Some(signal) = &signal {
            if signal.is_aborted() {
                return Err(anyhow!("Python execution aborted"));
            }
        }
        // The guard is strictly scoped to this decision block: a
        // conditionally-dropped non-Send MutexGuard would make ensure()
        // non-Send. Whoever installs the memo owns the boot task; everyone
        // else joins it through the shared latch.
        let (slot, owner) = {
            let mut state = self.lock_state();
            if state.disposed {
                return Err(anyhow!("Kernel provisioner disposed"));
            }
            // Only a terminally dead kernel drops the memo; a repairing
            // manager (idle/starting) recovers itself.
            if let Some(manager) = &state.manager {
                if manager.is_defunct() {
                    state.manager = None;
                    state.startup = None;
                }
            }
            if let Some(manager) = state.manager.clone() {
                return Ok(manager);
            }
            if let Some(existing) = state.startup.clone() {
                // A boot is in flight: join the very same latch.
                (existing, false)
            } else {
                let slot = StartupSlot::new();
                state.startup = Some(Arc::clone(&slot));
                (slot, true)
            }
        };
        if owner {
            let mut state = self.lock_state();
            if let Some(progress) = &on_progress {
                if let Some(message) = state.last_startup_message.as_deref() {
                    progress(message);
                }
                state.startup_listeners.push(progress.clone());
            }
            tokio::spawn(run_startup(
                Arc::clone(&self.inner),
                on_progress,
                Arc::clone(&slot),
            ));
        }
        // Every caller — owner included — awaits the same latch before
        // reading the settled manager/failure. On abort we abandon only this
        // wait; the boot keeps running for the other callers.
        let _ = slot
            .wait_or_abort(signal.as_ref(), "Kernel startup aborted")
            .await;
        self.settled_manager(signal).await
    }

    /// After the memoized startup settles, return the manager it produced —
    /// or its error when it failed and nothing superseded it.
    fn settled_manager(
        &self,
        signal: Option<AbortSignal>,
    ) -> impl std::future::Future<Output = anyhow::Result<ReplKernelManager>> {
        if let Some(signal) = signal {
            if signal.is_aborted() {
                return std::future::ready(Err(anyhow!("Python execution aborted")));
            }
        }
        let state = self.lock_state();
        std::future::ready(match state.manager.clone() {
            Some(manager) => Ok(manager),
            None => match state.last_startup_failure.clone() {
                Some(failure) => Err(anyhow!(
                    "kernel startup failed after {}ms: {}",
                    failure.duration_ms,
                    failure.message
                )),
                None => Err(anyhow!("kernel startup failed")),
            },
        })
    }

    /// Remove live variables above the snapshot's per-variable size limit.
    pub async fn prune_oversized_variables(&self) -> Option<Vec<String>> {
        let manager = self.manager()?;
        manager
            .prune_oversized_variables()
            .await
            .and_then(|r| r.pruned)
    }

    /// Capture the current namespace into `dir` for a rewind/fork point, so a
    /// later rewind to that point can revive it. Best-effort: a stopped kernel
    /// or a failed capture is a no-op (the rewind then leaves the namespace as
    /// it is, exactly as before this wiring).
    pub async fn capture_rewind_snapshot(&self, dir: &std::path::Path, timeout_ms: u64) {
        let Some(manager) = self.manager() else {
            return;
        };
        let path = crate::kernel::state_snapshot::snapshot_path_in(dir);
        let manifest = crate::kernel::state_snapshot::manifest_path_in(dir);
        if let Err(error) = manager
            .force_capture_snapshot(&path, &manifest, timeout_ms)
            .await
        {
            tracing::debug!(event = "rewind_snapshot_capture_failed", error = %error);
        }
    }

    /// Restore the namespace captured for a rewind/fork point, replacing the
    /// user namespace wholesale (names created after the snapshot are dropped).
    /// `Ok(false)` when no snapshot exists for the point (nothing to restore);
    /// the caller then leaves the namespace untouched.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running or the restore request
    /// fails or times out.
    pub async fn restore_rewind_snapshot(
        &self,
        dir: &std::path::Path,
        timeout_ms: u64,
    ) -> anyhow::Result<bool> {
        let path = crate::kernel::state_snapshot::snapshot_path_in(dir);
        if !path.exists() {
            return Ok(false);
        }
        let Some(manager) = self.manager() else {
            return Ok(false);
        };
        manager.force_restore_snapshot(&path, timeout_ms).await?;
        Ok(true)
    }

    /// Live user-defined names in the kernel namespace, or `None` if listing
    /// failed or no kernel is running.
    pub async fn list_namespace_names(&self, signal: Option<AbortSignal>) -> Option<Vec<String>> {
        let manager = self.manager()?;
        manager.list_namespace_names(signal).await
    }

    /// Dispose the kernel owned by this provisioner, including one still
    /// starting up. A still-queued boot drops out of the boot gate.
    /// Stop the owned kernel without marking the provisioner disposed (TS
    /// #2483's `stopKernel`): the shutdown flushes the final snapshot, and
    /// the next `ensure()` boots a fresh kernel gated on this stop (the
    /// pending-stop revival gate), so a follow-up turn revives from the
    /// flushed snapshot instead of racing the flush over the same on-disk
    /// file. A kernel still starting up is joined first and shut down the
    /// same way (the TS `managerPromise` arm - the boot is not left
    /// resident); with neither a live kernel nor an in-flight boot there
    /// is nothing to stop.
    ///
    /// Best-effort by construction: a failed shutdown leaves no manager
    /// and the next `ensure()` boots fresh.
    pub async fn stop_kernel(&self, options: Option<KernelShutdownOptions>) {
        let snapshot = options.is_none_or(|o| o.snapshot);
        let (manager, startup) = {
            let mut state = self.lock_state();
            state.dispose_snapshot = snapshot;
            (state.manager.take(), state.startup.take())
        };
        if manager.is_none() && startup.is_none() {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        self.lock_state().pending_stop = Some(stop_rx);
        let stop = tokio::spawn(async move {
            let manager = if let Some(manager) = manager {
                Some(manager)
            } else {
                if let Some(startup) = startup {
                    // The memo is a latch now (not a JoinHandle): it settles
                    // once `run_startup` has published the manager, which is
                    // exactly the point at which this stop can take it.
                    let _ = startup.wait_or_abort(None, "Kernel startup aborted").await;
                }
                inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .manager
                    .take()
            };
            if let Some(manager) = manager {
                let _ = manager
                    .shutdown(KernelShutdownOptions {
                        snapshot,
                        drain_host_requests: true,
                    })
                    .await;
            }
            let _ = stop_tx.send(true);
        });
        let _ = stop.await;
    }

    pub async fn dispose(&self, options: Option<KernelShutdownOptions>) {
        let snapshot = options.is_none_or(|o| o.snapshot);
        let (manager, startup) = {
            let mut state = self.lock_state();
            state.dispose_snapshot = snapshot;
            state.disposed = true;
            (state.manager.take(), state.startup.take())
        };
        self.inner.dispose_signal.abort();
        // Join a startup still in flight (like `stop_kernel`): taking only
        // the already-published manager let a boot that finished after
        // this dispose publish a kernel nobody would ever shut down.
        // The latch settles only after `run_startup`'s publish step, which
        // re-checks `disposed` and tears a raced kernel down itself; a
        // manager that nevertheless landed is taken and shut down below.
        let manager = if manager.is_some() {
            manager
        } else if let Some(startup) = startup {
            let _ = startup.wait_or_abort(None, "Kernel startup aborted").await;
            self.lock_state().manager.take()
        } else {
            None
        };
        if let Some(manager) = manager {
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot,
                    drain_host_requests: true,
                })
                .await;
        }
    }

    /// Kill the owned kernel without a final snapshot (busy-kernel restart).
    pub fn kill(&self) {
        let manager = {
            let mut state = self.lock_state();
            if state.startup.is_some() {
                // Synchronous kill cannot join the boot: record the
                // request so `run_startup` tears its kernel down at the
                // publish step instead of parking a live kernel here.
                state.startup_kill_requested = true;
            }
            state.manager.take()
        };
        if let Some(manager) = manager {
            manager.kill();
        }
    }
}
