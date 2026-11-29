//! The `ipython` tool: persistent Python REPL execution through a kernel.
//!
//! Port of the tool side of `packages/coding-agent/src/core/tools/ipython.ts`:
//! the model-facing definition, result text composition, busy-kernel choice,
//! and the rlm bootstrap code. Kernel process management itself lives behind
//! the [`IpythonKernelProvisioner`] trait (TS: `ReplKernelManager`), owned by
//! the kernel manager module.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::io::Write as _;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::kernel::state_snapshot::SnapshotResult;
use crate::session_engine::ipython_jobs::{IpythonJobRegistry, JobOutcome, JobState};
use crate::tools::tool_definition::{
    AbortSignal, ExecutionMode, OnUpdate, ToolContentBlock, ToolDefinition, ToolExecutionResult,
    ToolUpdate,
};

/// Mime types the model context accepts as images.
pub const IMAGE_MIME_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

// ---------------------------------------------------------------------------
// Kernel execution types
// ---------------------------------------------------------------------------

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

/// The kernel is still running a previously interrupted cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelBusyAfterInterruptError {
    pub message: String,
}

impl std::fmt::Display for KernelBusyAfterInterruptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl Default for KernelBusyAfterInterruptError {
    fn default() -> Self {
        Self {
            message: "The Python kernel is still running the previously interrupted cell. Wait and try again, or kill the kernel to start fresh.".to_string(),
        }
    }
}

/// Error surfaced by a kernel execute call.
#[derive(Debug)]
pub enum KernelExecError {
    /// The kernel is busy with a previously interrupted cell.
    BusyAfterInterrupt(KernelBusyAfterInterruptError),
    /// Any other kernel failure.
    Other(anyhow::Error),
}

impl KernelExecError {
    /// True when this error is a busy-after-interrupt error.
    #[must_use]
    pub fn is_busy_after_interrupt(&self) -> bool {
        matches!(self, KernelExecError::BusyAfterInterrupt(_))
    }

    /// The model-facing message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            KernelExecError::BusyAfterInterrupt(err) => err.message.clone(),
            // The full context chain, not just the outermost layer: a bare
            // top-level message hides the actual cause of kernel failures.
            KernelExecError::Other(err) => format!("{err:#}"),
        }
    }
}

