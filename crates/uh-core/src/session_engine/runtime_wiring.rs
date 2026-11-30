//! Wires the session runtime (goal host bridge) and the
//! Python kernel into the session engine build. This is the product-path
//! equivalent of the TS `AgentSession` host-request controllers: the kernel
//! provisioner receives the host-handler registry, and the agent loop gains
//! the `ipython` tool backed by that kernel.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use super::runtime::QueuedGoalContextPurge;
use crate::kernel::bootstrap::KernelPythonSkill;
use crate::kernel::provisioner::{
    IpythonKernelProvisioner as KernelProvisioner, IpythonKernelProvisionerOptions,
};
use crate::kernel::shared::HostRequestHandlers;
use crate::kernel::state_snapshot::SnapshotResult;
use crate::session::manager::SessionManager;
use crate::skills::{get_python_skill_runtime_info, Skill};
use crate::tools::ipython::{
    IpythonKernelProvisioner, IpythonToolOptions, KernelAttachment, KernelErrorInfo,
    KernelExecError, KernelExecuteOptions, KernelExecutor,
};

use super::runtime::SessionRuntime;

/// Session-scoped runtime wiring: the shared session manager handle, the
/// kernel host-handler registry, and the runtime itself.
pub struct SessionKernelWiring {
    pub session: Arc<tokio::sync::Mutex<SessionManager>>,
    pub handlers: HostRequestHandlers,
    pub runtime: Arc<SessionRuntime>,
}

/// Build the session runtime and register the `goal.*` host handlers the
/// kernel reaches through its registry.
/// `goal_complete_purge` is the embedding's queued-goal-context purge (TS
/// `_completeGoalFromHost` -> `_clearQueuedGoalContexts`).
#[must_use]
pub fn wire_session_runtime(
    session: SessionManager,
    goal_complete_purge: Option<QueuedGoalContextPurge>,
) -> SessionKernelWiring {
    let mut runtime = SessionRuntime::new(&session);
    if let Some(purge) = goal_complete_purge {
        runtime.set_goal_complete_purge(purge);
    }
    let runtime = Arc::new(runtime);
    let session = Arc::new(tokio::sync::Mutex::new(session));
    let mut handlers = HostRequestHandlers::default();
    runtime.register_host_handlers(session.clone(), &mut handlers);
    SessionKernelWiring {
        session,
        handlers,
        runtime,
    }
}

/// Kernel-side Python skill modules, pre-imported at bootstrap.
#[must_use]
pub fn kernel_python_skills(skills: &[Skill]) -> Vec<KernelPythonSkill> {
    get_python_skill_runtime_info(skills)
        .into_iter()
        .map(|info| KernelPythonSkill {
            name: info.name,
            import_name: info.import_name,
            package_path: info.package_path,
            pyproject_path: info.pyproject_path,
        })
        .collect()
}

/// Build the kernel provisioner for a session: host handlers for the
/// goal bridge plus the pre-imported Python skills.
///
/// The session's agent dir is propagated explicitly into the kernel env
/// (`UNHARNESSED_CODING_AGENT_DIR`): ambient inheritance is correct for the
/// product paths, but an embedding host whose ambient env differs from the
/// session's agent dir must not leak its own paths into the kernel. Same
/// discipline as the daemon worker env (#109).
///
/// `cwd` is the SESSION's working directory (TS
/// `new IpythonKernelProvisioner(this._cwd, ...)`), not the host process's:
/// the kernel-resident tools (bash/edit) run there, and a runtime whose
/// session cwd differs from the process cwd (a daemon worker switched onto
/// another session file) must spawn the kernel in the session's cwd.
#[allow(clippy::too_many_arguments)] // one wiring funnel, same style as AgentSession::from_session_arc
#[must_use]
pub fn kernel_provisioner(
    session_id: String,
    handlers: HostRequestHandlers,
    python_skills: Vec<KernelPythonSkill>,
    cwd: std::path::PathBuf,
    agent_dir: &std::path::Path,
    snapshot_dir: Option<std::path::PathBuf>,
    on_restore: Option<crate::kernel::provisioner::RestoreCallback>,
    on_background_work_settled: Option<crate::kernel::shared::BackgroundWorkSettledCallback>,
    on_unavailable_skills: Option<crate::kernel::provisioner::UnavailableSkillsCallback>,
) -> Arc<KernelProvisioner> {
    let mut env = HashMap::with_capacity(2);
    env.insert(
        "UNHARNESSED_CODING_AGENT_DIR".to_string(),
        agent_dir.to_string_lossy().to_string(),
    );
    let shells = crate::platform::KernelShells::resolve();
    if let Some(powershell) = shells.powershell {
        env.insert("UNHARNESSED_POWERSHELL".to_string(), powershell);
    }
    Arc::new(KernelProvisioner::new(
        cwd,
        IpythonKernelProvisionerOptions {
            python: None,
            env,
            command_prefix: None,
            shell_path: shells.git_bash.map(std::path::PathBuf::from),
            session_id: Some(session_id),
            host_handlers: handlers,
            python_skills,
            // Only persistent sessions (which have an artifact dir) get a
            // revivable snapshot, TS `snapshotDir` (the session artifact
            // dir).
            snapshot_dir,
            ready_gate: None,
            on_restore,
            on_background_work_settled,
            on_unavailable_skills,
        },
    ))
}

