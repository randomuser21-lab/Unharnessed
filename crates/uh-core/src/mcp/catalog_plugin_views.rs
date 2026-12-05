//! Cards for the service-catalog view: the shared projection of resolved
//! catalog services and user-declared MCP servers (port of the view half of
//! `packages/coding-agent/src/core/mcp/service-catalog.ts`:
//! `buildPluginViews`, `buildConnectionViews`, search/filter/paging).
//! Pure data assembly over the auth snapshot and connection records; no
//! secrets ever leave this module.

use std::collections::HashMap;

use super::catalog_schema::{AuthStrategy, SetupStatus};
use super::catalog_status_views::{
    account_states_for, http_connection_status, HttpStatusOptions, McpConnectionStatus,
    SnapshotCredentials,
};
use super::catalog_views::{
    fresh_mcp_login_allowed, is_pasteable_token_service, mcp_login_eligibility,
};
use super::connection_store::McpConnectionRecord;
use super::service_catalog::{DescriptorTransport, McpServiceDescriptor};
use super::McpServerConfig;

/// The pinned-definition hint (TS `service-catalog.ts:1081,1102`): shown
/// when a connection record outlives its catalog entry. The claim "the
/// catalog source is unavailable" is honest only when a validated remote
/// catalog snapshot is in hand — TS always has one (the compiled catalog
/// in the deployed release, the fetch lane's last-good cache or the
/// packaged bundle on main), so it never claims absence it cannot prove;
/// without a snapshot the pin keeps the connection manageable but makes
/// no source-unavailable claim.
pub(crate) const PINNED_FROM_RECORD_HINT: &str =
    "This service's catalog source is unavailable; its connection keeps the pinned definition.";

/// One card for the service-catalog view (TS `McpPluginView`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPluginView {
    /// Catalog service id, or the user server name.
    pub service_id: String,
    pub label: String,
    pub connection_status: McpConnectionStatus,
    /// True when the service can be connected through the host OAuth flow
    /// right now.
    pub connectable: bool,
    pub add_account_allowed: Option<bool>,
    /// Active login ownership, distinct from pending endpoint verification.
    pub login_pending: Option<bool>,
    pub uses_oauth: bool,
    pub source: ViewSource,
    /// Kernel dispatch ids; empty unless credentials make dispatch possible.
    pub connection_ids: Vec<String>,
    /// View-only marker: this row opens the inline paste panel (a
    /// requires-setup token service with credential fields). Never a
    /// connected/verified claim.
    pub paste_token: Option<bool>,
    /// Catalog metadata aliases (searchable; never runtime claims).
    pub aliases: Option<Vec<String>>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub publisher: Option<String>,
    pub docs_url: Option<String>,
    /// Honest requirement or failure detail; non-empty for `setup_required` and
    /// error states.
    pub setup_hint: Option<String>,
    /// True when the catalog entry itself has not been vetted.
    pub unverified: Option<bool>,
    /// From the connection record, when connected.
    pub verified_at: Option<u64>,
    pub tool_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewSource {
    Catalog,
    User,
    Acp,
}

/// Inputs for the view builders.
pub struct BuildViewsInputs<'a> {
    pub services: &'a [McpServiceDescriptor],
    pub user_servers: Option<&'a HashMap<String, McpServerConfig>>,
    pub credentials: &'a SnapshotCredentials,
    pub records: &'a HashMap<String, McpConnectionRecord>,
    /// A validated remote catalog snapshot is in hand (the fetch lane's
    /// last-good cache or the packaged bundle): the pinned-definition hint
    /// claims the service left the catalog, so it renders only when a
    /// snapshot can PROVE that. Without one (the fetch never ran, failed,
    /// or the bundle is missing) the pin keeps the connection manageable
    /// but stays silent.
    pub catalog_available: bool,
}

