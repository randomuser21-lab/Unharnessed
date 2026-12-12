//! Host side of MCP integrations. The protocol itself runs Python-side in the
//! kernel; the host only gates user-declared servers by auth and serves
//! `mcp.*` host requests. (The MCP OAuth login/refresh machinery, the
//! paste-token flow and the external service catalog were removed:
//! only servers declared in the `mcpServers` setting, plus ACP
//! session servers, are dispatchable.)
//!
//! Layout: the settings wire shapes are in [`config`], the manager in
//! [`manager`] (its `mcp.*` host-request handlers in [`manager::host_requests`],
//! its ACP session-server fence in [`manager::acp`]), and the cards /
//! inventory rows for the declared servers in [`plugin_views`].

mod config;
mod connection_store;
pub(crate) mod manager;
mod plugin_views;

pub use config::{AcpMcpServerConfig, EnvRef, McpServerConfig};
pub use manager::{remove_mcp_connection, McpManager, McpManagerOptions};
pub use plugin_views::ViewSource;

fn uses_oauth(config: &McpServerConfig) -> bool {
    matches!(
        config,
        McpServerConfig::Http {
            oauth: Some(true),
            ..
        }
    )
}

/// Wall-clock milliseconds since the Unix epoch, saturating to `0` on an
/// unreadable clock (the shared `now_ms` shape). Test-only: the record
/// builders that used it were removed with the external service catalog.
#[cfg(test)]
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}