impl IpythonKernelProvisioner for KernelProvisioner {
    fn ensure(
        &self,
        on_progress: Option<crate::tools::ipython::BootstrapProgressHandler>,
        signal: Option<crate::tools::tool_definition::AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Box<dyn KernelExecutor>>> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            // The tool contract uses the raw cancellation token; the kernel
            // wraps it in its own abort signal.
            let signal = signal.map(crate::kernel::cancellation::AbortSignal::from_token);
            let manager = this.ensure(on_progress, signal).await?;
            Ok(Box::new(KernelManagerExecutor { manager }) as Box<dyn KernelExecutor>)
        })
    }

    fn kill(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            this.kill();
        })
    }

    fn force_capture(
        &self,
        dir: std::path::PathBuf,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<SnapshotResult>> + Send>> {
        let this = self.clone();
        Box::pin(async move {
            let manager = this.ensure(None, None).await?;
            let path = crate::kernel::state_snapshot::snapshot_path_in(&dir);
            let manifest = crate::kernel::state_snapshot::manifest_path_in(&dir);
            manager
                .force_capture_snapshot(&path, &manifest, timeout_ms)
                .await
        })
    }

    fn spawn_child(
        &self,
        session_id: String,
        snapshot_dir: std::path::PathBuf,
    ) -> Arc<dyn IpythonKernelProvisioner> {
        Arc::new(self.for_isolated_cell(session_id, snapshot_dir))
    }
}

/// Adapts the kernel manager to the ipython tool's executor contract,
/// converting the kernel protocol result to the tool-facing shape.
struct KernelManagerExecutor {
    manager: crate::kernel::manager::ReplKernelManager,
}

impl KernelExecutor for KernelManagerExecutor {
    fn execute(
        &self,
        code: &str,
        options: KernelExecuteOptions<'_>,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<crate::tools::ipython::ExecuteResult, KernelExecError>>
                + Send,
        >,
    > {
        let manager = self.manager.clone();
        let code = code.to_string();
        let signal = options.signal;
        // Wire the streaming callback through to the kernel so live cell
        // output reaches the model / background `.out` during execution
        // instead of only when the cell finishes.
        let on_stream = options.on_stream.map(|callback| {
            Arc::new(
                move |chunk: &str, stream: crate::kernel::shared::StreamName| {
                    let name: &'static str = match stream {
                        crate::kernel::shared::StreamName::Stdout => "stdout",
                        crate::kernel::shared::StreamName::Stderr => "stderr",
                    };
                    callback(chunk, name);
                },
            ) as crate::kernel::shared::StreamCallback
        });
        Box::pin(async move {
            let result = manager
                .execute(
                    &code,
                    crate::kernel::shared::ExecuteOptions {
                        signal: signal.map(crate::kernel::cancellation::AbortSignal::from_token),
                        on_stream,
                        ..Default::default()
                    },
                )
                .await
                .map_err(KernelExecError::Other)?;
            Ok(convert_execute_result(result))
        })
    }
}

fn convert_status(
    status: crate::kernel::shared::ExecuteStatus,
) -> crate::tools::ipython::ExecuteStatus {
    match status {
        crate::kernel::shared::ExecuteStatus::Ok => crate::tools::ipython::ExecuteStatus::Ok,
        crate::kernel::shared::ExecuteStatus::Error => crate::tools::ipython::ExecuteStatus::Error,
        crate::kernel::shared::ExecuteStatus::Aborted => {
            crate::tools::ipython::ExecuteStatus::Aborted
        }
    }
}

fn convert_execute_result(
    result: crate::kernel::shared::ExecuteResult,
) -> crate::tools::ipython::ExecuteResult {
    crate::tools::ipython::ExecuteResult {
        status: convert_status(result.status),
        stdout: result.stdout,
        stderr: result.stderr,
        result: result.result,
        duration_ms: Some(result.duration_ms),
        background_output: result.background_output,
        error: result.error.map(|error| KernelErrorInfo {
            ename: error.ename,
            evalue: error.evalue,
            traceback: error.traceback,
        }),
        attachments: result
            .attachments
            .unwrap_or_default()
            .into_iter()
            .map(|attachment| KernelAttachment {
                mime_type: attachment.mime_type,
                data: attachment.data,
            })
            .collect(),
    }
}

/// Build the ipython tool options for a wired kernel provisioner.
#[must_use]
pub fn ipython_tool_options(
    provisioner: Arc<KernelProvisioner>,
    jobs: Arc<crate::session_engine::ipython_jobs::IpythonJobRegistry>,
    session_id: String,
) -> IpythonToolOptions {
    IpythonToolOptions {
        provisioner,
        ui: None,
        jobs,
        session_id,
    }
}
