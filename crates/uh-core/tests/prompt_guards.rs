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
use uh_core::prompts::layers::{self, CORE_LAYER};
use uh_core::prompts::system_prompt::{
    system_prompt_breakdown, BuildSystemPromptOptions, SegmentKind,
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

    // Nothing phantom: every documented token exists on the real surface
    // (as the exact token, or an entry point of an allowed module).
    for token in &documented {
        let root = token.split('.').next().expect("non-empty token");
        let known = allowed.contains(token)
            || allowed.contains(root)
            || allowed
                .iter()
                .any(|candidate| candidate.starts_with(&format!("{root}.")));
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
/// on its own), plus the Unharnessed-only `todo` planning skill and the
/// `ledger` skill for durable decisions across compactions. Keep this
/// inventory in sync when adding or removing a bundled skill.
const TS_PACKAGED_SKILL_SET: &[&str] = &["attach-image", "ledger", "mcp", "todo"];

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
        "Use this to call tools on the user's MCP services."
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
/// tag section, the philosophy and how-to, and the four tool descriptions.
fn acp_prose() -> String {
    [
        compress_tools::ACP_TAGS,
        compress_tools::COMPRESS_PHILOSOPHY,
        compress_tools::HOW_TO_COMPRESS_SHORT,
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

/// The parameter names a call's arguments spell: the leading identifier of
/// each top-level part (`{ blockIds: [...] }` -> `blockIds`, `toFile` ->
/// `toFile`); values, arrays and strings contribute nothing.
fn cited_keys(arguments: &str) -> Vec<String> {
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
        .iter()
        .filter_map(|part| {
            let trimmed = part.trim_start_matches(['{', '(', ' ']);
            if trimmed.starts_with('"') || trimmed.starts_with('[') {
                return None;
            }
            let key: String = trimmed
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect();
            if key.is_empty() || key.starts_with(|ch: char| ch.is_ascii_digit()) {
                None
            } else {
                Some(key)
            }
        })
        .collect()
}

/// Every key the prose spells inside a `tool(...)` call, for that tool.
fn prose_cites(prose: &str, tool: &str) -> BTreeSet<String> {
    call_arguments(prose, tool)
        .iter()
        .flat_map(|arguments| cited_keys(arguments))
        .collect()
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

/// The prose never teaches a parameter the registered schema does not
/// declare: this is exactly what `decompress({ blockIds: [...] })` against a
/// `blockId`-only schema used to violate.
#[test]
fn acp_prose_cites_only_parameters_the_schema_declares() {
    let contracts = uh_core::acp_tool_contracts();
    let prose = acp_prose();
    let mut cited_any = false;
    for contract in &contracts {
        let declared = schema_properties(contract);
        for cited in prose_cites(&prose, &contract.name) {
            cited_any = true;
            assert!(
                declared.contains(&cited),
                "the prose calls {} with parameter {cited:?}, which its schema does not declare \
                 (declared: {declared:?}) — teach the schema or stop teaching the parameter",
                contract.name
            );
        }
    }
    assert!(
        cited_any,
        "the guard extracted no parameter from the prose; it would be vacuous"
    );
}

/// The schema never advertises a parameter the prose never names: a phantom
/// knob (`full`, once) is a promise no executor has to keep.
#[test]
fn acp_schema_declares_only_parameters_the_prose_cites() {
    let contracts = uh_core::acp_tool_contracts();
    let prose = acp_prose();
    for contract in &contracts {
        for advertised in schema_properties(contract) {
            let named = prose_cites(&prose, &contract.name).contains(&advertised)
                || prose.contains(&advertised);
            assert!(
                named,
                "{} advertises parameter {advertised:?} that no prose ever names — remove the \
                 phantom parameter or teach it",
                contract.name
            );
        }
    }
}