/// Options for one kernel execute call.
pub type StreamFn<'a> = Option<&'a (dyn Fn(&str, &'static str) + Send + Sync)>;

pub struct KernelExecuteOptions<'a> {
    pub signal: Option<AbortSignal>,
    /// Streams cell output while the cell runs.
    pub on_stream: StreamFn<'a>,
}

type ExecuteCellFuture =
    Pin<Box<dyn Future<Output = Result<ExecuteResult, KernelExecError>> + Send>>;

/// A running kernel able to execute code cells.
pub trait KernelExecutor: Send + Sync {
    /// Execute one cell in the persistent kernel.
    fn execute(&self, code: &str, options: KernelExecuteOptions<'_>) -> ExecuteCellFuture;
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

// ---------------------------------------------------------------------------
// Busy-kernel choice UI
// ---------------------------------------------------------------------------

pub const BUSY_KERNEL_WAIT_CHOICE: &str = "Wait and preserve state";
pub const BUSY_KERNEL_KILL_CHOICE: &str = "Kill kernel and restart";

pub fn busy_kernel_prompt() -> String {
    [
        "Interrupted Python cell is still running",
        "Ctrl+C sent an interrupt, but the previous cell has not stopped yet. A new command cannot start until it finishes.",
        "Waiting preserves the current kernel state. Killing restarts the kernel and loses in-memory variables, imports, and running tasks.",
    ]
    .join("\n")
}

pub fn kernel_restart_notice() -> &'static str {
    "<ipython_kernel_reset>\nThe Python kernel was restarted after a previous interrupted cell kept running. Variables, imports, async tasks, and open resources from before the restart are no longer available; recreate them before using them.\n</ipython_kernel_reset>"
}

/// The UI surface the ipython tool needs from the host session (the TS
/// tool context).
pub trait IpythonToolUi: Send + Sync {
    /// Prompt the user to choose between `choices`.
    fn select(
        &self,
        prompt: &str,
        choices: &[&str],
        signal: Option<&AbortSignal>,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>;

    /// Show/hide a transient working message.
    fn set_working_message(&self, message: Option<&str>);
}

// ---------------------------------------------------------------------------
// Tool definition
// ---------------------------------------------------------------------------

/// Turn kernel image attachments into image blocks; non-images are dropped.
pub fn image_blocks_from_attachments(attachments: &[KernelAttachment]) -> Vec<ToolContentBlock> {
    attachments
        .iter()
        .filter(|a| IMAGE_MIME_TYPES.contains(&a.mime_type.as_str()))
        .map(|a| ToolContentBlock::Image {
            data: a.data.clone(),
            mime_type: a.mime_type.clone(),
        })
        .collect()
}

fn format_execute_text(result: &ExecuteResult, background_output: Option<&str>) -> String {
    let mut text = result.stdout.clone();
    if !result.stderr.is_empty() {
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(&result.stderr);
    }
    if let Some(result_text) = &result.result {
        text.push_str(if text.is_empty() { "" } else { "\n" });
        text.push_str(result_text);
    }
    if result.status == ExecuteStatus::Error {
        if let Some(error) = &result.error {
            text.push_str(if text.is_empty() { "" } else { "\n" });
            text.push_str(&error.traceback.join("\n"));
        }
    }
    if let Some(background) = background_output {
        let separator = if text.is_empty() { "" } else { "\n" };
        let _ = write!(
            text,
            "{separator}[background output (unattributed)]\n{background}"
        );
    }
    text
}

async fn execute_with_busy_kernel_choice(
    provisioner: &dyn IpythonKernelProvisioner,
    report_startup_progress: &BootstrapProgressHandler,
    code: &str,
    signal: Option<AbortSignal>,
    on_stream: StreamFn<'_>,
    on_working_message: &(dyn Fn(Option<&str>) + Send + Sync),
    ui: Option<&Arc<dyn IpythonToolUi>>,
) -> Result<(ExecuteResult, bool), KernelExecError> {
    let mut kernel_restarted = false;
    loop {
        let manager = provisioner
            .ensure(Some(report_startup_progress.clone()), signal.clone())
            .await
            .map_err(KernelExecError::Other)?;
        let result = manager
            .execute(
                code,
                KernelExecuteOptions {
                    signal: signal.clone(),
                    on_stream,
                },
            )
            .await;
        match result {
            Ok(result) => return Ok((result, kernel_restarted)),
            Err(err) => {
                let aborted = signal
                    .as_ref()
                    .is_some_and(tokio_util::sync::CancellationToken::is_cancelled);
                if !err.is_busy_after_interrupt() || aborted {
                    return Err(err);
                }
                // No UI (headless): cancel immediately.
                let Some(ui) = ui else {
                    return Err(err);
                };
                let choice = ui
                    .select(
                        &busy_kernel_prompt(),
                        &[BUSY_KERNEL_WAIT_CHOICE, BUSY_KERNEL_KILL_CHOICE],
                        signal.as_ref(),
                    )
                    .await;
                match choice.as_deref() {
                    Some(BUSY_KERNEL_WAIT_CHOICE) => {
                        on_working_message(Some("Waiting for Python kernel..."));
                    }
                    Some(BUSY_KERNEL_KILL_CHOICE) => {
                        on_working_message(Some("Restarting Python kernel..."));
                        provisioner.kill().await;
                        kernel_restarted = true;
                    }
                    _ => return Err(err),
                }
            }
        }
    }
}

/// Options for the ipython tool.
pub struct IpythonToolOptions {
    /// Shared provisioner owning the kernel lifecycle.
    pub provisioner: Arc<dyn IpythonKernelProvisioner>,
    /// UI surface; `None` in headless sessions.
    pub ui: Option<Arc<dyn IpythonToolUi>>,
    /// Session-owned registry of detached cells (handles, barriers, permits).
    pub jobs: Arc<IpythonJobRegistry>,
}

pub fn ipython_tool_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string" },
                "description": "Non-empty array of Python cell sources. Exact duplicates run once."
            },
            "background": {
                "type": "boolean",
                "default": false,
                "description": "Detach all cells, even one. Immediate [bg:n] ack; results arrive later as [ipython-done] rows."
            },
            "wait_for": {
                "type": "array",
                "items": { "type": "string", "pattern": "^bg:[0-9]+$" },
                "description": "Handles such as bg:0. Wait first, prepend their outputs, then run code."
            }
        }
    })
}