fn not_connected_catalog_view(service: &McpServiceDescriptor) -> McpPluginView {
    let http = service.transport.endpoint().map(str::to_string);
    let setup_hint: Option<String> = match service.setup.status {
        SetupStatus::RequiresSetup => Some(service.setup.reason.clone().unwrap_or_else(|| {
            "This service requires manual setup before it can be connected.".to_string()
        })),
        SetupStatus::Ready if http.is_none() => Some(
            "This service uses a stdio adapter or a tenant URL template. Add it manually with /mcp add."
                .to_string(),
        ),
        SetupStatus::Ready if service.auth_strategy == AuthStrategy::ApiKey => Some(
            "This service requires an API key. Add it manually with /mcp add.".to_string(),
        ),
        SetupStatus::Ready if service.auth_strategy == AuthStrategy::None => Some(
            "No login required. Add it manually with /mcp add to use it.".to_string(),
        ),
        SetupStatus::Ready if !service.metadata_reviewed => Some(
            "OAuth support has not been verified. Connect checks capabilities and asks for approval before login."
                .to_string(),
        ),
        SetupStatus::Ready => None,
    };
    McpPluginView {
        service_id: service.service_id.clone(),
        label: service.label.clone(),
        connection_status: match (&service.setup.status, &http, service.auth_strategy) {
            (SetupStatus::RequiresSetup, _, _) | (_, None, _)
                if service.auth_strategy != AuthStrategy::None =>
            {
                McpConnectionStatus::SetupRequired
            }
            (_, _, AuthStrategy::ApiKey) => McpConnectionStatus::SetupRequired,
            _ => McpConnectionStatus::NotConnected,
        },
        connectable: fresh_mcp_login_allowed(service),
        add_account_allowed: Some(fresh_mcp_login_allowed(service)),
        login_pending: None,
        uses_oauth: matches!(
            service.auth_strategy,
            AuthStrategy::Oauth | AuthStrategy::Unknown
        ),
        source: ViewSource::Catalog,
        connection_ids: Vec::new(),
        // A pasteable token service opens the inline paste panel from this row.
        paste_token: is_pasteable_token_service(service).then_some(true),
        aliases: (!service.aliases.is_empty()).then(|| service.aliases.clone()),
        description: service.description.clone(),
        category: service.category.clone(),
        publisher: service.publisher.clone(),
        docs_url: service.docs_url.clone(),
        setup_hint,
        unverified: (!service.metadata_reviewed).then_some(true),
        verified_at: None,
        tool_count: None,
    }
}

