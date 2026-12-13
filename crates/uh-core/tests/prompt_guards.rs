// The Tier-C/D ruling (fleet-uniform, 2026-09-28) - this target's own
// crate root: the same bounded-boundary disposition as src/lib.rs
// (large_futures/too_many_lines/the cast family; details there).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! Prompt guard tests (the prompt linters):
//!
//! 1. **Cache safety**: the static layer files never contain dynamic
//!    (session-specific) content, and the assembled prompt's cached prefix is
//!    byte-identical across sessions with different dynamic tails.
//! 2. **Tool surface**: every programmatic tool on the real registered
//!    surface — kernel-bound names from the bootstrap code, host-request
//!    handlers registered by the session engine, and the bundled Python
//!    skills' public functions — is documented, either in the core layer
//!    or in its bundled skill's SKILL.md (the skills inventory points the
//!    model there), and the core layer documents nothing phantom. Adding a
//!    tool without documenting it fails here.

use std::collections::BTreeSet;
use std::path::Path;

use uh_core::prompts::compress_tools;
use uh_core::prompts::compress_tools::COMPRESS_DESCRIPTION;
use uh_core::prompts::compress_tools::DECOMPRESS_DESCRIPTION;
use uh_core::prompts::layers::{self, CORE_LAYER};
use uh_core::prompts::system_prompt::{
    system_prompt_breakdown, BuildSystemPromptOptions, SegmentKind,
};
use uh_core::session_engine::compact_session::nudge::{
    render_fold_request, render_nudge, FOLD_REQUEST, FORCED_TURN_REQUEST, GENTLE_HEADER,
    NUDGE_HOW_TO_COMPRESS, REFUSAL_RIGHT,
};
use uh_core::session_engine::messages::{
    create_context_compaction_request_message, create_context_compaction_request_message_with,
};
use uh_core::skills::load_skills_from_dir;

/// The workspace bundled skills directory (source-checkout layout):
/// uh-core lives at `<root>/crates/uh-core`.
fn bundled_skills_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("skills")
}

fn sorted_bundled_skills() -> Vec<uh_core::skills::Skill> {
    let skills_dir = bundled_skills_dir();
    let mut loaded = load_skills_from_dir(&skills_dir, "package");
    loaded
        .skills
        .sort_by(|left, right| left.name.cmp(&right.name));
    loaded.skills
}

// ---------------------------------------------------------------------
// Cache safety
// ---------------------------------------------------------------------

/// Strings that only dynamic segments generate. If one of these ever
/// appears in a static layer file, the cached prefix has started leaking
/// per-session content.
const DYNAMIC_ONLY_MARKERS: &[&str] = &[
    "Working directory:",
    "Conversation log:",
    "Current date:",
    "<available_skills>",
    "Enabled generic MCP servers:",
    "# Project Context",
    "# Additional Guidance",
    "Pre-installed Python packages:",
];

#[test]
fn static_layers_contain_no_dynamic_content() {
    for (name, text) in [("core", CORE_LAYER)] {
        for marker in DYNAMIC_ONLY_MARKERS {
            assert!(
                !text.contains(marker),
                "static layer {name} contains dynamic-only marker {marker:?}: \
                 dynamic content must stay in the tail, not the cacheable prefix"
            );
        }
    }
}

#[test]
fn cached_prefix_is_stable_across_sessions() {
    let mut options = BuildSystemPromptOptions {
        cwd: "/first/cwd".to_string(),
        messages_path: Some("/first/session.jsonl".to_string()),
        model: Some("mock/mock-1"),
        skills: sorted_bundled_skills(),
        selected_tools: Some(vec!["ipython"]),
        ..Default::default()
    };
    let first = system_prompt_breakdown(&options);

    options.cwd = "/completely/different".into();
    options.messages_path = None;
    options.generic_mcp_servers = vec!["slack".into(), "github".into()];
    options.context_files = vec![("AGENTS.md".into(), "Never commit main.".into())];
    options.prompt_guidelines = Some(vec!["prefer tabs".into()]);
    let second = system_prompt_breakdown(&options);

    // The cacheable prefix is byte-identical and exactly the layered static
    // content; every per-session value lives after it.
    assert_eq!(first.cached_prefix_len, second.cached_prefix_len);
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        &second.assembled[..second.cached_prefix_len]
    );
    assert_eq!(
        &first.assembled[..first.cached_prefix_len],
        layers::static_prefix()
    );

    // The tails carry each session's own values.
    let first_tail = &first.assembled[first.cached_prefix_len..];
    assert!(first_tail.contains("Current date: "));
    assert!(first_tail.contains("Working directory: /first/cwd"));
    assert!(first_tail.contains("<available_skills>"));
    assert!(first_tail.contains("Pre-installed Python packages:"));
    let second_tail = &second.assembled[second.cached_prefix_len..];
    assert!(second_tail.contains("/completely/different"));
    assert!(second_tail.contains("Enabled generic MCP servers: `github`, `slack`."));
    assert!(second_tail.contains("# Project Context"));
    assert!(second_tail.contains("# Additional Guidance"));

    // Static segments all sit inside the cached prefix, dynamic ones after.
    for segment in &first.segments {
        let inside = first
            .assembled
            .find(&segment.text)
            .is_some_and(|at| at < first.cached_prefix_len);
        assert_eq!(
            inside,
            segment.kind == SegmentKind::Static,
            "segment {} on the wrong side of the cache boundary",
            segment.name
        );
    }
}

// ---------------------------------------------------------------------
// Tool surface
// ---------------------------------------------------------------------

/// Host-request types that are host-internal plumbing, not model-facing
/// programmatic tools (the prompt must not document them). `bash.*` are the
/// kernel's own detached-completion notices (`bash.py`).
const INTERNAL_HOST_REQUESTS: &[&str] = &[
    "model.info",
    "mcp.config",
    "bash.completed",
    "bash.consumed",
];

/// Map one registered host-request type to the prompt token that documents
/// it. `None` when the request is host-internal.
fn prompt_token_for_host_request(request: &str) -> Option<String> {
    if INTERNAL_HOST_REQUESTS.contains(&request) {
        return None;
    }
    Some(request.to_string())
}

/// Kernel-side programmatic tools implemented by the vendored
/// `unharnessed-runtime` package (generic MCP calls). Update together with
/// the runtime sidecar.
const KERNEL_LOCAL_TOKENS: &[&str] = &[
    "mcp.list_tools",
    "mcp.call_tool",
    "mcp.search_tools",
    "mcp.describe_tool",
];

/// A host-request type literal: lowercase dotted name (`rlm.collect`).
fn is_request_type_literal(literal: &str) -> bool {
    !literal.is_empty()
        && literal
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
        && literal
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
        && literal.contains('.')
}

/// Scan the uh-core sources for every host-request type the session engine
/// registers: `handlers.register("<type>", ...)` literals plus
/// `for request_type in [ "<type>", ... ]` loop tables.
fn registered_host_requests() -> BTreeSet<String> {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = BTreeSet::new();
    let mut stack = vec![src_root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read source");
            // Direct registrations: the first string literal after each
            // `.register(` (the request type comes first in the call).
            for remainder in source.split(".register(").skip(1) {
                if let Some(literal) = first_string_literal(remainder) {
                    if is_request_type_literal(&literal) {
                        found.insert(literal);
                    }
                }
            }
            // Loop tables: `for request_type in [ "a.b", ... ]`.
            for remainder in source.split("for request_type in").skip(1) {
                let Some(open) = remainder.find('[') else {
                    continue;
                };
                let Some(close) = remainder[open..].find(']') else {
                    continue;
                };
                for literal in all_string_literals(&remainder[open..open + close]) {
                    if is_request_type_literal(&literal) {
                        found.insert(literal);
                    }
                }
            }
        }
    }
    found
}

