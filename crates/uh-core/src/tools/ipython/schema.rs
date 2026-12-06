//! The model-facing tool schema, description, and argument normalization.

use serde_json::{json, Value};

pub(super) fn ipython_tool_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "required": ["code"],
        "properties": {
            "code": {
                "type": "string",
                "description": "The Python source of ONE cell. It runs in the shared, persistent REPL and may use top-level `await`."
            },
            "background": {
                "type": "boolean",
                "default": false,
                "description": "Launch the single cell detached in an isolated child kernel and return a [bg:n] handle immediately (no inline output). Manage it from the REPL with the `bg` object: `await bg.list()`, `await bg.output('bg:n')`, `await bg.join('bg:n')`, `await bg.kill('bg:n')`."
            }
        }
    })
}

pub fn ipython_tool_description() -> &'static str {
    "Run ONE Python cell in the persistent REPL. `code` is a single source string; top-level `await` works. The REPL is shared across calls, so variables, imports and functions you define survive to later turns (and across compaction); values larger than 16 MiB are dropped with a notice. There is no per-cell timeout: an infinite loop hangs the turn until the busy-watchdog SIGKILLs the kernel. For concurrency, either `await asyncio.gather(...)` several `bash()` handles inside one cell, or launch detached work with `background: true` and manage it through the `bg` object (`await bg.list()`, `await bg.output('bg:n')`, `await bg.join('bg:n')`, `await bg.kill('bg:n')`). Filesystem and network side effects are not sandboxed; read a truncated full output with `print(open('<path>', encoding='utf-8').read())`."
}

/// Normalize legacy `{"code": ["..."]}` calls to the single-string form.
///
/// The array form was removed: a one-element array (of a string, or of a
/// `{"code": "..."}` object some models emit) is unwrapped to the string it
/// holds, so saved sessions and scripts keep working after `--continue`. An
/// empty or 2+-element array is left untouched for the executor to reject with
/// a clear error.
pub fn normalize_ipython_arguments(mut args: Value) -> Value {
    if let Some(map) = args.as_object_mut() {
        if let Some(Value::Array(items)) = map.get("code").cloned() {
            if items.len() == 1 {
                let only = items.into_iter().next().expect("len checked");
                let unwrapped = match only {
                    Value::String(code) => Value::String(code),
                    Value::Object(mut object) => match object.remove("code") {
                        Some(Value::String(code)) => Value::String(code),
                        other => {
                            if let Some(code) = other {
                                object.insert("code".to_string(), code);
                            }
                            Value::Array(vec![Value::Object(object)])
                        }
                    },
                    other => Value::Array(vec![other]),
                };
                map.insert("code".to_string(), unwrapped);
            }
        }
    }
    args
}