fn base_catalog_service_view(
    service: &McpServiceDescriptor,
    credentials: &SnapshotCredentials,
    records: &HashMap<String, McpConnectionRecord>,
    catalog_available: bool,
) -> McpPluginView {
    if !matches!(service.transport, DescriptorTransport::Http { .. }) {
        return not_connected_catalog_view(service);
    }
    let accounts = account_states_for(service, credentials, records);
    if accounts.is_empty() {
        let mut view = not_connected_catalog_view(service);
        if service.pinned_from_record && catalog_available {
            view.setup_hint = Some(PINNED_FROM_RECORD_HINT.to_string());
        }
        return view;
    }
    let any_connected = accounts
        .iter()
        .any(|account| account.status == McpConnectionStatus::Connected);
    let any_pending = accounts
        .iter()
        .any(|account| account.status == McpConnectionStatus::Pending);
    let aggregate = if any_connected {
        McpConnectionStatus::Connected
    } else if any_pending {
        McpConnectionStatus::Pending
    } else if accounts
        .iter()
        .any(|account| account.status == McpConnectionStatus::Error)
    {
        McpConnectionStatus::Error
    } else {
        McpConnectionStatus::NotConnected
    };
    let newest_connected = accounts
        .iter()
        .filter(|account| account.status == McpConnectionStatus::Connected)
        .max_by_key(|account| account.verified_at.unwrap_or(0));
    let error_hint = accounts
        .iter()
        .find(|account| account.login_pending)
        .and_then(|account| account.setup_hint.clone())
        .or_else(|| {
            accounts
                .iter()
                .find(|account| account.status == McpConnectionStatus::Error)
                .and_then(|account| account.setup_hint.clone())
        })
        .or_else(|| {
            accounts
                .iter()
                .find(|account| account.status == McpConnectionStatus::NotConnected)
                .and_then(|account| account.setup_hint.clone())
        });
    let setup_hint = if service.pinned_from_record && catalog_available {
        Some(PINNED_FROM_RECORD_HINT.to_string())
    } else {
        error_hint
    };
    let credential_key = super::catalog_views::mcp_credential_key(&service.service_id);
    let connectable = !accounts.iter().any(|account| account.login_pending)
        && matches!(
            aggregate,
            McpConnectionStatus::Error | McpConnectionStatus::NotConnected
        )
        && mcp_login_eligibility(
            &service.service_id,
            Some(service),
            None,
            records.get(&service.service_id),
            credentials.get(&credential_key),
            false,
            false,
        )
        .allowed;
    McpPluginView {
        service_id: service.service_id.clone(),
        label: service.label.clone(),
        connection_status: aggregate,
        connectable,
        add_account_allowed: Some(
            fresh_mcp_login_allowed(service)
                && !accounts.iter().any(|account| account.login_pending),
        ),
        login_pending: accounts
            .iter()
            .any(|account| account.login_pending)
            .then_some(true),
        uses_oauth: matches!(
            service.auth_strategy,
            AuthStrategy::Oauth | AuthStrategy::Unknown
        ),
        source: ViewSource::Catalog,
        connection_ids: accounts
            .iter()
            .map(|account| account.connection_id.clone())
            .collect(),
        paste_token: is_pasteable_token_service(service).then_some(true),
        aliases: (!service.aliases.is_empty()).then(|| service.aliases.clone()),
        description: service.description.clone(),
        category: service.category.clone(),
        publisher: service.publisher.clone(),
        docs_url: service.docs_url.clone(),
        setup_hint,
        unverified: (!service.metadata_reviewed).then_some(true),
        verified_at: newest_connected.and_then(|account| account.verified_at),
        tool_count: newest_connected.and_then(|account| account.tool_count),
    }
}

fn user_server_view(
    name: &str,
    config: &McpServerConfig,
    credentials: &SnapshotCredentials,
    records: &HashMap<String, McpConnectionRecord>,
) -> McpPluginView {
    let disabled = matches!(
        config,
        McpServerConfig::Http {
            enabled: Some(false),
            ..
        } | McpServerConfig::Stdio {
            enabled: Some(false),
            ..
        }
    );
    if let McpServerConfig::Stdio { .. } = config {
        return McpPluginView {
            service_id: name.to_string(),
            label: name.to_string(),
            connection_status: if disabled {
                McpConnectionStatus::Disabled
            } else {
                McpConnectionStatus::Connected
            },
            connectable: false,
            add_account_allowed: None,
            login_pending: None,
            uses_oauth: false,
            source: ViewSource::User,
            connection_ids: if disabled {
                Vec::new()
            } else {
                vec![name.to_string()]
            },
            paste_token: None,
            aliases: None,
            description: None,
            category: None,
            publisher: None,
            docs_url: None,
            setup_hint: disabled.then(|| "Disabled in settings.".to_string()),
            unverified: None,
            verified_at: None,
            tool_count: None,
        };
    }
    let McpServerConfig::Http {
        url,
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
            endpoint: url,
            uses_oauth,
            bearer_token_env_var: bearer_token_env_var.as_deref(),
            static_token: false,
            declared_no_auth: !uses_oauth && bearer_token_env_var.is_none(),
        },
        credentials,
        records,
    );
    let credential_key = super::catalog_views::mcp_credential_key(name);
    let connectable = !state.login_pending
        && mcp_login_eligibility(
            name,
            None,
            Some(config),
            records.get(name),
            credentials.get(&credential_key),
            false,
            false,
        )
        .allowed
        && matches!(
            state.status,
            McpConnectionStatus::NotConnected | McpConnectionStatus::Error
        );
    McpPluginView {
        service_id: name.to_string(),
        label: name.to_string(),
        connection_status: if disabled {
            McpConnectionStatus::Disabled
        } else {
            state.status
        },
        connectable,
        add_account_allowed: (!state.login_pending
            && !disabled
            && uses_oauth
            && bearer_token_env_var.is_none()
            && super::catalog_views::concrete_oauth_endpoint(url))
        .then_some(true),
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
        paste_token: None,
        aliases: None,
        description: None,
        category: None,
        publisher: None,
        docs_url: None,
        setup_hint: state.setup_hint,
        unverified: None,
        verified_at: None,
        tool_count: None,
    }
}

