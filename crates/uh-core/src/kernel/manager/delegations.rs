//! `ReplKernelManager` delegations onto Inner.

use super::{
    AbortSignal, Arc, ExecuteOptions, Inner, InternalExecuteResult, ReplKernelManager, Request,
};

// ---------------------------------------------------------------------------
// ReplKernelManager delegations onto Inner
// ---------------------------------------------------------------------------

impl ReplKernelManager {
    pub(crate) async fn wait_for_protocol_repair(
        &self,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        self.inner.wait_for_protocol_repair(signal).await
    }

    pub(crate) fn schedule_snapshot(&self) {
        // `schedule_snapshot` is synchronous and spawns its own debounce timer;
        // only the runtime check belongs here (the sync drop path has none, and
        // the snapshot stays pending).
        if tokio::runtime::Handle::try_current().is_ok() {
            self.inner.schedule_snapshot();
        }
    }

    pub(crate) async fn wait_for_active_execution_to_clear_for_reuse(
        &self,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        self.inner
            .wait_for_active_execution_to_clear_for_reuse(signal)
            .await
    }

    pub(crate) async fn ensure_kernel_rebootstrapped(
        &self,
        signal: Option<&AbortSignal>,
    ) -> anyhow::Result<()> {
        self.inner.ensure_kernel_rebootstrapped(signal).await
    }
}

impl Inner {
    /// Type-erased entry onto the shared request plumbing: the state-op /
    /// repair paths recurse back through the queue (rebootstrap -> enqueue),
    /// so the cycle is broken with `dyn` here, not just `Box::pin`. The
    /// manager struct is a thin Arc wrapper, so the view is built inline.
    pub(crate) fn enqueue_request(
        self: &Arc<Self>,
        request: Request,
        code: &str,
        opts: ExecuteOptions,
        execution_timeout_ms: Option<u64>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<InternalExecuteResult>> + Send>,
    > {
        let manager = ReplKernelManager {
            inner: Arc::clone(self),
        };
        let code = code.to_string();
        Box::pin(async move {
            manager
                .enqueue_request(request, &code, opts, execution_timeout_ms)
                .await
        })
    }
}
