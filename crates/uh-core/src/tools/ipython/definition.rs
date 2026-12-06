//! The `ipython` tool definition: exact name, schema, and description.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;

use crate::tools::tool_definition::{ToolContentBlock, ToolDefinition, ToolExecutionResult};

use super::batch::{execute_isolated_batch, execute_shared_concurrent_cells};
use super::run::execute_ipython;
use super::schema::{
    ipython_tool_description, ipython_tool_schema, normalize_ipython_arguments,
    validate_wait_for_handle,
};
use super::types::IpythonToolOptions;
use super::wait_for::{resolve_wait_for, wait_for_prefix};

/// The `ipython` tool definition: exact name, schema, and description.
#[must_use]
pub fn create_ipython_tool_definition(_cwd: &str, options: IpythonToolOptions) -> ToolDefinition {
    tracing::debug!(event = "tool_registered", name = "ipython");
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
                    let waited = resolve_wait_for(&options, &wait_for, signal.as_ref()).await?;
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
                    let waited = resolve_wait_for(&options, &wait_for, signal.as_ref()).await?;
                    return execute_shared_concurrent_cells(
                        &options, unique, duplicates, waited, signal, on_update,
                    )
                    .await;
                }

                execute_isolated_batch(&options, unique, duplicates, wait_for, signal, on_update)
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
