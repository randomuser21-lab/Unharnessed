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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::anyhow;

use crate::kernel::bootstrap::{
    build_rlm_bootstrap_code, parse_unavailable_python_skills, KernelBootstrapProgressHandler,
    KernelPythonSkill, UnavailablePythonSkills,
};
use crate::kernel::cancellation::AbortSignal;
use crate::kernel::manager::{KernelStartOptions, ReplKernelManager};
use crate::kernel::shared::ExecuteStatus;
use crate::kernel::shared::{
    ExecuteOptions, HostRequestHandlers, KernelManagerOptions, KernelShutdownOptions,
    KernelSnapshotConfig,
};
use crate::kernel::state_snapshot::RestoreResult;
use crate::kernel::state_snapshot::{manifest_path_in, snapshot_path_in};

/// Byte index where the last `n` chars of `s` begin (0 when `s` has <= `n`
/// chars). Walks at most `n` chars from the end — no `Vec<char>` allocation —
/// and always lands on a valid UTF-8 char boundary.
fn tail_start(s: &str, n: usize) -> usize {
    if n == 0 {
        return s.len();
    }
    s.char_indices().rev().nth(n - 1).map_or(0, |(i, _)| i)
}

/// Above core count because boots are IO-bound, capped so a fan-out can't
/// thrash the FS past the ready-handshake window.
fn default_kernel_boot_concurrency() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    16.min((cores * 2).max(4))
}

fn resolve_kernel_boot_concurrency() -> usize {
    let Ok(raw) = std::env::var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS") else {
        return default_kernel_boot_concurrency();
    };
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return default_kernel_boot_concurrency();
    }
    let parsed: usize = raw.parse().unwrap_or(0);
    if parsed < 1 {
        return default_kernel_boot_concurrency();
    }
    parsed.min(64)
}

/// Semaphore bounding concurrent kernel boots. Resolved lazily on first boot so
/// an env override set before the first kernel starts is honored.
static BOOT_PERMITS: Mutex<Option<Arc<tokio::sync::Semaphore>>> = Mutex::new(None);

async fn with_kernel_boot_permit<F, Fut>(boot: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    let permits = {
        let mut guard = BOOT_PERMITS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get_or_insert_with(|| {
                Arc::new(tokio::sync::Semaphore::new(
                    resolve_kernel_boot_concurrency(),
                ))
            })
            .clone()
    };
    let _permit = permits.acquire().await;
    boot().await
}

/// Options for the provisioner's kernel, mirroring the TS `IpythonToolOptions`
/// subset the provisioner consumes.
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

/// Why and how long the last startup failed, kept so `ensure()` callers see
/// the full cause instead of a bare "kernel startup failed".
#[derive(Clone)]
struct StartupFailure {
    /// Full error chain (`{:#}` formatting).
    message: String,
    duration_ms: u64,
}

/// A one-shot latch for the memoized startup, mirroring the manager's
/// `MemoSlot`/`start_memo` (`manager/mod.rs`). Every `ensure()` caller awaits
/// this latch before reading `manager` / `last_startup_failure`, so concurrent
/// callers join one boot and see one settled result. An abort abandons only
/// the wait; the boot keeps running for the other callers.
struct StartupSlot {
    settled: tokio::sync::watch::Sender<bool>,
}

impl StartupSlot {
    fn new() -> Arc<Self> {
        let (settled, _receiver) = tokio::sync::watch::channel(false);
        Arc::new(Self { settled })
    }

    async fn wait_or_abort(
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

    fn finish(&self) {
        // `true` stays visible to late subscribers; a repeated finish (e.g.
        // from the unwind guard below) is harmless.
        let _ = self.settled.send_replace(true);
    }
}

/// Finishes the latch and releases the memo on *any* exit — including an
/// unwind through a user callback — so joined `ensure()` callers can neither
/// wait on a dead boot forever nor find a stale, permanently-latched memo.
struct FinishStartupSlot {
    inner: Arc<ProvisionerInner>,
    slot: Arc<StartupSlot>,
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

struct ProvisionerState {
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

struct ProvisionerInner {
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
        {
            let mut state = self.lock_state();
            state.dispose_snapshot = snapshot;
            state.disposed = true;
        }
        self.inner.dispose_signal.abort();
        let manager = {
            let mut state = self.lock_state();
            state.manager.take()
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
        let manager = self.lock_state().manager.take();
        if let Some(manager) = manager {
            manager.kill();
        }
    }

