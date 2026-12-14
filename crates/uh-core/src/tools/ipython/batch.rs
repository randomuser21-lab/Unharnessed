//! Detached background execution: one cell in an isolated child kernel.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::session_engine::ipython_jobs::{JobOutcome, JobState};
use crate::tools::tool_definition::{OnUpdate, ToolContentBlock, ToolExecutionResult, ToolUpdate};

use super::output::{append_bounded, append_final, private_file};
use super::run::execute_ipython;
use super::types::IpythonToolOptions;

/// Per-cell wall-clock deadline for a detached background cell. A cell that
/// never yields (an infinite loop) must not hold its permit, tempdir and
/// child kernel forever: past this bound the cell is aborted like a
/// teardown-cancelled one.
const BACKGROUND_CELL_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// Validate the session id that scopes output files (`{base}/{session_id}`).
/// The field is documented sanitized, but it is a plain `pub String`: a
/// value containing `/`, `\\`, `.`/`..` segments or control characters
/// would traverse out of the output root (and `restrict_dir` would then
/// chmod the traversed directories). Refuse anything that is not a single
/// path component of `[A-Za-z0-9._-]`.
fn validate_session_id(session_id: &str) -> anyhow::Result<()> {
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        anyhow::bail!("invalid ipython session id");
    }
    Ok(())
}

/// Launch ONE cell detached in an isolated child kernel.
///
/// The parent namespace is captured strictly once and the child is seeded from
/// that copy; the shared permit bounds how many kernels are alive at a time.
/// Returns the `[bg:n] started` acknowledgement immediately; the cell's output
/// is captured to a session-scoped `.out` file and the agent collects it from
/// the REPL with the `bg` manager (`await bg.output`/`await bg.join`).
pub(super) async fn execute_background_cell(
    options: &IpythonToolOptions,
    code: &str,
    signal: Option<crate::tools::tool_definition::AbortSignal>,
    on_update: Option<OnUpdate>,
) -> anyhow::Result<ToolExecutionResult> {
    validate_session_id(&options.session_id)?;
    // Bound the work BEFORE allocating any: a permit is taken up front
    // (refusing, not queueing without bound) so saturated parallelism can
    // never pile up unbounded tempdirs / seed copies / spawned children
    // waiting on the semaphore inside the task. The permit moves into the
    // spawned task and frees when the cell settles.
    let permit = Arc::clone(&options.jobs.semaphore)
        .try_acquire_owned()
        .map_err(|_| {
            anyhow::anyhow!(
                "too many background cells running; wait for one to finish (bg list/join) and retry"
            )
        })?;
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

    let dir = temp.path().join("cell-0");
    std::fs::create_dir_all(&dir)
        .map_err(|error| anyhow::anyhow!("cannot create cell dir: {error}"))?;
    for name in ["kernel-state.dill", "kernel-state.json"] {
        let from = seed.join(name);
        if from.exists() {
            std::fs::copy(&from, dir.join(name))
                .map_err(|error| anyhow::anyhow!("cannot seed cell namespace: {error}"))?;
        }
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
    // background cell left in this session's output dir; per-chunk appends then
    // bump this running total instead of re-scanning the whole directory.
    let session_used = Arc::new(AtomicU64::new(std::fs::read_dir(&output_root).map_or(
        0,
        |entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| std::fs::metadata(entry.path()).map_or(0, |m| m.len()))
                .sum()
        },
    )));

    let jobs = Arc::clone(&options.jobs);
    let handle = options.jobs.next_handle();
    let cancel = tokio_util::sync::CancellationToken::new();
    let output_path = output_root.join(format!("bg-{}.out", handle.trim_start_matches("bg:")));
    let provisioner = options
        .provisioner
        .spawn_child(format!("{}-bg-0", options.session_id), dir);
    let child_session = options.session_id.clone();
    options.jobs.register(
        &handle,
        0,
        cancel.clone(),
        Arc::clone(&provisioner),
        Some(output_path.clone()),
    );

    // A fresh output file starts at zero bytes; the session counter is
    // shared across every cell's stream so the session cap still holds.
    let file_len = AtomicU64::new(0);
    let session_used_stream = Arc::clone(&session_used);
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
            let _ = append_bounded(file, text.as_bytes(), &file_len, &session_used_stream);
        }
    }) as OnUpdate;

    let jobs_task = Arc::clone(&jobs);
    let handle_task = handle.clone();
    let temp = Arc::clone(&temp);
    let on_update = on_update.clone();
    let output_path_for_task = output_path;
    let code = code.to_string();
    let task = tokio::spawn(async move {
        // The permit was acquired before any allocation (see entry) and is
        // held for the cell's whole life; dropping it at settle frees the slot.
        let _permit = permit;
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
            () = tokio::time::sleep(BACKGROUND_CELL_DEADLINE) => Err(anyhow::anyhow!(
                "background cell deadline exceeded ({BACKGROUND_CELL_DEADLINE:?})"
            )),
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
                let full =
                    std::fs::read_to_string(&output_path_for_task).unwrap_or_else(|_| text.clone());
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
        drop(_permit);
        // The job is settled: reap its child kernel and detach the
        // task handle instead of keeping the process resident until
        // session teardown.
        jobs_task.reap(&handle_task).await;
        drop(temp);
    });
    options.jobs.set_task(&handle, task);

    let text = format!("[{handle}] started");
    Ok(ToolExecutionResult {
        content: vec![ToolContentBlock::text(text)],
        details: Some(json!({ "status": "ok" })),
        is_error: false,
    })
}
