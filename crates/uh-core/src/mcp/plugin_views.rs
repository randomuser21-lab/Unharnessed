//! Cards and inventory rows for the user-declared MCP servers (the
//! `mcpServers` setting) plus the session-scoped ACP servers: pure data
//! assembly over the connection records; no secrets ever leave this
//! module. The external service catalog was removed, so these views
//! cover only servers the user actually declared.

use std::collections::{HashMap, HashSet};

use super::connection_store::{McpConnectionRecord, McpRecordStatus as RecordStatus};
use super::McpServerConfig;

/// Connection status vocabulary shared with the kernel host-request
/// contract. "connected" requires a verified handshake (connection
/// record) or a declared no-auth endpoint, never bare token presence;
/// "pending" means credentials exist but verification has not succeeded
/// yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionStatus {
    Connected,
    Pending,
    NotConnected,
    Disabled,
    Error,
}

impl McpConnectionStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            McpConnectionStatus::Connected => "connected",
            McpConnectionStatus::Pending => "pending",
            McpConnectionStatus::NotConnected => "not_connected",
            McpConnectionStatus::Disabled => "disabled",
            McpConnectionStatus::Error => "error",
        }
    }
}

/// The computed state of one connection at one endpoint.
#[derive(Debug, Clone)]
pub(crate) struct HttpStatusResult {
    pub status: McpConnectionStatus,
    pub login_pending: bool,
    pub setup_hint: Option<String>,
}

/// Whether the environment variable holds a non-empty bearer token.
pub(crate) fn bearer_token_present(bearer_token_env_var: &str) -> bool {
    std::env::var(bearer_token_env_var).is_ok_and(|value| !value.trim().is_empty())
}

/// Options for [`http_connection_status`].
#[derive(Debug, Clone, Default)]
pub(crate) struct HttpStatusOptions<'a> {
    pub connection_id: &'a str,
    pub bearer_token_env_var: Option<&'a str>,
    /// Declared no-auth endpoint: dispatchable without credentials (the
    /// kernel handshakes).
    pub declared_no_auth: bool,
}

/// Status for an HTTP connection, driven by the credential binding and
/// the connection record.
pub(crate) fn http_connection_status(
    options: &HttpStatusOptions<'_>,
    records: &HashMap<String, McpConnectionRecord>,
) -> HttpStatusResult {
    let connection_id = options.connection_id;
    let record = records.get(connection_id).cloned();
    if record
        .as_ref()
        .is_some_and(|record| record.attempt_id.is_some())
    {
        return HttpStatusResult {
            status: McpConnectionStatus::Pending,
            login_pending: true,
            setup_hint: Some(
                "Login in progress. Finish it or remove the account to cancel.".to_string(),
            ),
        };
    }
    if let Some(env_var) = options.bearer_token_env_var {
        if !bearer_token_present(env_var) {
            if record.is_some() {
                return HttpStatusResult {
                    status: McpConnectionStatus::Error,
                    login_pending: false,
                    setup_hint: Some(format!(
                        "The {env_var} environment variable is no longer set. Reconnect required."
                    )),
                };
            }
            return HttpStatusResult {
                status: McpConnectionStatus::NotConnected,
                login_pending: false,
                setup_hint: Some(format!(
                    "Set the {env_var} environment variable to use this server."
                )),
            };
        }
        return record_driven(record.as_ref());
    }
    if options.declared_no_auth {
        // No credential is needed to dispatch, but a real record still tells
        // the truth about the last handshake: an Error or Pending verification
        // must not be reported as Connected. Reuse the SAME record-driven
        // states as the credential paths; only a connection with no record at
        // all is unconditionally Connected (the kernel handshakes).
        return match record {
            Some(record) => record_driven(Some(&record)),
            None => HttpStatusResult {
                status: McpConnectionStatus::Connected,
                login_pending: false,
                setup_hint: None,
            },
        };
    }
    HttpStatusResult {
        status: McpConnectionStatus::NotConnected,
        login_pending: false,
        setup_hint: None,
    }
}

