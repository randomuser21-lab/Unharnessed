//! User MCP server management, ported from `core/mcp/mcp-command.ts` together
//! with the minimal `mcpServers` settings store it reads and writes.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};

use crate::config::get_agent_dir;
use uh_core::mcp::{EnvRef, McpServerConfig};
use uh_core::settings::{SettingsManager, SettingsScope, SettingsStorage};

fn is_valid_env_name(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn settings_path() -> PathBuf {
    get_agent_dir().join("settings.json")
}

/// Locked read/modify/write of the global settings document. The TS `mcp`
/// command flushes through the settings manager, whose writes hold the
/// proper-lockfile directory lock on `settings.json` (`acquireLockSyncWithRetry`);
/// writes here must hold the same cross-process lock so TS and Rust never
/// race on the same document. `mutate` returns whether the document changed
/// (an unchanged document is not rewritten) plus an outcome captured from
/// *inside* the transaction, so a presence decision can never go stale
/// between an unlocked read and the write. A `mutate` error leaves the file
/// unchanged and surfaces. The storage re-invokes the mutator when a racing
/// first writer lands mid-acquisition, so the mutator must be idempotent for
/// the same input document; the last invocation's outcome is authoritative.
fn mutate_global_settings<T>(
    mut mutate: impl FnMut(&mut serde_json::Value) -> Result<(bool, T)>,
) -> Result<T> {
    let storage = uh_core::settings::FileSettingsStorage::new(
        std::env::current_dir().context("resolving the current directory")?,
        get_agent_dir(),
    );
    let mut failure: Option<anyhow::Error> = None;
    let mut outcome: Option<T> = None;
    storage
        .with_lock(uh_core::settings::SettingsScope::Global, &mut |current| {
            // Absent/empty is an empty document; present-but-unparseable
            // fails the transaction (no write-back derived from it).
            let mut settings = match &current {
                None => serde_json::json!({}),
                Some(content) if content.trim().is_empty() => serde_json::json!({}),
                Some(content) => match serde_json::from_str::<serde_json::Value>(content) {
                    Ok(settings) => settings,
                    Err(error) => {
                        failure = Some(anyhow!("parsing {}: {error}", settings_path().display()));
                        return None;
                    }
                },
            };
            match mutate(&mut settings) {
                Ok((changed, value)) => {
                    let content = if changed {
                        match serde_json::to_string_pretty(&without_nulls(settings)) {
                            Ok(content) => Some(content),
                            Err(error) => {
                                failure = Some(error.into());
                                return None;
                            }
                        }
                    } else {
                        None
                    };
                    outcome = Some(value);
                    content
                }
                Err(error) => {
                    failure = Some(error);
                    None
                }
            }
        })
        .context("updating settings.json")?;
    if let Some(error) = failure {
        return Err(error);
    }
    outcome.ok_or_else(|| anyhow!("settings lock did not run the mutation"))
}

/// Remove every `null` member, at any depth, before writing — the same
/// normalization `SettingsManager`'s write path applies, so `mcp add` never
/// re-emits keys the loader treats as unset.
fn without_nulls(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, without_nulls(value)))
                .collect(),
        ),
        other => other,
    }
}

/// Decode the `mcpServers` container. A *present but non-object* container is
/// an error, exactly as on the write path; an absent container is an empty
/// map. Malformed individual entries are skipped with a warning, exactly like
/// the daemon's `from_settings` reader: one bad entry never hides the others.
/// A `null` entry is unset, not malformed: it is dropped silently.
fn parse_mcp_servers(settings: &serde_json::Value) -> Result<BTreeMap<String, McpServerConfig>> {
    if !settings.is_object() {
        bail!("settings.json must contain a JSON object");
    }
    // An absent container is empty; a `null` one is unset (the settings
    // serialization writes `null` for an unset optional), not malformed.
    let Some(value) = settings.get("mcpServers").filter(|value| !value.is_null()) else {
        return Ok(BTreeMap::new());
    };
    let Some(entries) = value.as_object() else {
        bail!("the mcpServers setting must be a JSON object");
    };
    let entries: serde_json::Map<String, serde_json::Value> = entries
        .iter()
        .filter(|(_, config)| !config.is_null())
        .map(|(name, config)| (name.clone(), config.clone()))
        .collect();
    let mut servers = BTreeMap::new();
    for (name, config) in McpServerConfig::parse_server_entries(Some(&entries)) {
        if config.validate(&name).is_err() {
            tracing::warn!(
                event = "mcp_error",
                server = %name,
                reason = "invalid config",
                "ignoring invalid MCP server config"
            );
            continue;
        }
        servers.insert(name, config);
    }
    Ok(servers)
}