    /// Take the running kernel out of this provisioner, leaving it with none.
    /// The caller becomes the kernel's strong owner: warm-pool handoff.
    pub fn take_manager(&self) -> Option<ReplKernelManager> {
        self.lock_state().manager.take()
    }

    /// Adopt an already-running kernel (warm-pool handoff): `ensure()` returns
    /// it without booting, and this provisioner becomes its strong owner.
    ///
    /// Returns false when this provisioner was disposed — the caller keeps
    /// ownership, and dropping the manager tears the kernel down with it.
    pub fn adopt(&self, manager: ReplKernelManager) -> bool {
        if self.lock_state().disposed {
            return false;
        }
        // The provisioner that booted the kernel wired its own listener into
        // the manager; move the forwarding over to this provisioner's.
        let listener = Arc::clone(&self.inner.change_listener);
        manager.set_change_listener(Some(Arc::new(move |change| {
            let listener = listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(listener) = listener {
                listener(change);
            }
        })));
        let mut state = self.lock_state();
        // A boot in flight would publish its own manager over the adopted one.
        if state.disposed || state.startup.is_some() {
            return false;
        }
        state.manager = Some(manager);
        state.startup = None;
        state.last_startup_failure = None;
        true
    }
}

fn emit_startup_progress(
    inner: &Arc<ProvisionerInner>,
    on_progress: Option<&KernelBootstrapProgressHandler>,
    message: &str,
) {
    // Callbacks are arbitrary user code: clone the listeners and drop the
    // non-reentrant state guard before invoking them (the same pattern as
    // the change-listener wrapper), so a handler may re-enter the
    // provisioner on this thread without self-deadlocking.
    let listeners = {
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.last_startup_message = Some(message.to_string());
        state.startup_listeners.clone()
    };
    for listener in listeners {
        listener(message);
    }
    if let Some(on_progress) = on_progress {
        on_progress(message);
    }
}

/// Extra startup attempts beyond the first (one transient-failure retry by
/// default). The promise here is resilience against a wedged boot — a venv
/// python still settling, a slow fork under load — not masking a broken setup.
const DEFAULT_STARTUP_RETRIES: u32 = 1;
const DEFAULT_STARTUP_BUDGET_MS: u64 = 90_000;
const RETRY_BACKOFF_MS: [u64; 4] = [250, 1_000, 2_500, 5_000];

fn resolve_startup_retries() -> u32 {
    match std::env::var("UNHARNESSED_KERNEL_STARTUP_RETRIES") {
        Ok(raw) => raw
            .trim()
            .parse::<u32>()
            .map_or(DEFAULT_STARTUP_RETRIES, |n| n.min(5)),
        Err(_) => DEFAULT_STARTUP_RETRIES,
    }
}

fn resolve_startup_budget_ms() -> u64 {
    match std::env::var("UNHARNESSED_KERNEL_STARTUP_BUDGET_MS") {
        Ok(raw) => raw
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_STARTUP_BUDGET_MS),
        Err(_) => DEFAULT_STARTUP_BUDGET_MS,
    }
}

/// A failed boot the provisioner may retry on its own: transient spawn or
/// ready-handshake problems. Structural failures (disposed, aborts, a
/// misconfigured interpreter, a protocol mismatch, a failed runtime
/// bootstrap) never auto-retry — each needs either user action or a fresh
/// attempt initiated by the caller.
fn startup_failure_is_retryable(error: &anyhow::Error) -> bool {
    const FATAL_MARKERS: [&str; 8] = [
        "provisioner disposed",
        "aborted",
        "Failed to set up the Python kernel runtime",
        "UNHARNESSED_KERNEL_PYTHON points to a Python",
        "Failed to initialize rlm runtime",
        "Update unharnessed-runtime in the kernel Python",
        "Kernel start superseded",
        "Kernel was disposed during startup",
    ];
    let chain = format!("{error:#}");
    !FATAL_MARKERS.iter().any(|marker| chain.contains(marker))
}

/// Boot the kernel, retrying transient failures with backoff until the
/// retry allowance or the hard startup budget runs out.
async fn run_startup(
    inner: Arc<ProvisionerInner>,
    on_progress: Option<KernelBootstrapProgressHandler>,
    slot: Arc<StartupSlot>,
) {
    // Scoped guard: settles the latch and releases the memo on every exit,
    // normal or panicking. It drops after all state writes below.
    let _finish_on_exit = FinishStartupSlot {
        inner: Arc::clone(&inner),
        slot: Arc::clone(&slot),
    };
    let started = std::time::Instant::now();
    tracing::info!(
        event = "kernel_start",
        session_id = inner.options.session_id.as_deref().unwrap_or_default()
    );
    let budget = std::time::Duration::from_millis(resolve_startup_budget_ms());
    let mut remaining_retries = resolve_startup_retries();
    let mut attempt: u32 = 0;
    let outcome = loop {
        attempt += 1;
        match start_kernel(&inner, on_progress.as_ref()).await {
            Ok(manager) => break Ok(manager),
            Err(error) => {
                if inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .disposed
                    || !startup_failure_is_retryable(&error)
                    || remaining_retries == 0
                    || started.elapsed() >= budget
                {
                    break Err(error);
                }
                remaining_retries -= 1;
                let backoff_ms =
                    RETRY_BACKOFF_MS[(attempt as usize - 1).min(RETRY_BACKOFF_MS.len() - 1)];
                emit_startup_progress(
                    &inner,
                    on_progress.as_ref(),
                    &format!("Kernel start failed; retrying in {backoff_ms}ms…"),
                );
                tokio::select! {
                    () = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                    () = inner.dispose_signal.cancelled() => break Err(error),
                }
            }
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    match &outcome {
        Ok(_) => tracing::info!(
            event = "kernel_ready",
            session_id = inner.options.session_id.as_deref().unwrap_or_default(),
            attempt,
            duration_ms
        ),
        Err(error) => tracing::error!(
            event = "kernel_error",
            session_id = inner.options.session_id.as_deref().unwrap_or_default(),
            attempt,
            duration_ms,
            error = crate::platform::brief(&error.to_string(), 200)
        ),
    }
    let (raced_dispose, dispose_snapshot) = {
        let mut state = inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.startup_listeners.clear();
        state.last_startup_message = None;
        if let Err(error) = &outcome {
            state.manager = None;
            state.last_startup_failure = Some(StartupFailure {
                message: format!("{error:#}"),
                duration_ms,
            });
        }
        (outcome.is_ok() && state.disposed, state.dispose_snapshot)
    };
    if let Ok(manager) = outcome {
        if raced_dispose {
            // A dispose raced the boot: the kernel must not be parked
            // in — or outlive — a disposed provisioner. TS startKernel
            // runs the whole boot on a dispose-linked abort and its
            // catch tears the kernel down with the dispose's snapshot
            // policy; the Rust boot completes and the teardown follows
            // here with the same policy.
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: dispose_snapshot,
                    drain_host_requests: true,
                })
                .await;
        } else {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.last_startup_failure = None;
            state.manager = Some(manager);
        }
    }
    // `_finish_on_exit` now publishes the settled latch and evicts our memo
    // (in that order) as this function returns.
}

/// Boot one kernel, restore the prior namespace, then run the runtime
/// bootstrap.
async fn start_kernel(
    inner: &Arc<ProvisionerInner>,
    on_progress: Option<&KernelBootstrapProgressHandler>,
) -> anyhow::Result<ReplKernelManager> {
    let options = &inner.options;
    let cwd = inner.cwd.clone();
    let dispose_signal = inner.dispose_signal.clone();
    // The boot-permit closure moves its own clone; the bootstrap below runs
    // on the same shared signal.
    let permit_dispose_signal = dispose_signal.clone();
    // Wait for this provisioner's own in-flight stop_kernel() — and its
    // final snapshot flush — before reading that snapshot back (TS #2483's
    // `pendingStop` gate; a completed stop awaits instantly and each stop
    // supersedes the previous). `ready_gate` stays the cross-provisioner
    // /reload arm.
    let stop_gate = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pending_stop
        .clone();
    if let Some(mut stop_gate) = stop_gate {
        let _ = stop_gate.wait_for(|done| *done).await;
    }
    // Wait for a previous provisioner (e.g. on /reload) to finish disposing —
    // and flushing its final snapshot — before reading that snapshot back.
    if let Some(gate) = options.ready_gate.clone() {
        gate().await;
    }
    let snapshot_dir = options.snapshot_dir.clone();
    let bootstrap_code = build_rlm_bootstrap_code(&options.python_skills);
    let mut env = options.env.clone();
    if let Some(shell_path) = &options.shell_path {
        env.insert(
            "UNHARNESSED_BASH_SHELL".into(),
            shell_path.to_string_lossy().to_string(),
        );
    }
    if let Some(command_prefix) = &options.command_prefix {
        env.insert(
            "UNHARNESSED_BASH_COMMAND_PREFIX".into(),
            command_prefix.clone(),
        );
    }
    let snapshot = snapshot_dir.as_ref().map(|dir| KernelSnapshotConfig {
        path: snapshot_path_in(dir),
        manifest_path: manifest_path_in(dir),
        max_bytes: None,
        max_variable_bytes: None,
        debounce_ms: None,
    });
    let stderr_log_path = snapshot_dir
        .as_ref()
        .map(|dir| dir.join("kernel-stderr.log"));
    let manager = ReplKernelManager::new(KernelManagerOptions {
        python: options.python.clone(),
        cwd: Some(cwd),
        env,
        session_id: options.session_id.clone(),
        host_handlers: options.host_handlers.clone(),
        python_skills: options.python_skills.clone(),
        on_background_work_settled: options.on_background_work_settled.clone(),
        snapshot,
        bootstrap_code: Some(bootstrap_code.clone()),
        stderr_log_path,
    });
    let listener = Arc::clone(&inner.change_listener);
    manager.set_change_listener(Some(Arc::new(move |change| {
        let listener = listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener(change);
        }
    })));

