//! The manager body: options, the resolved-integration record, auth gating and
//! the ACP/generic-server queries. The `mcp.*` host-request handlers live in
//! [`host_requests`], the ACP session-server fence in [`acp`], and the
//! cards/inventory views in [`super::plugin_views`].

use std::collections::HashMap;

use super::config::{AcpMcpServerConfig, McpServerConfig};
use super::connection_store::{McpConnectionRecord, McpConnectionStore};
use super::plugin_views::{
    bearer_token_present, build_connection_views, build_plugin_views, AcpServerRow,
};

mod acp;
mod host_requests;

#[cfg(test)]
mod tests;

/// A resolved integration: a user-declared server entry plus its name.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedIntegration {
    pub(crate) server: String,
    pub(crate) config: McpServerConfig,
}

/// Options for constructing an [`McpManager`].
pub struct McpManagerOptions {
    /// Reads the current `mcpServers` setting. Called once at construction
    /// (and again only by the test-only [`McpManager::refresh`]).
    pub get_user_servers: Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    /// The agent dir: connection records (`mcp-connections.json`) live
    /// here. `None` in embedded hosts (in-memory records).
    pub agent_dir: Option<std::path::PathBuf>,
}

/// Host-side MCP manager: auth gating, config resolution, `mcp.*` host
/// requests, and ACP session servers.
pub struct McpManager {
    pub(crate) get_user_servers:
        Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    pub(crate) integrations: HashMap<String, ResolvedIntegration>,
    pub(crate) connection_store: std::sync::Arc<std::sync::Mutex<McpConnectionStore>>,
    acp_servers: std::sync::Arc<std::sync::Mutex<HashMap<String, AcpMcpServerConfig>>>,
    acp_owner_id: std::sync::Mutex<Option<String>>,
}

impl McpManager {
    #[must_use]
    pub fn new(options: McpManagerOptions) -> Self {
        let agent_dir = options.agent_dir;
        let connection_store = std::sync::Arc::new(std::sync::Mutex::new(match &agent_dir {
            Some(dir) => McpConnectionStore::open(dir.join("mcp-connections.json")),
            None => McpConnectionStore::in_memory(),
        }));
        let mut manager = Self {
            get_user_servers: options.get_user_servers,
            integrations: HashMap::new(),
            connection_store,
            acp_servers: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            acp_owner_id: std::sync::Mutex::new(None),
        };
        manager.resolve_integrations();
        manager
    }

