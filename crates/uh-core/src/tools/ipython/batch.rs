//! Batch execution: many cells in the one persistent kernel, or a fan-out
//! into isolated child kernels.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::session_engine::ipython_jobs::{JobOutcome, JobState};
use crate::tools::tool_definition::{OnUpdate, ToolContentBlock, ToolExecutionResult, ToolUpdate};

use super::output::{append_bounded, append_final, private_file};
use super::run::{execute_ipython, image_blocks_from_attachments, run_ipython};
use super::text::fence_for;
use super::types::{ExecuteStatus, IpythonToolOptions};
use super::wait_for::{resolve_wait_for, wait_for_prefix};

/// Run independent cells concurrently inside the ONE persistent kernel.
///
/// The cells are wrapped into a single request that starts each source as an
/// asyncio task in the shared `__main__` namespace. A context-local stdout
/// proxy attributes every chunk to its cell, so the model sees separate
/// `[n]` blocks without losing shared state. CPU-bound cells still contend on
/// the GIL; I/O and `bash()` handles genuinely overlap.
pub(super) async fn execute_shared_concurrent_cells(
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

    let mut result = run_ipython(options, &wrapper, signal, on_update).await?;
    let prefix = format!("{token} ");
    let mut outcomes: HashMap<usize, (String, String, u64)> = HashMap::new();
    // Raw fd writes (os.write, C extensions, inherited subprocess handles)
    // never carry a cell token. Surface them instead of silently dropping
    // them, like the single-cell path does with `[background output ...]`.
    let mut unattributed = String::new();
    for line in result.stdout.lines() {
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
    // The whole batch stdout has been split into per-cell bodies above;
    // release it now so it is not held alongside the assembled text.
    drop(std::mem::take(&mut result.stdout));
    if !result.stderr.is_empty() {
        unattributed.push_str(&result.stderr);
        if !result.stderr.ends_with('\n') {
            unattributed.push('\n');
        }
    }
    if let Some(background) = &result.background_output {
        unattributed.push_str(background);
        if !background.ends_with('\n') {
            unattributed.push('\n');
        }
    }

    let total_sources = unique_cells.len() + duplicates.len();
    let mut duplicate_of: HashMap<usize, usize> = duplicates.into_iter().collect();
    let prefix_text = wait_for_prefix(&waited);

    let mut cells_details = Vec::new();
    let mut any_error = false;
    // The Python wrapper enumerates unique cells only, so `outcomes` is keyed
    // 0..unique_cells.len(); duplicates must not consume an index.
    let mut unique_index = 0usize;
    // Assemble the final text in one buffer: each piece (the wait prefix, one
    // block per cell, the unattributed tail) is appended once and separated by
    // a blank line. This avoids keeping a `blocks` Vec plus a joined `body_text`
    // alive at the same time as the per-cell bodies and the final string.
    let mut text = prefix_text;
    for index in 0..total_sources {
        let source_index = index + 1;
        let block = if let Some(first) = duplicate_of.remove(&source_index) {
            cells_details.push(json!({
                "sourceIndex": source_index,
                "status": "skipped",
                "duplicateOf": first,
            }));
            format!(
                "[{source_index}] status=skipped (doublon de [{first}], ignoré — effets de bord non rejoués)"
            )
        } else {
            let (status, body, duration_ms) = outcomes.remove(&unique_index).unwrap_or_else(|| {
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
            cells_details.push(json!({
                "sourceIndex": source_index,
                "executionIndex": unique_index,
                "status": status,
                "durationMs": duration_ms,
            }));
            unique_index += 1;
            block
        };
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&block);
    }
    any_error |= result.status == ExecuteStatus::Error || result.status == ExecuteStatus::Aborted;

    if !unattributed.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("[background output (unattributed)]\n");
        text.push_str(&unattributed);
    }
    let mut content = vec![ToolContentBlock::text(text)];
    content.extend(image_blocks_from_attachments(&result.attachments));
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
pub(super) async fn execute_isolated_batch(
    options: &IpythonToolOptions,
    unique_cells: Vec<(usize, String)>,
    duplicates: Vec<(usize, usize)>,
    wait_handles: Vec<String>,
    signal: Option<crate::tools::tool_definition::AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    // Resolve the barrier ONCE, before any child starts (see `resolve_wait_for`).
    let waited = resolve_wait_for(options, &wait_handles, signal.as_ref()).await?;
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
    // Seed the session-wide output byte counter once from any files a previous
    // batch left in this session's output dir; per-chunk appends then bump this
    // running total instead of re-scanning the whole directory every chunk.
    let session_used = Arc::new(AtomicU64::new(std::fs::read_dir(&output_root).map_or(
        0,
        |entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| std::fs::metadata(entry.path()).map_or(0, |m| m.len()))
                .sum()
        },
    )));
    let semaphore = Arc::clone(&options.jobs.semaphore);
    let total_sources = cells.len() + duplicates.len();
    let mut ack_lines: HashMap<usize, String> = HashMap::new();
    for (execution_index, source_index, code, dir) in cells {
        let jobs = Arc::clone(&options.jobs);
        let handle = options.jobs.next_handle();
        let cancel = tokio_util::sync::CancellationToken::new();
        let output_path = output_root.join(format!("bg-{}.out", handle.trim_start_matches("bg:")));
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

        // A fresh output file starts at zero bytes; the session counter is
        // shared across every cell's stream so the session cap still holds.
        let file_len = AtomicU64::new(0);
        let session_used = Arc::clone(&session_used);
        // The stream closure below captures `session_used`; keep an
        // independent clone for the spawned task's `append_final` flush.
        let session_used_task = Arc::clone(&session_used);
        // Open the output file once, owner-only, and reuse the handle for
        // every streamed chunk instead of paying an `open`+`chmod` pair per
        // chunk (~14 us each). `append_final` re-opens by path afterwards to
        // tighten perms and flush the trailing bytes.
        let stream_file = Arc::new(std::sync::Mutex::new(private_file(&output_path).ok()));
        // Keep an independent clone of the stream file handle outside the
        // stream closure: the closure's clone may outlive the cell (held by
        // the job registry for later progress updates), which would keep the
        // bg .out fd open until the TempDir drops. The spawned task clears
        // this clone right after `append_final` so the fd closes promptly.
        let stream_file_task = Arc::clone(&stream_file);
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
            if text.is_empty() {
                return;
            }
            let mut guard = stream_file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(file) = guard.as_mut() {
                let _ = append_bounded(file, text.as_bytes(), &file_len, &session_used);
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
                        .into_iter()
                        .filter_map(|block| match block {
                            ToolContentBlock::Text { text } => Some(text),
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
                    append_final(
                        &output_path_for_task,
                        final_text.as_bytes(),
                        &session_used_task,
                    );
                    // The stream closure's clone of the file handle can be
                    // kept alive by the job registry after this cell ends;
                    // drop ours (and the shared `File`) now so the bg .out
                    // descriptor is released at completion, not at TempDir
                    // drop. `append_final` already re-tightened by path.
                    stream_file_task
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    let full = std::fs::read_to_string(&output_path_for_task)
                        .unwrap_or_else(|_| text.clone());
                    let summary = crate::session_engine::ipython_jobs::truncate_tool_output(
                        &full,
                        Some(&output_path_for_task),
                        full.len() as u64,
                    );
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
    Ok(ToolExecutionResult {
        content: vec![ToolContentBlock::text(text)],
        details: Some(json!({ "status": "ok" })),
        is_error: false,
    })
}
