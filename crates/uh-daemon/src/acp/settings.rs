//! The settings screen over ACP: the `_unharnessed/settings/*` methods the
//! terminal UI drives. `values` are the effective settings the agent uses
//! (global + project, the project winning the merge); writes go to the
//! global settings file (`<agent dir>/settings.json`) only, so the durable
//! split between the two files is unchanged.
//!
//! - `_unharnessed/settings/get` answers `{ values, defaults, restart,
//!   errors }`: each key's effective value (`null` when unset or unusable),
//!   the value the agent uses when it is unset (`null`: nothing), the keys
//!   whose change applies when the agent next starts, and any settings-file
//!   load errors (a corrupt file must not look like a fresh install). The
//!   other keys are read again each time they are used.
//! - `_unharnessed/settings/set` `{ key, value }` writes one key into the
//!   global file, or removes it with `null` (its default applies again),
//!   and answers like `get`. An unknown key or a value of the wrong kind is
//!   refused with `-32602` and `data.details`; nothing is written then.
//!
//! Keys are the file's dotted paths (`compaction.enabled`).

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use uh_core::session_engine::{compaction, provider_failover, provider_park, provider_retry};
use uh_core::settings::{SettingsManager, SettingsScope};

use super::jsonrpc;
use super::producer::FrameSink;

pub(super) const GET: &str = "_unharnessed/settings/get";
pub(super) const SET: &str = "_unharnessed/settings/set";

/// What a key holds.
#[derive(Clone, Copy)]
enum Kind {
    Bool,
    /// A whole number in `0..=max`.
    Count {
        max: u64,
    },
    /// A `provider/model-id` reference.
    Model,
    /// The `mcpServers` map: server name to its config.
    McpServers,
    /// The `modelInstructions` list: groups of models and their text.
    ModelInstructions,
    /// One of a fixed set of strings.
    Choice {
        values: &'static [&'static str],
    },
}

struct Key {
    name: &'static str,
    kind: Kind,
    /// Read when the agent starts (the engine keeps it), not on each use.
    restart: bool,
}

const HOUR_MS: u64 = 3_600_000;

