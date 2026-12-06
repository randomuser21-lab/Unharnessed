//! Kernel-facing execution types and the provisioner seam.
//!
//! Port of the type side of `packages/coding-agent/src/core/tools/ipython.ts`.
//! Kernel process management itself lives behind the
//! [`IpythonKernelProvisioner`] trait, owned by the kernel manager module.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::kernel::state_snapshot::SnapshotResult;
use crate::session_engine::ipython_jobs::IpythonJobRegistry;
use crate::tools::tool_definition::AbortSignal;

/// Kernel error traceback info.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KernelErrorInfo {
    pub ename: String,
    pub evalue: String,
    pub traceback: Vec<String>,
}

/// A media attachment loaded into context (e.g. by the attach-image skill).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelAttachment {
    pub mime_type: String,
    /// Base64 payload.
    pub data: String,
}

/// Outcome of one kernel cell execution.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ExecuteStatus {
    #[default]
    Ok,
    Error,
    Aborted,
}

/// Result of one kernel cell execution (TS: `ExecuteResult`).
#[derive(Debug, Clone, Default)]
pub struct ExecuteResult {
    pub status: ExecuteStatus,
    pub stdout: String,
    pub stderr: String,
    pub result: Option<String>,
    pub duration_ms: Option<u64>,
    /// Output that arrived without this cell's id, shown separately.
    pub background_output: Option<String>,
    pub error: Option<KernelErrorInfo>,
    pub attachments: Vec<KernelAttachment>,
}

/// Error surfaced by a kernel execute call.
#[derive(Debug)]
pub enum KernelExecError {
    /// Any kernel failure.
    Other(anyhow::Error),
}

impl KernelExecError {
    /// The model-facing message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            // The full context chain, not just the outermost layer: a bare
            // top-level message hides the actual cause of kernel failures.
            KernelExecError::Other(err) => format!("{err:#}"),
        }
    }
}

/// Streams cell output chunks while the cell runs. Owned (`Arc`) so the
/// callback can cross into the kernel's `'static` execute future; the
/// second argument is the stream name (`"stdout"` / `"stderr"`).
pub type StreamFn = Option<Arc<dyn Fn(&str, &'static str) + Send + Sync>>;

/// Options for one kernel execute call.
pub struct KernelExecuteOptions {
    pub signal: Option<AbortSignal>,
    /// Streams cell output while the cell runs.
    pub on_stream: StreamFn,
}

type ExecuteCellFuture =
    Pin<Box<dyn Future<Output = Result<ExecuteResult, KernelExecError>> + Send>>;

/// A running kernel able to execute code cells.
pub trait KernelExecutor: Send + Sync {
    /// Execute one cell in the persistent kernel.
    fn execute(&self, code: &str, options: KernelExecuteOptions) -> ExecuteCellFuture;

    /// The kernel's current working directory, tracking `os.chdir()`.
    ///
    /// Host-side tools that shell out (e.g. `verify`) use this to run where
    /// the kernel actually is. Fails when the kernel is not running.
    fn current_dir(
        &self,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<std::path::PathBuf>> + Send>>;
}

/// Startup progress handler (TS: `KernelBootstrapProgressHandler`).
pub type BootstrapProgressHandler = Arc<dyn Fn(&str) + Send + Sync>;

type EnsureFuture = Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>>;
type CaptureFuture = Pin<Box<dyn Future<Output = anyhow::Result<SnapshotResult>> + Send>>;

/// Owns the lazy create+start+bootstrap of one session's Python kernel
/// (TS: `IpythonKernelProvisioner`).
///
/// Implementations memoize one running kernel: concurrent `ensure` calls
/// await the same in-flight startup, a failed startup clears the memo so
/// the next call retries fresh, and `kill` terminates the kernel losing
/// all in-memory state. Object-safe on purpose (`Arc<dyn>` injection
/// without generics, hence `Pin<Box<dyn Future>>` returns instead of
/// RPITIT).
pub trait IpythonKernelProvisioner: Send + Sync {
    /// Start (or reuse) the kernel; resolves once it is ready to execute.
    fn ensure(
        &self,
        on_progress: Option<BootstrapProgressHandler>,
        signal: Option<AbortSignal>,
    ) -> EnsureFuture;

    /// Kill the kernel immediately, losing all in-memory state.
    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Strictly capture the current namespace into `dir` so an isolated child
    /// kernel can be seeded from it. Fails instead of returning stale state.
    fn force_capture(&self, dir: std::path::PathBuf, timeout_ms: u64) -> CaptureFuture;

    /// Build an isolated child provisioner for one parallel cell, seeded from
    /// a snapshot directory owned by the caller.
    fn spawn_child(
        &self,
        session_id: String,
        snapshot_dir: std::path::PathBuf,
    ) -> std::sync::Arc<dyn IpythonKernelProvisioner>;
}

/// Options for the ipython tool.
pub struct IpythonToolOptions {
    /// Shared provisioner owning the kernel lifecycle.
    pub provisioner: Arc<dyn IpythonKernelProvisioner>,
    /// Session-owned registry of detached cells (handles, barriers, permits).
    pub jobs: Arc<IpythonJobRegistry>,
    /// Sanitized session id, used to scope output files and child kernel ids.
    pub session_id: String,
}
