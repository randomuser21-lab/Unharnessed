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

    /// Withdraw the queued goal-context turns (TS `_clearQueuedGoalContexts`
    /// at the `_pauseGoal`/`_clearGoal`/`_startGoal` command sites): a
    /// minted continuation waiting in the embedding's queue never runs
    /// behind a paused/cleared/replaced goal. The daemon worker owns the
    /// queue lanes; embeddings without one (in-session engines) have no
    /// queued goal contexts and installed no seam.
    pub fn purge_queued_goal_contexts(&self) {
        if let Some(purge) = &self.queued_goal_context_purge {
            purge();
        }
    }

    /// Go back to `entry_id`, an entry on the current branch, while no
    /// turn runs: the conversation goes on from there, what came after
    /// stays in the file on a branch of its own, and the goal and todo
    /// state follow the branch. The kernel keeps what it holds.
    ///
    /// # Errors
    ///
    /// Returns an error when the full history cannot be read, or when
    /// `entry_id` is not on the current branch.
    pub async fn rewind_to(&self, entry_id: &str) -> anyhow::Result<()> {
        // The driver-first lock order the goal arms use, with ledger and todo
        // ahead of goal to match the host-handler lock order (ledger/todo ->
        // goal -> session).
        let mut ledger = self.ledger_driver.lock().await;
        let mut todo = self.todo_driver.lock().await;
        let mut driver = self.goal_driver.lock().await;
        self.session.rewind_to(entry_id).await?;
        let persistence = self.session.shared_persistence();
        let session = persistence.lock().await;
        driver.reload_from_branch(&session);
        todo.reload_from_branch(&session);
        ledger.reload_from_branch(&session);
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