const KEYS: &[Key] = &[
    // Whether compaction runs at all.
    Key {
        name: "compaction.enabled",
        kind: Kind::Bool,
        restart: true,
    },
    Key {
        name: "compaction.reserveTokens",
        kind: Kind::Count { max: 2_000_000 },
        restart: true,
    },
    Key {
        name: "compaction.keepRecentTokens",
        kind: Kind::Count { max: 2_000_000 },
        restart: true,
    },
    // Agent-driven dynamic compaction: `<acp>` history tags and the
    // `compress` / `decompress` / `search_context` / `acp_status` tools.
    Key {
        name: "compaction.agentDriven",
        kind: Kind::Bool,
        restart: true,
    },
    // The folding balance: `balanced` (default), `aggressive` or
    // `conservative`.
    Key {
        name: "compaction.preset",
        kind: Kind::Choice {
            values: &["balanced", "aggressive", "conservative"],
        },
        restart: true,
    },
    // Whether crossing the threshold may force a turn to fold ranges.
    Key {
        name: "compaction.forceTurn",
        kind: Kind::Bool,
        restart: true,
    },
    Key {
        name: "auxiliaryModel",
        kind: Kind::Model,
        restart: false,
    },
    Key {
        name: "retry.enabled",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "retry.maxRetries",
        kind: Kind::Count { max: 100 },
        restart: false,
    },
    Key {
        name: "retry.baseDelayMs",
        kind: Kind::Count { max: HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.provider.maxRetryDelayMs",
        kind: Kind::Count { max: 24 * HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.failover.enabled",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "retry.failover.maxRetries",
        kind: Kind::Count { max: 100 },
        restart: false,
    },
    Key {
        name: "retry.failover.baseDelayMs",
        kind: Kind::Count { max: HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.failover.maxDelayMs",
        kind: Kind::Count { max: HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.provider.waitForUsage.pauseUntilReset",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "retry.provider.waitForUsage.maxPauseMs",
        kind: Kind::Count {
            max: 7 * 24 * HOUR_MS,
        },
        restart: false,
    },
    Key {
        name: "retry.provider.waitForUsage.maxParks",
        kind: Kind::Count { max: 100 },
        restart: false,
    },
    Key {
        name: "imageModel",
        kind: Kind::Model,
        restart: false,
    },
    Key {
        name: "images.autoResize",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "images.blockImages",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "mcpServers",
        kind: Kind::McpServers,
        restart: true,
    },
    Key {
        name: "modelInstructions",
        kind: Kind::ModelInstructions,
        restart: true,
    },
];

/// Serve a `_unharnessed/settings/*` request; `false` when `method` is
/// not one.
pub(super) async fn handle_request(
    id: &Value,
    method: &str,
    params: &Value,
    cwd: &Arc<PathBuf>,
    agent_dir: &Arc<PathBuf>,
    tx: &FrameSink,
) -> bool {
    let write = match method {
        GET => None,
        SET => match parse_set(params) {
            Ok(write) => Some(write),
            Err(details) => {
                let _ = tx.send(super::mcp::invalid_params(id, &details)).await;
                return true;
            }
        },
        _ => return false,
    };
    // File reads and writes run off the async loop.
    let task = tokio::task::spawn_blocking({
        let cwd = Arc::clone(cwd);
        let agent_dir = Arc::clone(agent_dir);
        move || {
            let mut settings = SettingsManager::create(cwd.as_path(), agent_dir.as_path());
            if let Some((key, value)) = write {
                if key == "imageModel" {
                    check_image_model(agent_dir.as_path(), value.as_ref())?;
                }
                let path: Vec<&str> = key.split('.').collect();
                settings
                    .set_global_value(&path, value.as_ref())
                    .map_err(|error| error.to_string())?;
            }
            Ok::<Value, String>(view(&settings))
        }
    });
    let answer = match task.await {
        Ok(Ok(view)) => jsonrpc::response(id, &view),
        Ok(Err(details)) => super::mcp::invalid_params(id, &details),
        Err(_) => {
            jsonrpc::error_response(id, jsonrpc::INTERNAL_ERROR, "settings task failed", None)
        }
    };
    let _ = tx.send(answer).await;
    true
}

/// The `set` params, checked: the key and the value to write (`None`
/// removes it).
fn parse_set(params: &Value) -> Result<(&'static str, Option<Value>), String> {
    let name = params
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| "key must be a string".to_string())?;
    let key = KEYS
        .iter()
        .find(|key| key.name == name)
        .ok_or_else(|| format!("unknown setting: {name}"))?;
    let value = match params.get("value") {
        None | Some(Value::Null) => return Ok((key.name, None)),
        Some(value) => value,
    };
    let checked = match key.kind {
        Kind::Bool => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| format!("{name} takes true or false"))?,
        Kind::Count { max } => match value.as_u64() {
            Some(count) if count <= max => json!(count),
            _ => return Err(format!("{name} takes a whole number from 0 to {max}")),
        },
        Kind::Model => match value.as_str().map(str::trim) {
            Some(model) if !model.is_empty() => json!(model),
            _ => return Err(format!("{name} takes a provider/model reference")),
        },
        Kind::McpServers => check_mcp_servers(value)?,
        Kind::ModelInstructions => check_model_instructions(value)?,
        Kind::Choice { values } => match value.as_str() {
            Some(choice) if values.contains(&choice) => json!(choice),
            _ => return Err(format!("{name} takes one of: {}", values.join(", "))),
        },
    };
    Ok((key.name, Some(checked)))
}

/// Each entry must be a server the agent can read: an entry it cannot
/// parse would be dropped without a word. A non-object setting is refused
/// outright, not read as an empty map of servers.
fn check_mcp_servers(value: &Value) -> Result<Value, String> {
    let servers = value
        .as_object()
        .ok_or_else(|| "mcpServers takes an object of servers".to_string())?;
    for (name, config) in servers {
        if !super::mcp::server_name_matches_pattern(name, super::mcp::SERVER_NAME_PATTERN_MAX) {
            return Err(format!(
                "MCP server {name:?}: a name is 1 to 64 letters, digits, - or _, starting with a letter or digit"
            ));
        }
        match serde_json::from_value::<uh_core::mcp::McpServerConfig>(config.clone()) {
            Ok(uh_core::mcp::McpServerConfig::Http { url, .. }) => check_mcp_url(name, &url)?,
            Ok(uh_core::mcp::McpServerConfig::Stdio { command, .. })
                if command.trim().is_empty() =>
            {
                return Err(format!("MCP server {name}: the command is empty"));
            }
            Ok(_) => {}
            Err(error) => return Err(format!("MCP server {name}: {error}")),
        }
    }
    Ok(value.clone())
}

/// The URL must be one the kernel's MCP transport will actually open:
/// https, or plain http only to a loopback/private host. The kernel
/// lowercases the scheme and host before it applies that rule (`_require_secure_url`
/// in `mcp_base.py`), so classify the same way; the URL itself is stored as given.
fn check_mcp_url(name: &str, url: &str) -> Result<(), String> {
    if url.trim().is_empty() {
        return Err(format!("MCP server {name}: the URL is empty"));
    }
    // `mcp::ParsedUrl::parse` is the `url` crate's WHATWG parser: it yields
    // the lowercased scheme and rejects a missing or malformed scheme;
    // `rest` is the raw text after `scheme:`, absent when the input does not
    // separate that way (which the parser rejects as well).
    let Some(parsed) = super::mcp::ParsedUrl::parse(url) else {
        return Err(format!(
            "MCP server {name}: MCP endpoint requires https:// (got no scheme)"
        ));
    };
    let scheme = parsed.scheme;
    let Some(rest) = parsed.rest.as_deref() else {
        return Err(format!(
            "MCP server {name}: MCP endpoint requires https:// (got no scheme)"
        ));
    };
    if scheme == "https" {
        // `urlsplit("https:foo").hostname` is `None`: the authority must be
        // present, not just a path with a scheme in front of it. The kernel
        // would fail to open such a URL at connect time.
        let authority = rest.strip_prefix("//").unwrap_or_default();
        if authority.starts_with(['/', '\\']) || url_host(authority).is_none() {
            return Err(format!("MCP server {name}: the URL has no host"));
        }
        return Ok(());
    }
    if scheme != "http" {
        return Err(format!(
            "MCP server {name}: MCP endpoint requires https:// (got {scheme} scheme)"
        ));
    }
    let host = url_host(rest).unwrap_or_default().to_ascii_lowercase();
    if !allows_plaintext_http(&host) {
        return Err(format!(
            "MCP server {name}: MCP endpoint requires https:// (plain http is only allowed for loopback or private hosts)"
        ));
    }
    Ok(())
}

/// The host of an absolute URL's authority, the way `urlsplit().hostname`
/// sees it: userinfo, port and path/query/fragment are not part of it.
fn url_host(rest: &str) -> Option<&str> {
    let authority = rest
        .trim_start_matches(['/', '\\'])
        .split(['/', '?', '#', '\\'])
        .next()
        .unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if let Some(inside) = host_port.strip_prefix('[') {
        return inside
            .split_once(']')
            .map(|(host, _)| host)
            .filter(|host| !host.is_empty());
    }
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(host, _)| host);
    (!host.is_empty()).then_some(host)
}

/// Whether a bearer may travel in cleartext to `host`, mirroring the
/// kernel's `_allows_plaintext_http`: loopback names and literal
/// loopback/private/link-local/unspecified addresses. Hostnames that are not
/// literal addresses stay https-only, as does anything global.
fn allows_plaintext_http(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    // The kernel checks the loopback NAMES exactly, not a suffix: accepting
    // `foo.localhost` here would store a URL the kernel refuses to open.
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_loopback() || python_private_v4(v4),
        Ok(IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4() {
                return allows_plaintext_http(&v4.to_string());
            }
            v6.is_loopback() || python_private_v6(v6)
        }
        Err(_) => false,
    }
}

