//! The manager body: the admitted user-server snapshot, auth gating and the
//! ACP/generic-server queries. The `mcp.*` host-request handlers live in
//! [`host_requests`], the ACP session-server fence in [`acp`], and the
//! inventory rows in [`super::plugin_views`].

use std::collections::HashMap;

use super::config::{AcpMcpServerConfig, McpServerConfig};
use super::plugin_views::{bearer_token_present, build_connection_views, AcpServerRow};

mod acp;
mod host_requests;

#[cfg(test)]
mod tests;

/// Host-side MCP manager: auth gating, the admitted server snapshot,
/// `mcp.*` host requests, and ACP session servers.
pub struct McpManager {
    /// The admitted user-declared servers: entries that failed
    /// [`McpServerConfig::validate`] were dropped at construction.
    pub(crate) user_servers: HashMap<String, McpServerConfig>,
    /// The ACP session servers. Lock order: this mutex first, then
    /// [`Self::acp_owner_id`] - the admission fence reads and writes the
    /// owner while holding it.
    acp_servers: std::sync::Arc<std::sync::Mutex<HashMap<String, AcpMcpServerConfig>>>,
    acp_owner_id: std::sync::Mutex<Option<String>>,
}

impl McpManager {
    /// The manager over an already-parsed `mcpServers` map. This is the
    /// single admission point: each entry is validated once, and an invalid
    /// one is dropped with a redacted warning (server name and a fixed reason
    /// only).
    #[must_use]
    pub fn new(user_servers: HashMap<String, McpServerConfig>) -> Self {
        let user_servers = user_servers
            .into_iter()
            .filter(|(name, config)| {
                // The same shape rule the CLI applies. The reason stays
                // fixed: a validate message names a field, and this line
                // reaches logs and terminals.
                let valid = config.validate(name).is_ok();
                if !valid {
                    tracing::warn!(
                        event = "mcp_error",
                        server = %name,
                        reason = "invalid config",
                        "ignoring invalid MCP server config"
                    );
                }
                valid
            })
            .collect();
        Self {
            user_servers,
            acp_servers: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            acp_owner_id: std::sync::Mutex::new(None),
        }
    }

    /// The manager over the agent dir's files: the `mcpServers` setting of
    /// `cwd` (snapshotted at construction). No interactive login exists
    /// (MCP OAuth was removed).
    #[must_use]
    pub fn from_settings(cwd: &std::path::Path, agent_dir: &std::path::Path) -> Self {
        let settings = crate::settings::SettingsManager::create(cwd, agent_dir);
        let user_servers =
            McpServerConfig::parse_server_entries(settings.settings().mcp_servers.as_ref())
                .into_iter()
                .collect();
        Self::new(user_servers)
    }

    /// Whether a server may be dispatched: enabled, and for HTTP either a
    /// present bearer or no OAuth requirement. An empty bearer env var is
    /// absent (the fixed kernel contract).
    ///
    /// MCP OAuth was removed: a service that requires an OAuth
    /// credential has no credential shape left to authorize dispatch
    /// and stays gated until the MCP surface is reworked.
    #[must_use]
    fn is_authed(config: &McpServerConfig) -> bool {
        if !config.is_enabled() {
            return false;
        }
        match config {
            McpServerConfig::Stdio { .. } => true,
            McpServerConfig::Http {
                bearer_token_env_var,
                ..
            } => match bearer_token_env_var
                .as_deref()
                .filter(|env_var| !env_var.is_empty())
            {
                // The configured env var is the ONLY credential source for
                // this server.
                Some(env_var) => bearer_token_present(env_var),
                // A user server with neither OAuth nor a token env var is a
                // declared no-auth endpoint: nothing to hold, the kernel
                // handshakes (the views' `declared_no_auth` rule).
                None => !super::uses_oauth(config),
            },
        }
    }

    /// The enabled persistent generic servers the system prompt's MCP
    /// guidance names, and the manager the caller keeps for `mcp.*` host
    /// requests.
    #[must_use]
    pub fn prompt_gating(
        user_servers: std::collections::HashMap<String, McpServerConfig>,
    ) -> (Vec<String>, McpManager) {
        let manager = McpManager::new(user_servers);
        (manager.get_enabled_persistent_generic_servers(), manager)
    }

    /// Enabled servers available through the generic kernel API: the
    /// admitted user-declared servers that pass the auth gate.
    #[must_use]
    pub fn get_enabled_persistent_generic_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = self
            .user_servers
            .iter()
            .filter(|(_, config)| Self::is_authed(config))
            .map(|(name, _)| name.clone())
            .collect();
        servers.sort();
        servers
    }

    /// The kernel connection inventory for `mcp.list_connections`: the
    /// user-declared servers plus the session-scoped ACP servers, one row
    /// per dispatchable account.
    #[must_use]
    pub fn connection_views(
        &self,
        acp_servers: &[super::AcpMcpServerConfig],
    ) -> Vec<super::plugin_views::McpConnectionView> {
        build_connection_views(&self.user_servers, &AcpServerRow::from_configs(acp_servers))
    }
}
