//! Credential-key derivation over resolved service descriptors.
//!
//! The former helpers in this module — OAuth grant/static-token
//! usability, fresh-login eligibility, endpoint pinning from bound
//! credentials, and the paste-token credential collection — were
//! removed with the `AuthCredential::Oauth` / `McpStaticToken` shapes
//! and the MCP OAuth login flow. Services that require an auth
//! credential are simply not configurable until the MCP surface is
//! reworked; endpoint pinning now comes from the connection record
//! alone (see `manager_catalog`).

/// The `mcp:<connectionId>` credential key.
pub fn mcp_credential_key(connection_id: &str) -> String {
    format!("mcp:{connection_id}")
}
