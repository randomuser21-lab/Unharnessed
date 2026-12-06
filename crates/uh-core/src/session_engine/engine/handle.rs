//! The assembled session handle: the engine's own accessors and its kernel
//! lifecycle (dispose, snapshot, activity probes).

use super::SessionEngine;

impl Drop for SessionEngine {
    fn drop(&mut self) {
        // An engine can be abandoned without an explicit async dispose.
        // Sweep the output directories such a session leaves in the shared
        // temp root; `purge_orphan_output_dirs` only touches empty ones, so
        // a job still writing (or another live session) is never disturbed.
        crate::tools::ipython::purge_orphan_output_dirs();
    }
}

impl SessionEngine {
    /// The session's kernel provisioner as a weak reference (TS
    /// `AgentSession._ipythonKernelProvisioner`): embeddings mirror it for
    /// lock-free kernel liveness probes (TS `hasBackgroundWork`) without
    /// joining the strong ownership graph — the same weak discipline the
    /// `ipython` tool and the compaction kernel-state probe follow.
    pub fn kernel_provisioner_weak(
        &self,
    ) -> std::sync::Weak<crate::kernel::provisioner::IpythonKernelProvisioner> {
        std::sync::Arc::downgrade(&self.provisioner)
    }

    /// The session-owned registry of detached ipython jobs (handles, barriers,
    /// notices). Used by the wakes layer and the kernel panel ACP surface.
    pub fn kernel_jobs(&self) -> std::sync::Arc<super::super::ipython_jobs::IpythonJobRegistry> {
        std::sync::Arc::clone(&self.ipython_jobs)
    }

    /// Capture the kernel namespace as it stands now, keyed by `entry_id` (the
    /// turn-start leaf the conversation rewinds to), so a later rewind to that
    /// point can revive it. Called at turn start, before the prompt's cells run:
    /// the snapshot is the namespace the conversation had reached. Best-effort —
    /// an ephemeral session (no artifact dir), a stopped kernel or a failed
    /// capture is a no-op, and the rewind then leaves the namespace as it is.
    pub async fn capture_rewind_point(&self, entry_id: &str) {
        let artifact_dir = self
            .session
            .shared_persistence()
            .lock()
            .await
            .get_session_artifact_dir();
        let Some(dir) = artifact_dir
            .as_ref()
            .and_then(|dir| crate::kernel::state_snapshot::rewind_snapshot_dir_in(dir, entry_id))
        else {
            return;
        };
        self.provisioner
            .capture_rewind_snapshot(&dir, crate::kernel::shared::SNAPSHOT_EXECUTION_TIMEOUT_MS)
            .await;
    }

    /// Go back to `entry_id`, an entry on the current branch, while no
    /// turn runs: the conversation goes on from there, what came after
    /// stays in the file on a branch of its own, and the todo state follows
    /// the branch. The kernel namespace is restored to the snapshot captured
    /// at that point (names created later disappear), so the REPL matches the
    /// rewound context; with no snapshot for the point the kernel is left as
    /// it is.
    ///
    /// # Errors
    ///
    /// Returns an error when the full history cannot be read, or when
    /// `entry_id` is not on the current branch.
    pub async fn rewind_to(&self, entry_id: &str) -> anyhow::Result<()> {
        // Ledger and todo ahead of the session to match the host-handler
        // lock order (ledger/todo -> session).
        let mut ledger = self.ledger_driver.lock().await;
        let mut todo = self.todo_driver.lock().await;
        self.session.rewind_to(entry_id).await?;
        let persistence = self.session.shared_persistence();
        let artifact_dir = {
            let session = persistence.lock().await;
            todo.reload_from_branch(&session);
            ledger.reload_from_branch(&session);
            session.get_session_artifact_dir()
        };
        drop(ledger);
        drop(todo);
        // Restore the kernel namespace to the rewound point. After the session
        // lock is released so the kernel request never runs under it.
        if let Some(dir) = artifact_dir
            .as_ref()
            .and_then(|dir| crate::kernel::state_snapshot::rewind_snapshot_dir_in(dir, entry_id))
        {
            let _ = self
                .provisioner
                .restore_rewind_snapshot(&dir, crate::kernel::shared::RESTORE_EXECUTION_TIMEOUT_MS)
                .await;
        }
        Ok(())
    }

    /// Tear the session's kernel down now (a final namespace snapshot,
    /// like the TS session dispose). Dropping the engine tears the kernel
    /// down too — this is the explicit seam for a host that ends a
    /// session but keeps the engine object alive (the daemon worker's
    /// session disposal), so the kernel process never outlives the
    /// session that owns it.
    pub async fn dispose_kernel(&self) {
        // Detached cells are children of this session, not of the main
        // provisioner: kill them first, silently, before the kernel teardown.
        self.ipython_jobs.kill_all().await;
        self.provisioner.dispose(None).await;
        crate::tools::ipython::purge_orphan_output_dirs();
    }

    /// Release the session's kernel now with a final namespace snapshot,
    /// revivable: the provisioner stays undisposed, and the next kernel
    /// use boots a fresh kernel gated on this stop's flush and revives
    /// the flushed snapshot (TS #2483's `stopKernel({ snapshot: true })`
    /// — the settled-child release arm; the session stays live,
    /// listable, and collectable).
    pub async fn stop_kernel_snapshot(&self) {
        self.ipython_jobs.kill_all().await;
        self.provisioner
            .stop_kernel(Some(crate::kernel::shared::KernelShutdownOptions {
                snapshot: true,
                drain_host_requests: true,
            }))
            .await;
    }

    /// Out-of-band kernel bash activity, scoped to this session's live kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no running kernel, or the
    /// kernel's bash-activity validation or request fails.
    pub async fn bash_activity(
        &self,
        action: &str,
        activity_id: Option<&str>,
        lines: usize,
    ) -> anyhow::Result<serde_json::Value> {
        let manager = self
            .provisioner
            .manager()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        manager.bash_activity(action, activity_id, lines).await
    }

    /// Out-of-band kernel background-work inspection, scoped to this
    /// session's live kernel.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no running kernel, or the
    /// kernel's task-activity validation or request fails.
    pub async fn task_activity(
        &self,
        action: &str,
        target: Option<&str>,
    ) -> anyhow::Result<serde_json::Value> {
        let manager = self
            .provisioner
            .manager()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        manager.task_activity(action, target).await
    }

    /// Hear what changes in the session's kernel (its `bash()` handles,
    /// its cells), across kernel restarts.
    pub fn watch_kernel(&self, listener: crate::kernel::shared::KernelChangeListener) {
        self.provisioner.set_change_listener(Some(listener));
    }

    /// The kernel's last revive of the session's saved namespace, once.
    pub fn take_kernel_restore(&self) -> Option<crate::kernel::state_snapshot::RestoreResult> {
        self.provisioner.take_unreported_restore()
    }

    /// The variables the session's cells made (name, type, size or short
    /// value), read off the cell queue.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no running kernel, or the
    /// request fails.
    pub async fn kernel_variables(&self) -> anyhow::Result<serde_json::Value> {
        let manager = self
            .provisioner
            .manager()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        manager.variables().await
    }

    /// A bounded preview of one of the session's variables.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no running kernel, a cell is
    /// running, the name is not a variable, or the preview fails.
    pub async fn kernel_variable_preview(&self, name: &str) -> anyhow::Result<serde_json::Value> {
        let manager = self
            .provisioner
            .manager()
            .ok_or_else(|| anyhow::anyhow!("Kernel is not running"))?;
        manager.variable_preview(name).await
    }
}
