//! The manager body: options, the resolved-integration record, auth gating and
//! the ACP/generic-server queries. The `mcp.*` host-request handlers live in
//! [`host_requests`], the ACP session-server fence in [`acp`], and the
//! catalog-driven resolution + install flows in [`super::manager_catalog`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use serde_json::Value;

use crate::auth::manager::AuthStorage;

use super::config::{AcpMcpServerConfig, McpServerConfig};
use super::login::McpOAuth;
use super::{
    catalog_views, connection_store, manager_catalog, probe, remote_source, service_catalog,
};

mod acp;
mod host_requests;

#[cfg(test)]
mod tests;

/// A resolved integration: catalog/user entry plus auth state.
#[derive(Debug, Clone)]
// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ResolvedIntegration {
    pub(crate) server: String,
    pub(crate) label: String,
    pub(crate) config: McpServerConfig,
    pub(crate) uses_oauth: bool,
    /// True when this came from the `mcpServers` setting.
    pub(crate) user_declared: bool,
    /// Catalog token services only: the entry collects exactly ONE
    /// credential (alternative field names collapse to one prompt), so a
    /// stored `mcp_static_token` credential under this exact id is a valid
    /// credential source — bound to this endpoint.
    pub(crate) static_token_eligible: bool,
    /// Catalog entries only: explicitly public no-auth AND setup-ready, so
    /// credential-free dispatch is honest.
    pub(crate) credential_free_eligible: bool,
}

/// Options for constructing an [`McpManager`].
pub type BeginLoginFuture = Box<dyn Future<Output = anyhow::Result<()>> + Send>;
pub type BeginLoginFn = Arc<dyn Fn(String) -> BeginLoginFuture + Send + Sync>;

pub struct McpManagerOptions {
    pub auth_storage: AuthStorage,
    /// Reads the current `mcpServers` setting; re-read on refresh.
    pub get_user_servers: Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    /// Start an interactive host-side login for a server (UI mode supplies it).
    pub begin_login: Option<BeginLoginFn>,
    /// The agent dir: connection records (`mcp-connections.json`) and the
    /// default local source (`mcp-services.json`) live here. `None` in
    /// embedded hosts (in-memory records, no local source).
    pub agent_dir: Option<std::path::PathBuf>,
    /// Declared local service-catalog sources (settings
    /// `mcpCatalogSources`, ~-relative allowed); re-read on refresh.
    pub get_catalog_sources: Option<Box<dyn Fn() -> Vec<String> + Send + Sync>>,
    /// The remote plugins-catalog snapshot source; defaults to the disk
    /// cache then the packaged bundled snapshot. Never fetches — the
    /// fetch/cadence layer owns writing the cache.
    pub remote_source: Option<manager_catalog::RemoteCatalogSourceFn>,
    /// Injectable verification probe (tests); the real streamable-HTTP
    /// handshake by default.
    pub probe_override: Option<probe::McpEndpointProbe>,
}

/// Host-side MCP manager: auth gating, config resolution, `mcp.*` host
/// requests, and ACP session servers.
pub struct McpManager {
    auth_storage: Arc<tokio::sync::Mutex<AuthStorage>>,
    pub(crate) get_user_servers:
        Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    pub(crate) begin_login: Option<BeginLoginFn>,
    pub(crate) agent_dir: Option<std::path::PathBuf>,
    pub(crate) get_catalog_sources: Option<Box<dyn Fn() -> Vec<String> + Send + Sync>>,
    pub(crate) remote_source: Option<manager_catalog::RemoteCatalogSourceFn>,
    pub(crate) probe_override: Option<probe::McpEndpointProbe>,
    pub(crate) integrations: HashMap<String, ResolvedIntegration>,
    /// The resolved service catalog (the SAME resolution feeds integrations
    /// and the `/mcp` view).
    pub(crate) service_catalog: service_catalog::McpCatalogResolution,
    /// Whether the last resolution had a validated remote catalog snapshot
    /// in hand (the fetch lane's last-good cache or the packaged bundle):
    /// the pinned-definition hint claims a service left the catalog, so it
    /// renders only when a snapshot can prove that.
    pub(crate) catalog_available: bool,
    pub(crate) connection_store:
        std::sync::Arc<std::sync::Mutex<connection_store::McpConnectionStore>>,
    acp_servers: std::sync::Arc<std::sync::Mutex<HashMap<String, AcpMcpServerConfig>>>,
    acp_owner_id: std::sync::Mutex<Option<String>>,
}

