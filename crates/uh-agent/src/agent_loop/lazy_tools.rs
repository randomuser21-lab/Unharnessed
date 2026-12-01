//! Lazy tool schemas + `search_tools` (slice B2).
//!
//! Inlining every tool's full JSON Schema into each request is the dominant
//! per-request token cost once a session wires MCP servers: a single tool
//! schema runs ~129-356 tokens, and one server can expose dozens of tools.
//! Most of those schemas are never exercised in a given turn, yet they are
//! re-sent (and re-cached) on every call.
//!
//! This module keeps the full specs in a registry the loop already holds but
//! presents the model with cheap *stubs*: each stub exposes only its `name`, a
//! truncated description preview, and a minimal placeholder schema. A single
//! `search_tools(query)` tool lets the model find the tools it needs; a search
//! hit carries the matching tools' name + truncated description + full
//! parameters, and marks them *loaded* so the corresponding stub upgrades to
//! its full schema from then on. The expensive schemas therefore stay out of
//! the prompt until the model asks for them, and the cached prefix (system
//! prompt + early turns) stops changing shape with the tool set — cache reads
//! drop to ~0.1x of the eager cost.
//!
//! The registry is built from the same `Arc<dyn AgentTool>` values the loop
//! dispatches, so a stub's `execute` delegates to the real tool unchanged;
//! laziness only defers *schema* disclosure, never behaviour.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use crate::abort::AbortSignal;
use crate::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};

/// Registry name of the search tool.
pub const SEARCH_TOOLS_TOOL_NAME: &str = "search_tools";

/// Max characters of a tool description shown in a stub or a search hit.
pub const DESCRIPTION_PREVIEW_CHARS: usize = 200;

/// Default cap on how many tools one `search_tools` call returns.
pub const DEFAULT_SEARCH_LIMIT: usize = 8;

/// Rough chars-per-token ratio used only for the evidence estimate.
const CHARS_PER_TOKEN: usize = 4;

/// One tool's full definition as the registry stores it: everything the model
/// would otherwise see eagerly, plus the live tool the stub delegates to.
pub struct LoadedTool {
    /// Registry name (matches `AgentTool::name`).
    pub name: String,
    /// Full, untruncated description.
    pub description: String,
    /// Full JSON Schema for the tool parameters.
    pub parameters: serde_json::Value,
    /// The real tool; a stub's `execute` forwards to this.
    tool: Arc<dyn AgentTool>,
}

/// A single `search_tools` result: enough for the model to recognise the tool
/// and (once it decides to use it) to call it with the right arguments.
#[derive(Debug, Clone)]
pub struct SearchHit {
    /// Tool name.
    pub name: String,
    /// Truncated description preview.
    pub description: String,
    /// Full JSON Schema for the tool parameters.
    pub parameters: serde_json::Value,
}

/// Truncate `text` to at most `max` characters on a UTF-8 boundary, appending
/// an ellipsis when it was cut. `max == 0` yields just the ellipsis when the
/// text is non-empty.
#[must_use]
pub fn truncate_description(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('\u{2026}');
    out
}

/// Rough token estimate (~`CHARS_PER_TOKEN` chars/token). Evidence only — the
/// lazy path never branches on it.
#[must_use]
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(CHARS_PER_TOKEN)
}

/// The placeholder schema a stub exposes until the tool is loaded. Valid but
/// empty: it advertises no parameters, which is the whole point — the model
/// must `search_tools` to learn them.
#[must_use]
pub fn placeholder_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {},
    })
}

/// Shared registry of full tool specs behind the lazy stubs.
///
/// `loaded` is shared with every stub and the search tool, so a search that
/// touches a tool upgrades its stub's schema for the rest of the session.
pub struct LazyToolRegistry {
    tools: Vec<Arc<LoadedTool>>,
    loaded: Arc<Mutex<HashSet<String>>>,
}