    /// The manager over an agent dir's files: the `mcpServers` setting of
    /// `cwd` (snapshotted at construction) and its connection records. No
    /// interactive login exists (MCP OAuth was removed).
    #[must_use]
    pub fn from_settings(cwd: &std::path::Path, agent_dir: &std::path::Path) -> Self {
        let (servers_cwd, servers_agent_dir) = (cwd.to_path_buf(), agent_dir.to_path_buf());
        Self::new(McpManagerOptions {
            get_user_servers: Box::new(move || {
                let settings =
                    crate::settings::SettingsManager::create(&servers_cwd, &servers_agent_dir);
                Some(
                    McpServerConfig::parse_server_entries(settings.settings().mcp_servers.as_ref())
                        .into_iter()
                        .filter(|(name, config)| {
                            // The same shape rule the CLI applies. The reason
                            // stays fixed: a validate message names a field,
                            // and this line reaches logs and terminals.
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
                        .collect(),
                )
            }),
            agent_dir: Some(agent_dir.to_path_buf()),
        })
    }

    /// Re-read settings and re-resolve [`Self::integrations`] in place.
    ///
    /// Test-only: production has no caller. The integrations are this
    /// session's snapshot: host handlers registered before the refresh keep
    /// the copy they captured, and the views read the snapshot too. A
    /// settings edit therefore reaches the running MCP surface only through
    /// a restart (the product already answers `restart: true`); this method
    /// exists so tests can prove the closure re-reads settings.
    pub fn refresh(&mut self) {
        self.resolve_integrations();
    }

    /// Whether a resolved server may be dispatched (TS `isAuthed` over the
    /// declared servers): enabled, and for HTTP either a present bearer or
    /// no OAuth requirement.
    ///
    /// MCP OAuth was removed: a service that requires an OAuth
    /// credential has no credential shape left to authorize dispatch
    /// and stays gated until the MCP surface is reworked.
    fn is_authed(integration: &ResolvedIntegration) -> bool {
        if !integration.config.is_enabled() {
            return false;
        }
        if matches!(integration.config, McpServerConfig::Stdio { .. }) {
            return true;
        }
        let McpServerConfig::Http {
            bearer_token_env_var,
            ..
        } = &integration.config
        else {
            // Stdio returned above; a non-HTTP config cannot reach here, and
            // the fail-closed answer is the safe one if it ever does.
            return false;
        };
        if let Some(env_var) = bearer_token_env_var {
            // The configured env var is the ONLY credential source for this
            // server.
            return bearer_token_present(env_var);
        }
        // A user server with neither OAuth nor a token env var is a
        // declared no-auth endpoint: nothing to hold, the kernel handshakes
        // (the views' `declared_no_auth` rule).
        !super::uses_oauth(&integration.config)
    }

    /// The enabled persistent generic servers the system prompt's MCP
    /// guidance names, and the manager the caller keeps for `mcp.*` host
    /// requests.
    #[must_use]
    pub fn prompt_gating(
        user_servers: std::collections::HashMap<String, McpServerConfig>,
        agent_dir: &std::path::Path,
    ) -> (Vec<String>, McpManager) {
        let manager = McpManager::new(McpManagerOptions {
            get_user_servers: Box::new(move || Some(user_servers.clone())),
            agent_dir: Some(agent_dir.to_path_buf()),
        });
        (manager.get_enabled_persistent_generic_servers(), manager)
    }

    /// Enabled servers available through the generic kernel API: the
    /// user-declared servers that pass the auth gate.
    pub fn get_enabled_persistent_generic_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = self
            .integrations
            .values()
            .filter(|integration| {
                // The name check first: `is_authed` reads the environment and
                // must not run for integrations filtered out anyway.
                McpServerConfig::is_valid_server_name(
                    &integration.server,
                    McpServerConfig::SERVER_NAME_MAX,
                ) && Self::is_authed(integration)
            })
            .map(|integration| integration.server.clone())
            .collect();
        servers.sort();
        servers
    }

    /// Resolve integrations from the user-declared servers only (the
    /// external service catalog was removed).
    pub(crate) fn resolve_integrations(&mut self) {
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        let mut integrations: HashMap<String, ResolvedIntegration> = HashMap::new();
        for (server, config) in user_servers {
            integrations.insert(server.clone(), ResolvedIntegration { server, config });
        }
        self.integrations = integrations;
    }

    /// Records keyed by connectionId (view + status computations). Re-reads
    /// the file first: another process (the interactive client, another
    /// daemon worker) may have written since this store opened.
    pub(crate) fn records_by_id(&self) -> HashMap<String, McpConnectionRecord> {
        let mut store = self.connection_store.lock().unwrap();
        store.load();
        store
            .records()
            .into_iter()
            .map(|record| (record.connection_id.clone(), record))
            .collect()
    }

    /// The user-declared servers of this manager's resolved snapshot (not a
    /// fresh settings read: the session keeps the photo it started with).
    fn resolved_user_servers(&self) -> HashMap<String, McpServerConfig> {
        self.integrations
            .iter()
            .map(|(name, integration)| (name.clone(), integration.config.clone()))
            .collect()
    }

    /// The plugin views for the `/mcp` surface: the user-declared servers,
    /// connected-first.
    pub fn plugin_views(&self) -> Vec<super::plugin_views::McpPluginView> {
        let records = self.records_by_id();
        build_plugin_views(&self.resolved_user_servers(), &records)
    }

    /// The kernel connection inventory for `mcp.list_connections`: the
    /// user-declared servers plus the session-scoped ACP servers, one row
    /// per dispatchable account.
    pub fn connection_views(
        &self,
        acp_servers: &[super::AcpMcpServerConfig],
    ) -> Vec<super::plugin_views::McpConnectionView> {
        let records = self.records_by_id();
        build_connection_views(
            &self.resolved_user_servers(),
            &records,
            &AcpServerRow::from_configs(acp_servers),
        )
    }

    /// Remove one connection's record from the connections file - the
    /// view's remove-account action. Blocking file I/O: callers on an async
    /// runtime run it on a blocking thread.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error when the connection record cannot be
    /// written.
    ///
    /// # Panics
    ///
    /// Panics if the connection store mutex is poisoned.
    pub fn remove_connection(&self, server: &str) -> Result<(), String> {
        let mut store = self.connection_store.lock().unwrap();
        store
            .remove(server)
            .map_err(|error| format!("connection record write failed: {error}"))
    }
}

/// Test-only alias for the manager test module, which still names the
/// pre-consolidation helper; the grammar itself is
/// [`McpServerConfig::is_valid_server_name`].
#[cfg(test)]
fn is_generic_server_name(name: &str) -> bool {
    McpServerConfig::is_valid_server_name(name, McpServerConfig::SERVER_NAME_MAX)
}
