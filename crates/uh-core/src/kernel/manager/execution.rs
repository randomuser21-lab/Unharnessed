//! Execution bookkeeping: request writes, interrupts, abort forcing, and
//! active-execution resolution.

use super::{
    anyhow, json, lock, pid_identity_current, AbortSignal, ActiveExecution, Arc, AsyncWriteExt,
    Duration, ExecuteResult, ExecuteStatus, Inner, Instant, InternalExecuteResult, KernelState,
    Ordering, Value, KERNEL_ABORT_GRACE_MS, KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE,
    KERNEL_BUSY_INTERRUPT_INTERVAL_MS, KERNEL_BUSY_REUSE_WAIT_MS, MAX_BACKGROUND_OUTPUT_CHARS,
};
use crate::platform::process::{kill_pid, Signal};
use std::fmt::Write as _;

impl Inner {
    /// Write one JSON-lines request frame; completes when the OS accepted the bytes.
    pub(crate) async fn write_line(&self, frame: &Value) -> anyhow::Result<()> {
        let line = format!("{frame}\n");
        self.write_line_bytes(line.as_bytes()).await
    }

    /// Write a frame that was serialized straight into a byte buffer (already
    /// including its trailing newline). Used by replies whose key order must
    /// match the wire byte-for-byte without building an intermediate `Value`.
    pub(crate) async fn write_line_bytes(&self, line: &[u8]) -> anyhow::Result<()> {
        let stdin = {
            let child = lock(&self.child);
            child
                .as_ref()
                .map(|c| c.stdin.clone())
                .ok_or_else(|| anyhow!("Kernel stdin is not connected"))?
        };
        let mut guard = stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(anyhow!("Kernel stdin is not connected"));
        };
        stdin.write_all(line).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub(crate) async fn interrupt(&self, id: Option<&str>) -> anyhow::Result<()> {
        let mut frame = json!({ "type": "interrupt" });
        if let Some(id) = id {
            frame["id"] = json!(id);
        }
        self.write_line(&frame).await
    }

