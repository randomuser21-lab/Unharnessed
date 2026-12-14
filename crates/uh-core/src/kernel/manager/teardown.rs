//! Teardown: graceful shutdown, resource cleanup, and process killing.

use super::{
    json, live_kernels, lock, oneshot, orphan_journal, pid_identity_current, Arc, Duration, Inner,
    KernelChange, KernelShutdownOptions, KernelState, Ordering, Signal,
    HOST_REQUEST_SHUTDOWN_TIMEOUT_MS, KERNEL_SHUTDOWN_TIMEOUT_MS,
};

// ---------------------------------------------------------------------------
// Teardown
// ---------------------------------------------------------------------------

impl Inner {
    pub(crate) async fn perform_shutdown(self: &Arc<Self>, opts: KernelShutdownOptions) -> bool {
        if lock(&self.guarded).state == KernelState::Shutdown {
            live_kernels::remove(self);
            // Scoped read: re-locking inside the comparison self-deadlocks.
            let graceful_in_flight = {
                let g = lock(&self.guarded);
                g.graceful_shutdown_generation == Some(g.start_generation)
            };
            if graceful_in_flight {
                return false;
            }
            self.cleanup_resources(Signal::Term);
            return true;
        }
        // Captured before any await: teardowns and newer starts bump the counter.
        let generation = lock(&self.guarded).start_generation;
        if opts.snapshot {
            self.flush_snapshot_for_dispose().await;
            if self.start_stale(generation) {
                return false;
            }
        }
        // Protocol shutdown first: the runtime kills live bash() process
        // groups a bare hard-kill would leak.
        let protocol_shutdown_available = lock(&self.guarded).state == KernelState::Running;
        {
            let mut g = lock(&self.guarded);
            g.state = KernelState::Shutdown;
            g.graceful_shutdown_generation = Some(generation);
        }
        live_kernels::remove(self);

        let mut performed_cleanup = false;
        let mut request_id: Option<String> = None;
        if opts.drain_host_requests {
            let in_flight = {
                let mut g = lock(&self.guarded);
                std::mem::take(&mut g.host_inflight)
            };
            if !in_flight.is_empty() {
                self.wait_for_host_requests_to_settle(in_flight, HOST_REQUEST_SHUTDOWN_TIMEOUT_MS)
                    .await;
            }
        }
        if protocol_shutdown_available
            && !self.start_stale(generation)
            && lock(&self.child).is_some()
        {
            let id = uuid::Uuid::new_v4().to_string();
            let (done_tx, done_rx) = oneshot::channel::<()>();
            lock(&self.guarded)
                .pending_done_waiters
                .insert(id.clone(), done_tx);
            request_id = Some(id.clone());
            let frame = json!({ "type": "shutdown", "id": id });
            let send_result = self.write_line(&frame).await;
            if let Err(error) = send_result {
                self.append_diagnostic(&format!("failed to send shutdown request: {error:#}"));
            }
            let graceful_reply = async {
                let _ = done_rx.await;
            };
            let deadline = tokio::time::sleep(Duration::from_millis(KERNEL_SHUTDOWN_TIMEOUT_MS));
            let mut failed = false;
            tokio::select! {
                () = graceful_reply => {}
                () = self.wait_for_kernel_exit() => {}
                () = deadline => {
                    failed = true;
                    self.append_diagnostic(&format!(
                        "graceful shutdown failed (killing instead): Kernel did not shut down within {KERNEL_SHUTDOWN_TIMEOUT_MS}ms"
                    ));
                }
            }
            if !failed {
                let deadline =
                    tokio::time::sleep(Duration::from_millis(KERNEL_SHUTDOWN_TIMEOUT_MS));
                tokio::select! {
                    () = self.wait_for_kernel_exit() => {}
                    () = deadline => {}
                }
            }
        }
        if let Some(id) = request_id {
            lock(&self.guarded).pending_done_waiters.remove(&id);
        }
        {
            let mut g = lock(&self.guarded);
            if g.graceful_shutdown_generation == Some(generation) {
                g.graceful_shutdown_generation = None;
            }
        }
        if !self.start_stale(generation) {
            self.cleanup_resources(Signal::Term);
            performed_cleanup = true;
        }
        performed_cleanup
    }