impl LazyToolRegistry {
    /// Build a registry from the live tools, capturing each one's name,
    /// description and full parameters.
    #[must_use]
    pub fn from_tools(tools: Vec<Arc<dyn AgentTool>>) -> Self {
        let tools = tools
            .into_iter()
            .map(|tool| {
                Arc::new(LoadedTool {
                    name: tool.name().to_string(),
                    description: tool.description().to_string(),
                    parameters: tool.parameters().clone(),
                    tool,
                })
            })
            .collect();
        Self {
            tools,
            loaded: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Number of tools behind the registry.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Whether the registry holds no tools.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// Whether `name` has been loaded (its stub exposes the full schema).
    #[must_use]
    pub fn is_loaded(&self, name: &str) -> bool {
        lock(&self.loaded).contains(name)
    }

    /// Ranked search over the registry. Name matches sort before
    /// description-only matches; ties keep registry order. At most `limit`
    /// hits are returned, and every returned tool is marked loaded.
    #[must_use]
    pub fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        let needle = query.trim().to_lowercase();
        let mut hits: Vec<(usize, bool, &Arc<LoadedTool>)> = self
            .tools
            .iter()
            .enumerate()
            .filter_map(|(index, tool)| {
                let name_hit = !needle.is_empty() && tool.name.to_lowercase().contains(&needle);
                let desc_hit = tool.description.to_lowercase().contains(&needle);
                if needle.is_empty() || name_hit || desc_hit {
                    Some((index, name_hit, tool))
                } else {
                    None
                }
            })
            .collect();
        // Name hits first, then registry order within each group.
        hits.sort_by_key(|(index, name_hit, _)| (!*name_hit, *index));

        let mut loaded = lock(&self.loaded);
        hits.into_iter()
            .take(limit)
            .map(|(_, _, tool)| {
                loaded.insert(tool.name.clone());
                SearchHit {
                    name: tool.name.clone(),
                    description: truncate_description(
                        &tool.description,
                        DESCRIPTION_PREVIEW_CHARS,
                    ),
                    parameters: tool.parameters.clone(),
                }
            })
            .collect()
    }

    /// The model-facing tools: one lazy stub per registered tool followed by
    /// the `search_tools` tool. The stubs share this registry's `loaded` set,
    /// so a search upgrades them in place.
    #[must_use]
    pub fn stub_tools(&self) -> Vec<Arc<dyn AgentTool>> {
        let mut out: Vec<Arc<dyn AgentTool>> = self
            .tools
            .iter()
            .map(|tool| {
                Arc::new(LazyToolStub {
                    name: tool.name.clone(),
                    description: truncate_description(
                        &tool.description,
                        DESCRIPTION_PREVIEW_CHARS,
                    ),
                    full_parameters: tool.parameters.clone(),
                    placeholder: placeholder_schema(),
                    tool: Arc::clone(&tool.tool),
                    loaded: Arc::clone(&self.loaded),
                }) as Arc<dyn AgentTool>
            })
            .collect();
        out.push(Arc::new(SearchToolsTool {
            tools: self.tools.clone(),
            loaded: Arc::clone(&self.loaded),
            parameters: search_parameters(),
        }));
        out
    }
}

/// Recover the mutex guard, ignoring poisoning (the data is never left in a
/// broken state by this module).
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A cheap stand-in for one real tool: name + truncated description + a
/// placeholder schema until a search loads it, then the full schema. Execution
/// always delegates to the real tool.
struct LazyToolStub {
    name: String,
    description: String,
    full_parameters: serde_json::Value,
    placeholder: serde_json::Value,
    tool: Arc<dyn AgentTool>,
    loaded: Arc<Mutex<HashSet<String>>>,
}

impl AgentTool for LazyToolStub {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> &serde_json::Value {
        if lock(&self.loaded).contains(&self.name) {
            &self.full_parameters
        } else {
            &self.placeholder
        }
    }

    fn label(&self) -> &str {
        self.tool.label()
    }

    fn execution_mode(&self) -> Option<crate::types::ToolExecutionMode> {
        self.tool.execution_mode()
    }

    fn supports_batch(&self) -> bool {
        self.tool.supports_batch()
    }

    fn execute(
        self: Arc<Self>,
        tool_call_id: String,
        params: serde_json::Value,
        signal: AbortSignal,
        on_update: AgentToolUpdateCallback,
    ) -> crate::BoxFut<'static, anyhow::Result<AgentToolResult>> {
        self.tool.clone().execute(tool_call_id, params, signal, on_update)
    }

    fn execute_batch(
        self: Arc<Self>,
        calls: Vec<(String, serde_json::Value)>,
        signal: AbortSignal,
        on_update: AgentToolUpdateCallback,
    ) -> crate::BoxFut<'static, anyhow::Result<Vec<(String, AgentToolResult)>>> {
        self.tool.clone().execute_batch(calls, signal, on_update)
    }
}

/// The `search_tools` tool: returns matching tools' name + truncated
/// description + full parameters, and marks them loaded.
pub struct SearchToolsTool {
    tools: Vec<Arc<LoadedTool>>,
    loaded: Arc<Mutex<HashSet<String>>>,
    parameters: serde_json::Value,
}

impl AgentTool for SearchToolsTool {
    fn name(&self) -> &str {
        SEARCH_TOOLS_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Find tools by name or purpose and load their full parameter schemas. \
         Call this before using any tool whose schema you have not seen: pass a \
         `query` (a word from the tool's name or what it does; empty lists the \
         first tools). Returns each match's name, a short description, and its \
         full JSON Schema. Only the returned tools are loaded — the rest stay \
         lazy."
    }

    fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }

    fn execute(
        self: Arc<Self>,
        _tool_call_id: String,
        params: serde_json::Value,
        _signal: AbortSignal,
        _on_update: AgentToolUpdateCallback,
    ) -> crate::BoxFut<'static, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let query = params
                .get("query")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let limit = params
                .get("limit")
                .and_then(serde_json::Value::as_u64)
                .map_or(DEFAULT_SEARCH_LIMIT, |n| {
                    usize::try_from(n).unwrap_or(DEFAULT_SEARCH_LIMIT)
                });

            // Search through a throwaway registry view sharing the same loaded
            // set, so the matched tools are marked loaded for the live stubs.
            let registry = LazyToolRegistry {
                tools: self.tools.clone(),
                loaded: Arc::clone(&self.loaded),
            };
            let hits = registry.search(query, limit);
            let body = render_hits(&hits);
            Ok(AgentToolResult::text(body))
        })
    }
}

/// Render search hits as a compact, model-readable block.
fn render_hits(hits: &[SearchHit]) -> String {
    if hits.is_empty() {
        return "No matching tools. Try a broader query.".to_string();
    }
    let mut out = String::new();
    for hit in hits {
        out.push_str("- ");
        out.push_str(&hit.name);
        out.push_str(": ");
        out.push_str(&hit.description);
        out.push('\n');
        out.push_str("  schema: ");
        out.push_str(&serde_json::to_string(&hit.parameters).unwrap_or_default());
        out.push('\n');
    }
    out
}

/// JSON Schema for the `search_tools` parameters.
fn search_parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "A word from the tool's name or what it does. Empty lists the first tools."
            },
            "limit": {
                "type": "integer",
                "description": "Max matches to return (default 8)."
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeTool {
        name: String,
        description: String,
        parameters: serde_json::Value,
    }

    impl AgentTool for FakeTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            &self.description
        }
        fn parameters(&self) -> &serde_json::Value {
            &self.parameters
        }
        fn execute(
            self: Arc<Self>,
            _id: String,
            _p: serde_json::Value,
            _s: AbortSignal,
            _u: AgentToolUpdateCallback,
        ) -> crate::BoxFut<'static, anyhow::Result<AgentToolResult>> {
            Box::pin(async { Ok(AgentToolResult::text("ok")) })
        }
    }

    fn tool(name: &str, desc: &str) -> Arc<dyn AgentTool> {
        Arc::new(FakeTool {
            name: name.to_string(),
            description: desc.to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "x": { "type": "string" } },
                "required": ["x"],
            }),
        })
    }

    #[test]
    fn truncate_respects_char_boundary_and_ellipsis() {
        assert_eq!(truncate_description("hello", 10), "hello");
        let long = "a\u{00e9}b\u{00e9}c"; // 5 chars, multibyte
        let cut = truncate_description(long, 2);
        assert_eq!(cut, "a\u{00e9}\u{2026}");
        assert!(cut.is_char_boundary(cut.len()));
        assert_eq!(truncate_description("abc", 0), "\u{2026}");
    }

    #[test]
    fn estimate_tokens_rounds_up() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
    }

    #[test]
    fn stub_hides_schema_until_searched() {
        let registry = LazyToolRegistry::from_tools(vec![tool("read_file", "Read a file from disk")]);
        let stubs = registry.stub_tools();
        let stub = &stubs[0];
        assert_eq!(stub.name(), "read_file");
        // Placeholder schema exposes no properties before loading.
        assert!(stub.parameters()["properties"].as_object().unwrap().is_empty());
        assert!(!registry.is_loaded("read_file"));

        // A search loads it and upgrades the stub's schema in place.
        let hits = registry.search("read", 8);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "read_file");
        assert!(registry.is_loaded("read_file"));
        assert_eq!(stub.parameters()["required"], serde_json::json!(["x"]));
    }

    #[test]
    fn search_ranks_name_hits_before_description_hits() {
        let registry = LazyToolRegistry::from_tools(vec![
            tool("grep", "Search file contents"),
            tool("run_tests", "Run the grep-like test suite"),
        ]);
        let hits = registry.search("grep", 8);
        assert_eq!(hits[0].name, "grep");
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn empty_query_lists_all_up_to_limit() {
        let registry = LazyToolRegistry::from_tools(vec![
            tool("a", "first"),
            tool("b", "second"),
            tool("c", "third"),
        ]);
        assert_eq!(registry.search("", 2).len(), 2);
        assert_eq!(registry.search("", 8).len(), 3);
    }

    #[test]
    fn stub_tools_appends_search_tool() {
        let registry = LazyToolRegistry::from_tools(vec![tool("a", "first")]);
        let stubs = registry.stub_tools();
        assert_eq!(stubs.len(), 2);
        assert_eq!(stubs[1].name(), SEARCH_TOOLS_TOOL_NAME);
    }
}