impl McpManager {
    pub fn new(options: McpManagerOptions) -> Self {
        let agent_dir = options.agent_dir;
        let connection_store = std::sync::Arc::new(std::sync::Mutex::new(match &agent_dir {
            Some(dir) => {
                connection_store::McpConnectionStore::open(dir.join("mcp-connections.json"))
            }
            None => connection_store::McpConnectionStore::in_memory(),
        }));
        let remote_source = options.remote_source.or_else(|| {
            agent_dir.as_ref().map(|dir| {
                let dir = dir.clone();
                Box::new(move || remote_source::remote_plugins_snapshot(&dir))
                    as manager_catalog::RemoteCatalogSourceFn
            })
        });
        let mut manager = Self {
            auth_storage: Arc::new(tokio::sync::Mutex::new(options.auth_storage)),
            get_user_servers: options.get_user_servers,
            begin_login: options.begin_login,
            agent_dir,
            get_catalog_sources: options.get_catalog_sources,
            remote_source,
            probe_override: options.probe_override,
            integrations: HashMap::new(),
            service_catalog: crate::mcp::service_catalog::McpCatalogResolution::default(),
            catalog_available: false,
            connection_store,
            acp_servers: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            acp_owner_id: std::sync::Mutex::new(None),
        };
        manager.resolve_integrations_over_catalog();
        manager
    }