    emit_startup_progress(inner, on_progress, "Starting Python kernel...");
    // Only the process spawn + ready handshake contends for OS resources under
    // a fan-out, and it is bounded by start()'s own timeout — so the permit
    // covers only start(). Restore/bootstrap run per-kernel afterwards.
    let start = manager.start(KernelStartOptions {
        signal: None,
        on_bootstrap_progress: on_progress.cloned(),
    });
    let boot = async {
        with_kernel_boot_permit(move || async move {
            // Disposed while queued for the permit — don't spawn a kernel nobody wants.
            if permit_dispose_signal.is_aborted() {
                return Err(anyhow!("Kernel provisioner disposed before start"));
            }
            start.await
        })
        .await
    };
    let mut boot_future = Box::pin(boot);
    let boot = tokio::select! {
        result = &mut boot_future => result,
        () = dispose_signal.cancelled() => {
            // A terminal dispose during the ready handshake must tear the
            // child down now, not ride out start()'s 30 s timeout. kill() is
            // a no-op until the manager has wired the child, so wait for the
            // child to become visible (or for the start attempt to settle on
            // its own) before killing it — a child spawned *after* the kill
            // could otherwise reach Running and outlive dispose.
            tokio::select! {
                () = async {
                    while manager.process_id().is_none() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                } => {}
                _ = &mut boot_future => {}
            }
            manager.kill();
            Err(anyhow!("Kernel provisioner disposed during startup"))
        }
    };
    // The pinned future borrowed `manager` (through `start()`); release it
    // before the success path moves the manager out to its caller.
    drop(boot_future);
    if let Err(error) = boot {
        // Never leak the kernel process if startup fails after spawn — and
        // never surface the failure before the teardown (final snapshot flush
        // included) finished.
        let snapshot_policy = {
            inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .dispose_snapshot
        };
        let _ = manager
            .shutdown(KernelShutdownOptions {
                snapshot: snapshot_policy,
                drain_host_requests: true,
            })
            .await;
        // The drained stderr tail is the only extra evidence a failed boot
        // leaves behind; attach it to the cause so `ensure()` callers see it.
        // Cap the tail: the in-memory buffer holds up to 8 KiB, but the
        // surfaced error must stay readable.
        let stderr_tail = {
            let tail = manager.kernel_stderr();
            let start = tail_start(&tail, 2048);
            tail[start..].to_owned()
        };
        let error = if stderr_tail.trim().is_empty() {
            error.context("kernel start")
        } else {
            error.context(format!(
                "kernel start; kernel stderr tail:
{stderr_tail}"
            ))
        };
        tracing::error!(
            event = "kernel_error",
            session_id = options.session_id.as_deref().unwrap_or_default(),
            error = crate::platform::brief(&error.to_string(), 200)
        );
        return Err(error);
    }

