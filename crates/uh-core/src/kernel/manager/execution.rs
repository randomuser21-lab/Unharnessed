//! Execution bookkeeping: request writes, interrupts, abort forcing, and
//! active-execution resolution.

use super::{
    anyhow, json, lock, AbortSignal, ActiveExecution, Arc, AsyncWriteExt, Duration, ExecuteResult,
    ExecuteStatus, Inner, Instant, InternalExecuteResult, KernelState, Value,
    KERNEL_ABORT_GRACE_MS, KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE, KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
    KERNEL_BUSY_REUSE_WAIT_MS, MAX_BACKGROUND_OUTPUT_CHARS,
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
    /// holds the single REPL for as long as it runs. Called from the reuse
    /// wait just before the request that will become the active execution is
    /// admitted: the watchdog waits for that execution to appear, gives it the
    /// reuse window to finish, interrupts it cooperatively first, and SIGKILLs
    /// the kernel child if it is still active after the abort grace (the
    /// child's teardown rejects the execution and resolves its result).
    pub(crate) fn arm_busy_cell_watchdog(self: &Arc<Self>) {
        let inner = Arc::clone(self);
        tokio::spawn(async move {
            // Wait for the next execution to become active (the request being
            // admitted right after this call). Bounded: a request that fails
            // before installing its execution must not leave this watchdog
            // armed for the next, legitimate cell.
            // Event-driven: the request being admitted right after this call
            // installs its execution and wakes `busy_notify`. The deadline is
            // only the bound for a request that fails before installing one.
            let deadline = tokio::time::sleep(Duration::from_millis(2 * KERNEL_BUSY_REUSE_WAIT_MS));
            tokio::pin!(deadline);
            let execution = loop {
                let notified = inner.busy_notify.notified();
                tokio::pin!(notified);
                // Enable before the state read: a wake landing between the read
                // and the first poll must not be lost.
                notified.as_mut().enable();
                if let Some(execution) = lock(&inner.guarded).active_execution.clone() {
                    break execution;
                }
                tokio::select! {
                    () = notified => {}
                    () = &mut deadline => return,
                }
            };
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(KERNEL_BUSY_REUSE_WAIT_MS)) => {}
                () = inner.busy_notify.notified() => return,
            }
            // Still running past the window: cooperative interrupt first.
            let _ = inner.interrupt(Some(&execution.request_id)).await;
            let grace = AbortSignal::after(Duration::from_millis(KERNEL_ABORT_GRACE_MS));
            tokio::select! {
                () = inner.busy_notify.notified() => return,
                () = grace.cancelled() => {}
            }
            if !matches!(lock(&inner.guarded).active_execution.as_ref(), Some(active) if Arc::ptr_eq(active, &execution))
            {
                return;
            }
            // The cell ignored the interrupt: kill the process. Teardown
            // rejects the execution and wakes the caller; if the process was
            // already gone, force the settle here.
            let pid = lock(&inner.child).as_ref().map_or(0, |c| c.pid);
            if pid > 0 {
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
        });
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
            // The interrupt cadence only bounds how often a wedged cell is
            // poked again; the loop itself is event-driven (`notified`), so the
            // wake-up rate is the rate of real state changes, not a timer.
            // `notified` was enabled above and is still armed here: the select
            // below polls it first.
            let wait = tokio::time::sleep(Duration::from_millis(
                KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
            ));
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
            if execution
                .opts
                .signal
                .as_ref()
                .is_some_and(AbortSignal::is_aborted)
            {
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
