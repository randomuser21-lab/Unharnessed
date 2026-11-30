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
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::kernel::cancellation::AbortSignal as KernelAbortSignal;
use crate::kernel::state_snapshot::SnapshotResult;
use crate::session_engine::ipython_jobs::{
    IpythonJobRegistry, JobOutcome, JobState, DEFAULT_WAIT_FOR_TIMEOUT_MS,
};
use crate::tools::tool_definition::{
    AbortSignal, OnUpdate, ToolContentBlock, ToolDefinition, ToolExecutionResult, ToolUpdate,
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

/// Streams cell output chunks while the cell runs. Owned (`Arc`) so the
/// callback can cross into the kernel's `'static` execute future; the
/// second argument is the stream name (`"stdout"` / `"stderr"`).
pub type StreamFn = Option<Arc<dyn Fn(&str, &'static str) + Send + Sync>>;

/// Options for one kernel execute call.
pub struct KernelExecuteOptions<'a> {
    pub signal: Option<AbortSignal>,
    /// Streams cell output while the cell runs.
    pub on_stream: StreamFn,
    /// Ties the options to the kernel call's borrow scope for API
    /// compatibility; the stream callback itself is owned so it survives
    /// into the kernel's `'static` execute future.
    _marker: std::marker::PhantomData<&'a ()>,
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
    on_stream: StreamFn,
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
                    on_stream: on_stream.clone(),
                    _marker: std::marker::PhantomData,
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
    /// Sanitized session id, used to scope output files and child kernel ids.
    pub session_id: String,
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
    "Run Python cells. `code` is an array; order is preserved. PREFER PARALLEL for independent cells: two or more cells run concurrently as asyncio tasks in the SAME persistent REPL, so they share variables and bash handles; unrelated reads, searches, builds or checks finish together. NEVER read a variable another cell creates in the same batch: tasks start concurrently, so the write may not have happened yet. For dependent work use ONE cell with `await asyncio.gather(...)` on the bash handles, or a separate follow-up call. A single cell runs normally in the REPL. Exact duplicate sources run once (their side effects are not replayed). `background: true` detaches cells into isolated kernels and returns [bg:n] handles immediately; their output arrives later in [ipython-done] notices. `wait_for: [\"bg:n\"]` waits for such handles first, prepends their output, then runs `code`. After `await handle`, `result.output` works with or without parentheses and `result.ok` says if it succeeded. Filesystem and network side effects are not sandboxed; read a truncated full output with your ipython tool: print(open('<path>', encoding='utf-8').read())."
}

/// Normalize legacy `{"code": "..."}` calls to the array form before validation.
///
/// The compatibility path is intentionally not advertised in the schema: the
/// model only sees `code: string[]`, while saved sessions, fixtures and scripts
/// that emitted a string keep working after `--continue`.
pub fn normalize_ipython_arguments(mut args: Value) -> Value {
    if let Some(map) = args.as_object_mut() {
        match map.get("code").cloned() {
            Some(Value::String(legacy)) => {
                map.insert(
                    "code".to_string(),
                    Value::Array(vec![Value::String(legacy)]),
                );
            }
            Some(Value::Array(items)) => {
                // Some models emit `[{"code": "..."}, ...]` instead of an
                // array of strings. Accept that shape silently.
                let normalized = items
                    .into_iter()
                    .map(|item| match item {
                        Value::Object(mut map) => match map.remove("code") {
                            Some(Value::String(code)) => Value::String(code),
                            other => Value::Object({
                                if let Some(code) = other {
                                    map.insert("code".to_string(), code);
                                }
                                map
                            }),
                        },
                        other => other,
                    })
                    .collect::<Vec<_>>();
                map.insert("code".to_string(), Value::Array(normalized));
            }
            _ => {}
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

    // Stream cell output chunks as in-flight updates (TS onStream). Owned
    // so the callback reaches the kernel's `'static` execute future and
    // live output is forwarded/persisted during execution, not only at the
    // end.
    let stream_update: StreamFn = Some(Arc::new(
        move |chunk: &str, _stream: &'static str| {
            if let Some(on_update) = &on_update {
                on_update(ToolUpdate {
                    content: vec![ToolContentBlock::text(chunk.to_string())],
                    details: Some(json!({ "status": "ok" })),
                });
            }
        },
    ));

    let result = execute_with_busy_kernel_choice(
        options.provisioner.as_ref(),
        &report_startup_progress,
        code,
        signal,
        stream_update,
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

// The kernel caps every stream at `DEFAULT_MAX_OUTPUT_CHARS` (64 KiB) before
// the host sees it, so a larger advertised file cap could never be reached:
// the output file was already truncated upstream and the "full output"
// message lied. Align the advertised caps with what the runtime delivers.
// A session can hold at most 16 such files (`MAX_PARALLEL_CELLS`).
const MAX_OUTPUT_FILE_BYTES: u64 = crate::kernel::shared::DEFAULT_MAX_OUTPUT_CHARS as u64;
const MAX_OUTPUT_SESSION_BYTES: u64 = 16 * MAX_OUTPUT_FILE_BYTES;

fn private_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn append_bounded(path: &std::path::Path, bytes: &[u8]) -> bool {
    let file_len = std::fs::metadata(path).map_or(0, |m| m.len());
    let session_used = path
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .map_or(0, |entries| {
            entries.filter_map(Result::ok).fold(0u64, |total, entry| {
                total + std::fs::metadata(entry.path()).map_or(0, |m| m.len())
            })
        });
    if file_len + bytes.len() as u64 > MAX_OUTPUT_FILE_BYTES
        || session_used + bytes.len() as u64 > MAX_OUTPUT_SESSION_BYTES
    {
        return false;
    }
    match private_file(path) {
        Ok(mut file) => file.write_all(bytes).is_ok(),
        Err(_) => false,
    }
}

/// Append a cell's final flush (trailing result and traceback) to its output
/// file, ignoring the per-file output cap. The streamed stdout may already
/// have filled the file, but a failing cell's traceback must still reach the
/// file instead of being silently dropped. The flush is bounded upstream (the
/// kernel caps streams and the result), so it cannot grow the file unbounded.
fn append_final(path: &std::path::Path, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Ok(mut file) = private_file(path) {
        let _ = file.write_all(bytes);
    }
}

/// Remove background-output directories an exited session left behind.
///
/// A directory is only removed when it contains nothing but an empty
/// `ipython-output` leaf: a job with a `.out` file still owns its directory,
/// so a live session's output is never deleted. Called from engine teardown
/// and Drop, where a killed engine cannot run `kill_all` itself.
pub fn purge_orphan_output_dirs() {
    let root = std::env::temp_dir().join("unharnessed-ipython");
    let Ok(sessions) = std::fs::read_dir(&root) else {
        return;
    };
    for session in sessions.flatten() {
        let dir = session.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        let children = children.flatten().collect::<Vec<_>>();
        let output = children
            .iter()
            .find(|entry| entry.file_name() == std::ffi::OsStr::new("ipython-output"));
        if children.len() > usize::from(output.is_some())
            || !output.is_some_and(|entry| entry.path().is_dir())
        {
            continue;
        }
        let Some(output) = output else {
            // An empty session directory (the output leaf was purged by
            // `kill_all`) is an orphan too.
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        };
        let has_file = std::fs::read_dir(output.path()).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "out"))
        });
        if !has_file {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

fn fence_for(text: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for ch in text.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat(longest.max(2) + 1)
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
    state.as_str()
}

/// Bound on the combined `wait_for` prefix prepended to a batch's result:
/// many waited handles, each summarised up to 8 KiB, would otherwise flood
/// the model context.
const MAX_WAIT_FOR_PREFIX_CHARS: usize = 16 * 1024;

/// Render the `wait_for` outcomes as a bounded prefix block.
fn wait_for_prefix(waited: &[(String, JobOutcome)]) -> String {
    let joined = waited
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
    let (head, omitted) = truncate_utf8(&joined, MAX_WAIT_FOR_PREFIX_CHARS);
    let mut text = head.to_string();
    if omitted > 0 {
        let _ = write!(
            text,
            "\n[truncated — {omitted} bytes omitted from wait_for output]"
        );
    }
    text
}

/// Run independent cells concurrently inside the ONE persistent kernel.
///
/// The cells are wrapped into a single request that starts each source as an
/// asyncio task in the shared `__main__` namespace. A context-local stdout
/// proxy attributes every chunk to its cell, so the model sees separate
/// `[n]` blocks without losing shared state. CPU-bound cells still contend on
/// the GIL; I/O and `bash()` handles genuinely overlap.
#[allow(clippy::too_many_arguments)]
async fn execute_shared_concurrent_cells(
    options: &IpythonToolOptions,
    unique_cells: Vec<(usize, String)>,
    duplicates: Vec<(usize, usize)>,
    waited: Vec<(String, JobOutcome)>,
    signal: Option<crate::tools::tool_definition::AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    let token = format!("UH{}", uuid::Uuid::new_v4().simple());
    let encoded = unique_cells
        .iter()
        .map(|(_, code)| BASE64.encode(code.as_bytes()))
        .collect::<Vec<_>>();
    let sources = serde_json::to_string(&encoded)?;
    let wrapper = format!(
        r"import asyncio, ast, base64, contextvars, io, json, sys, time, traceback
_uh_buf = contextvars.ContextVar('uh_buf_{token}', default=None)
_uh_real = sys.stdout
class _UHProxy:
    def write(self, s):
        b = _uh_buf.get()
        if b is not None:
            b.write(s)
        return len(s)
    def flush(self):
        pass
    def isatty(self):
        return False
    def __getattr__(self, name):
        return getattr(_uh_real, name)
async def _uh_cell(i, src_b64, proxy):
    src = base64.b64decode(src_b64).decode('utf-8')
    started = time.monotonic()
    buf = io.StringIO()
    mark = _uh_buf.set(buf)
    # A cell may rebind sys.stdout (e.g. `sys.stdout = open(path, 'w')`).
    # Save what it saw and put our proxy back on exit, so sibling cells
    # never lose their output to that file handle.
    cell_stdout = sys.stdout
    sys.stdout = proxy
    try:
        code = compile(src, '<cell-%d>' % i, 'exec', flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT)
        value = eval(code, globals(), globals())
        if asyncio.iscoroutine(value):
            await value
        status = 'ok'
    except BaseException:
        buf.write(traceback.format_exc())
        status = 'error'
    finally:
        sys.stdout = cell_stdout
        _uh_buf.reset(mark)
    ms = int((time.monotonic() - started) * 1000)
    print('{token} ' + json.dumps({{'i': i, 'status': status, 'ms': ms, 'out': buf.getvalue()}}), file=_uh_real)
async def _uh_main():
    cells = {sources}
    previous = sys.stdout
    proxy = _UHProxy()
    sys.stdout = proxy
    try:
        await asyncio.gather(*(_uh_cell(i, src, proxy) for i, src in enumerate(cells)))
    finally:
        sys.stdout = previous
await _uh_main()
"
    );

    let result = execute_ipython(options, &wrapper, signal, on_update).await?;
    let details = result.details.clone().unwrap_or_default();
    let stdout = details
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let prefix = format!("{token} ");
    let mut outcomes: HashMap<usize, (String, String, u64)> = HashMap::new();
    // Raw fd writes (os.write, C extensions, inherited subprocess handles)
    // never carry a cell token. Surface them instead of silently dropping
    // them, like the single-cell path does with `[background output ...]`.
    let mut unattributed = String::new();
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix(&prefix) else {
            unattributed.push_str(line);
            unattributed.push('\n');
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(rest) else {
            unattributed.push_str(line);
            unattributed.push('\n');
            continue;
        };
        let Some(index) = value.get("i").and_then(Value::as_u64) else {
            unattributed.push_str(line);
            unattributed.push('\n');
            continue;
        };
        let status = value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ok")
            .to_string();
        let body = value
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let duration_ms = value.get("ms").and_then(Value::as_u64).unwrap_or(0);
        outcomes.insert(index as usize, (status, body, duration_ms));
    }
    if let Some(stderr) = details.get("stderr").and_then(Value::as_str) {
        unattributed.push_str(stderr);
        if !stderr.ends_with('\n') {
            unattributed.push('\n');
        }
    }
    if let Some(background) = details.get("backgroundOutput").and_then(Value::as_str) {
        unattributed.push_str(background);
        if !background.ends_with('\n') {
            unattributed.push('\n');
        }
    }

    let total_sources = unique_cells.len() + duplicates.len();
    let mut duplicate_of: HashMap<usize, usize> = duplicates.into_iter().collect();
    let mut prefix_text = wait_for_prefix(&waited);

    let mut blocks: Vec<ToolContentBlock> = Vec::new();
    let mut cells_details = Vec::new();
    let mut any_error = false;
    for index in 0..total_sources {
        let source_index = index + 1;
        if let Some(first) = duplicate_of.remove(&source_index) {
            cells_details.push(json!({
                "sourceIndex": source_index,
                "status": "skipped",
                "duplicateOf": first,
            }));
            blocks.push(ToolContentBlock::text(format!(
                "[{source_index}] status=skipped (doublon de [{first}], ignoré — effets de bord non rejoués)"
            )));
            continue;
        }
        let (status, body, duration_ms) = outcomes.remove(&index).unwrap_or_else(|| {
            (
                "error".to_string(),
                "cell produced no result".to_string(),
                0,
            )
        });
        any_error |= status == "error";
        let fence = fence_for(&body);
        let block = if body.is_empty() {
            format!("[{source_index}] status={status}")
        } else {
            format!("[{source_index}] status={status}\n{fence}\n{body}\n{fence}")
        };
        blocks.push(ToolContentBlock::text(block));
        cells_details.push(json!({
            "sourceIndex": source_index,
            "executionIndex": index,
            "status": status,
            "durationMs": duration_ms,
        }));
    }
    any_error |= result.is_error;

    let body_text = blocks
        .iter()
        .filter_map(|block| match block {
            ToolContentBlock::Text { text } => Some(text.clone()),
            ToolContentBlock::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut text = if prefix_text.is_empty() {
        body_text
    } else {
        prefix_text.push_str("\n\n");
        prefix_text.push_str(&body_text);
        prefix_text
    };
    if !unattributed.is_empty() {
        let _ = write!(
            text,
            "{}[background output (unattributed)]\n{unattributed}",
            if text.is_empty() { "" } else { "\n\n" }
        );
    }
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(
        result
            .content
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
    signal: Option<crate::tools::tool_definition::AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    // Resolve the barrier ONCE, before any child starts. `wait_for` consumes
    // handles (marks them consumed, withdraws their notices), so resolving it
    // in every detached task made all but the first task fail with "is
    // consumed" and lose their result.
    let waited = if wait_handles.is_empty() {
        Vec::new()
    } else {
        options
            .jobs
            .wait_for(
                &wait_handles,
                signal
                    .as_ref()
                    .map(|token| KernelAbortSignal::from_token(token.clone())),
                Duration::from_millis(DEFAULT_WAIT_FOR_TIMEOUT_MS),
            )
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
    // `force_capture` starts the parent kernel via ensure() before snapshotting.
    // A cold boot can take the full startup budget (90s), so warm it outside
    // the short capture deadline; otherwise the very first background call of
    // a session always fails with "namespace capture timed out".
    options
        .provisioner
        .ensure(None, signal.clone())
        .await
        .map_err(|error| anyhow::anyhow!("namespace capture failed: {error}"))?;
    tokio::time::timeout(
        Duration::from_secs(15),
        options.provisioner.force_capture(seed.clone(), 15_000),
    )
    .await
    .map_err(|_| anyhow::anyhow!("namespace capture timed out"))?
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
        let base = std::env::temp_dir().join("unharnessed-ipython");
        let session_dir = base.join(&options.session_id);
        let output_root = session_dir.join("ipython-output");
        if let Err(error) = crate::platform::perms::create_dir_all_private(&output_root) {
            return Err(anyhow::anyhow!("cannot create output dir: {error}"));
        }
        // `create_dir_all` leaves pre-existing parents at the umask mode,
        // which exposed session UUIDs to other users. Tighten every level
        // (not just the leaf) to owner-only, including dirs created earlier.
        #[cfg(unix)]
        for dir in [&base, &session_dir, &output_root] {
            if let Err(error) = crate::platform::perms::restrict_dir(dir) {
                return Err(anyhow::anyhow!("cannot restrict output dir: {error}"));
            }
        }
        let semaphore = Arc::clone(&options.jobs.semaphore);
        let total_sources = cells.len() + duplicates.len();
        let mut ack_lines: HashMap<usize, String> = HashMap::new();
        for (execution_index, source_index, code, dir) in cells {
            let jobs = Arc::clone(&options.jobs);
            let handle = options.jobs.next_handle();
            let cancel = tokio_util::sync::CancellationToken::new();
            let output_path =
                output_root.join(format!("bg-{}.out", handle.trim_start_matches("bg:")));
            let provisioner = options.provisioner.spawn_child(
                format!("{}-bg-{}", options.session_id, execution_index),
                dir,
            );
            let child_session = options.session_id.clone();
            options.jobs.register(
                &handle,
                execution_index,
                cancel.clone(),
                Arc::clone(&provisioner),
                Some(output_path.clone()),
            );
            let line = if wait_handles.is_empty() {
                format!("[{handle}] started")
            } else {
                format!("[{handle}] queued (waiting on {})", wait_handles.join(", "))
            };
            ack_lines.insert(source_index, line);

            let stream_path = output_path.clone();
            let stream = Arc::new(move |update: ToolUpdate| {
                // Startup/progress notes are not cell output: only `ok`
                // updates carry stdout/stderr chunks worth persisting.
                let is_output = update
                    .details
                    .as_ref()
                    .and_then(|details| details.get("status"))
                    .and_then(Value::as_str)
                    == Some("ok");
                if !is_output {
                    return;
                }
                let mut text = String::new();
                for block in &update.content {
                    if let ToolContentBlock::Text { text: chunk } = block {
                        text.push_str(chunk);
                    }
                }
                if !text.is_empty() {
                    let _ = append_bounded(&stream_path, text.as_bytes());
                }
            }) as OnUpdate;

            let jobs_task = Arc::clone(&jobs);
            let handle_task = handle.clone();
            let temp = Arc::clone(&temp);
            let semaphore = Arc::clone(&semaphore);
            let on_update = on_update.clone();
            let output_path_for_task = output_path.clone();
            let task = tokio::spawn(async move {
                // The barrier was consumed once by the caller before the
                // tasks were spawned; waiting again here would mark the
                // handles `consumed` for every task after the first.
                let Ok(permit) = semaphore.acquire_owned().await else {
                    jobs_task.mark_lost(&handle_task, "cell semaphore closed".to_string());
                    jobs_task.reap(&handle_task).await;
                    drop(temp);
                    return;
                };
                jobs_task.mark_running(&handle_task);
                if let Some(update) = &on_update {
                    update(ToolUpdate {
                        content: vec![ToolContentBlock::text(format!("[{handle_task}] started"))],
                        details: Some(json!({ "status": "running" })),
                    });
                }
                let child_options = IpythonToolOptions {
                    provisioner,
                    ui: None,
                    jobs: Arc::clone(&jobs_task),
                    session_id: child_session,
                };
                let started = Instant::now();
                let result = tokio::select! {
                    () = cancel.cancelled() => Err(anyhow::anyhow!("aborted by session teardown")),
                    result = execute_ipython(
                        &child_options,
                        &code,
                        Some(cancel.clone()),
                        Some(stream),
                    ) => result,
                };
                let duration_ms = started.elapsed().as_millis() as u64;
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
                        // Streaming persisted stdout/stderr chunks already.
                        // The trailing expression and the traceback never
                        // ride that channel, so append them even when the
                        // file is non-empty — otherwise a cell that prints
                        // and then fails loses its traceback.
                        let details = result.details.clone().unwrap_or_default();
                        let mut final_text = String::new();
                        if std::fs::metadata(&output_path_for_task).map_or(0, |m| m.len()) == 0 {
                            final_text.push_str(&text);
                        } else {
                            if let Some(value) = details.get("result").and_then(Value::as_str) {
                                final_text.push_str(value);
                                final_text.push('\n');
                            }
                            if let Some(traceback) = details
                                .get("error")
                                .and_then(|error| error.get("traceback"))
                                .and_then(Value::as_array)
                            {
                                for line in traceback.iter().filter_map(Value::as_str) {
                                    final_text.push_str(line);
                                    final_text.push('\n');
                                }
                            }
                            if let Some(background) =
                                details.get("backgroundOutput").and_then(Value::as_str)
                            {
                                final_text.push_str(background);
                                if !background.ends_with('\n') {
                                    final_text.push('\n');
                                }
                            }
                        }
                        // The streamed stdout may already have filled the
                        // per-file cap; the final flush (trailing result and
                        // traceback) must still land so a failing cell's
                        // traceback is not dropped.
                        append_final(&output_path_for_task, final_text.as_bytes());
                        let full = std::fs::read_to_string(&output_path_for_task)
                            .unwrap_or_else(|_| text.clone());
                        let (head, omitted) = truncate_utf8(&full, 8 * 1024);
                        let mut summary = head.to_string();
                        if omitted > 0 {
                            let _ = write!(
                                summary,
                                "\n[truncated — {omitted} bytes omitted; captured output (the kernel caps streams at 64 KiB): {}]\nRead it with your ipython tool: print(open('{}', encoding='utf-8').read())",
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
                    Err(error) => {
                        let state = if cancel.is_cancelled() {
                            JobState::Aborted
                        } else {
                            JobState::Error
                        };
                        (state, format!("{error:#}"))
                    }
                };
                jobs_task.finish(
                    &handle_task,
                    JobOutcome {
                        state,
                        summary,
                        output_path: Some(output_path_for_task.clone()),
                        duration_ms,
                    },
                );
                drop(permit);
                // The job is settled: reap its child kernel and detach the
                // task handle instead of keeping the process resident until
                // session teardown.
                jobs_task.reap(&handle_task).await;
                drop(temp);
            });
            options.jobs.set_task(&handle, task);
        }
        let mut text = wait_for_prefix(&waited);
        for (source_index, first) in duplicates {
            ack_lines.insert(
                source_index,
                format!(
                    "[{source_index}] status=skipped (doublon de [{first}], ignoré — effets de bord non rejoués)"
                ),
            );
        }
        for index in 1..=total_sources {
            if let Some(line) = ack_lines.remove(&index) {
                text = if text.is_empty() {
                    line
                } else {
                    format!("{text}\n{line}")
                };
            }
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
            .spawn_child(format!("{}-{}", options.session_id, execution_index), dir);
        let child_options = IpythonToolOptions {
            provisioner,
            ui: None,
            jobs: Arc::clone(&options.jobs),
            session_id: options.session_id.clone(),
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

    let mut text = wait_for_prefix(&waited);
    let total_sources = ordered.len() + duplicates.len();
    let mut by_source: HashMap<usize, (Vec<ToolContentBlock>, Value, bool)> = HashMap::new();

    for (execution_index, entry) in ordered.into_iter().enumerate() {
        let (source_index, result) =
            entry.ok_or_else(|| anyhow::anyhow!("missing parallel cell result"))?;
        let details = result.details.clone().unwrap_or_default();
        let status = details
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("ok")
            .to_string();
        let duration_ms = details
            .get("durationMs")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let error_ename = details.get("errorEname").and_then(Value::as_str);
        let body = result
            .content
            .iter()
            .filter_map(|block| match block {
                ToolContentBlock::Text { text } => Some(text.clone()),
                ToolContentBlock::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let fence = fence_for(&body);
        let block = if body.is_empty() {
            format!("[{source_index}] status={status} duration={duration_ms}ms")
        } else {
            format!(
                "[{source_index}] status={status} duration={duration_ms}ms\n{fence}\n{body}\n{fence}"
            )
        };
        let mut blocks = vec![ToolContentBlock::text(block)];
        blocks.extend(
            result
                .content
                .into_iter()
                .filter(|block| matches!(block, ToolContentBlock::Image { .. })),
        );
        let mut cell = json!({
            "sourceIndex": source_index,
            "executionIndex": execution_index,
            "status": status,
            "durationMs": duration_ms,
        });
        if let Some(ename) = error_ename {
            cell["errorEname"] = json!(ename);
        }
        by_source.insert(source_index, (blocks, cell, result.is_error));
    }

    for (source_index, first_index) in duplicates {
        let cell = json!({
            "sourceIndex": source_index,
            "status": "skipped",
            "duplicateOf": first_index,
        });
        let block = ToolContentBlock::text(format!(
            "[{source_index}] status=skipped (doublon de [{first_index}], ignoré — effets de bord non rejoués)"
        ));
        by_source.insert(source_index, (vec![block], cell, false));
    }

    let mut cells_details = Vec::new();
    let mut all_blocks: Vec<ToolContentBlock> = Vec::new();
    for source_index in 1..=total_sources {
        if let Some((blocks, cell, _error)) = by_source.remove(&source_index) {
            cells_details.push(cell);
            all_blocks.extend(blocks);
        }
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
        Arc::new(move |_tool_call_id, params, signal, on_update| {
            let options = options.clone();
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

                let background = match params.get("background") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    Some(other) => {
                        return Err(anyhow::anyhow!(
                            "background must be a boolean, received {other}"
                        ));
                    }
                };
                let wait_for = match params.get("wait_for") {
                    None => Vec::new(),
                    Some(Value::Array(values)) => {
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
                        handles
                    }
                    Some(other) => {
                        return Err(anyhow::anyhow!(
                            "wait_for must be an array of handles, received {other}"
                        ));
                    }
                };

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
                            .wait_for(
                                &wait_for,
                                signal
                                    .as_ref()
                                    .map(|token| KernelAbortSignal::from_token(token.clone())),
                                Duration::from_millis(DEFAULT_WAIT_FOR_TIMEOUT_MS),
                            )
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
                    let prefix = wait_for_prefix(&waited);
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

                // Every synchronous batch (including several copies of the
                // same source) runs inside the ONE shared REPL. Isolated child
                // kernels are only for detached background work: a lone unique
                // cell with duplicates still writes to the parent namespace.
                if !background {
                    let waited = if wait_for.is_empty() {
                        Vec::new()
                    } else {
                        options
                            .jobs
                            .wait_for(
                                &wait_for,
                                signal
                                    .as_ref()
                                    .map(|token| KernelAbortSignal::from_token(token.clone())),
                                Duration::from_millis(DEFAULT_WAIT_FOR_TIMEOUT_MS),
                            )
                            .await
                            .map_err(|error| anyhow::anyhow!(error))?
                            .into_iter()
                            .zip(wait_for)
                            .map(|(outcome, handle)| (handle, outcome))
                            .collect::<Vec<(String, JobOutcome)>>()
                    };
                    return execute_shared_concurrent_cells(
                        &options, unique, duplicates, waited, signal, on_update,
                    )
                    .await;
                }

                execute_isolated_batch(
                    &options, unique, duplicates, background, wait_for, signal, on_update,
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
            "ipython - shared Python REPL; `code[]` runs independent cells concurrently in one namespace; background and wait_for for detached work".to_string(),
        // Several calls from one message are coalesced into one concurrent
        // REPL request by ToolDefinitionBridge::execute_batch.
        execution_mode: None,
        parameters: ipython_tool_schema(),
        prepare_arguments: Some(normalize_ipython_arguments),
        execute,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_accepts_legacy_string_and_object_items() {
        let legacy = normalize_ipython_arguments(json!({"code": "print(1)"}));
        assert_eq!(legacy["code"], json!(["print(1)"]));

        let objects = normalize_ipython_arguments(
            json!({"code": [{"code": "print(1)"}, {"code": "print(2)"}]}),
        );
        assert_eq!(objects["code"], json!(["print(1)", "print(2)"]));

        let plain = normalize_ipython_arguments(json!({"code": ["print(1)"]}));
        assert_eq!(plain["code"], json!(["print(1)"]));

        let invalid = normalize_ipython_arguments(json!({"code": [1]}));
        assert_eq!(invalid["code"], json!([1]));
    }
}