/// `ipaddress.ip_address(ip).is_private` on the kernel's Python 3.11, which
/// is wider than `Ipv4Addr::is_private` (RFC1918 only) and narrower than a
/// blanket "non-global" rule (it excludes CGNAT 100.64/10 and multicast).
fn python_private_v4(v4: std::net::Ipv4Addr) -> bool {
    let [a, b, c, d] = v4.octets();
    let prefix = |bytes: &[u8]| v4.octets()[..bytes.len()] == bytes[..];
    a == 0
        || prefix(&[10])
        || (a == 172 && (16..=31).contains(&b))
        // Python 3.11 treats 192.0.0.0/29 plus .8 and .11-.15 as private;
        // .9 and .10 are not. Mirror that exact set.
        || prefix(&[192, 0, 0]) && matches!(d, 0..=8 | 11..=15)
        || prefix(&[192, 0, 2])
        || prefix(&[192, 168])
        || (a == 198 && (18..=19).contains(&b))
        || prefix(&[198, 51, 100])
        || prefix(&[203, 0, 113])
        || a >= 240
        || (a == 169 && b == 254)
        || (a == 127 && b == 0 && c == 0 && d == 1)
}

/// Python 3.11's IPv6 `is_private`: loopback, ULA `fc00::/7`, link-local
/// `fe80::/10`, unspecified, and the documentation range `2001:db8::/32`.
fn python_private_v6(v6: std::net::Ipv6Addr) -> bool {
    let s = v6.segments();
    v6.is_unspecified()
        || v6.is_unicast_link_local()
        || (s[0] & 0xfe00) == 0xfc00
        || (s[0] == 0x2001 && s[1] == 0x0db8)
}

