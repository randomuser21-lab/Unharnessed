//! The model-facing tool definitions for agent-driven dynamic compaction:
//! `compress` (fold consumed ranges into a summary the model writes) and
//! `acp_status` (context usage + compressible ranges). The descriptions are
//! verbatim from the billion-context ACP tool surface; the executors are wired
//! by the session engine's `AcpToolDefinitionBridge` over an `AcpRuntime`.
//!
//! Agent-driven compaction + nudge adapted from billion-context
//! (<https://github.com/ranxianglei/billion-context>, MIT).

use std::sync::Arc;

use super::tool_definition::{ExecuteFn, ToolDefinition};
// The descriptions are the same text the system prompt carries: one home
// (`prompts::compress_tools`) so the tool surface cannot contradict the prompt.
pub use crate::prompts::compress_tools::{
    ACP_STATUS_DESCRIPTION, COMPRESS_DESCRIPTION, DECOMPRESS_DESCRIPTION,
    SEARCH_CONTEXT_DESCRIPTION,
};

/// The `compress` parameters schema: a single open object with one string
/// `content` (the advertised line form).
fn compress_parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "content": {
                "type": "string",
                "description": "ONE plain string holding ALL ranges — each block starts with its 'm00150–m00220 optional topic' header line followed by that block's summary markdown. Batch multiple ranges into ONE call — do not split into one call per range."
            }
        }
    })
}

/// A no-op executor placeholder: the real executors are installed by the
/// `AcpToolDefinitionBridge`, which dispatches on the tool name. Reaching this
/// means a definition was bridged without a runtime — a wiring bug.
fn unreachable_executor() -> ExecuteFn {
    Arc::new(|_id, _params, _signal, _on_update| {
        Box::pin(async move { anyhow::bail!("acp tool executed without an AcpRuntime bridge") })
    })
}

/// Build the `compress` tool definition (model-facing contract only).
#[must_use]
pub fn compress_definition() -> ToolDefinition {
    ToolDefinition {
        name: "compress".to_string(),
        label: "Compress".to_string(),
        description: COMPRESS_DESCRIPTION.to_string(),
        prompt_snippet: String::new(),
        parameters: compress_parameters(),
        execution_mode: None,
        prepare_arguments: None,
        execute: unreachable_executor(),
    }
}

/// Build the `acp_status` tool definition (model-facing contract only).
#[must_use]
pub fn acp_status_definition() -> ToolDefinition {
    ToolDefinition {
        name: "acp_status".to_string(),
        label: "ACP Status".to_string(),
        description: ACP_STATUS_DESCRIPTION.to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({ "type": "object", "properties": {} }),
        execution_mode: None,
        prepare_arguments: None,
        execute: unreachable_executor(),
    }
}

/// Build the `search_context` tool definition (model-facing contract only).
#[must_use]
pub fn search_context_definition() -> ToolDefinition {
    ToolDefinition {
        name: "search_context".to_string(),
        label: "Search Context".to_string(),
        description: SEARCH_CONTEXT_DESCRIPTION.to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query" },
                "limit": { "type": "number", "description": "Max results (default 5)" }
            },
            "required": ["query"]
        }),
        execution_mode: None,
        prepare_arguments: None,
        execute: unreachable_executor(),
    }
}

/// Build the `decompress` tool definition (model-facing contract only).
#[must_use]
pub fn decompress_definition() -> ToolDefinition {
    ToolDefinition {
        name: "decompress".to_string(),
        label: "Decompress".to_string(),
        description: DECOMPRESS_DESCRIPTION.to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "blockId": { "type": "string", "description": "Block ID to decompress (e.g. b5)" },
                "toFile": { "type": "string", "description": "Optional: write content to file instead of context" },
                "full": { "type": "boolean", "description": "Restore all the way to original messages" }
            },
            "required": ["blockId"]
        }),
        execution_mode: None,
        prepare_arguments: None,
        execute: unreachable_executor(),
    }
}

/// The ACP tool definitions the engine registers when agent-driven compaction
/// is on: `compress` and `acp_status`.
#[must_use]
pub fn create_acp_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        compress_definition(),
        acp_status_definition(),
        search_context_definition(),
        decompress_definition(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_carry_the_advertised_contract() {
        let defs = create_acp_tool_definitions();
        assert_eq!(defs.len(), 4);
        assert_eq!(defs[0].name, "compress");
        assert_eq!(defs[1].name, "acp_status");
        assert_eq!(defs[2].name, "search_context");
        assert_eq!(defs[3].name, "decompress");
        assert!(defs[0].description.contains("ONE plain string"));
        assert_eq!(
            defs[0].parameters["properties"]["content"]["type"],
            "string"
        );
        assert_eq!(defs[1].parameters["type"], "object");
        // search_context requires a query; limit is optional.
        assert_eq!(defs[2].parameters["required"][0], "query");
        assert_eq!(defs[2].parameters["properties"]["query"]["type"], "string");
        // decompress requires a blockId; toFile/full are optional.
        assert_eq!(defs[3].parameters["required"][0], "blockId");
        assert_eq!(
            defs[3].parameters["properties"]["blockId"]["type"],
            "string"
        );
    }
}
