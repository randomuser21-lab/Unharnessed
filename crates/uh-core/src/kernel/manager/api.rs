//! The public surface of [`ReplKernelManager`]: construction, the lifecycle
//! entry points (start / shutdown / kill), cell execution, the out-of-band
//! side requests (bash and task activity, variables) and the state-ops
//! wrappers. All of them drive the same [`Inner`] state defined in the parent
//! module.

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::kernel::cancellation::AbortSignal;
use crate::kernel::live_kernels;
use crate::kernel::protocol::Request;
use crate::kernel::shared::{
    AbortMode, ExecuteOptions, ExecuteResult, ExecuteStatus, KernelChange, KernelShutdownOptions,
    SNAPSHOT_EXECUTION_TIMEOUT_MS,
};
use crate::kernel::state_snapshot::{RestoreResult, SnapshotResult};
use crate::platform::process::Signal;

use super::requests::describe_failure;
use super::{
    lock, InternalExecuteResult, KernelStartOptions, KernelState, MemoSlot, ReplKernelManager,
};

impl ReplKernelManager {
    // ---------------------------------------------------------------- start

    /// Start the kernel, memoizing concurrent callers onto one startup.
    /// An aborted signal abandons the wait without stopping the underlying
    /// startup, mirroring the TS `raceStartupWithAbort`.
    ///
    /// # Errors
    ///
    /// Returns an error when the abort signal is already cancelled or fires
    /// during the wait, when the kernel process fails to spawn or bootstrap,
    /// or when the startup task itself fails to join.
    pub async fn start(&self, options: KernelStartOptions) -> anyhow::Result<()> {
        if let Some(signal) = &options.signal {
            if signal.is_aborted() {
                return Err(anyhow!("Kernel startup aborted"));
            }
        }
        // One acquisition decides joiner-vs-owner: checking the memo and
        // installing ours under two locks lets two concurrent callers both
        // observe "no startup" and both spawn one (the second overwrites
        // the first's slot, stranding its joiners on a slot nobody
        // finishes owned). The guard stays scoped to this block: a
        // conditionally dropped non-Send MutexGuard would make the whole
        // future non-Send.
        let (slot, is_joiner) = {
            let mut memo = lock(&self.inner.start_memo);
            match memo.as_ref() {
                Some(existing) => (existing.clone(), true),
                None => {
                    let slot = MemoSlot::new();
                    *memo = Some(slot.clone());
                    (slot, false)
                }
            }
        };
        if is_joiner {
            return slot
                .wait_or_abort(options.signal.as_ref(), "Kernel startup aborted")
                .await;
        }
        // Owner: run the startup to completion in a task so the caller\'s abort
        // signal can abandon the wait without killing the kernel for others.
        let inner = self.inner.clone();
        let run_slot = slot.clone();
        let wait_signal = options.signal.clone();
        let task = tokio::spawn(async move {
            let result = inner.do_start(&options).await;
            run_slot.finish(result.as_ref().err().map(|e| anyhow!("{e:#}")));
            if result.is_err() {
                let mut memo = lock(&inner.start_memo);
                // Only clear our own memoization: a stale start must not evict a newer one.
                if matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &run_slot)) {
                    *memo = None;
                }
            }
            result
        });
        match wait_signal.as_ref() {
            None => match task.await {
                Ok(result) => result,
                Err(join_error) => {
                    slot.finish(Some(anyhow!("{join_error}")));
                    Err(anyhow!("{join_error}"))
                }
            },
            Some(signal) => {
                let wait = slot.wait();
                tokio::select! {
                    r = wait => {
                        // Join the task to keep it observable; its result is already in the slot.
                        let _ = task.await;
                        r
                    }
                    () = signal.cancelled() => {
                        // The startup keeps running for other callers.
                        Err(anyhow!("Kernel startup aborted"))
                    }
                }
            }
        }
    }

    // -------------------------------------------------------------- execute

    /// Execute one cell. Refreshes the on-disk snapshot after real work so a
    /// later resume (or a crash before graceful shutdown) revives the most
    /// recent namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when the in-flight protocol repair fails, or when the
    /// enqueued execution fails (kernel error, timeout, or aborted request).
    pub async fn execute(&self, code: &str, opts: ExecuteOptions) -> anyhow::Result<ExecuteResult> {
        let signal = opts.signal.to_signal();
        self.wait_for_protocol_repair(signal.as_ref()).await?;
        let result = self.enqueue_execute(code, opts, None).await;
        if matches!(&result, Ok(r) if r.reached_kernel) {
            // A cell that reached the kernel may have bound names even when
            // it failed or was interrupted. A pre-start abort / pre-write
            // error ran no user code, so there is nothing to announce.
            self.inner.notify_change(KernelChange::Cell);
        }
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                tracing::error!(
                    event = "kernel_error",
                    session_id = self.owner_session_id().unwrap_or_default(),
                    error = crate::platform::brief(&error.to_string(), 200)
                );
                return Err(error);
            }
        };
        if result.result.status == ExecuteStatus::Ok {
            self.schedule_snapshot();
        }
        Ok(result.result)
    }

    /// Queue and run a cell, serializing against all other executions.
    async fn enqueue_execute(
        &self,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> anyhow::Result<InternalExecuteResult> {
        self.enqueue_request(
            Request::Execute {
                code: code.to_string(),
            },
            code,
            opts,
            execution_timeout_ms,
        )
        .await
    }

    /// Inspect or stop a kernel-owned bash handle without waiting behind a cell.
    /// Does not boot an idle kernel. The caller scopes this manager to its session.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the action is
    /// unknown, `tail`/`kill` is missing its activity id, the `tail` line
    /// count is out of the 1..=200 range, or the request to the kernel
    /// fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        // The runtime's pre-validation answers with a protocol error that
        // carries no request id (so the waiter could only time out);
        // mirror the contract locally and fail fast instead.
        if !matches!(action, "list" | "tail" | "kill" | "kill_all") {
            return Err(anyhow!("unknown bash activity action"));
        }
        let requires_id =
            matches!(action, "tail" | "kill") && activity_id.map_or("", str::trim).is_empty();
        if requires_id {
            return Err(anyhow!(
                "bash activity tail/kill requires string activityId"
            ));
        }
        if action == "tail" && !(1..=200).contains(&lines) {
            return Err(anyhow!("lines must be an integer between 1 and 200"));
        }
        self.side_request(
            json!({"type": "bash_activity", "action": action,
                   "activityId": activity_id, "lines": lines}),
            "bash activity",
            Duration::from_secs(3),
        )
        .await
    }

    /// Inspect or cancel background work a cell left running (asyncio tasks,
    /// threads and bash handles). Like `bash_activity`, this bypasses the cell
    /// queue, so it answers even while a detached task holds the loop.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the action is
    /// unknown, `cancel` is missing its target, or the request fails.
    pub async fn task_activity(&self, action: &str, target: Option<&str>) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        if !matches!(action, "list" | "cancel" | "kill_all") {
            return Err(anyhow!("unknown task activity action"));
        }
        if action == "cancel" && target.map_or("", str::trim).is_empty() {
            return Err(anyhow!("task activity cancel requires a target"));
        }
        self.side_request(
            json!({"type": "task_activity", "action": action, "target": target}),
            "task activity",
            Duration::from_secs(3),
        )
        .await
    }

    /// The variables the cells made, as the host's panel lists them: name,
    /// type, and a size or a short value. Read off the cell queue; does not
    /// boot an idle kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running or the request fails.
    pub async fn variables(&self) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        let mut fields = self
            .side_request(
                json!({"type": "variables"}),
                "variables",
                Duration::from_secs(3),
            )
            .await?;
        Ok(fields
            .get_mut("variables")
            .map_or_else(|| json!([]), Value::take))
    }

    /// A bounded preview of one variable's value (`preview`, `style`,
    /// `truncated`). The kernel formats it only between cells, under its own
    /// deadline.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the name is not a
    /// listed variable, a cell is running (`busy`), or formatting fails or
    /// runs past its deadline.
    pub async fn variable_preview(&self, name: &str) -> anyhow::Result<Value> {
        if !self.is_running() {
            return Err(anyhow!("Kernel is not running"));
        }
        if name.is_empty() || name.len() > 256 {
            return Err(anyhow!("Unknown variable"));
        }
        self.side_request(
            json!({"type": "variable_preview", "name": name}),
            "variable preview",
            Duration::from_secs(5),
        )
        .await
    }

    /// One out-of-band request: it bypasses the cell queue, and its done
    /// event settles a waiter of its own.
    async fn side_request(
        &self,
        mut frame: Value,
        what: &str,
        timeout: Duration,
    ) -> anyhow::Result<Value> {
        let request_id = uuid::Uuid::new_v4().to_string();
        frame["id"] = json!(request_id);
        let (tx, rx) = oneshot::channel();
        lock(&self.inner.guarded)
            .side_waiters
            .insert(request_id.clone(), tx);
        // The deadline starts BEFORE the write: a wedged stdin (the kernel
        // stopped reading) must settle this request at `timeout`, not hang
        // past it inside `write_line` while the reply wait never starts.
        let deadline = tokio::time::Instant::now() + timeout;
        match tokio::time::timeout_at(deadline, self.inner.write_line(&frame)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                lock(&self.inner.guarded).side_waiters.remove(&request_id);
                return Err(error);
            }
            Err(_) => {
                lock(&self.inner.guarded).side_waiters.remove(&request_id);
                return Err(anyhow!("Kernel {what} request did not settle"));
            }
        }
        let Ok(Ok(fields)) = tokio::time::timeout_at(deadline, rx).await else {
            lock(&self.inner.guarded).side_waiters.remove(&request_id);
            return Err(anyhow!("Kernel {what} request did not settle"));
        };
        if fields.get("status").and_then(Value::as_str) != Some("ok") {
            return Err(anyhow!(
                "{}",
                fields
                    .get("reason")
                    .and_then(Value::as_str)
                    .map_or_else(|| format!("Kernel {what} failed"), str::to_string)
            ));
        }
        Ok(fields)
    }

    // -------------------------------------------------------- state ops API

    /// Serialize the user namespace to disk (best-effort, per-variable).
    /// `None` when the kernel isn\'t running or no snapshot target was
    /// configured. Never fails on kernel errors; they land in diagnostics.
    pub async fn snapshot_state(&self) -> Option<SnapshotResult> {
        self.inner.capture_snapshot(None, false).await
    }

    /// Strict snapshot to explicit paths for isolated child kernels.
    ///
    /// Bypasses the freshness memo and returns an error instead of `None`, so a
    /// parallel batch never seeds children from a stale or missing namespace.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the capture request
    /// fails or times out, or the runtime reports no `done` payload.
    pub async fn force_capture_snapshot(
        &self,
        path: &std::path::Path,
        manifest_path: &std::path::Path,
        timeout_ms: u64,
    ) -> anyhow::Result<SnapshotResult> {
        self.inner
            .force_capture_snapshot(path, manifest_path, timeout_ms)
            .await
    }

    /// Persist the namespace, then remove variables above the per-variable cap.
    pub async fn prune_oversized_variables(&self) -> Option<SnapshotResult> {
        self.inner
            .capture_snapshot(Some(SNAPSHOT_EXECUTION_TIMEOUT_MS), true)
            .await
    }

    /// Revive a previously snapshotted namespace into the kernel. Call right
    /// after `start()` and before the runtime bootstrap, which then refreshes
    /// live handles (rlm, skills) over anything restored.
    pub async fn restore_state(&self) -> Option<RestoreResult> {
        self.inner.perform_restore(false).await
    }

    /// Strictly restore a namespace from `path`, replacing the user namespace
    /// wholesale: names created after the snapshot was taken are dropped, so a
    /// rewind/fork lands the namespace exactly as of the target message. The
    /// injected surface and `_`-prefixed names always stay.
    ///
    /// # Errors
    ///
    /// Returns an error when the kernel is not running, the restore request
    /// fails or times out, or the runtime reports no `done` payload.
    pub async fn force_restore_snapshot(
        &self,
        path: &std::path::Path,
        timeout_ms: u64,
    ) -> anyhow::Result<RestoreResult> {
        self.inner.force_restore_snapshot(path, timeout_ms).await
    }

    /// Arm the one-shot post-restore snapshot skip: the debounced auto-snapshot
    /// the bootstrap scheduled would rewrite identical content — or, after a
    /// failed restore, clobber the healthy on-disk payload with a skills-only
    /// namespace — so it is skipped while the namespace is unchanged. Call
    /// after the bootstrap succeeds; its own settled execution must not
    /// defeat the arm. No-op when no non-repair restore was attempted.
    pub fn mark_restored_namespace_fresh(&self) {
        self.inner.mark_restored_namespace_fresh();
    }

    /// Live user-defined top-level names, or `None` if the kernel isn\'t running.
    pub async fn list_namespace_names(&self, signal: Option<AbortSignal>) -> Option<Vec<String>> {
        if !self.is_running() {
            return None;
        }
        let opts = ExecuteOptions {
            internal: true,
            signal: AbortMode::from_signal(signal),
            ..ExecuteOptions::default()
        };
        match self
            .enqueue_request(Request::ListNames, "", opts, None)
            .await
        {
            Ok(r) if r.result.status == ExecuteStatus::Ok => {
                let names = r
                    .done_fields
                    .as_ref()
                    .and_then(|fields| fields.get("names"))
                    .and_then(Value::as_array)
                    .map_or_default(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    });
                Some(names)
            }
            Ok(r) => {
                self.inner.append_diagnostic(&format!(
                    "namespace listing failed: {}",
                    describe_failure(&r.result)
                ));
                None
            }
            Err(error) => {
                self.inner
                    .append_diagnostic(&format!("namespace listing error: {error:#}"));
                None
            }
        }
    }

    // ----------------------------------------------------- lifecycle (rest)

    /// Resolves `true` when this call performed the cleanup, `false` when a
    /// concurrent teardown won: a joiner waits for that teardown to finish
    /// and its own `opts` are ignored — the first caller's snapshot/drain
    /// policy is the one that runs.
    ///
    /// # Errors
    ///
    /// The current implementation never returns `Err`: a failed teardown
    /// task is swallowed and reported as `Ok(false)`.
    pub async fn shutdown(&self, opts: KernelShutdownOptions) -> anyhow::Result<bool> {
        // One acquisition decides joiner-vs-owner, exactly like `start`:
        // two locks would let two concurrent teardowns both install and
        // both run, each ignoring the other's snapshot/drain policy race.
        let (slot, is_joiner) = {
            let mut memo = lock(&self.inner.shutdown_memo);
            match memo.as_ref() {
                Some(existing) => (existing.clone(), true),
                None => {
                    let slot = MemoSlot::new();
                    *memo = Some(slot.clone());
                    (slot, false)
                }
            }
        };
        if is_joiner {
            let _ = slot.wait().await;
            return Ok(false);
        }
        lock(&self.inner.guarded).teardown_in_flight += 1;
        self.inner.supersede_protocol_repair();
        let inner = self.inner.clone();
        let result = tokio::spawn(async move {
            let performed = inner.perform_shutdown(opts).await;
            slot.finish(None);
            let mut memo = lock(&inner.shutdown_memo);
            if matches!(memo.as_ref(), Some(current) if Arc::ptr_eq(current, &slot)) {
                *memo = None;
            }
            performed
        })
        .await
        .unwrap_or(false);
        lock(&self.inner.guarded).teardown_in_flight -= 1;
        Ok(result)
    }

    pub fn kill(&self) {
        self.inner.supersede_protocol_repair();
        {
            let mut g = lock(&self.inner.guarded);
            g.state = KernelState::Shutdown;
        }
        live_kernels::remove(&self.inner);
        self.inner.cleanup_resources(Signal::Kill);
    }
}