/// Each group needs a model and a text, or it would never reach a prompt.
/// `imageModel` names a model of `models.toml`, and one that reads images.
///
/// The shape of the value is checked with the other keys; this is the part a
/// shape cannot tell. Without it the row took any string, so a mistyped
/// provider or model id was stored and every prompt that carried an image was
/// left with no image model and nothing said about it.
///
/// A catalog that does not load cannot judge: the error is the load's, the
/// settings screen shows it above the rows, and the write goes through as it
/// always did — refusing would turn a broken `models.toml` into a settings
/// screen that cannot be used to say so.
fn check_image_model(agent_dir: &Path, value: Option<&Value>) -> Result<(), String> {
    let Some(reference) = value.and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(pair) = uh_types::acp::config_options::ModelPair::from_reference(reference) else {
        return Err(format!(
            "imageModel takes a provider/model reference, not `{reference}`"
        ));
    };
    let registry = uh_core::models::ModelRegistry::create(
        uh_core::auth::AuthStorage::create(agent_dir),
        agent_dir.join("models.toml"),
    );
    if registry.get_error().is_some() {
        return Ok(());
    }
    let Some(model) = registry
        .get_all()
        .iter()
        .find(|model| model.provider == pair.provider && model.id == pair.model)
    else {
        return Err(format!("{reference} is not one of models.toml's models"));
    };
    if !model.input.contains(&uh_types::ai::ModelInput::Image) {
        return Err(format!("{reference} does not read images"));
    }
    Ok(())
}

/// The models are `provider/model-id` references, trimmed, each once.
fn check_model_instructions(value: &Value) -> Result<Value, String> {
    let groups = value
        .as_array()
        .ok_or_else(|| "modelInstructions takes a list of groups".to_string())?;
    let mut checked = Vec::with_capacity(groups.len());
    for (at, group) in groups.iter().enumerate() {
        let number = at + 1;
        let models = group
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("group {number}: models takes a list of models"))?;
        let mut references: Vec<&str> = Vec::with_capacity(models.len());
        for model in models {
            let reference = model
                .as_str()
                .map(str::trim)
                .filter(|reference| {
                    reference
                        .split_once('/')
                        .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
                })
                .ok_or_else(|| {
                    format!("group {number}: {model} is not a provider/model reference")
                })?;
            if !references.contains(&reference) {
                references.push(reference);
            }
        }
        if references.is_empty() {
            return Err(format!("group {number} has no model"));
        }
        let text = group
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("group {number}: text takes a string"))?;
        if text.trim().is_empty() {
            return Err(format!("group {number} has no text"));
        }
        checked.push(json!({ "models": references, "text": text }));
    }
    Ok(Value::Array(checked))
}

/// The answer to `get` and `set`: the effective values the agent uses, not
/// just the global ones the screen writes.
fn view(settings: &SettingsManager) -> Value {
    // The merged scope the agent reads (a project file wins the merge): a
    // picker that showed the global value would lie about what is in force
    // and report a write the agent keeps ignoring.
    let effective = serde_json::to_value(settings.settings()).unwrap_or_default();
    let mut values = Map::new();
    for key in KEYS {
        let value = key
            .name
            .split('.')
            .try_fold(&effective, |value, part| value.get(part))
            .cloned()
            .unwrap_or(Value::Null);
        values.insert(key.name.to_string(), value);
    }
    let restart: Vec<&str> = KEYS
        .iter()
        .filter(|key| key.restart)
        .map(|key| key.name)
        .collect();
    // A scope that failed to parse left its typed settings at the defaults;
    // without this the page cannot be told from a fresh install. The load
    // detail is already in `errors()`, so pass it through verbatim.
    let errors: Vec<Value> = settings
        .errors()
        .iter()
        .map(|error| {
            let scope = match error.scope {
                SettingsScope::Global => "global",
                SettingsScope::Project => "project",
            };
            json!({ "scope": scope, "message": &error.message })
        })
        .collect();
    json!({ "values": values, "defaults": defaults(), "restart": restart, "errors": errors })
}

