//! The boot itself: the retry policy, the startup task that owns the memo
//! latch, and one kernel's spawn -> restore -> runtime-bootstrap sequence.

use std::sync::Arc;

use anyhow::anyhow;

use crate::kernel::bootstrap::{
    build_rlm_bootstrap_code, parse_unavailable_python_skills, KernelBootstrapProgressHandler,
};
use crate::kernel::manager::{tail_start, KernelStartOptions, ReplKernelManager};
use crate::kernel::shared::ExecuteStatus;
use crate::kernel::shared::{
    AbortMode, ExecuteOptions, KernelManagerOptions, KernelShutdownOptions, KernelSnapshotConfig,
};
use crate::kernel::state_snapshot::RestoreResult;
use crate::kernel::state_snapshot::{manifest_path_in, snapshot_path_in};

use super::boot_gate::{env_usize, with_kernel_boot_permit};
use super::{FinishStartupSlot, ProvisionerInner, StartupFailure, StartupSlot};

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
    env_usize(
        "UNHARNESSED_KERNEL_STARTUP_RETRIES",
        DEFAULT_STARTUP_RETRIES as usize,
        0,
        5,
    ) as u32
}

fn resolve_startup_budget_ms() -> u64 {
    env_usize(
        "UNHARNESSED_KERNEL_STARTUP_BUDGET_MS",
        DEFAULT_STARTUP_BUDGET_MS as usize,
        1,
        usize::MAX,
    ) as u64
}

/// A failed boot the provisioner may retry on its own: transient spawn or
/// ready-handshake problems. Structural failures (disposed, aborts, a
/// misconfigured interpreter, a protocol mismatch, a failed runtime
/// bootstrap) never auto-retry — each needs either user action or a fresh
/// attempt initiated by the caller.
pub(crate) fn startup_failure_is_retryable(error: &anyhow::Error) -> bool {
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
pub(crate) async fn run_startup(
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
                let (disposed_now, kill_requested) = {
                    let state = inner
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    (state.disposed, state.startup_kill_requested)
                };
                if disposed_now
                    || kill_requested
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
    let dispose_snapshot = {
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
            // A kill requested against this boot is consumed by its
            // failure: nothing was published for it to block.
            state.startup_kill_requested = false;
        }
        state.dispose_snapshot
    };
    if let Ok(manager) = outcome {
        // The publish decision re-checks `disposed` / kill-requested
        // UNDER THE SAME LOCK that installs the manager. Checking in an
        // earlier lock scope left a window where a dispose landing
        // between the check and the install parked a live kernel in a
        // disposed provisioner that would never shut it down.
        let mut manager_slot = Some(manager);
        let blocked_by: Option<bool> = {
            // `Some(disposed)` when publication is blocked: `true` for a
            // dispose raced boot, `false` for a kill requested mid-boot.
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.disposed {
                state.startup_kill_requested = false;
                Some(true)
            } else if state.startup_kill_requested {
                state.startup_kill_requested = false;
                Some(false)
            } else {
                state.last_startup_failure = None;
                state.manager = manager_slot.take();
                None
            }
        };
        if let Some(disposed) = blocked_by {
            // A dispose/kill raced the boot: the kernel must not be parked
            // in — or outlive — a provisioner that no longer wants it. TS
            // startKernel runs the whole boot on a dispose-linked abort
            // and its catch tears the kernel down with the dispose's
            // snapshot policy; the Rust boot completes and the teardown
            // follows here with the same policy (a kill never snapshots).
            let manager = manager_slot
                .take()
                .expect("blocked publish keeps the manager");
            let _ = manager
                .shutdown(KernelShutdownOptions {
                    snapshot: disposed && dispose_snapshot,
                    drain_host_requests: true,
                })
                .await;
            // The boot succeeded but no manager is published: a joiner
            // released by the latch must get that reason, not the bare
            // "kernel startup failed".
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.last_startup_failure = Some(StartupFailure {
                message: if disposed {
                    "kernel disposed during startup".to_string()
                } else {
                    "kernel startup killed".to_string()
                },
                duration_ms,
            });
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
                () = manager.wait_for_child() => {}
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
                signal: AbortMode::from_signal(Some(dispose_signal.clone())),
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
