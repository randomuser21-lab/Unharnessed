//! Inventory rows for the user-declared MCP servers (the `mcpServers`
//! setting) plus the session-scoped ACP servers: pure data assembly over the
//! admitted configs; no secrets ever leave this module. The external service
//! catalog and the connection records were removed, so these views cover only
//! servers the user actually declared.

use std::collections::HashMap;

use super::McpServerConfig;

/// Connection status vocabulary shared with the kernel host-request
/// contract. It reports what the declared configuration makes observable:
/// `connected` (stdio, a declared no-auth endpoint, or a present bearer
/// token), `not_connected` (a required credential is absent), `disabled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionStatus {
    Connected,
    NotConnected,
    Disabled,
}

/// The computed state of one connection at one endpoint.
#[derive(Debug, Clone)]
pub(crate) struct HttpStatusResult {
    pub status: McpConnectionStatus,
    pub setup_hint: Option<String>,
}

/// Whether the environment variable holds a non-empty bearer token.
#[must_use]
pub(crate) fn bearer_token_present(bearer_token_env_var: &str) -> bool {
    std::env::var(bearer_token_env_var).is_ok_and(|value| !value.trim().is_empty())
}

/// Options for [`http_connection_status`].
#[derive(Debug, Clone, Default)]
pub(crate) struct HttpStatusOptions<'a> {
    pub bearer_token_env_var: Option<&'a str>,
    /// Declared no-auth endpoint: dispatchable without credentials (the
    /// kernel handshakes).
    pub declared_no_auth: bool,
}

/// Status for an HTTP connection, driven by the declared credential.
#[must_use]
pub(crate) fn http_connection_status(options: &HttpStatusOptions<'_>) -> HttpStatusResult {
    if let Some(env_var) = options.bearer_token_env_var {
        if !bearer_token_present(env_var) {
            return HttpStatusResult {
                status: McpConnectionStatus::NotConnected,
                setup_hint: Some(format!(
                    "Set the {env_var} environment variable to use this server."
                )),
            };
        }
        return HttpStatusResult {
            status: McpConnectionStatus::Connected,
            setup_hint: None,
        };
    }
    if options.declared_no_auth {
        return HttpStatusResult {
            status: McpConnectionStatus::Connected,
            setup_hint: None,
        };
    }
    // OAuth is declared but there is no credential store to complete it.
    HttpStatusResult {
        status: McpConnectionStatus::NotConnected,
        setup_hint: None,
    }
}

/// The computed state of one user-declared server, shared by the inventory
/// rows.
#[derive(Debug, Clone)]
pub(crate) struct UserServerView {
    pub connection_status: McpConnectionStatus,
    pub uses_oauth: bool,
    /// Whether the kernel can dispatch this server today.
    pub dispatchable: bool,
    pub setup_hint: Option<String>,
}