fn record_driven(record: Option<&McpConnectionRecord>) -> HttpStatusResult {
    match record.map(|record| record.status) {
        Some(RecordStatus::Connected) => HttpStatusResult {
            status: McpConnectionStatus::Connected,
            login_pending: false,
            setup_hint: None,
        },
        Some(RecordStatus::Pending) => HttpStatusResult {
            status: McpConnectionStatus::Pending,
            login_pending: false,
            setup_hint: record.and_then(|r| r.last_error.clone()),
        },
        Some(RecordStatus::Error) => HttpStatusResult {
            status: McpConnectionStatus::Error,
            login_pending: false,
            setup_hint: record.and_then(|r| r.last_error.clone()),
        },
        None => HttpStatusResult {
            status: McpConnectionStatus::Pending,
            login_pending: false,
            setup_hint: Some("Bearer token present; connection verification pending.".to_string()),
        },
    }
}

/// One card for the `/mcp` view (a user-declared server).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPluginView {
    /// The user server name.
    pub service_id: String,
    pub label: String,
    pub connection_status: McpConnectionStatus,
    /// Active login ownership, distinct from pending endpoint verification.
    pub login_pending: Option<bool>,
    pub uses_oauth: bool,
    pub source: ViewSource,
    /// Kernel dispatch ids; empty unless credentials make dispatch possible.
    pub connection_ids: Vec<String>,
    /// Honest requirement or failure detail; non-empty for error states.
    pub setup_hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewSource {
    User,
    Acp,
}

fn user_server_view(
    name: &str,
    config: &McpServerConfig,
    records: &HashMap<String, McpConnectionRecord>,
) -> McpPluginView {
    let disabled = !config.is_enabled();
    if let McpServerConfig::Stdio { .. } = config {
        return McpPluginView {
            service_id: name.to_string(),
            label: name.to_string(),
            connection_status: if disabled {
                McpConnectionStatus::Disabled
            } else {
                McpConnectionStatus::Connected
            },
            login_pending: None,
            uses_oauth: false,
            source: ViewSource::User,
            connection_ids: if disabled {
                Vec::new()
            } else {
                vec![name.to_string()]
            },
            setup_hint: disabled.then(|| "Disabled in settings.".to_string()),
        };
    }
    let McpServerConfig::Http {
        bearer_token_env_var,
        oauth,
        ..
    } = config
    else {
        unreachable!("stdio handled above");
    };
    let uses_oauth = *oauth == Some(true);
    let state = http_connection_status(
        &HttpStatusOptions {
            connection_id: name,
            bearer_token_env_var: bearer_token_env_var.as_deref(),
            declared_no_auth: !uses_oauth && bearer_token_env_var.is_none(),
        },
        records,
    );
    McpPluginView {
        service_id: name.to_string(),
        label: name.to_string(),
        connection_status: if disabled {
            McpConnectionStatus::Disabled
        } else {
            state.status
        },
        login_pending: state.login_pending.then_some(true),
        uses_oauth,
        source: ViewSource::User,
        // A disabled server is never dispatchable, even when a stale record
        // survives for it: the enabled/auth gate comes BEFORE the record
        // lookup, so no dispatch id leaks from a leftover record.
        connection_ids: if disabled {
            Vec::new()
        } else if records.contains_key(name) {
            vec![name.to_string()]
        } else if state.status == McpConnectionStatus::Error
            || state.status == McpConnectionStatus::NotConnected
        {
            Vec::new()
        } else {
            vec![name.to_string()]
        },
        setup_hint: state.setup_hint,
    }
}

/// Cards for the `/mcp` view: the user-declared servers, sorted
/// connected-first then label, then id.
pub fn build_plugin_views(
    user_servers: &HashMap<String, McpServerConfig>,
    records: &HashMap<String, McpConnectionRecord>,
) -> Vec<McpPluginView> {
    let mut views: Vec<McpPluginView> = user_servers
        .iter()
        .map(|(name, config)| user_server_view(name, config, records))
        .collect();
    let rank = |view: &McpPluginView| -> i32 {
        match view.connection_status {
            McpConnectionStatus::Connected => 0,
            _ if view.login_pending == Some(true) => 1,
            McpConnectionStatus::Pending => 2,
            _ if !view.connection_ids.is_empty() => 3,
            _ => 4,
        }
    };
    views.sort_by(|left, right| {
        rank(left)
            .cmp(&rank(right))
            .then_with(|| left.label.to_lowercase().cmp(&right.label.to_lowercase()))
            .then_with(|| left.service_id.cmp(&right.service_id))
    });
    views
}