fn first_string_literal(text: &str) -> Option<String> {
    let open = text.find('"')?;
    let tail = &text[open + 1..];
    let close = tail.find('"')?;
    Some(tail[..close].to_string())
}

fn all_string_literals(text: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find('"') {
        let tail = &rest[open + 1..];
        match tail.find('"') {
            Some(close) => {
                literals.push(tail[..close].to_string());
                rest = &tail[close + 1..];
            }
            None => break,
        }
    }
    literals
}

/// Kernel-bound REPL names from the real bootstrap code (`rlm`, `bash`,
/// `mcp`), derived from `build_rlm_bootstrap_code`.
fn kernel_bound_names() -> BTreeSet<String> {
    let code = uh_core::kernel::bootstrap::build_rlm_bootstrap_code(&[]);
    let mut names = BTreeSet::new();
    for line in code.lines() {
        let line = line.trim_start();
        if line.starts_with("rlm = ") {
            names.insert("rlm".to_string());
        }
        if line.starts_with("bash = ") {
            names.insert("bash".to_string());
        }
        if let Some(rest) = line.strip_prefix("import rlm.mcp as ") {
            names.insert(rest.trim().to_string());
        }
    }
    names
}

/// One bundled Python skill's public module-level functions (column-zero
/// `def`/`async def` only, so nested helpers stay out).
fn python_skill_functions(package_path: &Path) -> Vec<String> {
    let mut functions = Vec::new();
    let mut stack = vec![package_path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("py") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            for line in source.lines() {
                let after = line
                    .strip_prefix("async def ")
                    .or_else(|| line.strip_prefix("def "));
                if let Some(signature) = after {
                    if let Some(name) = signature.split(['(', ':']).next() {
                        functions.push(name.trim().to_string());
                    }
                }
            }
        }
    }
    functions
}

/// (import name, public functions) for every bundled Python skill.
fn bundled_python_skills() -> Vec<(String, Vec<String>)> {
    sorted_bundled_skills()
        .into_iter()
        .filter_map(|skill| {
            let python = skill.python?;
            let mut functions = python_skill_functions(&python.package_path)
                .into_iter()
                .filter(|name| !name.starts_with('_'))
                .collect::<Vec<_>>();
            functions.sort();
            Some((python.import_name, functions))
        })
        .collect()
}

/// The surface tokens the prompt is allowed to document: kernel-bound names,
/// registered host requests, bundled Python skills, and the runtime-package
/// (harness + generic MCP) API.
fn allowed_surface_tokens() -> BTreeSet<String> {
    let mut allowed = BTreeSet::new();
    allowed.extend(kernel_bound_names());
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            allowed.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        allowed.insert(import.clone());
        for function in functions {
            allowed.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS {
        allowed.insert(token.to_string());
    }
    allowed
}

/// The surface tokens the prompt MUST document. Stricter than the allowed
/// set: skill entry points (`run`/`status`) are callable through the module
/// itself, so the module bullet suffices for them.
fn required_surface_tokens() -> BTreeSet<String> {
    let mut required = BTreeSet::new();
    for request in registered_host_requests() {
        if let Some(token) = prompt_token_for_host_request(&request) {
            required.insert(token);
        }
    }
    for (import, functions) in bundled_python_skills() {
        required.insert(import.clone());
        for function in functions {
            if function == "run" || function == "status" {
                continue;
            }
            required.insert(format!("{import}.{function}"));
        }
    }
    for token in KERNEL_LOCAL_TOKENS {
        required.insert(token.to_string());
    }
    required
}

/// Surface tokens documented in the core layer: bullet entries of its
/// `## Functions in the REPL` section whose first backtick token is a
/// lowercase module path (the rules section quotes REPL names too).
fn documented_surface_tokens() -> BTreeSet<String> {
    let mut documented = BTreeSet::new();
    let section = CORE_LAYER
        .split("\n## ")
        .find(|section| section.starts_with("Functions in the REPL"))
        .expect("core.md documents the REPL functions");
    for line in section.lines() {
        let Some(rest) = line.trim_start().strip_prefix("- `") else {
            continue;
        };
        let Some(end) = rest.find('`') else {
            continue;
        };
        let token = rest[..end].split('(').next().unwrap_or_default().trim();
        let valid = token
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
            && token
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '.')
            && !token.is_empty();
        if valid {
            documented.insert(token.to_string());
        }
    }
    documented
}