    // Revive a prior session's namespace before the bootstrap, so the
    // bootstrap then overwrites live handles (rlm, skills) on top of anything restored.
    let mut pending_restore: Option<RestoreResult> = None;
    let mut snapshot_existed = false;
    if let Some(dir) = &snapshot_dir {
        snapshot_existed = snapshot_path_in(dir).exists();
        emit_startup_progress(inner, on_progress, "Restoring Python state...");
        let restore = manager.restore_state().await;
        if snapshot_existed {
            pending_restore = Some(restore.unwrap_or_default());
        }
    }
    emit_startup_progress(inner, on_progress, "Preparing Python runtime...");
    // The bootstrap runs on the dispose signal (TS startKernel races every
    // boot stage against the dispose-linked abort): a dispose mid-bootstrap
    // settles the cell aborted, and the aborted-status arm below tears the
    // kernel down instead of leaking it into a disposed provisioner.
    let bootstrap = manager
        .execute(
            &bootstrap_code,
            ExecuteOptions {
                signal: Some(dispose_signal.clone()),
                ..Default::default()
            },
        )
        .await;
    match bootstrap {
        Ok(bootstrap) if bootstrap.status == ExecuteStatus::Ok && dispose_signal.is_aborted() => {
            // The cell completed, but the provisioner was disposed under it:
            // the same teardown as the aborted-status arm, with the honest
            // disposed-startup cause (TS startKernel's abort error).
            let snapshot_policy = {
                inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .dispose_snapshot
            };
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: snapshot_policy,
                    drain_host_requests: true,
                })
                .await;
            return Err(anyhow!("Kernel provisioner disposed during startup"));
        }
        Ok(bootstrap) if bootstrap.status == ExecuteStatus::Ok => {
            if snapshot_existed {
                // The just-restored namespace is fresh: the debounced
                // auto-snapshot the bootstrap scheduled would rewrite identical
                // content — or, after a failed restore, clobber the healthy
                // on-disk payload with a skills-only namespace.
                manager.mark_restored_namespace_fresh();
            }
            // Broken skill imports stay importable-looking placeholders;
            // report them so the model learns before its first call, not
            // from the placeholder's error (TS startKernel).
            let unavailable = parse_unavailable_python_skills(&bootstrap.stdout);
            if let (Some(on_unavailable_skills), Some(errors)) =
                (&inner.options.on_unavailable_skills, unavailable)
            {
                on_unavailable_skills(&errors);
            }
        }
        Ok(bootstrap) => {
            // The kernel booted but its runtime did not initialize: the venv
            // is the prime suspect, so drop the memoized runtime-ready result
            // and let the next start re-probe (and rebuild when broken).
            crate::kernel::bootstrap::invalidate_runtime_probe_cache();
            let details = [bootstrap.stderr.clone()]
                .into_iter()
                .chain(bootstrap.error.iter().map(|e| e.traceback.join("\n")))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            // TS startKernel's catch shuts the failed boot down with the
            // dispose snapshot policy (default true), not `false`.
            let snapshot_policy = {
                inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .dispose_snapshot
            };
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: snapshot_policy,
                    drain_host_requests: true,
                })
                .await;
            return Err(anyhow!(
                "Failed to initialize rlm runtime in the Python kernel:\n{details}"
            ));
        }
        Err(error) => {
            let snapshot_policy = {
                inner
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .dispose_snapshot
            };
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: snapshot_policy,
                    drain_host_requests: true,
                })
                .await;
            return Err(error);
        }
    }

    // Only tell the model what was revived once the kernel is actually usable —
    // a notice claiming restored state must never outlive a failed bootstrap.
    if let Some(restore) = pending_restore {
        if let Some(on_restore) = &inner.options.on_restore {
            on_restore(&restore);
        }
        {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.unreported_restore = Some(restore.clone());
            state.last_restore = Some(restore);
        }
        let listener = inner
            .change_listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(listener) = listener {
            listener(crate::kernel::shared::KernelChange::Restored);
        }
    }
    Ok(manager)
}


