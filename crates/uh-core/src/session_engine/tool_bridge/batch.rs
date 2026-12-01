//! Merged `ipython` batch execution (extracted from the tool bridge).
//!
//! Several `ipython` calls from one assistant message share one REPL request
//! and run concurrently inside it. The bridge's `execute_batch` delegates here;
//! the helpers below turn the merged engine payload back into one result per
//! original call (per-cell status, timing and details), byte-for-byte the
//! behaviour the inline bridge body had.

use std::sync::Arc;
use std::time::Instant;

use uh_agent::abort::AbortSignal;
use uh_agent::types::{AgentToolResult, ToolResultContent};

use crate::tools::tool_definition::ExecuteFn;
use crate::session_engine::tool_usage_log::{Entry, ToolUsageLog};

fn code_from_params(params: &serde_json::Value) -> String {
    match params.get("code") {
        Some(serde_json::Value::String(code)) => code.clone(),
        Some(serde_json::Value::Array(codes)) => codes
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn split_result_blocks(text: &str) -> Vec<(usize, String)> {
    let mut positions = Vec::new();
    let mut offset = 0usize;
    let mut fence: Option<String> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        if let Some(marker) = &fence {
            // Cell bodies are fenced with a run longer than any backtick run
            // they contain, so only the exact marker closes the block.
            if trimmed == marker {
                fence = None;
            }
            offset += line.len();
            continue;
        }
        if trimmed.len() >= 2 && trimmed.bytes().all(|byte| byte == b'`') {
            fence = Some(trimmed.to_string());
            offset += line.len();
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(stripped) = trimmed.strip_prefix('[') {
            if let Some(end) = stripped.find("] status=") {
                let number = &stripped[..end];
                if !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()) {
                    if let Ok(number) = number.parse::<usize>() {
                        positions.push((number, offset, offset + line.len()));
                    }
                }
            }
        }
        offset += line.len();
    }
    let ends = positions
        .iter()
        .skip(1)
        .map(|(_, start, _)| *start)
        .chain(std::iter::once(text.len()))
        .collect::<Vec<_>>();
    positions
        .into_iter()
        .zip(ends)
        .map(|((number, start, _), end)| (number, text[start..end].trim_end().to_string()))
        .collect()
}

/// Calls sharing one merged engine request: `(background, wait_for)` plus the
/// original position, id and parameters of each call.
type BatchGroup = ((bool, Vec<String>), Vec<(usize, String, serde_json::Value)>);

/// Per-call execution options for the merged ipython request.
fn batch_mode(params: &serde_json::Value) -> (bool, Vec<String>) {
    let background = params
        .get("background")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let wait_for = params
        .get("wait_for")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    (background, wait_for)
}

fn cell_status(details: Option<&serde_json::Value>, source_index: usize) -> Option<String> {
    let cells = details?.get("cells")?.as_array()?;
    cells
        .iter()
        .find(|cell| {
            cell.get("sourceIndex").and_then(serde_json::Value::as_u64) == Some(source_index as u64)
        })?
        .get("status")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

fn cell_duration_ms(details: Option<&serde_json::Value>, source_index: usize) -> Option<u64> {
    let cells = details?.get("cells")?.as_array()?;
    cells
        .iter()
        .find(|cell| {
            cell.get("sourceIndex").and_then(serde_json::Value::as_u64) == Some(source_index as u64)
        })?
        .get("durationMs")
        .and_then(serde_json::Value::as_u64)
}

/// Detached-cell acknowledgements emitted by the background branch.
fn background_ack_lines(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("[bg:") && (line.contains("] started") || line.contains("] queued"))
        })
        .map(str::to_string)
        .collect()
}

