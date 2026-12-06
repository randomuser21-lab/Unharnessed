//! The model-facing tool schema, description, and argument normalization.

use serde_json::{json, Value};

pub(super) fn ipython_tool_schema() -> serde_json::Value {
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
    "Run Python cells. `code` is an array; order is preserved. PREFER PARALLEL for independent cells: two or more cells run concurrently as asyncio tasks in the SAME persistent REPL, so they share variables and bash handles; unrelated reads, searches, builds or checks finish together. NEVER read a variable another cell creates in the same batch: tasks start concurrently, so the write may not have happened yet. For dependent work use ONE cell with `await asyncio.gather(...)` on the bash handles, or a separate follow-up call. A single cell runs normally in the REPL. Exact duplicate sources run once (their side effects are not replayed). `background: true` detaches cells into isolated kernels and returns [bg:n] handles immediately; their output arrives later in [ipython-done] notices. `wait_for: [\"bg:n\"]` waits for such handles first, prepends their output, then runs `code`. After `await handle`, `result.output` works with or without parentheses and `result.ok` says if it succeeded. Filesystem and network side effects are not sandboxed; read a truncated full output with your ipython tool: print(open('<path>', encoding='utf-8').read()). A synchronous cell has NO per-cell timeout: an infinite loop hangs the turn until the busy-watchdog SIGKILLs the kernel, and only if another cell is queued to trigger the reuse wait."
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

pub(super) fn validate_wait_for_handle(value: &Value) -> anyhow::Result<String> {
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