// ---------------------------------------------------------------------------
// Warm kernel pool
// ---------------------------------------------------------------------------

/// How long a parked kernel may sit untouched before it is evicted.
const DEFAULT_WARM_IDLE_TTL_SECS: u64 = 600;
/// How many pre-restored kernels the pool keeps by default.
const DEFAULT_WARM_POOL_SIZE: usize = 2;
/// The pool sweeps for idle entries at most this often.
const WARM_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

fn resolve_warm_pool_size() -> usize {
    std::env::var("UNHARNESSED_WARM_KERNEL_POOL_SIZE")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_WARM_POOL_SIZE)
}

fn resolve_warm_idle_ttl() -> std::time::Duration {
    std::time::Duration::from_secs(
        std::env::var("UNHARNESSED_WARM_KERNEL_IDLE_TTL_SECS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_WARM_IDLE_TTL_SECS),
    )
}

/// What the pool needs to boot a kernel it can hand to any session in `cwd`.
///
/// A warm kernel is pre-restored from `snapshot_dir`'s template before it is
/// parked, so the session that takes it starts with that namespace already
/// live. The parked kernel keeps the template's snapshot dir: later snapshots
/// of the adopted kernel land there, not in the adopting session's artifact
/// dir.
#[derive(Clone, Default)]
pub struct WarmKernelSpec {
    pub cwd: PathBuf,
    pub python: Option<PathBuf>,
    pub env: HashMap<String, String>,
    pub command_prefix: Option<String>,
    pub shell_path: Option<PathBuf>,
    pub python_skills: Vec<KernelPythonSkill>,
    /// Template snapshot the warm kernel restores before it is handed out.
    pub snapshot_dir: Option<PathBuf>,
}

/// A pre-restored kernel parked for a future session.
struct WarmEntry {
    provisioner: IpythonKernelProvisioner,
    cwd: PathBuf,
    /// When the kernel was parked; idle eviction is measured from here.
    touched: std::time::Instant,
}

struct WarmPoolState {
    entries: Vec<WarmEntry>,
    /// Set by the process-wide shutdown: a drained pool never hands out a
    /// kernel again.
    drained: bool,
}

struct WarmPoolInner {
    state: Mutex<WarmPoolState>,
    size: usize,
    idle_ttl: std::time::Duration,
}

/// Keeps up to `size` pre-restored kernels, hands one to a new session in the
/// same `cwd`, and evicts the ones idle for longer than `idle_ttl`.
///
/// The pool is a process-wide singleton ([`warm_kernel_pool`]); every parked
/// kernel is a normal provisioner-owned kernel, so the live-kernel registry
/// still tears it down exactly once on session end or process shutdown.
#[derive(Clone)]
pub struct WarmKernelPool {
    inner: Arc<WarmPoolInner>,
}

impl WarmKernelPool {
    /// A pool that keeps `size` kernels and evicts after `idle_ttl`.
    #[must_use]
    pub fn new(size: usize, idle_ttl: std::time::Duration) -> Self {
        Self {
            inner: Arc::new(WarmPoolInner {
                state: Mutex::new(WarmPoolState {
                    entries: Vec::new(),
                    drained: false,
                }),
                size,
                idle_ttl,
            }),
        }
    }

    /// The process-wide pool, sized and tuned from the environment.
    #[must_use]
    pub fn global() -> Self {
        static GLOBAL: std::sync::OnceLock<WarmKernelPool> = std::sync::OnceLock::new();
        GLOBAL
            .get_or_init(|| {
                let pool = Self::new(resolve_warm_pool_size(), resolve_warm_idle_ttl());
                if pool.inner.size > 0 {
                    pool.spawn_sweeper();
                }
                pool
            })
            .clone()
    }

    /// The most kernels this pool keeps.
    #[must_use]
    pub fn size(&self) -> usize {
        self.inner.size
    }

    /// How long a kernel may sit idle before it is evicted.
    #[must_use]
    pub fn idle_ttl(&self) -> std::time::Duration {
        self.inner.idle_ttl
    }

    /// The parked kernels, including the ones past their idle ttl.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether nothing is parked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WarmPoolState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Boot a kernel in the background and park it once it is ready. A boot
    /// that fails, or that the pool has no room for, is torn down instead of
    /// parked; the failure never surfaces at the call site (same contract as
    /// [`IpythonKernelProvisioner::prewarm`]).
    pub fn prewarm(&self, spec: WarmKernelSpec) {
        // A pool that keeps nothing must not boot a kernel just to kill it.
        if self.inner.size == 0 {
            return;
        }
        let provisioner = provisioner_for_spec(&spec);
        let pool = self.clone();
        tokio::spawn(async move {
            if provisioner.ensure(None, None).await.is_err() {
                return;
            }
            pool.park(spec, provisioner);
        });
    }

    /// Park an already-booted provisioner built from `spec`. Returns false
    /// when the pool is drained, the kernel is not running, or no slot could
    /// be freed — the caller keeps ownership and disposes it as usual.
    pub fn park(&self, spec: WarmKernelSpec, provisioner: IpythonKernelProvisioner) -> bool {
        let mut state = self.lock();
        if state.drained || !provisioner.has_running_kernel() {
            return false;
        }
        if state.entries.len() >= self.inner.size && !evict_one(&mut state, self.inner.idle_ttl) {
            return false;
        }
        state.entries.push(WarmEntry {
            provisioner,
            cwd: spec.cwd,
            touched: std::time::Instant::now(),
        });
        true
    }

    /// Take a pre-restored kernel for `cwd`, evicting the idle ones first.
    /// The returned manager is the caller's strong owner; `None` means the
    /// pool had nothing live for that `cwd` and the caller must boot its own.
    pub fn take(&self, cwd: &std::path::Path) -> Option<ReplKernelManager> {
        self.evict_idle();
        let mut state = self.lock();
        if state.drained {
            return None;
        }
        // A kernel that died while parked is not handed out.
        state
            .entries
            .retain(|entry| entry.provisioner.has_running_kernel());
        let index = state
            .entries
            .iter()
            .position(|entry| entry.cwd == cwd)?;
        let entry = state.entries.remove(index);
        entry.provisioner.take_manager()
    }

    /// Evict every kernel idle for longer than the ttl; returns how many.
    pub fn evict_idle(&self) -> usize {
        let ttl = self.inner.idle_ttl;
        evict_expired(&mut self.lock(), ttl)
    }

    /// Drop every parked kernel and refuse later handoffs; returns how many.
    pub fn drain(&self) -> usize {
        let mut state = self.lock();
        state.drained = true;
        let dropped = state.entries.len();
        state.entries.clear();
        dropped
    }

    /// Evict idle kernels in the background for the life of the process.
    fn spawn_sweeper(&self) {
        let pool = self.clone();
        let interval = self
            .inner
            .idle_ttl
            .min(WARM_SWEEP_INTERVAL)
            .max(std::time::Duration::from_secs(1));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                pool.evict_idle();
            }
        });
    }
}