/// What the agent uses for an unset key.
fn defaults() -> Value {
    let retry = provider_retry::DEFAULT_PROVIDER_RETRY_POLICY;
    let failover = provider_failover::DEFAULT_PROVIDER_FAILOVER_POLICY;
    let park = provider_park::DEFAULT_PROVIDER_PARK_POLICY;
    json!({
        "compaction.enabled": true,
        "compaction.reserveTokens": compaction::DEFAULT_RESERVE_TOKENS,
        "compaction.keepRecentTokens": compaction::DEFAULT_KEEP_RECENT_TOKENS,
        "compaction.agentDriven": false,
        "compaction.preset": "balanced",
        "compaction.forceTurn": true,
        "auxiliaryModel": null,
        "retry.enabled": retry.enabled,
        "retry.maxRetries": retry.max_retries,
        "retry.baseDelayMs": retry.base_delay_ms,
        "retry.provider.maxRetryDelayMs": retry.max_retry_delay_ms,
        "retry.failover.enabled": failover.enabled,
        "retry.failover.maxRetries": failover.max_retries,
        "retry.failover.baseDelayMs": failover.base_delay_ms,
        "retry.failover.maxDelayMs": failover.max_delay_ms,
        "retry.provider.waitForUsage.pauseUntilReset": park.pause_until_reset,
        "retry.provider.waitForUsage.maxPauseMs": park.max_pause_ms,
        "retry.provider.waitForUsage.maxParks": park.max_parks,
        "imageModel": null,
        "images.autoResize": true,
        "images.blockImages": false,
        "mcpServers": {},
        "modelInstructions": [],
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uh_core::settings::{InMemorySettingsStorage, SettingsScope, SettingsStorage};

    use super::*;

    fn check(servers: &Value) -> Result<Value, String> {
        check_mcp_servers(servers)
    }

    /// Nothing in `models.toml` and the catalog the image model row takes.
    fn agent_dir_with(models: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("models.toml"), models).unwrap();
        dir
    }

    const MODELS: &str = r#"
[providers.faux]
base_url = "http://127.0.0.1:1/v1"
api = "openai-completions"
api_key = "k"

[[providers.faux.models]]
id = "faux-1"
input = ["text"]

[[providers.faux.models]]
id = "faux-vision"
input = ["text", "image"]
"#;

    // How the `imageModel` row can be wrong, and must be refused: a model id
    // with no provider, a provider the catalog does not hold, a model id it
    // does not hold, and a model that is there but reads no images. A catalog
    // that does not load cannot judge, and the write goes through.
    #[test]
    fn the_image_model_row_names_a_model_that_reads_images() {
        let dir = agent_dir_with(MODELS);
        let check = |value: &str| check_image_model(dir.path(), Some(&json!(value)));

        assert!(
            check("faux/faux-vision").is_ok(),
            "a model that reads images"
        );
        assert_eq!(
            check("faux-1"),
            Err("imageModel takes a provider/model reference, not `faux-1`".to_string())
        );
        assert_eq!(
            check("other/faux-vision"),
            Err("other/faux-vision is not one of models.toml's models".to_string())
        );
        assert_eq!(
            check("faux/typo"),
            Err("faux/typo is not one of models.toml's models".to_string())
        );
        assert_eq!(
            check("faux/faux-1"),
            Err("faux/faux-1 does not read images".to_string())
        );
        assert!(
            check_image_model(dir.path(), Some(&Value::Null)).is_ok(),
            "cleared"
        );

        let broken = agent_dir_with("this is not toml [");
        assert!(
            check_image_model(broken.path(), Some(&json!("faux/faux-vision"))).is_ok(),
            "a catalog that does not load cannot judge"
        );
    }

    fn storage_with(global: &str, project: Option<&str>) -> Arc<dyn SettingsStorage> {
        let storage: Arc<dyn SettingsStorage> = Arc::new(InMemorySettingsStorage::default());
        storage
            .with_lock(SettingsScope::Global, &mut |_| Some(global.to_string()))
            .unwrap();
        if let Some(project) = project {
            storage
                .with_lock(SettingsScope::Project, &mut |_| Some(project.to_string()))
                .unwrap();
        }
        storage
    }

    /// A plain-http endpoint outside the local network is written by the
    /// settings screen but refused by the kernel when a session opens.
    #[test]
    fn a_server_url_is_accepted_only_when_the_kernel_would_open_it() {
        for url in [
            "http://mcp.example/mcp",
            "http://8.8.8.8/mcp",
            "http://localhost.example.com/mcp",
            "http://user:pw@mcp.example/mcp",
        ] {
            let error = check(&json!({ "x": { "type": "http", "url": url } })).unwrap_err();
            assert!(error.contains("requires https://"), "{url}: {error}");
        }
        // The scheme and host are classified the way the runtime classifies
        // them (lowercased), and a valid URL is stored as given.
        for url in [
            "https://mcp.example/mcp",
            "HTTPS://Example.COM/MCP",
            "http://localhost:8080/mcp",
            "HTTP://LOCALHOST:8080/MCP",
            "http://127.0.0.1:8080/mcp",
            "http://10.0.0.5/mcp",
            "http://192.168.1.2/mcp",
            "http://169.254.1.1/mcp",
            "http://[::1]:8080/mcp",
        ] {
            let servers = json!({ "x": { "type": "http", "url": url } });
            assert_eq!(check(&servers).unwrap(), servers, "{url}");
        }
        // The refusals the settings screen already shows keep their details.
        assert_eq!(
            check(&json!([])).unwrap_err(),
            "mcpServers takes an object of servers"
        );
        assert_eq!(
            check(&json!({ "x": { "type": "http", "url": " " } })).unwrap_err(),
            "MCP server x: the URL is empty"
        );
    }

    /// `https` without an authority is not a URL the transport can open;
    /// a scheme with a path (but no `//`) is no better than an empty one.
    #[test]
    fn an_https_url_without_a_host_is_refused() {
        for url in [
            "https:",
            "https://",
            "https:foo",
            "https:/foo",
            "https:///foo",
            "https:////mcp.example",
        ] {
            let error = check(&json!({ "x": { "type": "http", "url": url } })).unwrap_err();
            assert_eq!(error, "MCP server x: the URL has no host", "{url}");
        }
        // A real https authority, including userinfo and a port, still passes.
        for url in [
            "https://mcp.example/mcp",
            "https://user:pw@mcp.example:443/mcp",
        ] {
            let servers = json!({ "x": { "type": "http", "url": url } });
            assert_eq!(check(&servers).unwrap(), servers, "{url}");
        }
    }

    /// The picker must show the value the agent uses: a project file wins
    /// the merge and hides the global value, so reading the global scope
    /// here would show a state the agent does not have.
    #[test]
    fn view_shows_effective_values_not_global_ones() {
        let storage = storage_with(
            r#"{ "compaction": { "enabled": true }, "images": { "blockImages": false } }"#,
            Some(r#"{ "compaction": { "enabled": false }, "images": { "blockImages": true } }"#),
        );
        let answer = view(&SettingsManager::from_storage(storage));
        assert_eq!(answer["values"]["compaction.enabled"], json!(false));
        assert_eq!(answer["values"]["images.blockImages"], json!(true));
        // Unset keys still read `null`, the same wire shape as before.
        assert!(answer["values"]["retry.maxRetries"].is_null());
    }

    /// A corrupt global file is not a fresh install: the answer carries the
    /// load detail so the client can say the file is broken instead of
    /// showing defaults and only failing on the first edit.
    #[test]
    fn view_reports_a_corrupt_global_file() {
        let storage = storage_with("{ this is not json", None);
        let answer = view(&SettingsManager::from_storage(storage));
        let errors = answer["errors"].as_array().expect("errors array");
        assert!(
            errors.iter().any(|error| {
                error["scope"] == "global"
                    && error["message"]
                        .as_str()
                        .is_some_and(|message| !message.is_empty())
            }),
            "{answer}"
        );
    }
}
