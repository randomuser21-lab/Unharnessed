//! The `ipython` tool definition: exact name, schema, and description.

use std::sync::Arc;

use serde_json::Value;

use crate::tools::tool_definition::ToolDefinition;

use super::batch::execute_background_cell;
use super::run::execute_ipython;
use super::schema::{ipython_tool_description, ipython_tool_schema, normalize_ipython_arguments};
use super::types::IpythonToolOptions;

/// Describe a non-string `code` value for the single-cell rejection message.
fn describe_code(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => format!("an array of {} cell(s)", items.len()),
        Some(other) => format!("{other}"),
        None => "nothing".to_string(),
    }
}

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
                let code = params.get("code").and_then(Value::as_str).ok_or_else(|| {
                    anyhow::anyhow!(
                        "ipython `code` must be a single Python source string; the parallel \
                         array form was removed (received {}). Run one cell per call, or use \
                         `background: true` plus the `bg` manager for detached work.",
                        describe_code(params.get("code"))
                    )
                })?;

                let background = match params.get("background") {
                    None => false,
                    Some(Value::Bool(value)) => *value,
                    Some(other) => {
                        return Err(anyhow::anyhow!(
                            "background must be a boolean, received {other}"
                        ));
                    }
                };

                if background {
                    return execute_background_cell(&options, code, signal, on_update).await;
                }
                let result = execute_ipython(&options, code, signal, on_update).await?;
                Ok(result)
            })
        })
    };
    ToolDefinition {
        name: "ipython".to_string(),
        label: "ipython".to_string(),
        description: ipython_tool_description().to_string(),
        prompt_snippet:
            "ipython - shared Python REPL; `code` is ONE cell; `background: true` detaches it and the `bg` object manages the handle"
                .to_string(),
        // Several calls from one message are coalesced into one concurrent
        // REPL request by ToolDefinitionBridge::execute_batch.
        execution_mode: None,
        parameters: ipython_tool_schema(),
        prepare_arguments: Some(normalize_ipython_arguments),
        execute,
    }
}