    /// The manager over an agent dir's files: its auth store, the
    /// `mcpServers` and `mcpCatalogSources` settings of `cwd` (re-read on
    /// each resolve), its connection records and local catalog. No
    /// interactive login: hosts with a login UI call `set_begin_login`.
    #[must_use]
    pub fn from_settings(cwd: &std::path::Path, agent_dir: &std::path::Path) -> Self {
        let (servers_cwd, servers_agent_dir) = (cwd.to_path_buf(), agent_dir.to_path_buf());
        let (catalog_cwd, catalog_agent_dir) = (cwd.to_path_buf(), agent_dir.to_path_buf());
        Self::new(McpManagerOptions {
            auth_storage: AuthStorage::create_with_oauth(agent_dir, Arc::new(McpOAuth::new())),
            get_user_servers: Box::new(move || {
                let settings =
                    crate::settings::SettingsManager::create(&servers_cwd, &servers_agent_dir);
                Some(
                    settings
                        .settings()
                        .mcp_servers
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|(server, config)| {
                            match serde_json::from_value::<McpServerConfig>(config) {
                                Ok(parsed) => Some((server, parsed)),
                                Err(error) => {
                                    tracing::warn!(
                                        event = "mcp_error",
                                        server = %server,
                                        "ignoring invalid MCP server config: {error}"
                                    );
                                    None
                                }
                            }
                        })
                        .collect(),
                )
            }),
            begin_login: None,
            agent_dir: Some(agent_dir.to_path_buf()),
            get_catalog_sources: Some(Box::new(move || {
                crate::settings::SettingsManager::create(&catalog_cwd, &catalog_agent_dir)
                    .settings()
                    .mcp_catalog_sources
                    .clone()
                    .unwrap_or_default()
            })),
            remote_source: None,
            probe_override: None,
        })
    }

    /// Re-read settings and re-resolve integrations; call after a reload.
    pub fn refresh(&mut self) {
        self.resolve_integrations_over_catalog();
    }

    /// The resolved integrations (login resolution and status displays).
    pub(crate) fn integrations(&self) -> &HashMap<String, ResolvedIntegration> {
        &self.integrations
    }

    /// The shared auth store the login flow persists into.
    pub(crate) fn auth_storage_handle(&self) -> Arc<tokio::sync::Mutex<AuthStorage>> {
        Arc::clone(&self.auth_storage)
    }

    /// Wire (or clear) the interactive login behind the
    /// `mcp.begin_login` host request. Hosts with a login UI set it
    /// before the session registers host handlers.
    pub fn set_begin_login(&mut self, begin_login: Option<BeginLoginFn>) {
        self.begin_login = begin_login;
    }

    /// enablement; TS `isAuthed` over the resolved catalog).
    fn is_authed(&self, integration: &ResolvedIntegration) -> bool {
        if !integration.config.is_enabled() {
            return false;
        }
        if matches!(integration.config, McpServerConfig::Stdio { .. }) {
            return true;
        }
        let McpServerConfig::Http {
            url,
            bearer_token_env_var,
            ..
        } = &integration.config
        else {
            // Stdio returned above; a non-HTTP config cannot reach here, and
            // the fail-closed answer is the safe one if it ever does.
            return false;
        };
        let all = self.auth_storage_blocking_snapshot();
        let credential = all
            .get(&catalog_views::mcp_credential_key(&integration.server))
            .and_then(|value| {
                serde_json::from_value::<crate::auth::types::AuthCredential>(value.clone()).ok()
            });
        if !integration.user_declared && !integration.uses_oauth {
            // Catalog entry without OAuth: credential-free dispatch ONLY
            // for an explicitly public no-auth, setup-ready descriptor. A
            // token service additionally accepts its STORED pasted static
            // token — bound to this exact id and endpoint. Everything else
            // (no stored token, unbound token, or a non-token service with
            // a stray credential) fails closed. Credential binding is never
            // inferred from setup field ids: the env vars the fields NAME
            // are never read as credential sources.
            if integration.credential_free_eligible {
                return true;
            }
            if integration.static_token_eligible {
                return catalog_views::mcp_static_token_usable(credential.as_ref(), url).is_ok();
            }
            return false;
        }
        if let Some(env_var) = bearer_token_env_var {
            // The configured env var is the ONLY credential source for this
            // server: when it is unset, a stale OAuth credential stored
            // under the same id must never authorize dispatch.
            return std::env::var(env_var).is_ok_and(|value| !value.trim().is_empty());
        }
        // A user server with neither OAuth nor a token env var is a
        // declared no-auth endpoint: nothing to hold, the kernel handshakes
        // (the views' `declared_no_auth` rule).
        if !integration.uses_oauth {
            return true;
        }
        // ONE shared grant-usability rule (with the view states): typed
        // oauth, non-empty access, endpoint binding, and no
        // expired-without-refresh state.
        catalog_views::oauth_grant_usable(credential.as_ref(), url).is_ok()
    }

    pub(crate) fn auth_storage_blocking_snapshot(&self) -> serde_json::Map<String, Value> {
        // The auth storage data map, read without refresh side effects.
        let storage = self.auth_storage.clone();
        let handle = storage.blocking_lock();
        let all = handle.get_all();
        match serde_json::to_value(&all) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::default(),
        }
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
            auth_storage: crate::auth::AuthStorage::create_with_oauth(
                agent_dir,
                std::sync::Arc::new(McpOAuth::new()),
            ),
            get_user_servers: Box::new(move || Some(user_servers.clone())),
            begin_login: None,
            agent_dir: Some(agent_dir.to_path_buf()),
            get_catalog_sources: None,
            remote_source: None,
            probe_override: None,
        });
        (manager.get_enabled_persistent_generic_servers(), manager)
    }

    /// Enabled servers available through the generic kernel API: user-
    /// declared servers plus connected catalog services (a pasted-token
    /// install or an OAuth login).
    pub fn get_enabled_persistent_generic_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = self
            .integrations
            .values()
            .filter(|integration| {
                // The name check first: `is_authed` reads the auth store and
                // must not run for integrations filtered out anyway (async
                // callers).
                is_generic_server_name(&integration.server) && self.is_authed(integration)
            })
            .map(|integration| integration.server.clone())
            .collect();
        servers.sort();
        servers
    }
}

fn is_generic_server_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().expect("checked non-empty");
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    chars.all(|char| char.is_ascii_alphanumeric() || char == '_' || char == '-')
}

impl ResolvedIntegration {
    pub(crate) fn config_url(&self) -> Option<&str> {
        match &self.config {
            McpServerConfig::Http { url, .. } => Some(url.as_str()),
            McpServerConfig::Stdio { .. } => None,
        }
    }
}