/// Cards for the service-catalog view (TS `buildPluginViews`): the resolved
/// services plus user-declared servers, deduplicated per id (a user entry
/// owns its id), sorted connected-first then label, then id.
pub fn build_plugin_views(inputs: &BuildViewsInputs<'_>) -> Vec<McpPluginView> {
    let mut user_views: HashMap<String, McpPluginView> = HashMap::new();
    for (name, config) in inputs.user_servers.iter().flat_map(|m| m.iter()) {
        user_views.insert(
            name.clone(),
            user_server_view(name, config, inputs.credentials, inputs.records),
        );
    }
    let mut views: Vec<McpPluginView> = Vec::new();
    for service in inputs.services {
        // A user-declared server owns the id; no duplicate card.
        if user_views.contains_key(&service.service_id) {
            continue;
        }
        views.push(base_catalog_service_view(
            service,
            inputs.credentials,
            inputs.records,
            inputs.catalog_available,
        ));
    }
    views.extend(user_views.into_values());
    let rank = |view: &McpPluginView| -> i32 {
        match view.connection_status {
            McpConnectionStatus::Connected => 0,
            _ if view.login_pending == Some(true) => 1,
            McpConnectionStatus::Pending => 2,
            _ if view.connectable => 3,
            _ if !view.connection_ids.is_empty() => 4,
            _ => 5,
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

/// One row of the kernel connection inventory (TS `McpConnectionView`): the
/// dispatch id `mcp.config` / `mcp.list_tools` / `mcp.call_tool` address,
/// with its honestly-computed status. `setup_required` never appears — it
/// maps to `not_connected` in the inventory rows.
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

/// The kernel connection inventory (TS `buildConnectionViews`): one row per
/// dispatchable account of every service and user-declared server (the same
/// centralized status the plugin cards compute), plus the session-scoped ACP
/// servers a catalog/user id does not already shadow. Sorted by connectionId.
pub fn build_connection_views(
    inputs: &BuildViewsInputs<'_>,
    acp_servers: &[AcpServerRow],
) -> Vec<McpConnectionView> {
    let user_servers = inputs.user_servers;
    let mut views: Vec<McpConnectionView> = Vec::new();
    // Every catalog service id and every user-declared server name owns its
    // id on the cards, whether or not it is dispatchable today. Ownership is
    // what shadows an ACP session server, so seed it up front rather than
    // deriving it from the rows that happened to be emitted.
    let mut owned_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for service in inputs.services {
        owned_ids.insert(service.service_id.clone());
    }
    if let Some(servers) = user_servers {
        for name in servers.keys() {
            owned_ids.insert(name.clone());
        }
    }
    // Only the FIRST row pushed for a dispatch id survives: a catalog alias
    // may collide with another service's id or a user server's name, and an
    // ambiguous dispatch id must never appear twice in the inventory.
    let mut emitted_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for service in inputs.services {
        // A user-declared server owns the id (as on the cards).
        if user_servers.is_some_and(|servers| servers.contains_key(&service.service_id)) {
            continue;
        }
        let plugin = base_catalog_service_view(
            service,
            inputs.credentials,
            inputs.records,
            inputs.catalog_available,
        );
        if plugin.connection_ids.is_empty() {
            continue;
        }
        // One inventory row per account, each with the SAME centralized,
        // honestly-computed status (credential binding + expiry + record) —
        // never a raw record.status that could claim a stale Connected.
        for account in account_states_for(service, inputs.credentials, inputs.records) {
            if !emitted_ids.insert(account.connection_id.clone()) {
                // An earlier catalog account already owns this dispatch id.
                continue;
            }
            let label = if account.connection_id == service.service_id {
                service.label.clone()
            } else {
                format!("{} ({})", service.label, account.connection_id)
            };
            views.push(McpConnectionView {
                connection_id: account.connection_id.clone(),
                service_id: Some(service.service_id.clone()),
                label,
                status: if account.status == McpConnectionStatus::SetupRequired {
                    McpConnectionStatus::NotConnected
                } else {
                    account.status
                },
                login_pending: account.login_pending.then_some(true),
                uses_oauth: plugin.uses_oauth,
                transport: "http".to_string(),
                source: ViewSource::Catalog,
                setup_hint: account.setup_hint.clone(),
            });
        }
    }
    for (name, config) in user_servers.iter().flat_map(|servers| servers.iter()) {
        let plugin = user_server_view(name, config, inputs.credentials, inputs.records);
        if plugin.connection_ids.is_empty() {
            continue;
        }
        if !emitted_ids.insert(name.clone()) {
            // A catalog account alias already pushed this dispatch id; keep
            // that row rather than emitting a second, ambiguous one.
            continue;
        }
        views.push(McpConnectionView {
            connection_id: name.clone(),
            service_id: None,
            label: name.clone(),
            status: if plugin.connection_status == McpConnectionStatus::SetupRequired {
                McpConnectionStatus::NotConnected
            } else {
                plugin.connection_status
            },
            uses_oauth: plugin.uses_oauth,
            transport: config.server_type().to_string(),
            login_pending: plugin.login_pending,
            source: ViewSource::User,
            setup_hint: plugin.setup_hint.clone(),
        });
    }
    for server in acp_servers {
        if owned_ids.contains(&server.name) || emitted_ids.contains(&server.name) {
            // A catalog id or a user name owns this id even when it produced
            // no row (disabled / setup-required / no accounts); an emitted
            // alias owns it too. The ACP session server stays shadowed.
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
mod connection_view_tests {
    use super::*;
    use crate::mcp::service_catalog::McpServiceDescriptor;

    fn http_descriptor(service_id: &str) -> McpServiceDescriptor {
        McpServiceDescriptor::from_entry(
            &serde_json::from_value::<crate::mcp::catalog_schema::McpServiceEntry>(serde_json::json!({
                "server": service_id, "service": service_id, "label": service_id,
                "url": format!("https://{service_id}.example/mcp"),
                "aliases": [],
                "transport": { "type": "http", "url": format!("https://{service_id}.example/mcp") },
                "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
                "setup": { "status": "ready" },
                "verification": { "status": "unverified" },
                "legacyBuiltin": false,
                "provenance": [{ "source": "prime" }]
            }))
            .expect("fixture entry parses"),
            false,
        )
    }

    fn connected_record(connection_id: &str, service_id: &str) -> McpConnectionRecord {
        let mut record = crate::mcp::connection_store::new_pending_record(
            connection_id,
            service_id,
            connection_id,
            "https://alpha.example/mcp",
        );
        record.status = crate::mcp::connection_store::McpRecordStatus::Connected;
        record.verified_at = Some(1_700_000_000_000);
        record
    }

    /// A usable OAuth grant bound to the service endpoint: what a Connected
    /// row requires (the status machine refuses record-only claims).
    fn bound_grant(connection_id: &str) -> crate::auth::types::AuthCredential {
        crate::auth::types::AuthCredential::Oauth {
            access: format!("access-{connection_id}"),
            refresh: Some("refresh-token".to_string()),
            expires: 4_102_444_800_000,
            endpoint: Some("https://alpha.example/mcp".to_string()),
            token_endpoint: None,
            client_id: None,
            resource: None,
            issuer: None,
            account_id: None,
            enterprise_url: None,
        }
    }

    fn credentials_with(
        entries: &[(&str, crate::auth::types::AuthCredential)],
    ) -> SnapshotCredentials {
        let credentials: HashMap<String, crate::auth::types::AuthCredential> = entries
            .iter()
            .map(|(id, credential)| {
                (
                    crate::mcp::catalog_views::mcp_credential_key(id),
                    credential.clone(),
                )
            })
            .collect();
        SnapshotCredentials { credentials }
    }

    fn inputs<'a>(
        services: &'a [McpServiceDescriptor],
        user_servers: Option<&'a HashMap<String, McpServerConfig>>,
        credentials: &'a SnapshotCredentials,
        records: &'a HashMap<String, McpConnectionRecord>,
    ) -> BuildViewsInputs<'a> {
        BuildViewsInputs {
            services,
            user_servers,
            credentials,
            records,
            catalog_available: false,
        }
    }

    fn empty_credentials() -> SnapshotCredentials {
        SnapshotCredentials::empty()
    }

    /// The TS `buildConnectionViews` contract: one row per dispatchable
    /// account (the verified record wins), user-declared stdio servers get
    /// rows, unshadowed ACP servers get rows, a user entry sharing a catalog
    /// service's id owns it, and the whole inventory sorts by connectionId.
    #[test]
    fn connection_views_cover_accounts_user_and_acp_rows() {
        let services = vec![http_descriptor("alpha"), http_descriptor("linear")];
        let mut records = HashMap::new();
        records.insert("alpha".to_string(), connected_record("alpha", "alpha"));
        // A per-account record: its own dispatchable row.
        records.insert("alpha-2".to_string(), connected_record("alpha-2", "alpha"));
        let mut user_servers = HashMap::new();
        user_servers.insert(
            "local-tool".to_string(),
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
            },
        );
        // A user entry sharing the catalog service's id: the user server
        // owns it.
        user_servers.insert(
            "linear".to_string(),
            McpServerConfig::Stdio {
                command: "linear-mcp".to_string(),
                args: None,
                cwd: None,
                env: None,
                enabled: None,
                enabled_tools: None,
                disabled_tools: None,
                startup_timeout_ms: None,
                call_timeout_ms: None,
            },
        );
        let credentials = credentials_with(&[
            ("alpha", bound_grant("alpha")),
            ("alpha-2", bound_grant("alpha-2")),
        ]);
        let view_inputs = inputs(&services, Some(&user_servers), &credentials, &records);
        let views = build_connection_views(
            &view_inputs,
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
        assert_eq!(
            ids,
            vec!["alpha", "alpha-2", "linear", "local-tool", "session-tool"]
        );
        let alpha = &views[0];
        assert_eq!(alpha.status, McpConnectionStatus::Connected);
        assert_eq!(alpha.transport, "http");
        assert_eq!(alpha.source, ViewSource::Catalog);
        assert_eq!(alpha.service_id.as_deref(), Some("alpha"));
        // The per-account row carries the account-suffixed label.
        let alpha_two = &views[1];
        assert_eq!(alpha_two.label, "alpha (alpha-2)");
        assert_eq!(alpha_two.status, McpConnectionStatus::Connected);
        // The shared id: one row, the user server's.
        let shared: Vec<_> = views
            .iter()
            .filter(|v| v.connection_id == "linear")
            .collect();
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].source, ViewSource::User);
        assert_eq!(shared[0].transport, "stdio");
        // The user stdio server reports connected with its transport.
        let local = views
            .iter()
            .find(|v| v.connection_id == "local-tool")
            .unwrap();
        assert_eq!(local.status, McpConnectionStatus::Connected);
        assert_eq!(local.transport, "stdio");
        assert_eq!(local.source, ViewSource::User);
        // The ACP server joins as its own connected row.
        let acp = views
            .iter()
            .find(|v| v.connection_id == "session-tool")
            .unwrap();
        assert_eq!(acp.status, McpConnectionStatus::Connected);
        assert_eq!(acp.source, ViewSource::Acp);
    }

    /// A service with no dispatchable accounts produces NO row (TS skips the empty connectionIds path silently).
    #[test]
    fn connection_views_skip_undispatchable_services() {
        let services = vec![http_descriptor("beta")];
        let user_servers: HashMap<String, McpServerConfig> = HashMap::new();
        let records: HashMap<String, McpConnectionRecord> = HashMap::new();
        let credentials = empty_credentials();
        let view_inputs = inputs(&services, Some(&user_servers), &credentials, &records);
        assert!(build_connection_views(&view_inputs, &[]).is_empty());
    }
}