    pub(crate) fn force_abort(&self, execution: &Arc<ActiveExecution>) {
        {
            let g = lock(&self.guarded);
            let is_active = matches!(g.active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, execution));
            if !is_active {
                return;
            }
        }
        lock(&execution.buffers).status = ExecuteStatus::Aborted;
        self.resolve_execution(execution, false);
    }

    /// Arm the busy-cell watchdog for the next execution to become active.
    ///
    /// The kernel runs one request at a time, so a cell that runs past the
    /// reuse window (the p90/max evidence: 11.3s / 102s behind one busy cell)
    /// holds the single REPL for as long as it runs. A single long-lived task
    /// is spawned once for this manager's lifetime (guarded by
    /// `busy_watchdog_armed`); every later call is a no-op. The task re-arms
    /// itself off the same `busy_notify` that fires on each settle, so a fast
    /// REPL with many tiny cells pays one task spawn total instead of one per
    /// cell. For each active execution it gives the reuse window to finish,
    /// interrupts it cooperatively first, and SIGKILLs the kernel child if it
    /// is still active after the abort grace (the child's teardown rejects the
    /// execution and resolves its result).
    pub(crate) fn arm_busy_cell_watchdog(self: &Arc<Self>) {
        // Spawn exactly one watchdog for the manager's lifetime. `swap` makes
        // the first caller the spawner and every subsequent caller a no-op.
        if self.busy_watchdog_armed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Weak, not a strong clone: a strong Arc would keep this Inner (and
        // its kernel child) alive for as long as the parked task runs, so
        // Inner::drop (which aborts the stored handle below) could never
        // run. The task upgrades per check and drops the strong clone while
        // parked (its own Arc clone keeps `busy_notify` alive); dropping the
        // last manager reference then runs Drop, which aborts the task.
        let weak = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            loop {
                // Wait for the next execution to become active. Event-driven:
                // the waiter is registered before the state read
                // (enable-before-check, like
                // `wait_for_active_execution_to_clear_for_reuse`), so a cell
                // that becomes active between the check and the wait is caught
                // on the next loop turn instead of costing a 5 ms poll — one
                // notify now detects the active cell. No deadline: a persistent
                // task simply parks until the next real cell, so a request that
                // fails before installing its execution cannot leave a stale
                // arm behind.
                let (inner, execution) = loop {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let notify = Arc::clone(&inner.busy_notify);
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let active = lock(&inner.guarded).active_execution.clone();
                    if let Some(execution) = active {
                        break (inner, execution);
                    }
                    drop(inner);
                    notified.await;
                };
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(KERNEL_BUSY_REUSE_WAIT_MS)) => {}
                    () = inner.busy_notify.notified() => continue,
                }
                // Still running past the window: cooperative interrupt first.
                let _ = inner.interrupt(Some(&execution.request_id)).await;
                let grace = AbortSignal::after(Duration::from_millis(KERNEL_ABORT_GRACE_MS));
                tokio::select! {
                    () = inner.busy_notify.notified() => continue,
                    () = grace.cancelled() => {}
                }
                if !matches!(lock(&inner.guarded).active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, &execution))
                {
                    continue;
                }
                // The cell ignored the interrupt: kill the process. Teardown
                // rejects the execution and wakes the caller; if the process
                // was already gone, force the settle here.
                let (pid, start_id) = lock(&inner.child)
                    .as_ref()
                    .map_or((0, None), |c| (c.pid, c.start_id.clone()));
                if pid_identity_current(pid, start_id.as_deref()) {
                    let _ = kill_pid(pid, Signal::Kill);
                }
                let settle = AbortSignal::after(Duration::from_millis(KERNEL_ABORT_GRACE_MS));
                tokio::select! {
                    () = inner.busy_notify.notified() => {}
                    () = settle.cancelled() => {}
                }
                if matches!(lock(&inner.guarded).active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, &execution))
                {
                    inner.force_abort(&execution);
                }
            }
        });
        *lock(&self.busy_watchdog) = Some(handle);
    }

    /// Wait until no execution is active, interrupting a busy cell, bounded by
    /// the busy-reuse window.
    pub(crate) async fn wait_for_active_execution_to_clear_for_reuse(
        self: &Arc<Self>,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        let started = Instant::now();
        loop {
            // Register the waiter before reading the state. `notify_waiters`
            // wakes the waiters that exist at the time of the call: an idle
            // notification landing between the guard check below and the
            // first poll of this future must not be lost (it used to cost a
            // full interrupt interval before the loop re-checked).
            let notified = self.busy_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let g = lock(&self.guarded);
                if g.active_execution.is_none() {
                    drop(g);
                    self.arm_busy_cell_watchdog();
                    return Ok(());
                }
                if g.state == KernelState::Shutdown {
                    return Err(anyhow!("Kernel has been shut down"));
                }
            }
            // A settle may have landed after the check. Re-check from the top
            // instead of interrupting an execution that is no longer active.
            if notified.as_mut().enable() {
                continue;
            }
            let elapsed = started.elapsed();
            if elapsed >= Duration::from_millis(KERNEL_BUSY_REUSE_WAIT_MS) {
                break;
            }
            let wait_ms = (KERNEL_BUSY_REUSE_WAIT_MS - elapsed.as_millis() as u64)
                .min(KERNEL_BUSY_INTERRUPT_INTERVAL_MS);
            let wait = tokio::time::sleep(Duration::from_millis(wait_ms.max(1)));
            let active_id = lock(&self.guarded)
                .active_execution
                .as_ref()
                .map(|a| a.request_id.clone());
            let interrupt = {
                let inner = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = inner.interrupt(active_id.as_deref()).await;
                })
            };
            tokio::select! {
                () = notified => {}
                () = wait => {}
                () = async {
                    match signal {
                        Some(signal) => signal.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    interrupt.abort();
                    return Ok(());
                }
            }
        }
        if lock(&self.guarded).active_execution.is_some() {
            return Err(anyhow!("{KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE}"));
        }
        self.arm_busy_cell_watchdog();
        Ok(())
    }

    fn notify_active_execution_idle(&self) {
        self.busy_notify.notify_waiters();
    }

    pub(crate) fn reject_active_execution(&self, message: &str) {
        let execution = {
            let mut g = lock(&self.guarded);
            g.active_execution.take()
        };
        if let Some(execution) = execution {
            if let Some(tx) = lock(&execution.result_tx).take() {
                let _ = tx.send(Err(anyhow!("{message}")));
            }
            self.notify_active_execution_idle();
        }
    }

    pub(crate) fn finish_active_execution(&self, execution: &Arc<ActiveExecution>) {
        let is_active = {
            let g = lock(&self.guarded);
            matches!(g.active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, execution))
        };
        if !is_active {
            return;
        }
        self.resolve_execution(execution, true);
    }

    fn resolve_execution(&self, execution: &Arc<ActiveExecution>, clear_active: bool) {
        let did_clear_active = if clear_active {
            let mut g = lock(&self.guarded);
            matches!(g.active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, execution))
                .then(|| {
                    g.active_execution = None;
                    true
                })
                .unwrap_or(false)
        } else {
            false
        };
        let mut buffers = lock(&execution.buffers);
        if !buffers.settled {
            buffers.settled = true;
            {
                let mut g = lock(&self.guarded);
                g.completed_executions += 1;
                if !execution.opts.internal {
                    g.user_executions += 1;
                }
                // The freshness memo describes the namespace as of its
                // commit. A settled request that runs user-namespace code
                // (an execute — the bootstrap class included, internal or
                // not) or replaces the namespace wholesale (a restore) ends
                // that description: the next capture must re-dump. The
                // state reads (the listing) and the captures themselves do
                // not clear it — the captures re-arm the memo at their own
                // commits.
                if execution.namespace_code || execution.restores_namespace {
                    g.capture_freshness = None;
                    g.freshness_epoch += 1;
                }
            }
            let mut stdout = std::mem::take(&mut buffers.stdout);
            buffers.stdout_chars = 0;
            let mut stderr = std::mem::take(&mut buffers.stderr);
            buffers.stderr_chars = 0;
            let mut result = buffers.result.take();
            let mut status = buffers.status;
            if buffers.stdout_truncated {
                let _ = write!(
                    stdout,
                    "\n[... output truncated at {} chars ...]",
                    execution.max_chars
                );
            }
            if buffers.stderr_truncated {
                let _ = write!(
                    stderr,
                    "\n[... output truncated at {} chars ...]",
                    execution.max_chars
                );
            }
            if let Some(text) = &result {
                // Counted in Unicode scalars like the streams: a byte index
                // could split a multi-byte char and panic the reader.
                if let Some((end, _)) = text.char_indices().nth(execution.max_chars) {
                    let mut clipped = text[..end].to_string();
                    let _ = write!(
                        clipped,
                        "\n[... output truncated at {} chars ...]",
                        execution.max_chars
                    );
                    result = Some(clipped);
                }
            }
            if execution.opts.signal.is_aborted() {
                status = ExecuteStatus::Aborted;
            }

            let mut background_output = std::mem::take(&mut buffers.background_output);
            buffers.background_output_chars = 0;
            if buffers.background_output_truncated {
                let _ = write!(background_output,
                    "\n[... background output truncated at {MAX_BACKGROUND_OUTPUT_CHARS} chars ...]",
                );
            }
            let done_fields = buffers.done_fields.take();
            let result = ExecuteResult {
                stdout,
                stderr,
                result,
                diffs: (!buffers.diffs.is_empty()).then(|| std::mem::take(&mut buffers.diffs)),
                attachments: (!buffers.attachments.is_empty())
                    .then(|| std::mem::take(&mut buffers.attachments)),
                background_output: (!background_output.is_empty()).then_some(background_output),
                status,
                error: buffers.error.take(),
                duration_ms: execution.started.elapsed().as_millis() as u64,
            };
            drop(buffers);
            if let Some(tx) = lock(&execution.result_tx).take() {
                let _ = tx.send(Ok(InternalExecuteResult {
                    result,
                    done_fields,
                    reached_kernel: true,
                }));
            }
        }
        if did_clear_active {
            self.notify_active_execution_idle();
        }
    }
}