/// The process-wide warm kernel pool.
#[must_use]
pub fn warm_kernel_pool() -> WarmKernelPool {
    WarmKernelPool::global()
}

/// Build the session-less provisioner a warm kernel boots in: no host
/// handlers and no session callbacks, so a parked kernel can never emit a
/// restore notice or a background-work event for a session it does not serve.
fn provisioner_for_spec(spec: &WarmKernelSpec) -> IpythonKernelProvisioner {
    static NEXT_WARM_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let session_id = NEXT_WARM_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    IpythonKernelProvisioner::new(
        spec.cwd.clone(),
        IpythonKernelProvisionerOptions {
            python: spec.python.clone(),
            env: spec.env.clone(),
            command_prefix: spec.command_prefix.clone(),
            shell_path: spec.shell_path.clone(),
            session_id: Some(format!("warm-{session_id}")),
            host_handlers: HostRequestHandlers::new(),
            python_skills: spec.python_skills.clone(),
            snapshot_dir: spec.snapshot_dir.clone(),
            ready_gate: None,
            on_restore: None,
            on_background_work_settled: None,
            on_unavailable_skills: None,
        },
    )
}

/// Drop the entries past their ttl; returns how many were evicted.
fn evict_expired(state: &mut WarmPoolState, ttl: std::time::Duration) -> usize {
    let now = std::time::Instant::now();
    let before = state.entries.len();
    state.entries.retain(|entry| now.duration_since(entry.touched) < ttl);
    before - state.entries.len()
}