    /// Tear the child down: stop timers, fail pending work, close pipes, kill
    /// the process, and reap any `bash()` process groups it journaled.
    pub(crate) fn cleanup_resources(&self, kill_signal: Signal) {
        let had_background_work = {
            let mut g = lock(&self.guarded);
            // Any teardown invalidates in-flight starts.
            g.start_generation = g.start_generation.saturating_add(1);
            if let Some(timer) = lock(&self.snapshot_timer).take() {
                timer.abort();
            }
            g.pending_done_waiters.clear();
            g.side_waiters.clear();
            let had_background_work = !g.background_bash_handles.is_empty();
            g.background_bash_handles.clear();
            // Stale pre-teardown background output must not surface after a restart.
            g.pending_background_output.clear();
            g.pending_background_output_chars = 0;
            g.pending_background_output_truncated = false;
            had_background_work
        };
        // Teardown kills the handles with the kernel, so owed continuations
        // waiting on them must hear the settlement once before it is lost.
        if had_background_work {
            self.notify_background_work_settled();
            self.notify_change(KernelChange::Bash);
        }
        self.reject_active_execution("Kernel has been shut down");
        *lock(&self.stderr_log) = None;
        let child = lock(&self.child).take();
        lock(&self.guarded).ready_tx.take();
        if let Some(child) = child {
            // Dropping the write pipe signals EOF to the child's stdin reader;
            // closing stdin is equivalent to a shutdown request.
            if let Ok(mut stdin) = child.stdin.try_lock() {
                *stdin = None;
            }
            let pid = child.pid;
            // Signal only when pid still names OUR child (start-id
            // witness): an exited kernel's reused pid is an innocent
            // process and must never be killed by bare pid.
            let signaled = if pid_identity_current(pid, child.start_id.as_deref()) {
                // Detached descendants (own session) leave the kernel's
                // group and are not journaled: reap them before the kill.
                kill_descendants(pid);
                kill_process(pid, kill_signal)
            } else {
                false
            };
            // Inactive only when the signal proved the pid still named our child.
            if pid > 0 && signaled {
                orphan_journal::record_orphan_process_state(pid, false);
            }
            // A killed/crashed kernel cannot run its own shutdown hook, so the
            // host reaps the bash() process groups it journaled under this pid.
            if pid > 0 {
                orphan_journal::reap_kernel_orphan_processes(pid);
            }
        }
        // The journal is shared by every kernel of this host: release each
        // outstanding registration only after this manager's own reaping
        // above. The last teardown removes the file, so stale records cannot
        // accumulate across restarts or sibling kernels.
        for _ in 0..self.journal_users.swap(0, Ordering::SeqCst) {
            orphan_journal::release_journal();
        }
        *lock(&self.start_memo) = None;
    }
}

fn kill_process(pid: i32, signal: Signal) -> bool {
    crate::platform::process::kill_pid(pid, signal)
}

/// Kill every live descendant of the kernel before the kernel itself is
/// killed. A child that detached into its own session is
/// outside the kernel's process group and not in the `bash()` orphan journal,
/// so nothing else would reap it: it would outlive the kernel as an orphan.
fn kill_descendants(root: i32) {
    let mut descendants = Vec::new();
    collect_descendants(root, &mut descendants);
    // Deepest first (the collection pushes a child after its own subtree):
    // killing a parent only re-parents what is below it, never the list.
    for (pid, start_id) in descendants {
        if pid_identity_current(pid, start_id.as_deref()) {
            let _ = crate::platform::process::kill_process_group_or_pid(pid);
        }
    }
}

/// Depth-first collection of `pid`'s descendants through
/// `/proc/<pid>/task/*/children` (one file per thread: a child is listed
/// under the thread that forked it). A missing `/proc` (non-Linux Unix)
/// collects nothing and leaves the kernel's own kill as the fallback.
fn collect_descendants(pid: i32, out: &mut Vec<(i32, Option<String>)>) {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return;
    };
    for task in tasks.flatten() {
        let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        for child in children
            .split_whitespace()
            .filter_map(|child| child.parse::<i32>().ok())
        {
            collect_descendants(child, out);
            out.push((child, orphan_journal::get_process_start_id(child)));
        }
    }
}
