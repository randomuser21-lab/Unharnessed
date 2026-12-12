//! Host side of MCP integrations. The protocol itself runs Python-side in the
//! kernel; the host only gates user-declared servers by auth and serves
//! `mcp.*` host requests. (The MCP OAuth login/refresh machinery, the
//! paste-token flow, the external service catalog and the connection-record
//! store were removed: only servers declared in the `mcpServers` setting,
//! plus ACP session servers, are dispatchable. An old
//! `<agent dir>/mcp-connections.json` left on disk is ignored.)
//!
//! Layout: the settings wire shapes are in [`config`], the manager in
//! [`manager`] (its `mcp.*` host-request handlers in [`manager::host_requests`],
//! its ACP session-server fence in [`manager::acp`]), and the cards /
//! inventory rows for the declared servers in [`plugin_views`].

mod config;
pub(crate) mod manager;
mod plugin_views;

pub use config::{AcpMcpServerConfig, EnvRef, McpServerConfig};
pub use manager::{McpManager, McpManagerOptions};
pub use plugin_views::McpConnectionView;

fn uses_oauth(config: &McpServerConfig) -> bool {
    matches!(
        config,
        McpServerConfig::Http {
            oauth: Some(true),
            ..
        }
    )
}