/// Free one slot by dropping the oldest idle entry; false when none is idle.
fn evict_one(state: &mut WarmPoolState, ttl: std::time::Duration) -> bool {
    let now = std::time::Instant::now();
    let oldest = state
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| now.duration_since(entry.touched) >= ttl)
        .min_by_key(|(_, entry)| entry.touched)
        .map(|(index, _)| index);
    match oldest {
        Some(index) => {
            state.entries.remove(index);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_concurrency_defaults_and_override() {
        let default = default_kernel_boot_concurrency();
        assert!(default >= 4);
        std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "2");
        assert_eq!(resolve_kernel_boot_concurrency(), 2);
        std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "0");
        assert_eq!(resolve_kernel_boot_concurrency(), default);
        std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "junk");
        assert_eq!(resolve_kernel_boot_concurrency(), default);
        std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "1000");
        assert_eq!(resolve_kernel_boot_concurrency(), 64);
        std::env::remove_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS");
    }

    #[tokio::test]
    async fn ensure_rejects_aborted_signal() {
        let provisioner =
            IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
        let error = provisioner
            .ensure(None, Some(AbortSignal::aborted()))
            .await
            .expect_err("aborted startup must reject");
        assert!(error.to_string().contains("aborted"));
    }

    #[tokio::test]
    async fn dispose_then_ensure_fails() {
        let provisioner =
            IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
        provisioner.dispose(None).await;
        let error = provisioner
            .ensure(None, None)
            .await
            .expect_err("disposed provisioner");
        assert!(error.to_string().contains("disposed"));
    }

    #[test]
    fn retryable_failure_classification() {
        assert!(startup_failure_is_retryable(&anyhow!(
            "failed to spawn kernel python /x"
        )));
        assert!(startup_failure_is_retryable(&anyhow!(
            "Kernel did not become ready within 30000ms. stderr tail: ..."
        )));
        assert!(!startup_failure_is_retryable(&anyhow!(
            "Kernel provisioner disposed before start"
        )));
        assert!(!startup_failure_is_retryable(&anyhow!(
            "Python execution aborted"
        )));
        assert!(!startup_failure_is_retryable(&anyhow!(
            "UNHARNESSED_KERNEL_PYTHON points to a Python missing a current unharnessed-runtime: /bad"
        )));
        assert!(!startup_failure_is_retryable(&anyhow!(
            "Kernel runtime speaks protocol 2, expected 3. \
             Update unharnessed-runtime in the kernel Python (UNHARNESSED_KERNEL_PYTHON) to match this unharnessed."
        )));
    }

    #[tokio::test]
    async fn startup_failure_surfaces_cause_and_duration() {
        let options = IpythonKernelProvisionerOptions {
            python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
            ..Default::default()
        };
        let provisioner = IpythonKernelProvisioner::new("/tmp", options);
        let error = provisioner
            .ensure(None, None)
            .await
            .expect_err("bogus python must fail");
        let message = format!("{error:#}");
        assert!(
            message.contains("kernel startup failed after "),
            "error must carry the duration: {message}"
        );
        assert!(
            message.contains("ms: "),
            "error must carry the duration unit: {message}"
        );
        assert!(
            message.contains("failed to spawn"),
            "error must carry the spawn cause: {message}"
        );
        // The next ensure() retries fresh rather than rethrowing the memo.
        assert!(provisioner.ensure(None, None).await.is_err());
    }

    #[tokio::test]
    async fn startup_retries_transient_failure() {
        // One retry (the default), so the bogus-python boot fails twice and
        // the backoff (>= 250ms) shows up in the elapsed time.
        let started = std::time::Instant::now();
        let options = IpythonKernelProvisionerOptions {
            python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
            ..Default::default()
        };
        let provisioner = IpythonKernelProvisioner::new("/tmp", options);
        assert!(provisioner.ensure(None, None).await.is_err());
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(250),
            "the retry backoff must elapse before the failure surfaces"
        );
    }

    #[tokio::test]
    async fn startup_retry_cancelled_by_dispose() {
        let options = IpythonKernelProvisionerOptions {
            python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
            ..Default::default()
        };
        let provisioner = IpythonKernelProvisioner::new("/tmp", options);
        let p = provisioner.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            p.dispose(None).await;
        });
        // The boot fails; the dispose cancels any pending retry, so ensure()
        // settles without hanging on the backoff chain.
        let started = std::time::Instant::now();
        let _ = provisioner.ensure(None, None).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "dispose during retry must cancel the backoff promptly"
        );
    }

    #[tokio::test]
    async fn clone_shares_kernel_state() {
        let provisioner =
            IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
        let clone = provisioner.clone();
        provisioner.dispose(None).await;
        assert!(clone.ensure(None, None).await.is_err());
    }

    /// The prewarm contract (TS `prewarm(): void this.ensure().catch(() =>
    /// {})`): a background boot never surfaces its failure at the call site,
    /// and the swallowed failure stays recoverable — the next `ensure()` runs
    /// (and surfaces) a fresh attempt, the lazy first-call start.
    #[tokio::test]
    async fn prewarm_swallows_failure_and_keeps_lazy_fallback() {
        let options = IpythonKernelProvisionerOptions {
            python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
            ..Default::default()
        };
        let provisioner = IpythonKernelProvisioner::new("/tmp", options);
        // Returns immediately; the background boot fails on its own.
        provisioner.prewarm();
        // Let the background startup settle into its failure.
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !provisioner.has_running_kernel(),
            "the failed prewarm must not leave a running kernel"
        );
        // The next ensure() surfaces the prewarm's swallowed cause (or a
        // fresh attempt's identical one) instead of hanging on the memo.
        let error = provisioner
            .ensure(None, None)
            .await
            .expect_err("the bogus python must fail ensure too");
        assert!(
            format!("{error:#}").contains("failed to spawn"),
            "ensure must surface the spawn cause: {error:#}"
        );
    }
}