fn user_server_view(config: &McpServerConfig) -> UserServerView {
    let disabled = !config.is_enabled();
    match config {
        McpServerConfig::Stdio { .. } => UserServerView {
            connection_status: if disabled {
                McpConnectionStatus::Disabled
            } else {
                McpConnectionStatus::Connected
            },
            uses_oauth: false,
            dispatchable: !disabled,
            setup_hint: disabled.then(|| "Disabled in settings.".to_string()),
        },
        McpServerConfig::Http {
            bearer_token_env_var,
            oauth,
            ..
        } => {
            let uses_oauth = *oauth == Some(true);
            // The fixed kernel contract: an empty env var is absent.
            let bearer = bearer_token_env_var
                .as_deref()
                .filter(|env_var| !env_var.is_empty());
            let state = http_connection_status(&HttpStatusOptions {
                bearer_token_env_var: bearer,
                declared_no_auth: !uses_oauth && bearer.is_none(),
            });
            UserServerView {
                connection_status: if disabled {
                    McpConnectionStatus::Disabled
                } else {
                    state.status
                },
                uses_oauth,
                // A disabled server is never dispatchable, and neither is
                // one with nothing to connect with (NotConnected).
                dispatchable: !disabled && state.status != McpConnectionStatus::NotConnected,
                setup_hint: state.setup_hint,
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewSource {
    User,
    Acp,
}

/// One row of the kernel connection inventory: the dispatch id
/// `mcp.config` / `mcp.list_tools` / `mcp.call_tool` address, with its
/// honestly-computed status.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectionView {
    /// The dispatch id: `mcp.config` + `list_tools`/`call_tool` address this.
    pub connection_id: String,
    /// Display metadata the kernel passes through; always the dispatch id.
    pub label: String,
    pub status: McpConnectionStatus,
    pub uses_oauth: bool,
    /// The transport (`http` / `stdio`).
    pub transport: String,
    pub source: ViewSource,
    pub setup_hint: Option<String>,
}

/// An ACP session server for [`build_connection_views`]: name + transport.
pub struct AcpServerRow {
    pub name: String,
    pub transport: String,
}

impl AcpServerRow {
    #[must_use]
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
#[must_use]
pub fn build_connection_views(
    user_servers: &HashMap<String, McpServerConfig>,
    acp_servers: &[AcpServerRow],
) -> Vec<McpConnectionView> {
    let mut views: Vec<McpConnectionView> = Vec::new();
    for (name, config) in user_servers {
        let user = user_server_view(config);
        if !user.dispatchable {
            continue;
        }
        views.push(McpConnectionView {
            connection_id: name.clone(),
            label: name.clone(),
            status: user.connection_status,
            uses_oauth: user.uses_oauth,
            transport: config.server_type().to_string(),
            source: ViewSource::User,
            setup_hint: user.setup_hint,
        });
    }
    for server in acp_servers {
        // A user name owns this id even when it produced no row
        // (disabled / setup-required); the ACP session server stays
        // shadowed.
        if user_servers.contains_key(&server.name) {
            continue;
        }
        views.push(McpConnectionView {
            connection_id: server.name.clone(),
            label: server.name.clone(),
            status: McpConnectionStatus::Connected,
            uses_oauth: false,
            transport: server.transport.clone(),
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

    /// How it can fail: the status reports dispatchability from the wrong
    /// gate - a disabled server still reads dispatchable, or a missing bearer
    /// token reads as connected.
    #[test]
    fn user_server_view_gates_on_enablement_and_credentials() {
        // stdio: connected and dispatchable unless disabled.
        let view = user_server_view(&stdio_config());
        assert_eq!(view.connection_status, McpConnectionStatus::Connected);
        assert!(view.dispatchable);
        assert_eq!(view.setup_hint, None);

        let mut disabled = stdio_config();
        if let McpServerConfig::Stdio { enabled, .. } = &mut disabled {
            *enabled = Some(false);
        }
        let view = user_server_view(&disabled);
        assert_eq!(view.connection_status, McpConnectionStatus::Disabled);
        assert!(!view.dispatchable, "a disabled server is not dispatchable");
        assert_eq!(view.setup_hint.as_deref(), Some("Disabled in settings."));

        // http with a bearer env var: absent -> not connected, present ->
        // connected.
        let env_var = "UH_TEST_MCP_VIEW_BEARER";
        std::env::remove_var(env_var);
        let http = http_config_with_env(env_var);
        let view = user_server_view(&http);
        assert_eq!(view.connection_status, McpConnectionStatus::NotConnected);
        assert!(!view.dispatchable);
        assert!(view.setup_hint.unwrap().contains(env_var));
        std::env::set_var(env_var, "token");
        let view = user_server_view(&http);
        assert_eq!(view.connection_status, McpConnectionStatus::Connected);
        assert!(view.dispatchable);
        std::env::remove_var(env_var);

        // The fixed kernel contract: an empty bearer env var is absent, so
        // the server is a declared no-auth endpoint.
        let view = user_server_view(&http_config_with_env(""));
        assert_eq!(view.connection_status, McpConnectionStatus::Connected);
        assert!(view.dispatchable);

        // oauth without a credential store: not connected, no dispatch.
        let view = user_server_view(&http_config(true));
        assert_eq!(view.connection_status, McpConnectionStatus::NotConnected);
        assert!(!view.dispatchable);
    }

    /// The `buildConnectionViews` contract for local servers: user-declared
    /// stdio servers get rows, an unauthenticated HTTP server gets a row,
    /// unshadowed ACP servers get rows, a user name shadows a same-named ACP
    /// server, and the whole inventory sorts by connectionId.
    #[test]
    fn connection_views_cover_user_and_acp_rows() {
        let mut user_servers = HashMap::new();
        user_servers.insert("local-tool".to_string(), stdio_config());
        user_servers.insert("session-tool".to_string(), stdio_config());
        user_servers.insert("remote".to_string(), http_config(false));
        let views = build_connection_views(
            &user_servers,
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
        let views = build_connection_views(&user_servers, &[]);
        assert_eq!(views.len(), 0);
    }
}