/// One row of the kernel connection inventory: the dispatch id
/// `mcp.config` / `mcp.list_tools` / `mcp.call_tool` address, with its
/// honestly-computed status.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectionView {
    /// The dispatch id: `mcp.config` + `list_tools`/`call_tool` address this.
    pub connection_id: String,
    pub service_id: Option<String>,
    pub label: String,
    pub status: McpConnectionStatus,
    pub uses_oauth: bool,
    /// The transport (`http` / `stdio`).
    pub transport: String,
    pub login_pending: Option<bool>,
    pub source: ViewSource,
    pub setup_hint: Option<String>,
}

/// An ACP session server for [`build_connection_views`]: name + transport.
pub struct AcpServerRow {
    pub name: String,
    pub transport: String,
}

impl AcpServerRow {
    pub fn from_configs(servers: &[super::AcpMcpServerConfig]) -> Vec<Self> {
        servers
            .iter()
            .map(|server| AcpServerRow {
                name: server.name().to_string(),
                transport: match server {
                    super::AcpMcpServerConfig::Stdio { .. } => "stdio".to_string(),
                    super::AcpMcpServerConfig::Http { .. } => "http".to_string(),
                },
            })
            .collect()
    }
}

/// The kernel connection inventory: one row per dispatchable user-declared
/// server, plus the session-scoped ACP servers a user-declared name does
/// not already shadow. Sorted by connectionId.
pub fn build_connection_views(
    user_servers: &HashMap<String, McpServerConfig>,
    records: &HashMap<String, McpConnectionRecord>,
    acp_servers: &[AcpServerRow],
) -> Vec<McpConnectionView> {
    let mut views: Vec<McpConnectionView> = Vec::new();
    // Every user-declared server name owns its id on the cards, whether or
    // not it is dispatchable today. Ownership is what shadows an ACP
    // session server, so seed it up front rather than deriving it from the
    // rows that happened to be emitted.
    let mut owned_ids: HashSet<String> = HashSet::new();
    for name in user_servers.keys() {
        owned_ids.insert(name.clone());
    }
    for (name, config) in user_servers {
        let plugin = user_server_view(name, config, records);
        if plugin.connection_ids.is_empty() {
            continue;
        }
        views.push(McpConnectionView {
            connection_id: name.clone(),
            service_id: None,
            label: name.clone(),
            status: plugin.connection_status,
            uses_oauth: plugin.uses_oauth,
            transport: config.server_type().to_string(),
            login_pending: plugin.login_pending,
            source: ViewSource::User,
            setup_hint: plugin.setup_hint,
        });
    }
    for server in acp_servers {
        if owned_ids.contains(&server.name) {
            // A user name owns this id even when it produced no row
            // (disabled / setup-required); the ACP session server stays
            // shadowed.
            continue;
        }
        views.push(McpConnectionView {
            connection_id: server.name.clone(),
            service_id: None,
            label: server.name.clone(),
            status: McpConnectionStatus::Connected,
            uses_oauth: false,
            transport: server.transport.clone(),
            login_pending: None,
            source: ViewSource::Acp,
            setup_hint: None,
        });
    }
    views.sort_by(|left, right| left.connection_id.cmp(&right.connection_id));
    views
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdio_config() -> McpServerConfig {
        McpServerConfig::Stdio {
            command: "run".to_string(),
            args: Some(vec!["tool".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        }
    }

    fn http_config(oauth: bool) -> McpServerConfig {
        McpServerConfig::Http {
            url: "https://example.test/mcp".to_string(),
            headers: None,
            bearer_token_env_var: None,
            oauth: Some(oauth),
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        }
    }

    fn http_config_with_env(env_var: &str) -> McpServerConfig {
        McpServerConfig::Http {
            url: "https://example.test/mcp".to_string(),
            headers: None,
            bearer_token_env_var: Some(env_var.to_string()),
            oauth: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        }
    }

    /// How it can fail: the card reports dispatchability from the wrong
    /// gate - a disabled server still hands out its dispatch id, or a
    /// missing bearer token reads as connected.
    #[test]
    fn user_server_view_gates_on_enablement_and_credentials() {
        let records = HashMap::new();

        // stdio: connected and dispatchable unless disabled.
        let view = user_server_view("local", &stdio_config(), &records);
        assert_eq!(view.connection_status, McpConnectionStatus::Connected);
        assert_eq!(view.connection_ids, vec!["local".to_string()]);
        assert_eq!(view.setup_hint, None);

        let mut disabled = stdio_config();
        if let McpServerConfig::Stdio { enabled, .. } = &mut disabled {
            *enabled = Some(false);
        }
        let view = user_server_view("local", &disabled, &records);
        assert_eq!(view.connection_status, McpConnectionStatus::Disabled);
        assert!(
            matches!(view.connection_ids.as_slice(), []),
            "a disabled server is not dispatchable"
        );
        assert_eq!(view.setup_hint.as_deref(), Some("Disabled in settings."));

        // http with a bearer env var: absent -> not connected, present ->
        // pending verification (no record yet).
        let env_var = "UH_TEST_MCP_VIEW_BEARER";
        std::env::remove_var(env_var);
        let http = http_config_with_env(env_var);
        let view = user_server_view("remote", &http, &records);
        assert_eq!(view.connection_status, McpConnectionStatus::NotConnected);
        assert!(matches!(view.connection_ids.as_slice(), []));
        assert!(view.setup_hint.unwrap().contains(env_var));
        std::env::set_var(env_var, "token");
        let view = user_server_view("remote", &http, &records);
        assert_eq!(view.connection_status, McpConnectionStatus::Pending);
        assert_eq!(view.connection_ids, vec!["remote".to_string()]);
        std::env::remove_var(env_var);
    }

    /// The `buildConnectionViews` contract for local servers: user-declared
    /// stdio servers get rows, an HTTP server with a connected record gets
    /// a row, unshadowed ACP servers get rows, a user name shadows a
    /// same-named ACP server, and the whole inventory sorts by connectionId.
    #[test]
    fn connection_views_cover_user_and_acp_rows() {
        let mut user_servers = HashMap::new();
        user_servers.insert("local-tool".to_string(), stdio_config());
        user_servers.insert("session-tool".to_string(), stdio_config());
        user_servers.insert("remote".to_string(), http_config(false));
        let mut records = HashMap::new();
        let mut record = crate::mcp::connection_store::new_pending_record(
            "remote",
            "remote",
            "remote",
            "https://example.test/mcp",
        );
        record.status = RecordStatus::Connected;
        records.insert("remote".to_string(), record);
        let views = build_connection_views(
            &user_servers,
            &records,
            &[AcpServerRow {
                name: "session-tool".to_string(),
                transport: "stdio".to_string(),
            }],
        );
        let ids: Vec<&str> = views
            .iter()
            .map(|view| view.connection_id.as_str())
            .collect();
        let mut sorted = ids.clone();
        sorted.sort_unstable();
        assert_eq!(ids, sorted, "rows sort by connectionId");
        assert_eq!(ids, vec!["local-tool", "remote", "session-tool"]);
        // The user stdio server reports connected with its transport.
        let local = views
            .iter()
            .find(|view| view.connection_id == "local-tool")
            .unwrap();
        assert_eq!(local.status, McpConnectionStatus::Connected);
        assert_eq!(local.transport, "stdio");
        assert_eq!(local.source, ViewSource::User);
        // The shared id: one row, the user server's (the ACP row is shadowed).
        let shared: Vec<_> = views
            .iter()
            .filter(|view| view.connection_id == "session-tool")
            .collect();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].source, ViewSource::User);
        // An unshadowed ACP server joins as its own connected row.
        let views = build_connection_views(
            &user_servers,
            &records,
            &[AcpServerRow {
                name: "acp-only".to_string(),
                transport: "stdio".to_string(),
            }],
        );
        let acp = views
            .iter()
            .find(|view| view.connection_id == "acp-only")
            .unwrap();
        assert_eq!(acp.status, McpConnectionStatus::Connected);
        assert_eq!(acp.source, ViewSource::Acp);
    }

    /// A server with no dispatchable connection produces NO row.
    #[test]
    fn connection_views_skip_undispatchable_servers() {
        let mut user_servers = HashMap::new();
        user_servers.insert("beta".to_string(), http_config(true));
        let records: HashMap<String, McpConnectionRecord> = HashMap::new();
        let views = build_connection_views(&user_servers, &records, &[]);
        assert_eq!(views.len(), 0);
    }
}
