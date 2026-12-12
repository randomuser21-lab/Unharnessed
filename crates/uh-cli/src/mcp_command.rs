//! User MCP server management, ported from `core/mcp/mcp-command.ts` together
//! with the minimal `mcpServers` settings store it reads and writes.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context, Result};
use clap::ArgMatches;
use serde::{Deserialize, Serialize};

use crate::config::get_agent_dir;
use uh_core::settings::SettingsStorage;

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

/// The refusal every path gives a document whose root is not an object.
const SETTINGS_MUST_BE_OBJECT: &str = "settings.json must contain a JSON object";
/// The refusal every path gives a `mcpServers` member that is not an object.
const SERVERS_MUST_BE_OBJECT: &str = "the mcpServers setting must be a JSON object";

fn settings_path() -> PathBuf {
    get_agent_dir().join("settings.json")
}

/// Decode a settings document: absent (or empty) is an empty document, but a
/// document that fails to parse is an error naming the path — never a silent
/// `{}` that a later write could persist over the user's real settings. Both
/// the read paths and the locked transaction decode through here.
fn decode_settings(content: Option<&str>) -> Result<serde_json::Value> {
    let Some(content) = content else {
        return Ok(serde_json::json!({}));
    };
    if content.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(content)
        .map_err(|error| anyhow!("parsing {}: {error}", settings_path().display()))
}

