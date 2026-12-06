//! Single-cell execution: one kernel request, its typed outcome, and the
//! model-facing result composition.

use std::fmt::Write as _;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use serde_json::json;

use crate::tools::tool_definition::{
    AbortSignal, OnUpdate, ToolContentBlock, ToolExecutionResult, ToolUpdate,
};

use super::output::MAX_OUTPUT_FILE_BYTES;
use super::types::{
    BootstrapProgressHandler, ExecuteResult, ExecuteStatus, IpythonKernelProvisioner,
    IpythonToolOptions, KernelAttachment, KernelExecError, KernelExecuteOptions, StreamFn,
};

/// Mime types the model context accepts as images.
const IMAGE_MIME_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

pub(super) fn image_blocks_from_attachments(
    attachments: &[KernelAttachment],
) -> Vec<ToolContentBlock> {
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
            if error.ename == "SyntaxError" {
                text.push_str(
                    "\n[hint: the cell did not parse. When embedding Rust/Markdown or shell \
                     source inside a Python string literal, escape `\\u` as `\\\\u`, `'''` as \
                     `\\'\\'\\'`, and `\"` inside `bash(\"...\")` as `\\\"` — unescaped, Python \
                     raises SyntaxError and the cell does not run.]",
                );
            }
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

async fn ensure_and_execute(
    provisioner: &dyn IpythonKernelProvisioner,
    report_startup_progress: &BootstrapProgressHandler,
    code: &str,
    signal: Option<AbortSignal>,
    on_stream: StreamFn,
) -> Result<ExecuteResult, KernelExecError> {
    let manager = provisioner
        .ensure(Some(report_startup_progress.clone()), signal.clone())
        .await
        .map_err(KernelExecError::Other)?;
    manager
        .execute(code, KernelExecuteOptions { signal, on_stream })
        .await
}

/// Run one kernel request and return the typed kernel outcome, so callers
/// that need the raw streams do not re-parse the `details` JSON.
pub(super) async fn run_ipython(
    options: &IpythonToolOptions,
    code: &str,
    signal: Option<AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ExecuteResult> {
    let report_startup_progress: BootstrapProgressHandler = {
        let on_update = on_update.clone();
        Arc::new(move |message: &str| {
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
    // The kernel caps each stream at `DEFAULT_MAX_OUTPUT_CHARS`, but that cap
    // is only applied once the cell finishes: a cell that streams a lot before
    // the cap would make the host allocate without bound (one `chunk.to_string()`
    // + `json!` per chunk). Track a running byte budget here and stop
    // forwarding/persisting once the cap is exceeded, emitting a single
    // truncation note instead.
    let streamed_bytes = Arc::new(AtomicU64::new(0));
    let truncation_noted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stream_update: StreamFn = Some(Arc::new(move |chunk: &str, _stream: &'static str| {
        let Some(on_update) = &on_update else { return };
        let cap = MAX_OUTPUT_FILE_BYTES;
        let total = streamed_bytes
            .fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed)
            + chunk.len() as u64;
        if total <= cap {
            on_update(ToolUpdate {
                content: vec![ToolContentBlock::text(chunk.to_string())],
                details: Some(json!({ "status": "ok" })),
            });
        } else if !truncation_noted.swap(true, std::sync::atomic::Ordering::Relaxed) {
            on_update(ToolUpdate {
                content: vec![ToolContentBlock::text(
                    "\n[output truncated — stream exceeded the output cap]",
                )],
                details: Some(json!({ "status": "ok" })),
            });
        }
    }));

    let result = ensure_and_execute(
        options.provisioner.as_ref(),
        &report_startup_progress,
        code,
        signal,
        stream_update,
    )
    .await;

    result.map_err(|err| anyhow::anyhow!("{}", err.message()))
}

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
    let r = run_ipython(options, code, signal, on_update).await?;

    let text = format_execute_text(&r, r.background_output.as_deref());

    let image_blocks = image_blocks_from_attachments(&r.attachments);
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(image_blocks);

    let mut details = json!({
        "status": match r.status {
            ExecuteStatus::Ok => "ok",
            ExecuteStatus::Error => "error",
            ExecuteStatus::Aborted => "aborted",
        },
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