/// Build one call's `details` from the merged batch payload.
///
/// The merged payload (and its `cells` array) is shared by every call in the
/// group, so cloning it whole once per call is wasteful. This rebuilds the
/// object in its original key order, cloning only the cells that belong to
/// `local` — byte-for-byte what an in-place `status`/`cells` edit of a full
/// clone produced.
fn per_call_details(
    combined: Option<&serde_json::Value>,
    status: Option<&str>,
    local: usize,
) -> serde_json::Value {
    let Some(base) = combined else {
        return serde_json::Value::Null;
    };
    // Without a per-cell status the payload passes through unchanged.
    let (Some(status), serde_json::Value::Object(map)) = (status, base) else {
        return base.clone();
    };
    let mut rebuilt = serde_json::Map::new();
    for (key, value) in map {
        if key.as_str() == "cells" {
            let mine: Vec<serde_json::Value> = value
                .as_array()
                .map(|cells| {
                    cells
                        .iter()
                        .filter(|cell| {
                            cell.get("sourceIndex").and_then(serde_json::Value::as_u64)
                                == Some(local as u64)
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            // No matching cell: keep the full array, as the in-place edit did.
            let cells = if mine.is_empty() {
                value.clone()
            } else {
                serde_json::Value::Array(mine)
            };
            rebuilt.insert(key.clone(), cells);
        } else {
            rebuilt.insert(key.clone(), value.clone());
        }
    }
    let mut details = serde_json::Value::Object(rebuilt);
    details["status"] = serde_json::json!(status);
    details
}
/// Run one merged batch request and split its payload back into per-call
/// results. `request_seq`/`model` are the batch's shared correlation; `signal`
/// is the loop abort source relayed into the engine request.
pub(super) async fn run_batch(
    execute_fn: ExecuteFn,
    tool_name: String,
    log: Option<Arc<ToolUsageLog>>,
    session_id: String,
    request_seq: u64,
    model: String,
    calls: Vec<(String, serde_json::Value)>,
    signal: AbortSignal,
) -> anyhow::Result<Vec<(String, AgentToolResult)>> {
            let total = calls.len();
            // Calls with different execution modes cannot share one request:
            // `background`/`wait_for` used to be dropped by the merge, so a
            // detached call silently ran in the foreground. Group by mode and
            // pass each group's own options to the engine.
            let mut groups: Vec<BatchGroup> = Vec::new();
            for (index, (id, params)) in calls.into_iter().enumerate() {
                let mode = batch_mode(&params);
                if let Some(group) = groups.iter_mut().find(|(candidate, _)| *candidate == mode) {
                    group.1.push((index, id, params));
                } else {
                    groups.push((mode, vec![(index, id, params)]));
                }
            }
            let mut results: Vec<Option<(String, AgentToolResult)>> =
                (0..total).map(|_| None).collect();
            for ((background, wait_for), group) in groups {
                let codes = group
                    .iter()
                    .map(|(_, _, params)| code_from_params(params))
                    .collect::<Vec<_>>();
                let params = serde_json::json!({
                    "code": codes,
                    "background": background,
                    "wait_for": wait_for,
                });
                tracing::info!(
                    event = "tool_start",
                    tool = %tool_name,
                    session_id = %session_id,
                    request_seq,
                    model = %model,
                );
                let batch_started = Instant::now();
                let abort = crate::tools::tool_definition::AbortSignal::new();
                let settled = crate::tools::tool_definition::AbortSignal::new();
                let _settled_guard = settled.clone().drop_guard();
                let relay_abort = abort.clone();
                let signal = signal.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = signal.aborted() => relay_abort.cancel(),
                        () = settled.cancelled() => {}
                    }
                });
                let combined = match execute_fn("batch", params, Some(abort), None).await {
                    Ok(combined) => combined,
                    Err(error) => {
                        tracing::info!(
                            event = "tool_end",
                            tool = %tool_name,
                            session_id = %session_id,
                            request_seq,
                            model = %model,
                            duration_ms = batch_started.elapsed().as_millis() as u64,
                            ok = false,
                        );
                        // A merged request still stands for every call in it:
                        // log each one as failed with its own id/params.
                        if let Some(log) = &log {
                            let message = format!("{error:#}");
                            for (_, id, params) in group {
                                // No per-cell timing survives a failed merged
                                // request; never present the batch wall time
                                // as if it belonged to each call.
                                log.record(&ToolUsageLog::entry(
                                    Entry {
                                        tool: &tool_name,
                                        session_id: &session_id,
                                        tool_call_id: &id,
                                        params: &params,
                                        duration_ms: 0,
                                        ok: false,
                                        error: Some(&message),
                                        output_excerpt: "",
                                    },
                                ));
                            }
                        }
                        return Err(error);
                    }
                };
                tracing::info!(
                    event = "tool_end",
                    tool = %tool_name,
                    session_id = %session_id,
                    request_seq,
                    model = %model,
                    duration_ms = batch_started.elapsed().as_millis() as u64,
                    ok = !combined.is_error,
                );
                let text = combined
                    .content
                    .iter()
                    .filter_map(crate::tools::tool_definition::ToolContentBlock::as_text)
                    .collect::<Vec<_>>()
                    .join("\n");
                let blocks = split_result_blocks(&text);
                let skipped = blocks
                    .iter()
                    .filter(|(_, body)| body.contains("status=skipped"))
                    .map(|(number, _)| *number)
                    .collect::<Vec<_>>();
                let mut acks = background_ack_lines(&text).into_iter();
                let group_len = group.len();
                for (local_index, (global_index, id, params)) in group.into_iter().enumerate() {
                    let local = local_index + 1;
                    let body = blocks
                        .iter()
                        .find(|(number, _)| *number == local)
                        .map(|(_, body)| body.clone())
                        .or_else(|| {
                            if background && !skipped.contains(&local) {
                                acks.next()
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| {
                            // A single foreground cell is executed directly by
                            // the engine and emits no `[n] status=` block: its
                            // whole output belongs to that one call.
                            if group_len == 1 && blocks.is_empty() {
                                text.trim().to_string()
                            } else {
                                "parallel cell produced no output".to_string()
                            }
                        });
                    // A failed cell must not mark every other call in the
                    // batch as failed: consult this call's own cell status.
                    let status = cell_status(combined.details.as_ref(), local);
                    let is_error = match status.as_deref() {
                        Some("error" | "aborted" | "lost") => true,
                        Some(_) => false,
                        None => combined.is_error || body.contains("status=error"),
                    };
                    let details =
                        per_call_details(combined.details.as_ref(), status.as_deref(), local);
                    if let Some(log) = &log {
                        let error = is_error
                            .then(|| body.lines().next().unwrap_or("tool error").to_string());
                        // The merged request's wall time is not each cell's
                        // duration: use the engine's per-cell timing when it
                        // provides one, and leave it unset otherwise.
                        let duration_ms =
                            cell_duration_ms(combined.details.as_ref(), local).unwrap_or(0);
                        log.record(&ToolUsageLog::entry(
                            Entry {
                                tool: &tool_name,
                                session_id: &session_id,
                                tool_call_id: &id,
                                params: &params,
                                duration_ms,
                                ok: !is_error,
                                error: error.as_deref(),
                                output_excerpt: &body,
                            },
                        ));
                    }
                    let total = body.len() as u64;
                    let body = crate::session_engine::ipython_jobs::truncate_tool_output(
                        &body,
                        None,
                        total,
                    );
                    results[global_index] = Some((
                        id,
                        AgentToolResult {
                            content: vec![ToolResultContent::text(body)],
                            details,
                            terminate: None,
                            is_error,
                        },
                    ));
                }
            }
            Ok(results
                .into_iter()
                .flatten()
                .collect::<Vec<(String, AgentToolResult)>>())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_result_blocks_ignores_status_lines_inside_cell_bodies() {
        // A cell printing `[2] status=` used to split its own block early and
        // lose the rest of its output (reviewer's `spoofed` case).
        let text = "[1] status=ok
```
[2] status=spoofed
```

\
                    [2] status=error
```
boom
```";
        let blocks = split_result_blocks(text);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].0, 1);
        assert!(blocks[0].1.contains("[2] status=spoofed"));
        assert_eq!(blocks[1].0, 2);
        assert!(blocks[1].1.starts_with("[2] status=error"));
    }
}