pub fn ipython_tool_description() -> &'static str {
    "Run Python cells. `code` is an array; order is preserved. A single cell without flags runs in the persistent REPL. Multiple cells run in isolated parallel kernels: they see current REPL variables but do not share variables they create; exact duplicates run once and their side effects are not replayed. `background: true` detaches even a single cell and returns a [bg:n] handle immediately; its output arrives later in an [ipython-done] notice. `wait_for: [\"bg:n\"]` waits for handles first, prepends their output, then runs `code`. Filesystem and network side effects are not sandboxed; read a truncated full output with Python's open()."
}

/// Normalize legacy `{"code": "..."}` calls to the array form before validation.
///
/// The compatibility path is intentionally not advertised in the schema: the
/// model only sees `code: string[]`, while saved sessions, fixtures and scripts
/// that emitted a string keep working after `--continue`.
pub fn normalize_ipython_arguments(mut args: Value) -> Value {
    if let Some(map) = args.as_object_mut() {
        if let Some(code) = map.get("code").and_then(Value::as_str) {
            let legacy = code.to_string();
            map.insert(
                "code".to_string(),
                Value::Array(vec![Value::String(legacy)]),
            );
        }
    }
    args
}

fn validate_wait_for_handle(value: &Value) -> anyhow::Result<String> {
    let handle = value
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("wait_for entries must be strings"))?;
    let digits = handle.strip_prefix("bg:").ok_or_else(|| {
        anyhow::anyhow!("invalid wait_for handle {handle:?}; expected bg:<number>")
    })?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(anyhow::anyhow!(
            "invalid wait_for handle {handle:?}; expected bg:<number>"
        ));
    }
    Ok(handle.to_string())
}

/// Execute one ipython tool call against a provisioner.
#[tracing::instrument(
    level = "debug",
    name = "tool_ipython_execute",
    skip(options, on_update)
    fields(code),
)]
pub async fn execute_ipython(
    options: &IpythonToolOptions,
    code: &str,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    let set_tool_working_message = |message: Option<&str>| {
        if let Some(ui) = &options.ui {
            ui.set_working_message(message);
        }
    };

    let ui = options.ui.clone();
    let report_startup_progress: BootstrapProgressHandler = {
        let on_update = on_update.clone();
        let ui = ui.clone();
        Arc::new(move |message: &str| {
            if let Some(ui) = &ui {
                ui.set_working_message(Some(message));
            }
            if let Some(on_update) = &on_update {
                on_update(ToolUpdate {
                    content: vec![ToolContentBlock::text(message.to_string())],
                    details: Some(json!({ "status": "starting" })),
                });
            }
        })
    };

    // Stream cell output chunks as in-flight updates (TS onStream).
    let stream_update = |chunk: &str, _stream: &'static str| {
        if let Some(on_update) = &on_update {
            on_update(ToolUpdate {
                content: vec![ToolContentBlock::text(chunk.to_string())],
                details: Some(json!({ "status": "ok" })),
            });
        }
    };

    let result = execute_with_busy_kernel_choice(
        options.provisioner.as_ref(),
        &report_startup_progress,
        code,
        signal,
        Some(&stream_update),
        &|message| {
            set_tool_working_message(message);
        },
        options.ui.as_ref(),
    )
    .await;

    set_tool_working_message(None);

    let (r, kernel_restarted) = result.map_err(|err| anyhow::anyhow!("{}", err.message()))?;

    let mut text = format_execute_text(&r, r.background_output.as_deref());
    if kernel_restarted {
        text = if text.is_empty() {
            kernel_restart_notice().to_string()
        } else {
            format!("{}\n\n{}", kernel_restart_notice(), text)
        };
    }

    let image_blocks = image_blocks_from_attachments(&r.attachments);
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(image_blocks);

    let mut details = json!({
        "status": match r.status {
            ExecuteStatus::Ok => "ok",
            ExecuteStatus::Error => "error",
            ExecuteStatus::Aborted => "aborted",
        },
        "kernelRestarted": kernel_restarted,
    });
    if let Some(duration) = r.duration_ms {
        details["durationMs"] = json!(duration);
    }
    if !r.stdout.is_empty() {
        details["stdout"] = json!(r.stdout);
    }
    if !r.stderr.is_empty() {
        details["stderr"] = json!(r.stderr);
    }
    if let Some(result_text) = &r.result {
        details["result"] = json!(result_text);
    }
    if let Some(background) = &r.background_output {
        details["backgroundOutput"] = json!(background);
    }
    if let Some(error) = &r.error {
        details["error"] = json!({
            "ename": error.ename,
            "evalue": error.evalue,
            "traceback": error.traceback,
        });
        details["errorEname"] = json!(error.ename);
    }

    Ok(ToolExecutionResult {
        content,
        details: Some(details),
        is_error: r.status == ExecuteStatus::Error || r.status == ExecuteStatus::Aborted,
    })
}

fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, usize) {
    if text.len() <= max_bytes {
        return (text, 0);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], text.len() - end)
}

fn status_text(state: JobState) -> &'static str {
    match state {
        JobState::Ok => "ok",
        JobState::Error => "error",
        JobState::Aborted => "aborted",
        JobState::Killed => "killed",
        JobState::Lost => "lost",
        JobState::Queued => "queued",
        JobState::Running => "running",
        JobState::Consumed => "consumed",
        JobState::Expired => "expired",
    }
}

/// Execute a batch of cells in isolated child kernels.
///
/// The parent namespace is captured strictly once, every child is seeded from
/// that copy, and the shared permit bounds how many kernels are alive at a
/// time. Results are emitted in input order regardless of completion order.
#[allow(clippy::too_many_arguments)]
async fn execute_isolated_batch(
    options: &IpythonToolOptions,
    unique_cells: Vec<(usize, String)>,
    duplicates: Vec<(usize, usize)>,
    background: bool,
    wait_handles: Vec<String>,
    tool_call_id: &str,
    signal: Option<crate::tools::tool_definition::AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    // A synchronous barrier resolves before the batch; a background barrier
    // resolves inside the detached task so the ack can stay immediate.
    let waited = if background || wait_handles.is_empty() {
        Vec::new()
    } else {
        options
            .jobs
            .wait_for(&wait_handles)
            .await
            .map_err(|error| anyhow::anyhow!(error))?
            .into_iter()
            .zip(wait_handles.iter().cloned())
            .map(|(outcome, handle)| (handle, outcome))
            .collect::<Vec<(String, JobOutcome)>>()
    };
    let temp = Arc::new(
        tempfile::tempdir()
            .map_err(|error| anyhow::anyhow!("cannot create isolated cell workspace: {error}"))?,
    );
    let seed = temp.path().join("seed");
    std::fs::create_dir_all(&seed)
        .map_err(|error| anyhow::anyhow!("cannot create seed dir: {error}"))?;
    options
        .provisioner
        .force_capture(seed.clone(), 5_000)
        .await
        .map_err(|error| anyhow::anyhow!("namespace capture failed: {error}"))?;

    let mut cells = Vec::new();
    for (execution_index, (source_index, code)) in unique_cells.into_iter().enumerate() {
        let dir = temp.path().join(format!("cell-{execution_index}"));
        std::fs::create_dir_all(&dir)
            .map_err(|error| anyhow::anyhow!("cannot create cell dir: {error}"))?;
        for name in ["kernel-state.dill", "kernel-state.json"] {
            let from = seed.join(name);
            if from.exists() {
                std::fs::copy(&from, dir.join(name))
                    .map_err(|error| anyhow::anyhow!("cannot seed cell namespace: {error}"))?;
            }
        }
        cells.push((execution_index, source_index, code, dir));
    }

    if background {
        let mut handles = Vec::new();
        for (execution_index, _source_index, code, dir) in cells {
            let jobs = Arc::clone(&options.jobs);
            let handle = options.jobs.next_handle();
            let cancel = tokio_util::sync::CancellationToken::new();
            options
                .jobs
                .register(&handle, execution_index, code.clone(), cancel.clone());
            handles.push(handle.clone());
            let provisioner = options
                .provisioner
                .spawn_child(format!("{tool_call_id}-bg-{execution_index}"), dir);
            let output_dir = std::env::temp_dir().join("unharnessed-ipython");
            if let Err(error) = std::fs::create_dir_all(&output_dir) {
                jobs.mark_lost(&handle, format!("cannot create output dir: {error}"));
                continue;
            }
            let output_path =
                output_dir.join(format!("bg-{}.out", handle.trim_start_matches("bg:")));
            if let Err(error) = std::fs::write(&output_path, "") {
                jobs.mark_lost(&handle, format!("cannot create output file: {error}"));
                continue;
            }
            let file = Arc::new(std::sync::Mutex::new(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&output_path)
                    .map_err(|error| anyhow::anyhow!("cannot open output file: {error}"))?,
            ));
            let stream = {
                let file = Arc::clone(&file);
                Arc::new(move |update: ToolUpdate| {
                    if let Ok(mut file) = file.lock() {
                        for block in &update.content {
                            if let ToolContentBlock::Text { text } = block {
                                let _ = file.write_all(text.as_bytes());
                            }
                        }
                    }
                }) as OnUpdate
            };
            let semaphore = Arc::clone(&jobs.semaphore);
            let temp = Arc::clone(&temp);
            let wait_handles = wait_handles.clone();
            let on_update = on_update.clone();
            let output_path_for_task = output_path.clone();
            tokio::spawn(async move {
                if !wait_handles.is_empty() {
                    if let Err(error) = jobs.wait_for(&wait_handles).await {
                        jobs.mark_lost(&handle, error);
                        return;
                    }
                }
                let Ok(permit) = semaphore.acquire_owned().await else {
                    return;
                };
                jobs.mark_running(&handle);
                if let Some(update) = &on_update {
                    update(ToolUpdate {
                        content: vec![ToolContentBlock::text(format!("[{handle}] started"))],
                        details: Some(json!({ "status": "running" })),
                    });
                }
                let child_options = IpythonToolOptions {
                    provisioner,
                    ui: None,
                    jobs: Arc::clone(&jobs),
                };
                let result = execute_ipython(&child_options, &code, None, Some(stream)).await;
                let (state, summary) = match result {
                    Ok(result) => {
                        let text = result
                            .content
                            .iter()
                            .filter_map(|block| match block {
                                ToolContentBlock::Text { text } => Some(text.clone()),
                                ToolContentBlock::Image { .. } => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        let full = std::fs::read_to_string(&output_path_for_task)
                            .unwrap_or_else(|_| text.clone());
                        let (head, omitted) = truncate_utf8(&full, 8 * 1024);
                        let mut summary = head.to_string();
                        if omitted > 0 {
                            let _ = write!(
                                summary,
                                "\n[truncated — {omitted} bytes omitted; full output: {}]\nRead it with your ipython tool: print(open('{}', encoding='utf-8').read())",
                                output_path_for_task.display(),
                                output_path_for_task.display(),
                            );
                        }
                        let state = if result.is_error {
                            JobState::Error
                        } else {
                            JobState::Ok
                        };
                        (state, summary)
                    }
                    Err(error) => (JobState::Error, format!("{error:#}")),
                };
                jobs.finish(
                    &handle,
                    JobOutcome {
                        state,
                        summary,
                        output_path: Some(output_path_for_task.clone()),
                        duration_ms: 0,
                    },
                );
                drop(permit);
                drop(temp);
                cancel.cancel();
            });
        }
        let mut text = waited
            .iter()
            .map(|(handle, outcome)| {
                format!(
                    "[{handle}] status={}\n{}",
                    status_text(outcome.state),
                    outcome.summary
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        for handle in handles {
            let line = if wait_handles.is_empty() {
                format!("[{handle}] started")
            } else {
                format!("[{handle}] queued (waiting on {})", wait_handles.join(", "))
            };
            text = if text.is_empty() {
                line
            } else {
                format!("{text}\n{line}")
            };
        }
        return Ok(ToolExecutionResult {
            content: vec![ToolContentBlock::text(text)],
            details: Some(json!({ "status": "ok" })),
            is_error: false,
        });
    }

    // Synchronous isolated batch: one task per cell, results in input order.
    let semaphore = Arc::clone(&options.jobs.semaphore);
    let mut tasks = Vec::new();
    for (execution_index, source_index, code, dir) in cells {
        let provisioner = options
            .provisioner
            .spawn_child(format!("{tool_call_id}-{execution_index}"), dir);
        let child_options = IpythonToolOptions {
            provisioner,
            ui: None,
            jobs: Arc::clone(&options.jobs),
        };
        let semaphore = Arc::clone(&semaphore);
        let signal = signal.clone();
        let on_update = on_update.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire_owned().await?;
            let prefixed = on_update.map(|update| {
                let index = execution_index + 1;
                Arc::new(move |mut tool_update: ToolUpdate| {
                    if let Some(ToolContentBlock::Text { text }) = tool_update.content.first_mut() {
                        *text = format!("[{index}] {text}");
                    }
                    update(tool_update);
                }) as OnUpdate
            });
            let result = execute_ipython(&child_options, &code, signal, prefixed).await;
            Ok::<(usize, usize, ToolExecutionResult), anyhow::Error>((
                execution_index,
                source_index,
                result?,
            ))
        }));
    }

    let mut ordered: Vec<Option<(usize, ToolExecutionResult)>> = vec![None; tasks.len()];
    let mut any_error = false;
    for task in tasks {
        let (execution_index, source_index, result) = task
            .await
            .map_err(|error| anyhow::anyhow!("parallel cell task failed: {error}"))??;
        any_error |= result.is_error;
        ordered[execution_index] = Some((source_index, result));
    }

    let mut text = waited
        .iter()
        .map(|(handle, outcome)| {
            format!(
                "[{handle}] status={}\n{}",
                status_text(outcome.state),
                outcome.summary
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut cells_details = Vec::new();
    let mut all_blocks: Vec<ToolContentBlock> = Vec::new();
    for (execution_index, entry) in ordered.into_iter().enumerate() {
        let (source_index, result) =
            entry.ok_or_else(|| anyhow::anyhow!("missing parallel cell result"))?;
        let status = result
            .details
            .as_ref()
            .and_then(|details| details.get("status"))
            .and_then(|value| value.as_str())
            .unwrap_or("ok")
            .to_string();
        cells_details.push(json!({
            "executionIndex": execution_index,
            "status": status,
        }));
        let body = result
            .content
            .iter()
            .filter_map(|block| match block {
                ToolContentBlock::Text { text } => Some(text.clone()),
                ToolContentBlock::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let block = if body.is_empty() {
            format!("[{source_index}] status={status}")
        } else {
            format!("[{source_index}] status={status}\n{body}")
        };
        all_blocks.push(ToolContentBlock::text(block));
        all_blocks.extend(
            result
                .content
                .into_iter()
                .filter(|block| matches!(block, ToolContentBlock::Image { .. })),
        );
    }
    // Duplicates occupy their original slot in the output.
    for (source_index, first_index) in duplicates {
        all_blocks.push(ToolContentBlock::text(format!(
            "[{source_index}] status=skipped (doublon de [{first_index}], ignoré — effets de bord non rejoués)"
        )));
    }
    let blocks_text = all_blocks
        .iter()
        .filter_map(|block| match block {
            ToolContentBlock::Text { text } => Some(text.clone()),
            ToolContentBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    text = if text.is_empty() {
        blocks_text
    } else {
        format!("{text}\n\n{blocks_text}")
    };
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(
        all_blocks
            .into_iter()
            .filter(|block| matches!(block, ToolContentBlock::Image { .. })),
    );
    Ok(ToolExecutionResult {
        content,
        details: Some(json!({
            "status": if any_error { "error" } else { "ok" },
            "cells": cells_details,
        })),
        is_error: any_error,
    })
}

/// The `ipython` tool definition: exact name, schema, and description.
#[must_use]
pub fn create_ipython_tool_definition(_cwd: &str, options: IpythonToolOptions) -> ToolDefinition {
    let options = Arc::new(options);
    let execute: crate::tools::tool_definition::ExecuteFn = {
        let options = options;
        Arc::new(move |tool_call_id, params, signal, on_update| {
            let options = options.clone();
            let tool_call_id = tool_call_id.to_string();
            Box::pin(async move {
                let codes = params
                    .get("code")
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        anyhow::anyhow!("ipython tool requires an array of code strings")
                    })?;
                if codes.is_empty() {
                    return Err(anyhow::anyhow!(
                        "ipython tool requires at least one code string"
                    ));
                }
                let codes = codes
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .ok_or_else(|| anyhow::anyhow!("code entries must be strings"))
                    })
                    .collect::<anyhow::Result<Vec<String>>>()?;

                let background = params
                    .get("background")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let wait_for = params
                    .get("wait_for")
                    .and_then(Value::as_array)
                    .map(|values| {
                        let mut handles = Vec::new();
                        for value in values {
                            let handle = validate_wait_for_handle(value)?;
                            if handles.contains(&handle) {
                                return Err(anyhow::anyhow!(
                                    "duplicate wait_for handle {handle:?}"
                                ));
                            }
                            handles.push(handle);
                        }
                        Ok(handles)
                    })
                    .transpose()?
                    .unwrap_or_default();

                if codes.len() == 1 && !background && wait_for.is_empty() {
                    return execute_ipython(&options, &codes[0], signal, on_update).await;
                }

                // A barrier alone still runs the single cell in the REPL.
                if codes.len() == 1 && !background {
                    let waited = if wait_for.is_empty() {
                        Vec::new()
                    } else {
                        options
                            .jobs
                            .wait_for(&wait_for)
                            .await
                            .map_err(|error| anyhow::anyhow!(error))?
                            .into_iter()
                            .zip(wait_for)
                            .map(|(outcome, handle)| (handle, outcome))
                            .collect::<Vec<(String, JobOutcome)>>()
                    };
                    let result = execute_ipython(&options, &codes[0], signal, on_update).await?;
                    if waited.is_empty() {
                        return Ok(result);
                    }
                    let prefix = waited
                        .iter()
                        .map(|(handle, outcome)| {
                            format!(
                                "[{handle}] status={}\n{}",
                                status_text(outcome.state),
                                outcome.summary
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    let mut content = vec![ToolContentBlock::text(prefix)];
                    content.extend(result.content);
                    return Ok(ToolExecutionResult {
                        content,
                        details: result.details,
                        is_error: result.is_error,
                    });
                }

                let mut first_index: HashMap<String, usize> = HashMap::new();
                let mut unique = Vec::new();
                let mut duplicates = Vec::new();
                for (index, code) in codes.into_iter().enumerate() {
                    let source_index = index + 1;
                    if let Some(first) = first_index.get(&code) {
                        duplicates.push((source_index, *first));
                    } else {
                        first_index.insert(code.clone(), source_index);
                        unique.push((source_index, code));
                    }
                }

                execute_isolated_batch(
                    &options,
                    unique,
                    duplicates,
                    background,
                    wait_for,
                    &tool_call_id,
                    signal,
                    on_update,
                )
                .await
            })
        })
    };
    ToolDefinition {
        name: "ipython".to_string(),
        label: "ipython".to_string(),
        description: ipython_tool_description().to_string(),
        prompt_snippet:
            "ipython - persistent Python REPL for code, state, and bash() orchestration".to_string(),
        // The kernel is single-threaded; calls must not run in parallel.
        execution_mode: Some(ExecutionMode::Sequential),
        parameters: ipython_tool_schema(),
        prepare_arguments: Some(normalize_ipython_arguments),
        execute,
    }
}