/// The global settings document for the read paths (list/get).
fn read_settings() -> Result<serde_json::Value> {
    let path = settings_path();
    match std::fs::read_to_string(&path) {
        Ok(content) => decode_settings(Some(&content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::json!({})),
        Err(error) => Err(anyhow!("reading {}: {error}", path.display())),
    }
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
            // A document that does not parse fails the transaction: no
            // write-back may be derived from it.
            let mut settings = match decode_settings(current.as_deref()) {
                Ok(settings) => settings,
                Err(error) => {
                    failure = Some(error);
                    return None;
                }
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
        bail!(SETTINGS_MUST_BE_OBJECT);
    }
    let Some(value) = settings.get("mcpServers") else {
        return Ok(BTreeMap::new());
    };
    if !value.is_object() {
        bail!(SERVERS_MUST_BE_OBJECT);
    }
    Ok(serde_json::from_value(value.clone()).unwrap_or_default())
}

fn get_global_mcp_servers() -> Result<BTreeMap<String, McpServerConfig>> {
    parse_global_mcp_servers(&read_settings()?)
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
        .ok_or_else(|| anyhow!(SETTINGS_MUST_BE_OBJECT))?
        .entry("mcpServers".to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(map) = servers.as_object_mut() else {
        bail!(SERVERS_MUST_BE_OBJECT);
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
        bail!(SETTINGS_MUST_BE_OBJECT);
    };
    let Some(servers) = root.get_mut("mcpServers") else {
        return Ok(RemoveOutcome::NotFound);
    };
    let Some(map) = servers.as_object_mut() else {
        bail!(SERVERS_MUST_BE_OBJECT);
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
/// What the `mcp` subcommand asked for: clap owns the argv, this is the typed
/// shape the store functions take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpInvocation {
    Add {
        name: String,
        url: Option<String>,
        bearer_token_env_var: Option<String>,
        force: bool,
        cwd: Option<String>,
        env: Vec<String>,
        command: Vec<String>,
    },
    List,
    Get {
        name: String,
    },
    Remove {
        name: String,
    },
}

impl McpInvocation {
    /// Read clap's matches into the typed invocation. clap already enforced
    /// arity and the `--` shape; the name/URL/env validation stays here.
    ///
    /// # Errors
    ///
    /// Returns an error when clap reports no known `mcp` subcommand.
    pub fn from_matches(sub: &ArgMatches) -> Result<Self> {
        let one = |matches: &ArgMatches, id: &str| matches.get_one::<String>(id).cloned();
        let many = |matches: &ArgMatches, id: &str| {
            matches
                .get_many::<String>(id)
                .map_or_else(Vec::new, |values| values.cloned().collect::<Vec<_>>())
        };
        match sub.subcommand() {
            Some(("add", add)) => Ok(Self::Add {
                name: one(add, "name").unwrap_or_default(),
                url: one(add, "url"),
                bearer_token_env_var: one(add, "bearer_token_env_var"),
                force: add.get_flag("force"),
                cwd: one(add, "cwd"),
                env: many(add, "env"),
                command: many(add, "command"),
            }),
            Some(("list", _)) => Ok(Self::List),
            Some(("get", get)) => Ok(Self::Get {
                name: one(get, "name").unwrap_or_default(),
            }),
            Some(("remove", remove)) => Ok(Self::Remove {
                name: one(remove, "name").unwrap_or_default(),
            }),
            _ => bail!("Usage: mcp <add|list|get|remove>."),
        }
    }

    /// Run the invocation against the settings store and return the line the
    /// command prints.
    ///
    /// # Errors
    ///
    /// Returns the validation or store error the command reports.
    pub fn run(self) -> Result<String> {
        let (action, service) = {
            let (action, name) = self.labels();
            (action, name.to_string())
        };
        tracing::info!(
            target: "harness.cli",
            event = "mcp_login",
            action,
            service = %service,
        );
        let outcome = self.run_inner();
        if let Err(error) = &outcome {
            tracing::error!(
                target: "harness.cli",
                event = "mcp_error",
                action,
                service = %service,
                error = %error,
            );
        }
        outcome
    }

    /// The verb and the server name this invocation names, for the log lines.
    fn labels(&self) -> (&'static str, &str) {
        match self {
            Self::Add { name, .. } => ("add", name),
            Self::List => ("list", "-"),
            Self::Get { name } => ("get", name),
            Self::Remove { name } => ("remove", name),
        }
    }

    fn run_inner(self) -> Result<String> {
        match self {
            Self::List => Ok(format_mcp_server_list(&get_global_mcp_servers()?)),
            Self::Get { name } => {
                let name = validate_name(&name)?;
                let servers = get_global_mcp_servers()?;
                let config = servers
                    .get(name)
                    .ok_or_else(|| anyhow!("MCP server \"{name}\" was not found."))?;
                Ok(format!("{name}: {}", config.type_name()))
            }
            Self::Remove { name } => {
                let name = validate_name(&name)?;
                // The presence check and the deletion share one locked
                // transaction; no unlocked pre-read can go stale here.
                if remove_global_mcp_server(name)? == RemoveOutcome::NotFound {
                    bail!("MCP server \"{name}\" was not found.");
                }
                Ok(format!("Removed MCP server \"{name}\"."))
            }
            Self::Add {
                name,
                url,
                bearer_token_env_var,
                force,
                cwd,
                env,
                command,
            } => {
                let name = validate_name(&name)?;
                let config = build_add_config(
                    url,
                    bearer_token_env_var,
                    cwd,
                    &env,
                    &command,
                )?;
                let outcome = set_global_mcp_server(name, &config, force)?;
                Ok(format!(
                    "{} MCP server \"{name}\".",
                    match outcome {
                        SetOutcome::Replaced => "Replaced",
                        SetOutcome::Added => "Added",
                    }
                ))
            }
        }
    }
}

/// The config one `mcp add` describes, with the placement rules the argv
/// parser used to enforce.
fn build_add_config(
    url: Option<String>,
    bearer_token_env_var: Option<String>,
    cwd: Option<String>,
    env: &[String],
    command: &[String],
) -> Result<McpServerConfig> {
    let mut seen: BTreeMap<String, EnvRef> = BTreeMap::new();
    for pair in env {
        let equals = pair.find('=').filter(|&e| e > 0 && e < pair.len() - 1);
        let Some(equals) = equals else {
            bail!("--env must use CHILD=SOURCE, where both sides are environment variable names.");
        };
        let child = validate_env_name(&pair[..equals], "--env child")?;
        let source = validate_env_name(&pair[equals + 1..], "--env source")?;
        if seen.contains_key(child.as_str()) {
            bail!("Duplicate child environment variable: {child}");
        }
        seen.insert(child, EnvRef { env: source });
    }
    if !command.is_empty() {
        if url.is_some() || bearer_token_env_var.is_some() {
            bail!("Stdio MCP servers cannot use HTTP options.");
        }
        if command[0].trim().is_empty() {
            bail!("A command is required after --.");
        }
        let args: Vec<String> = command[1..].to_vec();
        return Ok(McpServerConfig::Stdio {
            command: command[0].clone(),
            args: (!args.is_empty()).then_some(args),
            cwd,
            env: (!seen.is_empty()).then_some(seen),
        });
    }
    if cwd.is_some() || !seen.is_empty() {
        bail!("--cwd and --env require a stdio command after --.");
    }
    let Some(url) = url else {
        bail!("Use --url <url> for HTTP or -- <command> [args...] for stdio.");
    };
    Ok(McpServerConfig::Http {
        url: validate_http_url(&url)?,
        bearer_token_env_var,
    })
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

fn validate_name(name: &str) -> Result<&str> {
    if is_valid_server_name(name) {
        Ok(name)
    } else {
        bail!("MCP server names must be 1-64 letters, numbers, underscores, or hyphens and start with a letter or number.")
    }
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
    // credentials. The `url` crate is the WHATWG parser `new URL()` implements,
    // so its serialization is exactly the stored form the daemon reads back:
    // lowercase scheme/host, no default port, resolved dot segments, encoded
    // space.
    // The raw value is never echoed: it may carry embedded credentials,
    // and this error lands on stderr and in the harness log.
    let parsed = url::Url::parse(value).map_err(|_| anyhow!("Invalid MCP URL"))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!("MCP URL must be an http(s) URL without embedded credentials.");
    }
    Ok(parsed.into())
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
                bearer_token_env_var: None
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
        assert_eq!(err, "Invalid MCP URL");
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
