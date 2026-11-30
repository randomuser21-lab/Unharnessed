//! User MCP server management, ported from `core/mcp/mcp-command.ts` together
//! with the minimal `mcpServers` settings store it reads and writes.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::get_agent_dir;
use uh_core::auth::AuthStorageBackend;
use uh_core::settings::SettingsStorage;

const NAME_PATTERN: fn(&str) -> bool = is_valid_server_name;

fn is_valid_server_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    let rest = chars.count();
    rest <= 63
        && name[1..]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn is_valid_env_name(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A user-configured MCP server entry, matching the TS `McpServerConfig`
/// wire shape (camelCase keys).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum McpServerConfig {
    #[serde(rename = "http")]
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_token_env_var: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        oauth: bool,
    },
    #[serde(rename = "stdio")]
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<BTreeMap<String, EnvRef>>,
    },
}

impl McpServerConfig {
    fn type_name(&self) -> &'static str {
        match self {
            McpServerConfig::Http { .. } => "http",
            McpServerConfig::Stdio { .. } => "stdio",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvRef {
    pub env: String,
}

fn settings_path() -> PathBuf {
    get_agent_dir().join("settings.json")
}

fn read_settings() -> serde_json::Value {
    std::fs::read_to_string(settings_path())
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_else(|| serde_json::json!({}))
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
            let mut settings = current
                .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
                .unwrap_or_else(|| serde_json::json!({}));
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
/// normalization `SettingsManager::save_global` and `set_global_value` apply,
/// so `mcp add` never re-emits keys the loader treats as unset.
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
/// map. Malformed individual entries are dropped like the daemon's
/// `from_settings` reader does.
fn parse_global_mcp_servers(
    settings: &serde_json::Value,
) -> Result<BTreeMap<String, McpServerConfig>> {
    if !settings.is_object() {
        bail!("settings.json must contain a JSON object");
    }
    let Some(value) = settings.get("mcpServers") else {
        return Ok(BTreeMap::new());
    };
    if !value.is_object() {
        bail!("the mcpServers setting must be a JSON object");
    }
    Ok(serde_json::from_value(value.clone()).unwrap_or_default())
}

fn get_global_mcp_servers() -> Result<BTreeMap<String, McpServerConfig>> {
    parse_global_mcp_servers(&read_settings())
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
    let present = map.contains_key(name);
    if present && !force {
        bail!("MCP server \"{name}\" already exists. Use --force to replace it.");
    }
    map.insert(name.to_string(), value.clone());
    Ok(if present {
        SetOutcome::Replaced
    } else {
        SetOutcome::Added
    })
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

/// Drop the `mcp:<name>` credential from auth.json under the auth storage
/// lock, mirroring `AuthStorage.removeVerified`: the TS product serializes the
/// current document and writes it back inside `withLock`, so a concurrent TS
/// credential refresh and a Rust credential drop never race on the file.
fn drop_server_credentials(name: &str) -> Result<()> {
    let backend = uh_core::auth::FileAuthStorageBackend::new(get_agent_dir().join("auth.json"));
    backend
        .with_lock(&mut |current| {
            let mut auth: serde_json::Value =
                serde_json::from_str(current.as_deref().unwrap_or("{}"))
                    .context("parsing auth.json")?;
            let Some(object) = auth.as_object_mut() else {
                bail!("auth.json must contain a JSON object");
            };
            if object.remove(&format!("mcp:{name}")).is_none() {
                return Ok(((), None));
            }
            Ok((
                (),
                Some(serde_json::to_string_pretty(&auth).context("serializing auth.json")?),
            ))
        })
        .context("updating auth.json")?;
    Ok(())
}

/// Run an `mcp <add|list|get|remove>` command; the returned message is printed
/// by the caller, and errors are printed as `Error: <message>` with exit 1.
pub fn run_mcp_management_command(args: &[String]) -> Result<String> {
    let action = args.first().map_or("-", String::as_str);
    let name = args.get(1).map_or("-", String::as_str);
    tracing::info!(
        target: "harness.cli",
        event = "mcp_login",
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
    let action = args.first().map(String::as_str).unwrap_or_default();
    match action {
        "list" => {
            require_count(args, 1, "mcp list")?;
            Ok(format_mcp_server_list(&get_global_mcp_servers()?))
        }
        "get" => {
            require_count(args, 2, "mcp get <name>")?;
            let name = validate_name(&args[1])?;
            let servers = get_global_mcp_servers()?;
            let config = servers
                .get(name)
                .ok_or_else(|| anyhow!("MCP server \"{name}\" was not found."))?;
            Ok(format!("{name}: {}", config.type_name()))
        }
        "remove" => {
            require_count(args, 2, "mcp remove <name>")?;
            let name = validate_name(&args[1])?;
            // The presence check and the deletion share one locked
            // transaction; no unlocked pre-read can go stale here.
            if remove_global_mcp_server(name)? == RemoveOutcome::NotFound {
                bail!("MCP server \"{name}\" was not found.");
            }
            // The server is already gone. A stale credential is benign, so a
            // credential-drop failure is a warning, not a failed command.
            if let Err(error) = drop_server_credentials(name) {
                eprintln!(
                    "Warning: could not remove the credential for MCP server \"{name}\": {error}"
                );
            }
            Ok(format!("Removed MCP server \"{name}\"."))
        }
        "add" => {
            let (name, config, force) = parse_mcp_add_args(&args[1..])?;
            // Write first: a failed write must never have dropped the
            // credential. `force` and the added/replaced decision are made
            // inside the same lock as the write.
            let outcome = set_global_mcp_server(name, &config, force)?;
            if outcome == SetOutcome::Replaced {
                // Only a replaced entry can carry a credential for the old
                // transport; drop it now that the new config is on disk.
                if let Err(error) = drop_server_credentials(name) {
                    eprintln!(
                        "Warning: could not remove the old credential for MCP server \"{name}\": {error}"
                    );
                }
            }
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

fn format_mcp_server_list(servers: &BTreeMap<String, McpServerConfig>) -> String {
    if servers.is_empty() {
        return "No user-configured MCP servers.".to_string();
    }
    servers
        .iter()
        .map(|(name, config)| format!("{name}: {}", config.type_name()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn require_count(args: &[String], count: usize, usage: &str) -> Result<()> {
    if args.len() != count {
        bail!("Usage: {usage}");
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<&str> {
    if NAME_PATTERN(name) {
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
    let mut oauth = false;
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
        if option == "--oauth" || option == "--force" {
            if option == "--oauth" {
                oauth = true;
            } else {
                force = true;
            }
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
                env.insert(
                    child.clone(),
                    EnvRef {
                        env: source.clone(),
                    },
                );
            }
        }
        index += 2;
    }

    if separator.is_some() {
        if url.is_some() || bearer_token_env_var.is_some() || oauth {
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
                env: (!env.is_empty()).then_some(env),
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
    if bearer_token_env_var.is_some() && oauth {
        bail!("--oauth and --bearer-token-env-var cannot be combined.");
    }
    Ok((
        name,
        McpServerConfig::Http {
            url: validate_http_url(&url)?,
            bearer_token_env_var,
            oauth,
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

fn validate_http_url(value: &str) -> Result<String> {
    // Admission matches the daemon: an absolute http(s) URL with no embedded
    // credentials. Normalization matches `new URL(value).toString()` so the
    // stored value is exactly the form the daemon reads back: lowercase
    // scheme/host, no default port, resolved dot segments, encoded space.
    let Some((raw_scheme, rest)) = split_scheme(value) else {
        bail!("Invalid MCP URL: {value}");
    };
    let scheme = raw_scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        bail!("MCP URL must be an http(s) URL without embedded credentials.");
    }

    // The WHATWG parser skips extra slashes/backslashes after the scheme and
    // treats backslashes as slashes for special (http(s)) URLs.
    let rest = rest.trim_start_matches(['/', '\\']);
    let authority_end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];

    let hostport = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => {
            let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
            if !username.is_empty() || !password.is_empty() {
                bail!("MCP URL must be an http(s) URL without embedded credentials.");
            }
            hostport // `@host` has no credentials in WHATWG; they are dropped.
        }
        None => authority,
    };

    let (host, port) = split_host_port(hostport, value)?;
    if host.is_empty()
        || host
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        bail!("Invalid MCP URL: {value}");
    }
    let default_port =
        (scheme == "http" && port == Some(80)) || (scheme == "https" && port == Some(443));
    let host_lower = host.to_ascii_lowercase();
    let authority_out = match port {
        Some(port) if !default_port => format!("{host_lower}:{port}"),
        _ => host_lower,
    };

    Ok(format!(
        "{scheme}://{authority_out}{}",
        normalize_tail(tail)
    ))
}

/// Split a `host[:port]` authority, rejecting a non-numeric or out-of-range
/// port (`new URL("http://h:bad/x")` throws). An empty port means no port.
fn split_host_port<'a>(hostport: &'a str, value: &str) -> Result<(&'a str, Option<u16>)> {
    let (host, raw_port) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            bail!("Invalid MCP URL: {value}");
        };
        let close = end + 1; // index of `]` within `hostport`
        let remainder = &hostport[close + 1..];
        let port = match remainder {
            "" => None,
            rest => Some(
                rest.strip_prefix(':')
                    .ok_or_else(|| anyhow!("Invalid MCP URL: {value}"))?,
            ),
        };
        (&hostport[..=close], port)
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        }
    };
    let port = match raw_port {
        None | Some("") => None,
        Some(raw) if raw.bytes().all(|byte| byte.is_ascii_digit()) => Some(
            raw.parse::<u16>()
                .map_err(|_| anyhow!("Invalid MCP URL: {value}"))?,
        ),
        Some(_) => bail!("Invalid MCP URL: {value}"),
    };
    Ok((host, port))
}

/// Normalize everything after the authority: dot segments in the path, a
/// leading `/` for an empty path, `\` as `/`, and percent-encoding of the
/// characters `new URL()` encodes. Existing `%XX` escapes are preserved.
fn normalize_tail(tail: &str) -> String {
    let path_end = [tail.find('?'), tail.find('#')]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(tail.len());
    let raw_path = &tail[..path_end];
    let remainder = &tail[path_end..];
    let (raw_query, raw_fragment) = match remainder.strip_prefix('?') {
        Some(after_question) => match after_question.split_once('#') {
            Some((query, fragment)) => (Some(query), Some(fragment)),
            None => (Some(after_question), None),
        },
        None => (None, remainder.strip_prefix('#')),
    };

    let path = remove_dot_segments(&raw_path.replace('\\', "/"));
    let mut out = percent_encode(&path, UrlComponent::Path);
    if let Some(query) = raw_query {
        out.push('?');
        out.push_str(&percent_encode(query, UrlComponent::Query));
    }
    if let Some(fragment) = raw_fragment {
        out.push('#');
        out.push_str(&percent_encode(fragment, UrlComponent::Fragment));
    }
    out
}

#[derive(Clone, Copy)]
enum UrlComponent {
    Path,
    Query,
    Fragment,
}

fn remove_dot_segments(path: &str) -> String {
    let absolute = path.starts_with('/');
    let trailing_slash = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    let mut out = String::new();
    if absolute {
        out.push('/');
    }
    out.push_str(&segments.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn percent_encode(input: &str, component: UrlComponent) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push(bytes[index + 1] as char);
            out.push(bytes[index + 2] as char);
            index += 3;
            continue;
        }
        if must_percent_encode(byte, component) {
            write!(out, "%{byte:02X}").unwrap();
        } else if byte.is_ascii() {
            out.push(byte as char);
        } else {
            // Non-ASCII is emitted as its UTF-8 bytes, as `new URL()` does.
            write!(out, "%{byte:02X}").unwrap();
        }
        index += 1;
    }
    out
}

fn must_percent_encode(byte: u8, component: UrlComponent) -> bool {
    if byte <= b' ' || byte == 0x7f || !byte.is_ascii() {
        return true;
    }
    match component {
        UrlComponent::Path => matches!(byte, b'"' | b'<' | b'>' | b'`' | b'{' | b'}'),
        UrlComponent::Query => matches!(byte, b'"' | b'\'' | b'<' | b'>'),
        UrlComponent::Fragment => matches!(byte, b'"' | b'<' | b'>' | b'`'),
    }
}

fn split_scheme(value: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = value.split_once(':')?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    if !scheme
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
    {
        return None;
    }
    Some((scheme, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip() {
        let value: BTreeMap<String, McpServerConfig> = serde_json::from_value(serde_json::json!({
            "y": {"type": "http", "url": "https://example.com/mcp"}
        }))
        .unwrap();
        assert_eq!(
            value.get("y"),
            Some(&McpServerConfig::Http {
                url: "https://example.com/mcp".to_string(),
                bearer_token_env_var: None,
                oauth: false
            })
        );
        let serialized = serde_json::to_value(&value).unwrap();
        assert_eq!(
            serialized,
            serde_json::json!({"y": {"type": "http", "url": "https://example.com/mcp"}})
        );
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
        assert!(validate_http_url("https://example.com/mcp").is_ok());
        assert!(validate_http_url("http://localhost:8080").is_ok());
        let err = validate_http_url("notaurl").unwrap_err().to_string();
        assert_eq!(err, "Invalid MCP URL: notaurl");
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
        assert_eq!(err, "Invalid MCP URL: http://");
        let err = validate_http_url("https:///").unwrap_err().to_string();
        assert_eq!(err, "Invalid MCP URL: https:///");
        assert_eq!(validate_http_url("http:///path").unwrap(), "http://path/");

        // Failures from the audit: a bad port is rejected, and accepted URLs
        // are normalized the way `new URL()` normalizes them.
        assert_eq!(validate_http_url("http://h:80/x").unwrap(), "http://h/x");
        assert_eq!(validate_http_url("https://h:443/x").unwrap(), "https://h/x");
        assert_eq!(validate_http_url("http://h/a/../b").unwrap(), "http://h/b");
        assert_eq!(validate_http_url("http://h/a b").unwrap(), "http://h/a%20b");
        assert_eq!(
            validate_http_url("HTTP://Example.COM/MCP").unwrap(),
            "http://example.com/MCP"
        );
        let err = validate_http_url("http://h:bad/x").unwrap_err().to_string();
        assert_eq!(err, "Invalid MCP URL: http://h:bad/x");
    }

    #[test]
    fn non_object_mcp_servers_is_rejected_on_every_path() {
        let error = parse_global_mcp_servers(&serde_json::json!({"mcpServers": []}))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "the mcpServers setting must be a JSON object");
        assert!(parse_global_mcp_servers(&serde_json::json!({}))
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
}