/// The read view of `mcp list` / `mcp get`: the effective servers (the same
/// global + project merge the agent runs with) and the global-only ones, to
/// tell which servers the project scope tunes. A settings file that failed to
/// load is surfaced, never silently shown as defaults.
fn effective_mcp_servers() -> Result<(
    BTreeMap<String, McpServerConfig>,
    BTreeMap<String, McpServerConfig>,
)> {
    let cwd = std::env::current_dir().context("resolving the current directory")?;
    let manager = SettingsManager::create(cwd, get_agent_dir());
    if let Some(error) = manager.errors().first() {
        let scope = match error.scope {
            SettingsScope::Global => "global",
            SettingsScope::Project => "project",
        };
        bail!("reading settings ({scope}): {}", error.message);
    }
    let effective = serde_json::to_value(manager.settings())?;
    let global = serde_json::to_value(manager.global_settings())?;
    Ok((parse_mcp_servers(&effective)?, parse_mcp_servers(&global)?))
}

/// A server entry's enablement, `None` when unset (enabled by default).
fn enabled_state(config: &McpServerConfig) -> Option<bool> {
    match config {
        McpServerConfig::Http { enabled, .. } | McpServerConfig::Stdio { enabled, .. } => *enabled,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetOutcome {
    Added,
    Replaced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveOutcome {
    Removed,
    NotFound,
}

/// Keys that describe how a server is used rather than what it connects to:
/// a `--force` rewrite keeps them across any transport change.
const SETTINGS_ONLY_KEYS: [&str; 5] = [
    "enabled",
    "enabledTools",
    "disabledTools",
    "startupTimeoutMs",
    "callTimeoutMs",
];

/// Keys bound to a server's identity: an endpoint's credentials, a command's
/// argv/environment. A rewrite that changes the identity drops them.
const HTTP_IDENTITY_KEYS: [&str; 3] = ["headers", "bearerTokenEnvVar", "oauth"];
const STDIO_IDENTITY_KEYS: [&str; 3] = ["args", "cwd", "env"];

/// A stdio entry's argv, an absent list being the empty one.
fn args_of(entry: &serde_json::Map<String, serde_json::Value>) -> &[serde_json::Value] {
    entry
        .get("args")
        .and_then(serde_json::Value::as_array)
        .map_or(&[], Vec::as_slice)
}

/// The entry a `--force` write leaves in place: settings-only keys always
/// survive; with the same transport the existing object is the base, except
/// for the fields bound to an identity the command changed (a bearer must not
/// follow a new URL, an argv must not follow a new command); a different
/// transport replaces the transport keys wholesale.
fn merge_server_entry(
    existing: &serde_json::Value,
    value: &serde_json::Value,
) -> serde_json::Value {
    let (Some(old), Some(new)) = (existing.as_object(), value.as_object()) else {
        return value.clone();
    };
    let transport = new.get("type").and_then(serde_json::Value::as_str);
    let mut merged = serde_json::Map::new();
    for key in SETTINGS_ONLY_KEYS {
        if let Some(setting) = old.get(key) {
            merged.insert(key.to_string(), setting.clone());
        }
    }
    if old.get("type") == new.get("type") {
        let identity_changed = match transport {
            Some("http") => old.get("url") != new.get("url"),
            // The argv is part of a stdio server's identity: an absent list
            // is the empty one, so dropping the old args counts as a change.
            _ => old.get("command") != new.get("command") || args_of(old) != args_of(new),
        };
        let dropped: &[&str] = if identity_changed {
            match transport {
                Some("http") => &HTTP_IDENTITY_KEYS,
                _ => &STDIO_IDENTITY_KEYS,
            }
        } else {
            &[]
        };
        for (key, setting) in old {
            if SETTINGS_ONLY_KEYS.contains(&key.as_str()) || dropped.contains(&key.as_str()) {
                continue;
            }
            merged.insert(key.clone(), setting.clone());
        }
    }
    merged.extend(new.iter().map(|(key, value)| (key.clone(), value.clone())));
    serde_json::Value::Object(merged)
}

/// The pure transform behind `set_global_mcp_server`. Kept separate from the
/// locked I/O so the presence decision is testable; it ALWAYS runs inside the
/// settings lock, so `force` is checked against the document actually about
/// to be written.
fn apply_set(
    settings: &mut serde_json::Value,
    name: &str,
    value: &serde_json::Value,
    force: bool,
) -> Result<SetOutcome> {
    let servers = settings
        .as_object_mut()
        .ok_or_else(|| anyhow!("settings.json must contain a JSON object"))?
        .entry("mcpServers".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(map) = servers.as_object_mut() else {
        bail!("the mcpServers setting must be a JSON object");
    };
    // A `null` entry is unset, not an existing server (the loader treats it
    // that way), so it neither blocks the add nor needs `--force`.
    let Some(existing) = map.get(name).filter(|value| !value.is_null()) else {
        map.insert(name.to_string(), value.clone());
        return Ok(SetOutcome::Added);
    };
    if !force {
        bail!("MCP server \"{name}\" already exists. Use --force to replace it.");
    }
    let merged = merge_server_entry(existing, value);
    // The merged entry is what lands on disk: re-parse and validate it, so an
    // invalid value inherited from the existing entry (a bad timeout, an
    // empty URL) is refused instead of being rewritten as "Replaced". The
    // message names fields only, never values.
    let checked: McpServerConfig = serde_json::from_value(merged.clone())
        .map_err(|_| anyhow!("MCP server \"{name}\": the merged entry is not a valid config"))?;
    checked
        .validate(name)
        .map_err(|error| anyhow!("MCP server \"{name}\": {error}"))?;
    map.insert(name.to_string(), merged);
    Ok(SetOutcome::Replaced)
}

fn set_global_mcp_server(name: &str, config: &McpServerConfig, force: bool) -> Result<SetOutcome> {
    let value = serde_json::to_value(config)?;
    mutate_global_settings(|settings| {
        let outcome = apply_set(settings, name, &value, force)?;
        Ok((true, outcome))
    })
}

/// The pure transform behind `remove_global_mcp_server`; like `apply_set`, it
/// runs inside the settings lock. A missing `mcpServers` key means "nothing
/// to remove", but a present non-object container gets the same refusal
/// `add` gives. `NotFound` leaves the document untouched (no rewrite).
fn apply_remove(settings: &mut serde_json::Value, name: &str) -> Result<RemoveOutcome> {
    let Some(root) = settings.as_object_mut() else {
        bail!("settings.json must contain a JSON object");
    };
    let Some(servers) = root.get_mut("mcpServers") else {
        return Ok(RemoveOutcome::NotFound);
    };
    let Some(map) = servers.as_object_mut() else {
        bail!("the mcpServers setting must be a JSON object");
    };
    Ok(if map.remove(name).is_some() {
        RemoveOutcome::Removed
    } else {
        RemoveOutcome::NotFound
    })
}

fn remove_global_mcp_server(name: &str) -> Result<RemoveOutcome> {
    mutate_global_settings(|settings| {
        let outcome = apply_remove(settings, name)?;
        Ok((outcome == RemoveOutcome::Removed, outcome))
    })
}

/// Run an `mcp <add|list|get|remove>` command; the returned message is printed
/// by the caller, and errors are printed as `Error: <message>` with exit 1.
pub fn run_mcp_management_command(args: &[String]) -> Result<String> {
    let action = args.first().map_or("-", String::as_str);
    let name = args.get(1).map_or("-", String::as_str);
    tracing::info!(
        target: "harness.cli",
        event = "mcp_command",
        action,
        service = name,
    );
    let outcome = run_mcp_management_command_inner(args);
    if let Err(error) = &outcome {
        tracing::error!(
            target: "harness.cli",
            event = "mcp_error",
            action,
            service = name,
            error = %error,
        );
    }
    outcome
}

fn run_mcp_management_command_inner(args: &[String]) -> Result<String> {
    let action = args.first().map_or_default(String::as_str);
    match action {
        "list" => {
            require_count(args, 1, "mcp list")?;
            let (effective, global) = effective_mcp_servers()?;
            Ok(format_mcp_server_list(&effective, &global))
        }
        "get" => {
            require_count(args, 2, "mcp get <name>")?;
            let name = validate_name(&args[1])?;
            let (effective, global) = effective_mcp_servers()?;
            let Some(config) = effective.get(name) else {
                if global.contains_key(name) {
                    bail!("MCP server \"{name}\": the effective configuration is invalid.");
                }
                bail!("MCP server \"{name}\" was not found.");
            };
            config
                .validate(name)
                .map_err(|error| anyhow!("MCP server \"{name}\": {error}"))?;
            let mut text = format_mcp_server(name, config);
            if global.get(name) != Some(config) {
                text.push_str("\n  scope: project settings override this server");
            }
            Ok(text)
        }
        "remove" => {
            require_count(args, 2, "mcp remove <name>")?;
            let name = validate_name(&args[1])?;
            match remove_global_mcp_server(name)? {
                RemoveOutcome::Removed => Ok(format!("Removed MCP server \"{name}\".")),
                RemoveOutcome::NotFound => bail!("MCP server \"{name}\" was not found."),
            }
        }
        "add" => {
            let (name, config, force) = parse_mcp_add_args(&args[1..])?;
            config
                .validate(name)
                .map_err(|error| anyhow!("MCP server \"{name}\": {error}"))?;
            // Write first: a failed write leaves the entry untouched.
            // `force` and the added/replaced decision are made inside the
            // same lock as the write.
            let outcome = set_global_mcp_server(name, &config, force)?;
            // A replaced entry removes nothing: `AuthStorage` in this
            // binary is an in-memory shim that ignores auth.json, so there
            // is no stored credential to drop (or reuse) here.
            Ok(format!(
                "{} MCP server \"{name}\".",
                match outcome {
                    SetOutcome::Replaced => "Replaced",
                    SetOutcome::Added => "Added",
                }
            ))
        }
        _ => bail!("Usage: mcp <add|list|get|remove>."),
    }
}

fn format_mcp_server_list(
    servers: &BTreeMap<String, McpServerConfig>,
    global: &BTreeMap<String, McpServerConfig>,
) -> String {
    if servers.is_empty() {
        return "No MCP servers in the effective settings.".to_string();
    }
    let mut lines = vec!["MCP servers (effective settings):".to_string()];
    lines.extend(servers.iter().map(|(name, config)| {
        let state = match enabled_state(config) {
            Some(false) => " (disabled)",
            _ => "",
        };
        let origin = if global.get(name) == Some(config) {
            ""
        } else {
            " [project]"
        };
        format!("{name}: {}{state}{origin}", config.server_type())
    }));
    lines.join("\n")
}

/// One server's settings for `mcp get`: the transport and endpoint, then the
/// optional settings that are set. Credential-bearing fields show only where
/// they come from - the bearer env var's name, the env refs' names, the
/// header names - never a value.
fn format_mcp_server(name: &str, config: &McpServerConfig) -> String {
    let mut lines = vec![format!("{name}: {}", config.server_type())];
    let (enabled, enabled_tools, disabled_tools, startup_timeout_ms, call_timeout_ms) = match config
    {
        McpServerConfig::Http {
            url,
            headers,
            bearer_token_env_var,
            oauth,
            enabled,
            enabled_tools,
            disabled_tools,
            startup_timeout_ms,
            call_timeout_ms,
        } => {
            lines.push(format!("  url: {url}"));
            if let Some(headers) = headers {
                let mut names: Vec<&str> = headers.keys().map(String::as_str).collect();
                names.sort_unstable();
                if !names.is_empty() {
                    lines.push(format!("  headers: {}", names.join(", ")));
                }
            }
            if let Some(env_var) = bearer_token_env_var {
                lines.push(format!("  bearer token env var: {env_var}"));
            }
            if *oauth == Some(true) {
                lines.push("  oauth: required".to_string());
            }
            (
                enabled,
                enabled_tools,
                disabled_tools,
                startup_timeout_ms,
                call_timeout_ms,
            )
        }
        McpServerConfig::Stdio {
            command,
            args,
            cwd,
            env,
            enabled,
            enabled_tools,
            disabled_tools,
            startup_timeout_ms,
            call_timeout_ms,
        } => {
            let invocation = std::iter::once(command.as_str())
                .chain(args.iter().flatten().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(format!("  command: {invocation}"));
            if let Some(cwd) = cwd {
                lines.push(format!("  cwd: {cwd}"));
            }
            if let Some(env) = env {
                let mut refs: Vec<String> = env
                    .iter()
                    .map(|(child, source)| format!("{child} (from {})", source.env))
                    .collect();
                refs.sort();
                if !refs.is_empty() {
                    lines.push(format!("  env: {}", refs.join(", ")));
                }
            }
            (
                enabled,
                enabled_tools,
                disabled_tools,
                startup_timeout_ms,
                call_timeout_ms,
            )
        }
    };
    if *enabled == Some(false) {
        lines.push("  enabled: false".to_string());
    }
    if let Some(tools) = enabled_tools.as_ref().filter(|tools| !tools.is_empty()) {
        lines.push(format!("  enabled tools: {}", tools.join(", ")));
    }
    if let Some(tools) = disabled_tools.as_ref().filter(|tools| !tools.is_empty()) {
        lines.push(format!("  disabled tools: {}", tools.join(", ")));
    }
    if let Some(timeout) = startup_timeout_ms {
        lines.push(format!("  startup timeout: {timeout} ms"));
    }
    if let Some(timeout) = call_timeout_ms {
        lines.push(format!("  call timeout: {timeout} ms"));
    }
    lines.join("\n")
}

fn require_count(args: &[String], count: usize, usage: &str) -> Result<()> {
    if args.len() != count {
        bail!("Usage: {usage}");
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<&str> {
    if McpServerConfig::is_valid_server_name(name, McpServerConfig::SERVER_NAME_MAX) {
        Ok(name)
    } else {
        bail!("MCP server names must be 1-64 letters, numbers, underscores, or hyphens and start with a letter or number.")
    }
}

fn parse_mcp_add_args(args: &[String]) -> Result<(&str, McpServerConfig, bool)> {
    let name = validate_name(args.first().map_or("", String::as_str))?;
    let separator = args.iter().position(|arg| arg == "--");
    let option_args = &args[1..separator.unwrap_or(args.len())];
    let command_args: &[String] = separator.map_or(&[], |sep| &args[sep + 1..]);
    let mut url: Option<String> = None;
    let mut bearer_token_env_var: Option<String> = None;
    let mut force = false;
    let mut cwd: Option<String> = None;
    let mut env: BTreeMap<String, EnvRef> = BTreeMap::new();
    let mut seen_options: Vec<&str> = Vec::new();

    let mut index = 0;
    while index < option_args.len() {
        let option = option_args[index].as_str();
        if option != "--env" && seen_options.contains(&option) {
            bail!("Duplicate MCP add option: {option}");
        }
        seen_options.push(option);
        if option == "--force" {
            force = true;
            index += 1;
            continue;
        }
        if option != "--url"
            && option != "--bearer-token-env-var"
            && option != "--cwd"
            && option != "--env"
        {
            bail!("Unknown MCP add option: {option}");
        }
        let Some(value) = option_args.get(index + 1).filter(|v| !v.is_empty()) else {
            bail!("{option} requires a value.");
        };
        match option {
            "--url" => url = Some(value.clone()),
            "--bearer-token-env-var" => {
                bearer_token_env_var = Some(validate_env_name(value, option)?);
            }
            "--cwd" => cwd = Some(value.clone()),
            _ => {
                let equals = value.find('=').filter(|&e| e > 0 && e < value.len() - 1);
                let Some(equals) = equals else {
                    bail!("--env must use CHILD=SOURCE, where both sides are environment variable names.");
                };
                let child = validate_env_name(&value[..equals], "--env child")?;
                let source = validate_env_name(&value[equals + 1..], "--env source")?;
                if env.contains_key(child.as_str()) {
                    bail!("Duplicate child environment variable: {child}");
                }
                env.insert(child, EnvRef { env: source });
            }
        }
        index += 2;
    }

    if separator.is_some() {
        if url.is_some() || bearer_token_env_var.is_some() {
            bail!("Stdio MCP servers cannot use HTTP options.");
        }
        let command = command_args.first().filter(|c| !c.trim().is_empty());
        let Some(command) = command else {
            bail!("A command is required after --.");
        };
        return Ok((
            name,
            McpServerConfig::Stdio {
                command: command.clone(),
                args: (!command_args[1..].is_empty()).then(|| command_args[1..].to_vec()),
                cwd,
                env: (!env.is_empty()).then(|| env.into_iter().collect()),
                enabled: None,
                enabled_tools: None,
                disabled_tools: None,
                startup_timeout_ms: None,
                call_timeout_ms: None,
            },
            force,
        ));
    }

    if cwd.is_some() || !env.is_empty() {
        bail!("--cwd and --env require a stdio command after --.");
    }
    let Some(url) = url else {
        bail!("Use --url <url> for HTTP or -- <command> [args...] for stdio.");
    };
    Ok((
        name,
        McpServerConfig::Http {
            url: McpServerConfig::parse_http_url(&url)
                .map(|parsed| parsed.to_string())
                .map_err(|error| anyhow!("{error}"))?,
            headers: None,
            bearer_token_env_var,
            oauth: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
        force,
    ))
}

fn validate_env_name(value: &str, option: &str) -> Result<String> {
    if is_valid_env_name(value) {
        Ok(value.to_string())
    } else {
        bail!("{option} requires an environment variable name.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The command's own shorthands for the shared grammar/parser.
    fn is_valid_server_name(name: &str) -> bool {
        McpServerConfig::is_valid_server_name(name, McpServerConfig::SERVER_NAME_MAX)
    }

    fn validate_http_url(value: &str) -> Result<String> {
        McpServerConfig::parse_http_url(value)
            .map(|url| url.to_string())
            .map_err(|error| anyhow!("{error}"))
    }

    #[test]
    fn settings_roundtrip() {
        let value: BTreeMap<String, McpServerConfig> = serde_json::from_value(serde_json::json!({
            "y": {"type": "http", "url": "https://example.com/mcp"},
            "z": {
                "type": "stdio",
                "command": "npx",
                "args": ["-y", "server"],
                "env": {"TOKEN": {"env": "API_TOKEN"}}
            }
        }))
        .unwrap();
        assert!(matches!(
            value.get("y"),
            Some(McpServerConfig::Http { url, .. }) if url == "https://example.com/mcp"
        ));
        assert!(matches!(
            value.get("z"),
            Some(McpServerConfig::Stdio { env, .. })
                if env.as_ref().and_then(|env| env.get("TOKEN"))
                    == Some(&EnvRef { env: "API_TOKEN".to_string() })
        ));
        let serialized = serde_json::to_value(&value).unwrap();
        assert_eq!(
            serialized,
            serde_json::json!({
                "y": {"type": "http", "url": "https://example.com/mcp"},
                "z": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "server"],
                    "env": {"TOKEN": {"env": "API_TOKEN"}}
                }
            })
        );
    }

    /// The CLI write path and the daemon read path share one type: the JSON
    /// `mcp add` produces must round-trip through `uh_core` with the runtime's
    /// camelCase key (a local `snake_case` copy wrote `bearer_token_env_var`,
    /// which the daemon silently ignored).
    #[test]
    fn added_http_config_roundtrips_through_the_core_type() {
        let args = [
            "demo",
            "--url",
            "https://example.test/mcp",
            "--bearer-token-env-var",
            "TOKEN",
        ]
        .map(String::from);
        let (_, config, _) = parse_mcp_add_args(&args).unwrap();
        let value = serde_json::to_value(&config).unwrap();
        assert_eq!(value["bearerTokenEnvVar"], "TOKEN");
        let parsed: McpServerConfig = serde_json::from_value(value).unwrap();
        let McpServerConfig::Http {
            bearer_token_env_var,
            ..
        } = parsed
        else {
            panic!("expected an http config");
        };
        assert_eq!(bearer_token_env_var, Some("TOKEN".to_string()));
    }

    /// One malformed entry must not hide the valid ones: the daemon skips it
    /// with a warning, so `mcp list`/`mcp get` must agree.
    #[test]
    fn invalid_entries_are_skipped_one_by_one() {
        let servers = parse_mcp_servers(&serde_json::json!({
            "mcpServers": {
                "valid": {"type": "http", "url": "https://e.example/mcp"},
                "invalid": {"type": "http"}
            }
        }))
        .unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers["valid"].server_type(), "http");
        assert!(!servers.contains_key("invalid"));
    }

    /// `mcp add --force` updates the entry instead of replacing it: fields the
    /// command line cannot express survive, including `enabled: false`, but a
    /// credential bound to the old endpoint never follows a new URL.
    #[test]
    fn force_keeps_settings_and_drops_credentials_bound_to_the_old_target() {
        let mut settings = serde_json::json!({
            "mcpServers": {
                "s": {
                    "type": "http",
                    "url": "https://old.example/mcp",
                    "headers": {"X-Test": "1"},
                    "oauth": true,
                    "enabled": false,
                    "enabledTools": ["tool"],
                    "startupTimeoutMs": 1000
                }
            }
        });
        let value = serde_json::json!({"type": "http", "url": "https://new.example/mcp"});
        assert_eq!(
            apply_set(&mut settings, "s", &value, true).unwrap(),
            SetOutcome::Replaced
        );
        // The endpoint changed: its headers and login marker are gone, the
        // server's settings survive.
        assert_eq!(
            settings["mcpServers"]["s"],
            serde_json::json!({
                "type": "http",
                "url": "https://new.example/mcp",
                "enabled": false,
                "enabledTools": ["tool"],
                "startupTimeoutMs": 1000
            })
        );

        // The same endpoint keeps its credential fields.
        let mut settings = serde_json::json!({
            "mcpServers": {
                "s": {"type": "http", "url": "https://same.example/mcp", "headers": {"X-Test": "1"}, "enabled": false}
            }
        });
        let value = serde_json::json!({"type": "http", "url": "https://same.example/mcp", "bearerTokenEnvVar": "TOKEN"});
        apply_set(&mut settings, "s", &value, true).unwrap();
        assert_eq!(
            settings["mcpServers"]["s"],
            serde_json::json!({
                "type": "http",
                "url": "https://same.example/mcp",
                "headers": {"X-Test": "1"},
                "enabled": false,
                "bearerTokenEnvVar": "TOKEN"
            })
        );

        // A transport change drops the old transport's keys but keeps the
        // settings-only ones (a disabled server is not silently re-enabled).
        let mut settings = serde_json::json!({
            "mcpServers": {"s": {"type": "stdio", "command": "old", "args": ["a"], "enabled": false}}
        });
        assert_eq!(
            apply_set(&mut settings, "s", &value, true).unwrap(),
            SetOutcome::Replaced
        );
        assert_eq!(
            settings["mcpServers"]["s"],
            serde_json::json!({
                "type": "http",
                "url": "https://same.example/mcp",
                "bearerTokenEnvVar": "TOKEN",
                "enabled": false
            })
        );

        // A new command does not inherit the old command's argv or env.
        let mut settings = serde_json::json!({
            "mcpServers": {"s": {"type": "stdio", "command": "old", "args": ["--dangerous"], "env": {"K": {"env": "SRC"}}}}
        });
        let value = serde_json::json!({"type": "stdio", "command": "new"});
        apply_set(&mut settings, "s", &value, true).unwrap();
        assert_eq!(
            settings["mcpServers"]["s"],
            serde_json::json!({"type": "stdio", "command": "new"})
        );
    }

    /// `mcp get` must summarize a server honestly without printing a
    /// credential value: bearer/env/header entries show their NAMES only,
    /// and the optional settings appear exactly when they are set.
    #[test]
    fn server_detail_names_credentials_without_their_values() {
        let http = McpServerConfig::Http {
            url: "https://example.test/mcp".to_string(),
            headers: Some(std::collections::HashMap::from([
                ("X-Api-Key".to_string(), "header-secret".to_string()),
                ("X-Team".to_string(), "team-secret".to_string()),
            ])),
            bearer_token_env_var: Some("MCP_TOKEN".to_string()),
            oauth: None,
            enabled: Some(false),
            enabled_tools: Some(vec!["search".to_string()]),
            disabled_tools: Some(vec!["delete".to_string()]),
            startup_timeout_ms: Some(5000),
            call_timeout_ms: Some(1500),
        };
        let text = format_mcp_server("remote", &http);
        assert!(text.starts_with("remote: http\n"), "{text}");
        for expected in [
            "url: https://example.test/mcp",
            "headers: X-Api-Key, X-Team",
            "bearer token env var: MCP_TOKEN",
            "enabled: false",
            "enabled tools: search",
            "disabled tools: delete",
            "startup timeout: 5000 ms",
            "call timeout: 1500 ms",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        assert!(!text.contains("header-secret"), "{text}");
        assert!(!text.contains("team-secret"), "{text}");

        let stdio = McpServerConfig::Stdio {
            command: "npx".to_string(),
            args: Some(vec!["-y".to_string(), "server".to_string()]),
            cwd: Some("/tmp".to_string()),
            env: Some(std::collections::HashMap::from([(
                "TOKEN".to_string(),
                EnvRef {
                    env: "API_TOKEN".to_string(),
                },
            )])),
            enabled: None,
            enabled_tools: Some(vec![]),
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        };
        let text = format_mcp_server("local", &stdio);
        assert!(text.starts_with("local: stdio\n"), "{text}");
        for expected in ["command: npx -y server", "cwd: /tmp", "env: TOKEN (from API_TOKEN)"] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        // Unset settings (and an empty tool filter) stay out.
        assert!(!text.contains("enabled"), "{text}");
        assert!(!text.contains("timeout"), "{text}");
    }

    #[test]
    fn name_patterns() {
        assert!(is_valid_server_name("a"));
        assert!(is_valid_server_name("A-b_9"));
        assert!(!is_valid_server_name(""));
        assert!(!is_valid_server_name("-abc"));
        assert!(!is_valid_server_name("a".repeat(65).as_str()));
    }

    #[test]
    fn http_url_validation() {
        assert_eq!(
            validate_http_url("https://example.com/mcp").unwrap(),
            "https://example.com/mcp"
        );
        assert_eq!(
            validate_http_url("http://localhost:8080").unwrap(),
            "http://localhost:8080/"
        );
        let err = validate_http_url("notaurl").unwrap_err().to_string();
        assert_eq!(err, "Invalid MCP URL");
        let err = validate_http_url("ftp://example.com")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "MCP URL must be an http(s) URL without embedded credentials."
        );
        let err = validate_http_url("http://u:p@example.com")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "MCP URL must be an http(s) URL without embedded credentials."
        );
        let err = validate_http_url("http://").unwrap_err().to_string();
        assert_eq!(err, "Invalid MCP URL");
        let err = validate_http_url("https:///").unwrap_err().to_string();
        assert_eq!(err, "Invalid MCP URL");
        assert_eq!(
            validate_http_url("http:///localhost").unwrap(),
            "http://localhost/"
        );

        // Failures from the audit: a bad port is rejected, and accepted URLs
        // are normalized the way `new URL()` normalizes them.
        assert_eq!(
            validate_http_url("http://localhost:80/x").unwrap(),
            "http://localhost/x"
        );
        assert_eq!(validate_http_url("https://h:443/x").unwrap(), "https://h/x");
        assert_eq!(
            validate_http_url("http://localhost/a/../b").unwrap(),
            "http://localhost/b"
        );
        assert_eq!(
            validate_http_url("http://localhost/a b").unwrap(),
            "http://localhost/a%20b"
        );
        assert_eq!(
            validate_http_url("HTTP://LocalHost/MCP").unwrap(),
            "http://localhost/MCP"
        );
        let err = validate_http_url("http://localhost:bad/x")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Invalid MCP URL");

        // The kernel's transport policy: plain http only to a loopback or
        // private host, https anywhere.
        for allowed in [
            "http://127.0.0.1:3000",
            "http://[::1]:3000",
            "http://10.0.0.5/mcp",
            "http://172.16.4.2",
            "http://192.168.1.10",
            "http://169.254.1.1",
        ] {
            assert!(validate_http_url(allowed).is_ok(), "{allowed}");
        }
        let insecure = "MCP endpoint requires https:// (plain http is only allowed for loopback or private hosts).";
        for refused in [
            "http://example.com/mcp",
            "http://8.8.8.8/mcp",
            "http://localhost.example.com",
        ] {
            assert_eq!(
                validate_http_url(refused).unwrap_err().to_string(),
                insecure,
                "{refused}"
            );
        }
    }

    /// A `null` entry is unset, not an existing server: the loader treats it
    /// that way, so `mcp add` must add it without `--force`.
    #[test]
    fn a_null_entry_is_not_an_existing_server() {
        let value = serde_json::json!({"type": "http", "url": "https://e.example/mcp"});
        let mut settings = serde_json::json!({"mcpServers": {"s": null}});
        assert_eq!(
            apply_set(&mut settings, "s", &value, false).unwrap(),
            SetOutcome::Added
        );
        assert_eq!(settings["mcpServers"]["s"], value);
    }

    #[test]
    fn non_object_mcp_servers_is_rejected_on_every_path() {
        let error = parse_mcp_servers(&serde_json::json!({"mcpServers": []}))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "the mcpServers setting must be a JSON object");
        assert!(parse_mcp_servers(&serde_json::json!({}))
            .unwrap()
            .is_empty());

        let mut settings = serde_json::json!({"mcpServers": []});
        let value = serde_json::json!({"type": "http", "url": "https://e.example/mcp"});
        assert_eq!(
            apply_set(&mut settings, "s", &value, false)
                .unwrap_err()
                .to_string(),
            "the mcpServers setting must be a JSON object"
        );
        assert_eq!(
            apply_remove(&mut settings, "s").unwrap_err().to_string(),
            "the mcpServers setting must be a JSON object"
        );
    }

    #[test]
    fn set_and_remove_outcomes_come_from_the_document_under_the_lock() {
        let value = serde_json::json!({"type": "http", "url": "https://e.example/mcp"});
        let mut settings = serde_json::json!({"mcpServers": {}});
        assert_eq!(
            apply_set(&mut settings, "s", &value, false).unwrap(),
            SetOutcome::Added
        );
        assert_eq!(
            apply_set(&mut settings, "s", &value, false)
                .unwrap_err()
                .to_string(),
            "MCP server \"s\" already exists. Use --force to replace it."
        );
        assert_eq!(
            apply_set(&mut settings, "s", &value, true).unwrap(),
            SetOutcome::Replaced
        );
        assert_eq!(
            apply_remove(&mut settings, "s").unwrap(),
            RemoveOutcome::Removed
        );
        assert_eq!(
            apply_remove(&mut settings, "s").unwrap(),
            RemoveOutcome::NotFound
        );
    }

    #[test]
    fn null_members_are_stripped_on_write() {
        let settings = serde_json::json!({
            "defaultModel": null,
            "compaction": {"enabled": true, "reserveTokens": null},
            "mcpServers": {}
        });
        assert_eq!(
            without_nulls(settings),
            serde_json::json!({"compaction": {"enabled": true}, "mcpServers": {}})
        );
    }

    /// How it can fail: `--force` keeps the old argv when the new entry has no
    /// args (args are part of the identity: absent means empty), or keeps
    /// env/cwd when the args change.
    #[test]
    fn force_drops_stdio_identity_fields_when_args_change() {
        // Same command, no args in the new entry: the old argv is dropped.
        let mut settings = serde_json::json!({
            "mcpServers": {"s": {
                "type": "stdio", "command": "run", "args": ["--dangerous"],
                "cwd": "/old", "env": {"K": {"env": "SRC"}}
            }}
        });
        let value = serde_json::json!({"type": "stdio", "command": "run"});
        apply_set(&mut settings, "s", &value, true).unwrap();
        assert_eq!(
            settings["mcpServers"]["s"],
            serde_json::json!({"type": "stdio", "command": "run"}),
            "no args means none, not the old ones"
        );

        // Same command, different args: the old env/cwd go too.
        let mut settings = serde_json::json!({
            "mcpServers": {"s": {
                "type": "stdio", "command": "run", "args": ["--old"],
                "cwd": "/old", "env": {"K": {"env": "SRC"}}
            }}
        });
        let value = serde_json::json!({"type": "stdio", "command": "run", "args": ["--new"]});
        apply_set(&mut settings, "s", &value, true).unwrap();
        assert_eq!(
            settings["mcpServers"]["s"],
            serde_json::json!({"type": "stdio", "command": "run", "args": ["--new"]})
        );

        // Same command and args: the environment survives.
        let mut settings = serde_json::json!({
            "mcpServers": {"s": {
                "type": "stdio", "command": "run", "args": ["--same"],
                "env": {"K": {"env": "SRC"}}
            }}
        });
        let value = serde_json::json!({"type": "stdio", "command": "run", "args": ["--same"]});
        apply_set(&mut settings, "s", &value, true).unwrap();
        assert_eq!(
            settings["mcpServers"]["s"]["env"],
            serde_json::json!({"K": {"env": "SRC"}})
        );
    }

    /// How it can fail: an invalid value inherited from the existing entry (a
    /// zero timeout) rides along into the replacement and is written back as
    /// if it were fine.
    #[test]
    fn force_refuses_to_rewrite_an_invalid_inherited_entry() {
        let mut settings = serde_json::json!({
            "mcpServers": {"s": {
                "type": "http", "url": "https://e.example/mcp", "startupTimeoutMs": 0
            }}
        });
        let before = settings.clone();
        let value = serde_json::json!({"type": "http", "url": "https://e.example/mcp"});
        let error = apply_set(&mut settings, "s", &value, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("startupTimeoutMs"), "{error}");
        assert_eq!(settings, before, "the document is untouched");
    }

    /// How it can fail: a `null` entry (unset, per the loader) is warned as an
    /// invalid config or hides its siblings.
    #[test]
    fn a_null_entry_is_dropped_silently() {
        let servers = parse_mcp_servers(&serde_json::json!({
            "mcpServers": {
                "gone": null,
                "valid": {"type": "http", "url": "https://e.example/mcp"}
            }
        }))
        .unwrap();
        assert_eq!(servers.len(), 1);
        assert!(servers.contains_key("valid"));
    }

    /// The list shows the effective state: a server the project disabled is
    /// annotated, and a server the project narrowed is marked as such.
    #[test]
    fn list_shows_effective_state_and_project_origin() {
        let global: BTreeMap<String, McpServerConfig> = serde_json::from_value(serde_json::json!({
            "remote": {"type": "http", "url": "https://e.example/mcp"},
            "local": {"type": "stdio", "command": "run"}
        }))
        .unwrap();
        let mut effective = global.clone();
        let McpServerConfig::Http { enabled, .. } = effective.get_mut("remote").unwrap() else {
            panic!("expected an http config");
        };
        *enabled = Some(false);
        let text = format_mcp_server_list(&effective, &global);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "MCP servers (effective settings):");
        assert!(
            lines.contains(&"remote: http (disabled) [project]"),
            "{text}"
        );
        assert!(lines.contains(&"local: stdio"), "{text}");
    }
}
