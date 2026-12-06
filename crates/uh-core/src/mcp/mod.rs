//! Host side of MCP integrations. The protocol itself runs Python-side in the
//! kernel; the host only gates integration skills by auth and serves `mcp.*`
//! host requests. Port of core/mcp/mcp-manager.ts plus the TS MCP catalog
//! (the OAuth flow lives in the `oauth*` submodules).
//!
//! This module is a public facade: the catalog schema, the connection
//! status views and the OAuth callback types are part of the host-facing
//! surface (the CLI/daemon layers and the `/mcp` picker consume them), not
//! crate-internal helpers. Only the modules that are not re-exported stay
//! private.
//!
//! Layout: the settings wire shapes are in [`config`], the manager in
//! [`manager`] (its `mcp.*` host-request handlers in [`manager::host_requests`],
//! its ACP session-server fence in [`manager::acp`]), and the catalog-driven
//! resolution and install flows in [`manager_catalog`].

pub(crate) mod catalog;
mod catalog_plugin_views;
mod catalog_schema;
mod catalog_status_views;
mod catalog_views;
mod config;
mod connection_store;
mod fetch_lane;
mod local_catalog;
mod login;
pub(crate) mod manager;
mod manager_catalog;
mod oauth;
mod oauth_callback;
mod oauth_discovery;
mod oauth_http;
mod probe;
mod remote_source;
mod service_catalog;
mod url_checks;

pub use catalog_plugin_views::ViewSource;
pub use catalog_views::{mcp_credential_field_prompt_label, mcp_paste_credential};
pub use config::{AcpMcpServerConfig, EnvRef, McpServerConfig};
pub use fetch_lane::refresh_plugins_catalog_for;
pub(crate) use manager::ResolvedIntegration;
pub use manager::{BeginLoginFn, BeginLoginFuture, McpManager, McpManagerOptions};
pub use manager_catalog::{install_static_token, remove_mcp_connection};
pub use oauth::{mcp_login, McpLoginUi};
pub use oauth_http::{OAuthHttp, OAuthHttpRequest, OAuthHttpResponse, ReqwestOAuthHttp};
pub use probe::PROBE_ERROR_UNAUTHORIZED;

/// Wall-clock milliseconds since the Unix epoch, saturating to `0` on an
/// unreadable clock (the shared `now_ms` shape).
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

fn uses_oauth(config: &McpServerConfig) -> bool {
    matches!(
        config,
        McpServerConfig::Http {
            oauth: Some(true),
            ..
        }
    )
}