/// The bundled skills' SKILL.md texts, joined: the documentation for the
/// surface the core layer leaves to the skills.
fn bundled_skill_docs() -> String {
    sorted_bundled_skills()
        .iter()
        .map(|skill| std::fs::read_to_string(&skill.file_path).expect("read SKILL.md"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn core_layer_documents_the_real_tool_surface() {
    let documented = documented_surface_tokens();
    let skill_docs = bundled_skill_docs();
    let allowed = allowed_surface_tokens();
    let required = required_surface_tokens();

    assert!(
        !required.is_empty() && !documented.is_empty(),
        "surface extraction produced nothing; the guard would be vacuous"
    );

    // Nothing phantom: every documented token exists on the real surface, by
    // its exact name. Two tolerant clauses used to sit here and both accepted
    // every invented member of a known module — `allowed.contains(root)` (the
    // root `mcp` is itself an allowed token) and `allowed.iter().any(|c|
    // c.starts_with("{root}."))` — so a `- \`mcp.teleport(ship)\` — invented
    // tool` bullet in the REPL section reached the model on every request and
    // the guard whose whole reason to exist is "the core layer documents
    // nothing phantom" stayed green. The tolerant direction is the OTHER loop
    // (surface -> prose, where a module's member counts as documented); here
    // the documented token must exist as itself.
    for token in &documented {
        let known = allowed.contains(token);
        assert!(
            known,
            "prompt documents unknown tool {token:?}: a tool-surface change must \
             update prompts/layers/core.md (and this test's token mapping)"
        );
    }

    // Nothing missing: every registered surface entry is documented, either
    // in the core layer (as its own bullet or through a documented member of
    // its module) or in a bundled SKILL.md (called, or through a member).
    for token in &required {
        let documented_form = documented.contains(token)
            || documented
                .iter()
                .any(|entry| entry.starts_with(&format!("{token}.")))
            || documented
                .iter()
                .any(|entry| entry.starts_with(token.as_str()) && entry.contains('.'))
            || skill_docs.contains(&format!("{token}("))
            || skill_docs.contains(&format!("{token}."));
        assert!(
            documented_form,
            "tool {token:?} is on the registered surface but neither the core \
             layer nor a bundled SKILL.md documents it: update \
             prompts/layers/core.md or the skill's SKILL.md"
        );
    }
}

// ---------------------------------------------------------------------
// Packaged-set parity (TS packages/coding-agent/skills)
// ---------------------------------------------------------------------

/// The packaged skill set: the TS tip `f62dae4d0` set
/// (`packages/coding-agent/skills/`) reduced to the three Unharnessed keeps,
/// the kernel's API to the runtime (the generic `mcp` doc skill in, the
/// per-service linear/notion pair out, `compact` out: the harness compacts
/// on its own), plus the Unharnessed-only `todo` planning skill. Keep this
/// inventory in sync when adding or removing a bundled skill.
const TS_PACKAGED_SKILL_SET: &[&str] = &["attach-image", "mcp", "todo"];

/// The bundled skills directory matches the TS packaged set name-for-name:
/// the generic `mcp` skill is present and markdown-only, and the retired
/// per-service pair (linear/notion) is gone.
#[test]
fn bundled_skills_match_the_ts_packaged_set() {
    let skills = sorted_bundled_skills();
    let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
    let mut expected = TS_PACKAGED_SKILL_SET.to_vec();
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "the packaged skill set must match the TS packaged set"
    );
    assert!(
        !names.contains(&"linear") && !names.contains(&"notion"),
        "the per-service MCP skills retired with the generic mcp skill"
    );
    let mcp_skill = skills
        .iter()
        .find(|skill| skill.name == "mcp")
        .expect("the generic mcp skill is packaged");
    assert!(
        mcp_skill.python.is_none(),
        "the mcp skill is documentation for the pre-imported runtime module, not a Python package"
    );
    assert_eq!(
        mcp_skill.description,
        "Use this to call tools on the user's MCP servers."
    );
}

/// The generic mcp skill loads through the normal markdown discovery and
/// renders in the `<available_skills>` inventory exactly like any other
/// markdown skill: the `[skill name location]`-style XML the TS
/// `formatSkillsForPrompt` emits, without a `python_import` line.
#[test]
fn generic_mcp_skill_renders_in_the_prompt_inventory() {
    let mut options = BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        messages_path: Some("/log.jsonl".to_string()),
        model: Some("mock/mock-1"),
        skills: sorted_bundled_skills(),
        selected_tools: Some(vec!["ipython"]),
        ..Default::default()
    };
    let breakdown = system_prompt_breakdown(&options);
    let inventory = breakdown
        .segments
        .iter()
        .find(|segment| {
            matches!(segment.kind, SegmentKind::Dynamic)
                && segment.text.contains("<available_skills>")
        })
        .map(|segment| segment.text.clone())
        .expect("the skills inventory segment renders");
    assert!(inventory.contains("<name>mcp</name>"));
    assert!(inventory.contains("<type>markdown</type>"));
    let mcp_block_start = inventory
        .find("<name>mcp</name>")
        .expect("the mcp skill block");
    let mcp_block_end = inventory[mcp_block_start..]
        .find("</skill>")
        .map_or(inventory.len(), |end| mcp_block_start + end);
    let mcp_block = &inventory[mcp_block_start..mcp_block_end];
    assert!(
        !mcp_block.contains("python_import"),
        "a markdown skill never carries a python_import line"
    );
    // The prompt documents the discovery surface the skill describes.
    options.generic_mcp_servers = vec!["notion".into()];
    let second = system_prompt_breakdown(&options);
    assert!(second
        .assembled
        .contains("await mcp.list_tools(\"notion\")"));
}

// ---------------------------------------------------------------------
// ACP prose vs schema
// ---------------------------------------------------------------------

/// The prose the model reads about dynamic compaction, all of it: the `<acp>`
/// tag section, the philosophy, the writing rules a nudge carries, and the four
/// tool descriptions.
fn acp_prose() -> String {
    [
        compress_tools::ACP_TAGS,
        compress_tools::COMPRESS_PHILOSOPHY,
        uh_core::session_engine::compact_session::nudge::NUDGE_HOW_TO_COMPRESS,
        compress_tools::WHEN_NOT_TO_COMPRESS,
        compress_tools::COMPRESSION_SUMMARIES_IN_CONTEXT,
        compress_tools::ONE_CALL_HINT,
        compress_tools::COMPRESS_DESCRIPTION,
        compress_tools::DECOMPRESS_DESCRIPTION,
        compress_tools::SEARCH_CONTEXT_DESCRIPTION,
        compress_tools::ACP_STATUS_DESCRIPTION,
    ]
    .join("\n")
}

/// The argument text of every `tool(...)` call in `text`: the inside of the
/// parentheses, string contents skipped, one entry per call.
fn call_arguments(text: &str, tool: &str) -> Vec<String> {
    let mut calls = Vec::new();
    let needle = format!("{tool}(");
    let mut from = 0usize;
    while let Some(at) = text[from..].find(&needle) {
        let absolute = from + at;
        let glued = text[..absolute]
            .chars()
            .next_back()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_');
        if glued {
            // `decompress(` contains `compress(`: a tool name only counts at a
            // word start, or every description would be blamed on its prefix.
            from = absolute + 1;
            continue;
        }
        let start = absolute + needle.len();
        let mut depth = 1usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut end = None;
        for (offset, ch) in text[start..].char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }
            match ch {
                '"' => in_string = true,
                '(' | '{' | '[' => depth += 1,
                ')' | '}' | ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(start + offset);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(end) = end {
            calls.push(text[start..end].to_string());
            from = end + 1;
        } else {
            break;
        }
    }
    calls
}

/// One `key: value` citation inside a `tool(...)` call: what the prose TEACHES
/// about a parameter, not just its name.
#[derive(Clone, Debug, PartialEq)]
struct Citation {
    /// The parameter name the example spells.
    key: String,
    /// The JSON type its literal spells (`string`, `array`, `integer`, ...).
    json_type: String,
    /// The literal's value when it is a number (`limit: 10`).
    number: Option<f64>,
}

/// The top-level `key: <literal>` parts of one call's arguments.
fn split_call_parts(arguments: &str) -> Vec<String> {
    let mut body = arguments.trim();
    body = body.strip_prefix('{').unwrap_or(body);
    body = body.strip_suffix('}').unwrap_or(body);
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for ch in body.chars() {
        if in_string {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                current.push(ch);
            }
            '{' | '[' | '(' => {
                depth += 1;
                current.push(ch);
            }
            '}' | ']' | ')' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => parts.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

/// The JSON type a literal spells, and its numeric value when it is one.
/// `None` for a value that is not a JSON literal at all (a bare word): an
/// example the reader cannot copy is not an example.
fn literal_type(value: &str) -> Option<(String, Option<f64>)> {
    let value = value.trim();
    if value.starts_with('"') {
        return Some(("string".to_string(), None));
    }
    if value.starts_with('[') {
        return Some(("array".to_string(), None));
    }
    if value.starts_with('{') {
        return Some(("object".to_string(), None));
    }
    if value == "true" || value == "false" {
        return Some(("boolean".to_string(), None));
    }
    if let Ok(number) = value.parse::<f64>() {
        let integral = !value.contains('.') && !value.contains('e') && !value.contains('E');
        let json_type = if integral { "integer" } else { "number" };
        return Some((json_type.to_string(), Some(number)));
    }
    None
}

/// Every `key: value` the prose spells inside a `tool(...)` call, for that
/// tool. The old guard here compared NAMES only, so a prose example could
/// contradict the schema's type, its `minimum`, or its `required` list and
/// nothing failed.
fn prose_citations(prose: &str, tool: &str) -> Vec<Citation> {
    let mut citations = Vec::new();
    for arguments in call_arguments(prose, tool) {
        for part in split_call_parts(&arguments) {
            let trimmed = part.trim_start_matches(['{', '(', ' ']);
            if trimmed.starts_with('"') || trimmed.starts_with('[') {
                continue;
            }
            let key: String = trimmed
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect();
            if key.is_empty() || key.starts_with(|ch: char| ch.is_ascii_digit()) {
                continue;
            }
            let Some(rest) = trimmed[key.len()..].trim_start().strip_prefix(':') else {
                // A bare key (`decompress({ blockIds })`): teaches the name and
                // nothing about its shape.
                citations.push(Citation {
                    key,
                    json_type: String::new(),
                    number: None,
                });
                continue;
            };
            let Some((json_type, number)) = literal_type(rest) else {
                citations.push(Citation {
                    key,
                    json_type: "<not a json literal>".to_string(),
                    number: None,
                });
                continue;
            };
            citations.push(Citation {
                key,
                json_type,
                number,
            });
        }
    }
    citations
}

fn schema_properties(contract: &uh_core::ToolContract) -> BTreeSet<String> {
    contract
        .parameters
        .get("properties")
        .and_then(serde_json::Value::as_object)
        .map_or_else(BTreeSet::new, |properties| {
            properties.keys().cloned().collect()
        })
}

fn declared_property<'a>(
    contract: &'a uh_core::ToolContract,
    key: &str,
) -> Option<&'a serde_json::Value> {
    contract.parameters.get("properties")?.get(key)
}

fn declared_type(contract: &uh_core::ToolContract, key: &str) -> Option<String> {
    declared_property(contract, key)?
        .get("type")?
        .as_str()
        .map(str::to_string)
}

/// Whether a schema's declared type accepts the type the prose teaches.
/// `integer` is narrower than `number`: a `number`-declared parameter accepts
/// an integral example, and an `integer`-declared one rejects `3.5`.
fn type_accepts(declared: &str, cited: &str) -> bool {
    if cited.is_empty() {
        return true;
    }
    match declared {
        "number" => cited == "number" || cited == "integer",
        other => other == cited,
    }
}

fn required_list(contract: &uh_core::ToolContract) -> BTreeSet<String> {
    contract
        .parameters
        .get("required")
        .and_then(serde_json::Value::as_array)
        .map_or_else(BTreeSet::new, |values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
}

/// Prose -> schema: every parameter the prose teaches must be DECLARED, with a
/// type (and, for numbers, a range) that accepts what the example shows.
///
/// Returns how many citations were checked, so the caller can prove the guard
/// is not vacuous. Errors are collected, not short-circuited: one run lists
/// every contradiction.
fn check_prose_against_schemas(
    contracts: &[uh_core::ToolContract],
    prose: &str,
) -> Result<usize, Vec<String>> {
    let mut errors = Vec::new();
    let mut checked = 0usize;
    for contract in contracts {
        for citation in prose_citations(prose, &contract.name) {
            checked += 1;
            let Some(declared) = declared_type(contract, &citation.key) else {
                errors.push(format!(
                    "the prose calls {} with parameter {:?}, which its schema does not declare",
                    contract.name, citation.key
                ));
                continue;
            };
            if !type_accepts(&declared, &citation.json_type) {
                errors.push(format!(
                    "the prose calls {} with {} of type {}, but the schema declares {}",
                    contract.name, citation.key, citation.json_type, declared
                ));
                continue;
            }
            if let (Some(minimum), Some(number)) = (
                declared_property(contract, &citation.key)
                    .and_then(|property| property.get("minimum"))
                    .and_then(serde_json::Value::as_f64),
                citation.number,
            ) {
                if number < minimum {
                    errors.push(format!(
                        "the prose calls {} with {} = {number}, below the schema's minimum {minimum}",
                        contract.name, citation.key
                    ));
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(checked)
    } else {
        Err(errors)
    }
}

/// Schema -> prose: every parameter a schema ADVERTISES must be taught by an
/// example inside a `tool(...)` call, with a type the schema accepts.
///
/// The previous rule fell back to `prose.contains(name)`, which any stray
/// mention satisfied, so a phantom knob (`full`) validated itself by appearing
/// in a sentence. There is no fallback now: a parameter is taught when the
/// prose SHOWS it.
fn check_schemas_against_prose(
    contracts: &[uh_core::ToolContract],
    prose: &str,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for contract in contracts {
        let citations = prose_citations(prose, &contract.name);
        for advertised in schema_properties(contract) {
            let matching: Vec<&Citation> = citations
                .iter()
                .filter(|citation| citation.key == advertised)
                .collect();
            if matching.is_empty() {
                errors.push(format!(
                    "{} advertises parameter {advertised:?} that no `{}({{ … }})` example shows — \
                     remove the phantom parameter or teach it",
                    contract.name, contract.name
                ));
                continue;
            }
            let declared = declared_type(contract, &advertised).unwrap_or_default();
            for citation in matching {
                if !type_accepts(&declared, &citation.json_type) {
                    errors.push(format!(
                        "{} advertises {advertised:?} as {} but its example shows {}",
                        contract.name, declared, citation.json_type
                    ));
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The parameters the EXECUTOR cannot run without, read from the bridge:
/// `compress` reads `content` (an absent one is refused as `NoHeader`) and
/// `search_context` reads `query`. Neither can be optional in the schema —
/// the loop's validator is what turns a missing one into an error the model
/// sees, instead of a wasted round trip.
const EXECUTOR_REQUIRED: &[(&str, &str)] = &[("compress", "content"), ("search_context", "query")];

/// The bridge source the executors live in: what "read by the executor" means.
fn tool_bridge_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("session_engine")
        .join("tool_bridge.rs");
    std::fs::read_to_string(&path).expect("read the ACP tool bridge")
}

/// Required <-> executor: the schema requires exactly the parameters the
/// executor cannot do without, and every advertised parameter is actually READ
/// by the bridge (its name appears there as a string literal).
fn check_required_matches_executor(
    contracts: &[uh_core::ToolContract],
    bridge: &str,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    for contract in contracts {
        let expected: BTreeSet<String> = EXECUTOR_REQUIRED
            .iter()
            .filter(|(tool, _)| *tool == contract.name)
            .map(|(_, parameter)| (*parameter).to_string())
            .collect();
        let declared = required_list(contract);
        if declared != expected {
            errors.push(format!(
                "{} requires {declared:?} but the executor requires {expected:?}",
                contract.name
            ));
        }
        for property in schema_properties(contract) {
            if !bridge.contains(&format!("\"{property}\"")) {
                errors.push(format!(
                    "{} advertises {property:?}, which the executor never reads",
                    contract.name
                ));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// The prose never teaches a parameter a schema does not declare, WITH its
/// type: this is what the old name-only guard let through.
#[test]
fn acp_prose_agrees_with_the_schemas() {
    let contracts = uh_core::acp_tool_contracts();
    let prose = acp_prose();
    let checked = check_prose_against_schemas(&contracts, &prose)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    check_schemas_against_prose(&contracts, &prose)
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
    assert!(
        checked >= 6,
        "the guard extracted {checked} parameter citation(s) from the prose; it would be vacuous"
    );
}

/// The `required` lists are the executor's, and every advertised parameter is
/// read: a knob nobody reads is a promise nobody keeps.
#[test]
fn acp_required_parameters_are_the_ones_the_executor_reads() {
    let contracts = uh_core::acp_tool_contracts();
    check_required_matches_executor(&contracts, &tool_bridge_source())
        .unwrap_or_else(|errors| panic!("{}", errors.join("\n")));
}

/// Re-injection: the guards must FAIL on the three defects they exist for.
/// A guard that cannot fail is a comment.
#[test]
fn acp_guards_reject_a_phantom_parameter() {
    let mut contracts = uh_core::acp_tool_contracts();
    let prose = acp_prose();
    let decompress = contracts
        .iter_mut()
        .find(|contract| contract.name == "decompress")
        .expect("decompress contract");
    decompress.parameters["properties"]["full"] = serde_json::json!({ "type": "boolean" });
    let errors = check_schemas_against_prose(&contracts, &prose).expect_err(
        "a phantom parameter the prose never shows in a call must fail the schema->prose guard",
    );
    assert!(
        errors.iter().any(|error| error.contains("\"full\"")),
        "{errors:?}"
    );
}

/// Re-injection: a type lie in the PROSE must fail (the prose is what the
/// model copies).
#[test]
fn acp_guards_reject_a_parameter_type_lie() {
    let contracts = uh_core::acp_tool_contracts();
    let lying = DECOMPRESS_DESCRIPTION.replace(
        "decompress({ blockIds: [\"b3\"] })",
        "decompress({ blockIds: \"b3\" })",
    );
    assert_ne!(lying, DECOMPRESS_DESCRIPTION, "the example must exist");
    let errors = check_prose_against_schemas(&contracts, &lying)
        .expect_err("teaching blockIds as a string while the schema declares an array must fail");
    assert!(
        errors.iter().any(|error| error.contains("blockIds")),
        "{errors:?}"
    );
}

/// Re-injection: a required parameter that the executor needs but the schema
/// leaves optional must fail.
#[test]
fn acp_guards_reject_a_missing_required_parameter() {
    let mut contracts = uh_core::acp_tool_contracts();
    let compress = contracts
        .iter_mut()
        .find(|contract| contract.name == "compress")
        .expect("compress contract");
    compress.parameters["required"] = serde_json::json!([]);
    let errors = check_required_matches_executor(&contracts, &tool_bridge_source())
        .expect_err("a schema that stops requiring `content` must fail");
    assert!(
        errors.iter().any(|error| error.contains("content")),
        "{errors:?}"
    );
}

/// T1: the prose teaches the header `fold_header` really renders — one span
/// per covered run, comma separated, NO count. The old text promised
/// `(18 entries)` and a count-based hole test the header never printed.
#[test]
fn decompress_prose_teaches_the_real_fold_header() {
    let description = DECOMPRESS_DESCRIPTION;
    assert!(
        !description.contains("entries)"),
        "the fold header carries no count: {description}"
    );
    assert!(
        !description.contains("count lower than"),
        "there is no count to compare against: {description}"
    );
    // …and the SHAPE it teaches (two comma-separated ref spans) is the shape
    // the renderer produces: the refs themselves are the example's own, the
    // spelling is the contract.
    let holey = uh_core::context::fold_header(
        "b3",
        &[
            "m00012".to_string(),
            "m00013".to_string(),
            "m00021".to_string(),
        ],
    );
    assert_eq!(holey, "<context-fold b3 m00012–m00013,m00021>");
    // The prose mentions a placeholder line (`<context-fold b3 …>`) and then
    // the contiguous header; the holey one is what this test is about.
    let taught = taught_spans(description, "b3")
        .into_iter()
        .find(|spans| spans.len() > 1)
        .expect("the prose shows a holey b3 fold line");
    let rendered = taught_spans(&holey, "b3")
        .into_iter()
        .next()
        .expect("fold_header renders a b3 fold line");
    assert_eq!(
        taught,
        vec!["m00012–m00019".to_string(), "m00021".to_string()],
        "the prose must show a holey coverage as comma-separated ref spans"
    );
    assert_eq!(
        taught.len(),
        rendered.len(),
        "taught {taught:?}, rendered {rendered:?}"
    );
    for span in &taught {
        assert!(
            span.starts_with('m')
                && span
                    .chars()
                    .all(|ch| ch.is_ascii_digit() || ch == 'm' || ch == '\u{2013}'),
            "a taught span must be a ref or a ref range: {span:?}"
        );
    }
}

/// The comma-separated spans of every `<context-fold {block_id} …>` line in
/// `text`, in order of appearance.
fn taught_spans(text: &str, block_id: &str) -> Vec<Vec<String>> {
    let open = format!("<context-fold {block_id} ");
    let mut found = Vec::new();
    let mut from = 0usize;
    while let Some(at) = text[from..].find(&open) {
        let start = from + at + open.len();
        let Some(length) = text[start..].find('>') else {
            break;
        };
        found.push(
            text[start..start + length]
                .split(',')
                .map(|span| span.trim().to_string())
                .collect(),
        );
        from = start + length;
    }
    found
}

/// T2: the two selectors do different things, and the prose must say so.
#[test]
fn decompress_prose_splits_the_two_selectors() {
    let description = DECOMPRESS_DESCRIPTION;
    assert!(
        description.contains("UNFOLDS"),
        "blockIds must be taught as an in-place unmask: {description}"
    );
    assert!(
        description.contains("never unfolds"),
        "refs must be taught as a render that does NOT unmask: {description}"
    );
    assert!(
        description.contains("never folded"),
        "refs must also work on an entry that was never folded: {description}"
    );
}

/// T10: the prose names the alternative to folding (the engine's generic
/// compaction, which loses the detail the model chose to keep) and forbids
/// forging a fold marker — the reference had models write 17 fake ones.
#[test]
fn acp_prose_names_the_engine_fallback_and_bans_a_forged_marker() {
    let prose = acp_prose();
    assert!(
        prose.contains("compacted by the engine")
            && prose.contains("generic summary")
            && prose.contains("detail you chose to keep is lost"),
        "the fallback to the engine's whole-session compaction must be named"
    );
    assert!(
        prose.contains("Never write such a line yourself")
            && prose.contains("a hand-written one folds nothing"),
        "the prose must forbid a hand-written <context-fold …> line"
    );
}

/// T11: the ACP prose is paid on EVERY request — the section on each turn, the
/// four tool descriptions with the schemas — so both are measured (chars/4) by
/// the real assembly and pinned in ONE budget, not one and a half.
///
/// MEASURED, then written down: section 1 215 tokens, the four registered
/// descriptions 463, total 1 678 against a budget of 1 700. The margin is 22
/// tokens on purpose — this guard is meant to fail on a paragraph, not to be
/// raised whenever it does. A rewrite that re-cites a description in the
/// section, or lets the writing rules or the philosophy creep back into it,
/// blows it; that is the failure it exists for.
///
/// Re-measured on this tree, never copied from the review report: the report's
/// table (1 657) predates the prose-slim merge that moved the writing rules and
/// the philosophy out of the section.
#[test]
fn acp_section_stays_cheap() {
    let options = BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        messages_path: Some("/log.jsonl".to_string()),
        model: Some("mock/mock-1"),
        skills: sorted_bundled_skills(),
        selected_tools: Some(vec!["ipython", "compress"]),
        ..Default::default()
    };
    let breakdown = system_prompt_breakdown(&options);
    let section = breakdown
        .segments
        .iter()
        .find(|segment| segment.name == "acp")
        .expect("the ACP section renders when compress is selected")
        .text
        .clone();
    let section_tokens = section.chars().count() / 4;
    // The four descriptions ride the tool schemas the provider sends: they are
    // NOT in the section, and they are NOT free either — measure both.
    let contracts = uh_core::acp_tool_contracts();
    assert_eq!(contracts.len(), 4, "the ACP surface is four tools");
    let description_tokens: usize = contracts
        .iter()
        .map(|c| c.description.chars().count() / 4)
        .sum();
    let total = section_tokens + description_tokens;
    // Only the descriptions the model is NOT already given may be absent; the
    // roster must still name all four tools.
    for tool in ["compress", "decompress", "search_context", "acp_status"] {
        assert!(section.contains(tool), "the roster must name {tool}");
    }
    for description in [
        COMPRESS_DESCRIPTION,
        DECOMPRESS_DESCRIPTION,
        uh_core::prompts::compress_tools::SEARCH_CONTEXT_DESCRIPTION,
        uh_core::prompts::compress_tools::ACP_STATUS_DESCRIPTION,
    ] {
        assert!(
            !section.contains(description),
            "a tool description is recited in the system prompt AND sent with the schema"
        );
    }
    // Neither of the two texts that left may creep back in: the writing rules
    // and the philosophy (the nudge and its fold request carry both).
    for text in [
        NUDGE_HOW_TO_COMPRESS,
        uh_core::session_engine::compact_session::nudge::FOLD_REQUEST,
        compress_tools::ONE_CALL_HINT,
        compress_tools::COMPRESS_PHILOSOPHY,
    ] {
        assert!(
            !section.contains(text),
            "a nudge-only text is paid on every request AND carried by the nudge:\n{text}"
        );
    }
    assert!(
        !section.contains("INTEGRITY") && !section.contains("PRIORITY when compacting"),
        "the fold's writing rules are back in the section: they belong to the nudge"
    );
    assert!(
        total <= 1_700,
        "the ACP prose (section {section_tokens} + descriptions {description_tokens}) costs \
         {total} tokens/request; the budget is 1 700 and this tree measures 1 678 (1 215 + \
         463). It was 2 054 for the section alone before the prose pass"
    );
}

// ---------------------------------------------------------------------
// T9: the REPL byte utility never answers to a compaction tool's name
// ---------------------------------------------------------------------

/// The kernel runtime package's source file, from the workspace layout.
fn runtime_python(relative: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("unharnessed-runtime")
        .join("src")
        .join("rlm");
    std::fs::read_to_string(root.join(relative))
        .unwrap_or_else(|error| panic!("read rlm/{relative}: {error}"))
}

/// `rlm.compress(key, content)` used to exist, succeed, return a tombstone and
/// fold NOTHING: a silent false success under three of the four compaction tool
/// names. The Python surface and the wire both say `stash`/`scratchpad` now.
#[test]
fn the_repl_byte_utility_does_not_use_the_compaction_names() {
    let init = runtime_python("__init__.py");
    let stash = runtime_python("stash.py");
    for name in ["compress", "decompress", "search_context"] {
        for source in [&init, &stash] {
            assert!(
                !source.contains(&format!("def {name}(")),
                "the REPL exposes `{name}` again: it is a compaction tool name, and the byte \
                 utility does none of what that name promises"
            );
        }
    }
    for request in ["scratchpad.put", "scratchpad.get", "scratchpad.find"] {
        assert!(
            stash.contains(request),
            "the kernel must call the {request} host request"
        );
    }
    assert!(
        !stash.contains("context.compress") && !stash.contains("context.decompress"),
        "the host request types are scratchpad.*: `context.*` collided with the tool surface"
    );
    // `stash` is reachable from the module the kernel binds (`rlm`).
    assert!(init.contains("stash"), "rlm must expose the stash module");
}
// ---------------------------------------------------------------------
// ACP: the writing rules of a fold reach the model WHEREVER they live
//
// They used to be paid twice (system section + nudge); they are paid once now,
// in the nudge, because `WHEN NOT TO COMPRESS` forbids a spontaneous fold. That
// move makes one failure possible that no other test can catch: a simplification
// drops a rule from the text it moved to, and nothing asks for it again. This
// region is pinned HERE, at the end of the file, so the `TS_PACKAGED_SKILL_SET`
// edit next door merges cleanly.
// ---------------------------------------------------------------------

/// The rendered ACP section of the real assembly, with `compress` selected.
fn acp_section_prose() -> String {
    let options = BuildSystemPromptOptions {
        cwd: "/w".to_string(),
        messages_path: Some("/log.jsonl".to_string()),
        model: Some("mock/mock-1"),
        skills: sorted_bundled_skills(),
        selected_tools: Some(vec!["ipython", "compress"]),
        ..Default::default()
    };
    let breakdown = system_prompt_breakdown(&options);
    breakdown
        .segments
        .iter()
        .find(|segment| segment.name == "acp")
        .expect("the ACP section renders when compress is selected")
        .text
        .clone()
}

/// One nudge as a boundary renders it: the raw window (never the estimate), one
/// compressible range and one folded block, so the text under test is the one a
/// request tail really carries when the engine asks for a fold.
fn rendered_nudge() -> String {
    render_nudge(
        "Context window: 200000 tokens",
        &[("m00001".to_string(), "m00042".to_string(), 42, 12_000)],
        "Active blocks (1): b1=m00010–m00020",
    )
}

/// The forced turn exactly as the escalation builds it (`acp_turn_boundary`):
/// the same ranges and the same block map the nudge measured.
fn rendered_forced_turn() -> String {
    render_fold_request(
        200_000,
        &[("m00001".to_string(), "m00042".to_string(), 42, 12_000)],
        "Active blocks (1): b1=m00010–m00020",
    )
}

/// Every load-bearing CLAUSE of the fold contract, with its full wording.
///
/// The previous guard used 35-40 character prefixes ("KEEP VERBATIM"), so
/// deleting the twelve bullets under the title, or the "An answer not actually
/// sent is PENDING" sentence, left it green. Each entry below is a whole clause:
/// a rewrite that drops it fails here.
const ACP_FOLD_CLAUSES: &[(&str, &str)] = &[
    (
        "the summary must stand alone (and why it is not the only copy)",
        "the summary must stand alone: every user request, purpose and task in the range is captured there, once",
    ),
    (
        "the summary records the past, never a live instruction",
        "It records the PAST: label task state as history",
    ),
    (
        "INTEGRITY: facts and state, never a simulated transcript",
        "INTEGRITY — record facts and state only, never a simulated transcript of the dialogue",
    ),
    (
        "INTEGRITY: an unmade answer is PENDING",
        "An answer not actually sent is PENDING; user questions are recorded as asked (with ref), never as answered.",
    ),
    (
        "KEEP VERBATIM: paths with line numbers",
        "- File paths with line numbers and directory prefix on every mention (lib/hooks.ts:347); never a bare filename — ambiguous, un-greppable.",
    ),
    (
        "KEEP VERBATIM: signatures and the decisive code lines",
        "- Function/class/type signatures AND the critical code lines that encode logic (the line that IS the finding).",
    ),
    (
        "KEEP VERBATIM: exact error text",
        "- Error messages and stack traces (exact text — needed to grep later).",
    ),
    (
        "KEEP VERBATIM: a user quote only with its ref",
        "short quotes verbatim ONLY WITH message ref",
    ),
    (
        "KEEP VERBATIM: open objectives are carried, not re-executed",
        "Last to drop, first to restore in every later summary — carrying is not a directive to re-execute unconfirmed.",
    ),
    (
        "KEEP VERBATIM: anchor refs for decompress",
        "- Message refs of key anchors (m00420, m00510–m00520) for decompress.",
    ),
    (
        "DROP: the signal stays, the vessel goes",
        "DROP — keep the signal, discard the vessel",
    ),
    (
        "PRIORITY: the five-rank order",
        "PRIORITY when compacting: 1. user goal/evolution/intent/hard constraints · 2. decisions + rationale · 3. exact artifacts (paths, signatures, errors, values) · 4. conclusions · 5. lessons learned (what failed and why).",
    ),
    (
        "Format: dense bullets, not narrative",
        "Format: dense scannable bullets under short thematic headers, not narrative prose; every line earns its place.",
    ),
    (
        "the fold request itself: one call, whole consumed ranges, up to the newest foldable",
        "call `compress` on the consumed ranges you are done with, ending at the newest foldable one — ONE call, one self-contained summary per range, with the refs it covers from the Compressible ranges below"
    ),
    (
        "the fold request prices a fold by what it LEAVES behind it",
        "The call right after a fold re-writes everything past it at the full input price, so a fold that stops short pays that price for nothing: reach the newest foldable range."
    ),
    (
        "the ban on a hand-written <context-fold> line",
        "Never write a `<context-fold …>` line yourself: only the harness renders a fold, and a hand-written one folds nothing.",
    ),
    (
        "the fold floor (ranges under 1 250 tokens)",
        "under 1 250 tokens",
    ),
    (
        "the philosophy: compress by need, not by percentage",
        "compress by need, not by percentage",
    ),
    (
        "the philosophy: everything listed folds except protected/live content",
        "All listed ranges (user prompts, tool outputs, code, logs, exploration, intermediate steps) fold to summary format",
    ),
];

/// Where a clause may live: the system section (paid every request) — the
/// writing clauses move out of it once a nudge carries them, so they are looked
/// up in the texts a fold actually reads.
fn fold_texts() -> Vec<(&'static str, String)> {
    vec![
        ("system section", acp_section_prose()),
        ("nudge", rendered_nudge()),
        ("forced turn", rendered_forced_turn()),
    ]
}

/// Clauses whose home is the system section, paid on every request: they
/// motivate a fold (and name what a session without folds gets) rather than
/// teach how to write one, so they are not required in a nudge tail.
const ACP_SECTION_CLAUSES: &[(&str, &str)] = &[
    (
        "the engine fallback a session without folds gets",
        "compacted by the engine at the threshold",
    ),
    (
        "the fold floor, as the section states it",
        "under 1 250 tokens",
    ),
    (
        "the ban on a hand-written fold line, in the section's own words",
        "a hand-written one folds nothing",
    ),
];

/// The guard's own strength, pinned: the needles the review called blind are
/// matched against a copy of the rules with EVERY bullet deleted under its kept
/// title — the exact gutting that left six tests green — and the clause list
/// must be red on it. Without this, a future edit can quietly turn the clauses
/// back into prefixes and nobody notices until the bullets are gone for real.
#[test]
fn the_guard_is_red_on_a_text_gutted_under_its_titles() {
    let gutted = NUDGE_HOW_TO_COMPRESS
        .lines()
        .map(|line| {
            // Keep every title, drop every bullet it introduces.
            if line.starts_with("- ") {
                ""
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    // The old needle set was "a load-bearing prefix per rule": every one of
    // them still matches, which is why the old guard could not see this.
    for prefix in [
        "INTEGRITY — record facts and state only",
        "KEEP VERBATIM",
        "PRIORITY when compacting: 1.",
        "Format: dense scannable bullets",
    ] {
        assert!(
            gutted.contains(prefix),
            "the fixture no longer reproduces the review's gutting: {prefix:?}"
        );
    }
    // ...and the clause set is red on the same text: at least the bullets.
    let lost = ACP_FOLD_CLAUSES
        .iter()
        .filter(|(_, needle)| !gutted.contains(needle))
        .count();
    assert!(
        lost >= 8,
        "the clause list only drops {lost} clauses on the gutted text: it is drifting back \
         towards prefixes"
    );
}

/// A clause reaches the model if ANY text the engine can send carries it
/// verbatim; the per-path test below then says WHICH paths must carry it.
#[test]
fn every_fold_clause_survives_somewhere() {
    let texts = fold_texts();
    for (clause, needle) in ACP_FOLD_CLAUSES.iter().chain(ACP_SECTION_CLAUSES) {
        assert!(
            texts.iter().any(|(_, text)| text.contains(needle)),
            "the fold clause `{clause}` reaches the model in NO text:\n  {needle}"
        );
    }
}

/// The load-bearing rule the escalation used to lose: a forced turn asked for a
/// summary with no KEEP VERBATIM, no PRIORITY, no Format, no ranges and no
/// block map. `/compact` and the escalation both admit this row.
#[test]
fn the_forced_turn_carries_the_whole_fold_contract() {
    let forced = rendered_forced_turn();
    for (clause, needle) in ACP_FOLD_CLAUSES {
        assert!(
            forced.contains(needle),
            "the forced turn asks for a summary WITHOUT `{clause}`:\n  {needle}\n\n{forced}"
        );
    }
    // ...and it carries the very text the row is built from, under the
    // `context_compaction_request` type: the row is journaled, the nudge is not.
    let row = create_context_compaction_request_message_with(&forced);
    let uh_types::ai::UserContent::Text(body) = row.content else {
        panic!("the forced turn's row must be text");
    };
    assert_eq!(body, forced);
    assert_eq!(row.custom_type, "context_compaction_request");
    // The bare builder (no ranges known) still names the tool and the way out.
    let uh_types::ai::UserContent::Text(bare) = create_context_compaction_request_message().content
    else {
        panic!("the bare forced turn must be text");
    };
    assert!(
        bare.contains("compress"),
        "the bare request must still name the tool"
    );
    assert!(
        bare.contains("say so in one line"),
        "the bare request must still offer the way out"
    );
}

/// The nudge and the forced turn must agree on the rights of a model that
/// cannot fold: without "not a new task" the tail reads as a fresh instruction,
/// and without the refusal line the only sanctioned answer is a fold.
#[test]
fn the_nudge_states_the_frame_and_the_way_out() {
    let text = rendered_nudge();
    assert!(text.contains("engine-issued, not a new task"), "no frame");
    assert!(text.contains(REFUSAL_RIGHT), "no way out");
    assert!(text.contains("Compressible ranges (1,"), "no ranges");
    assert!(text.contains("Active blocks (1)"), "no block map");
    assert!(text.contains(NUDGE_HOW_TO_COMPRESS), "no writing rules");
    // The philosophy left the system section (it was paid twice): the nudge is
    // now its only home, so it must carry it.
    assert!(
        text.contains(compress_tools::COMPRESS_PHILOSOPHY),
        "the philosophy is in NO text: it left the section and the nudge does not carry it"
    );
    assert!(text.contains(FOLD_REQUEST), "no fold request");
    assert!(!text.contains('%'), "a nudge states a percentage:\n{text}");
    // One voice, one header — and never the promise of a stronger alert this
    // fork has no band left to send.
    assert!(text.contains(GENTLE_HEADER));
    assert!(
        !text.contains("stronger alert"),
        "the nudge promises an alert that cannot come"
    );
    let forced = rendered_forced_turn();
    assert!(forced.contains("engine-issued, not a new task"));
    assert!(
        forced.contains(compress_tools::COMPRESS_PHILOSOPHY),
        "the forced turn drops the philosophy"
    );
    assert!(
        forced.contains("Context window: 200000 tokens"),
        "the forced turn drops the window line"
    );
    assert!(
        forced.contains("m00001–m00042  42 msgs  12.0K"),
        "the forced turn drops the ranges"
    );
    assert!(
        forced.contains("Active blocks (1)"),
        "the forced turn drops the block map"
    );
    assert!(
        !forced.contains('%'),
        "the forced turn states a percentage:\n{forced}"
    );
    // The two paths must agree on the rules, not merely both be non-empty.
    let nudge = rendered_nudge();
    for (clause, needle) in ACP_FOLD_CLAUSES {
        assert!(
            nudge.contains(needle) && forced.contains(needle),
            "`{clause}` is missing from one of the two fold texts"
        );
    }
}

/// `ACP_TAGS` promised that citing any message of a unit covers the whole unit.
/// It is false for exactly one unit — a `compress`/`decompress` exchange — and
/// the planner is what makes it false (`plan::widen`, decision F: an ACP call
/// never pulls its result in, an aged ACP result does pull its call).
#[test]
fn acp_tags_names_the_one_unit_it_cannot_split() {
    let tags = compress_tools::ACP_TAGS;
    assert!(
        tags.contains("a `compress`/`decompress` exchange is never whole"),
        "ACP_TAGS still promises a unit it cannot deliver: {tags}"
    );
    assert!(
        tags.contains("naming its CALL folds the call alone"),
        "the exception must say which half does what: {tags}"
    );
}

/// The doctrine outlaws a percentage and a tier ladder this fork does not have
/// (there is no `full`, no partial restore: a block is unmasked). Both are one
/// word away from creeping back into the texts read at a fold.
#[test]
fn the_fold_prose_names_no_tier_and_no_percentage() {
    let texts = fold_texts();
    for (where_, text) in texts {
        assert!(!text.contains('%'), "{where_} states a percentage");
        assert!(
            !text.contains("tier"),
            "{where_} promises tiers this fork has not got"
        );
    }
}

/// Decision `cache-suffixe`: a fold is paid by what it LEAVES behind it, not by
/// where it starts, so the prose sells `one call` up to the newest foldable
/// range — and it never bills a fold on every later turn (FALSE: only the call
/// right after the fold re-writes, then the new prefix is hot).
///
/// Failure list (written before the code):
///  a. the cost bullet keeps the reference's claim that every later turn re-pays
///     what follows the fold, which bills a fold at ~10x its cost;
///  b. the cost bullet stops naming what a fold is actually paid on (the tokens
///     it leaves behind), so a model reads "compression saves tokens" again;
///  c. the cost bullet loses the planner's floor (1 250), the number
///     `the_prose_floor_is_the_planners_constant` pins;
///  d. the fold request keeps ordering the OLDEST ranges, the one instruction
///     that pushes the expensive shape;
///  e. one voice stops saying `one call` while the other still does.
#[test]
fn the_fold_prose_prices_a_fold_by_what_it_leaves_behind() {
    let prose = compress_tools::WHEN_NOT_TO_COMPRESS;
    assert!(
        !prose.contains("every later turn re-pays"),
        "a: the prose still bills the fold on every later turn: {prose}"
    );
    assert!(
        prose.contains("fold up to the newest foldable range, in ONE call"),
        "b: the prose must say what a fold is paid on: {prose}"
    );
    assert!(
        prose.contains("under 1 250 tokens"),
        "c: the fold floor left the cost bullet: {prose}"
    );
    for (where_, text) in [
        ("the section", prose),
        ("the fold request", FOLD_REQUEST),
        ("the forced turn", FORCED_TURN_REQUEST),
    ] {
        assert!(
            !text.contains("oldest consumed"),
            "d: {where_} still orders the OLDEST ranges, which is the shape that pays twice: {text}"
        );
    }
    assert!(
        FOLD_REQUEST.contains("ending at the newest foldable one")
            && FORCED_TURN_REQUEST.contains("ending at the newest foldable one"),
        "e: neither fold voice may stop asking for the newest foldable range"
    );
}

/// The prose states the floor the planner enforces: the "1 250" in
/// `WHEN_NOT_TO_COMPRESS` IS `range::MIN_COVERAGE_TOKENS`, not a number someone
/// typed once and forgot when the constant moved.
#[test]
fn the_prose_floor_is_the_planners_constant() {
    let floor = uh_core::MIN_COVERAGE_TOKENS;
    let expected = format!("under {} {} tokens", floor / 1_000, floor % 1_000);
    assert!(
        uh_core::prompts::compress_tools::WHEN_NOT_TO_COMPRESS.contains(&expected),
        "the prose must state the planner's own floor ({expected})"
    );
}

/// FRAGMENT\_FAILURES: "Your summary is the ONLY record" is FALSE in the request
/// that carries it — `ACP_TAGS` says the originals stay in the session log,
/// `DECOMPRESS_DESCRIPTION` and `SEARCH_CONTEXT_DESCRIPTION` are in the same
/// tool list. The two texts contradicted each other by construction; this test
/// is what keeps the correction from being undone by a "punchier" rewrite.
#[test]
fn the_summary_alone_claim_matches_the_rest_of_the_request() {
    let prose = acp_prose();
    for lie in ["ONLY record", "the only record", "only record of"] {
        assert!(
            !prose.contains(lie),
            "a text still claims the summary is the ONLY record ({lie:?}) while the session \
             log, `decompress` and `search_context` are served in the same request"
        );
    }
    assert!(
        prose.contains("The originals stay in the session log"),
        "the prose must say where the originals went, since `decompress` brings them back"
    );
}

/// The other half of the same contract: the rules that were NOT moved are still
/// where the model reads them on every request, and the moved ones are gone —
/// a rewrite that empties the section would otherwise pass the guard above
/// through the nudge alone.
#[test]
fn the_acp_section_keeps_its_own_rules() {
    let section = acp_section_prose();
    for (rule, needle) in [
        (
            "the <acp> tag contract",
            "NEVER echo, repeat, or reference these XML tags",
        ),
        (
            "the ban on a hand-written fold line",
            "a hand-written one folds nothing",
        ),
        ("the when-not-to gate", "WHEN NOT TO COMPRESS"),
        ("the fold floor", "under 1 250 tokens"),
        (
            "the summary-is-history guard",
            "COMPRESSION SUMMARIES IN CONTEXT",
        ),
        ("the engine-fallback warning", "compacted by the engine"),
        (
            "the four-tool roster",
            "`search_context` finds a block by keyword",
        ),
    ] {
        assert!(
            section.contains(needle),
            "the ACP section lost `{rule}` (needle {needle:?}): it is paid on every \
             request because it is read then"
        );
    }
    for tool in ["compress", "decompress", "search_context", "acp_status"] {
        assert!(section.contains(tool), "the roster must name {tool}");
    }
}
