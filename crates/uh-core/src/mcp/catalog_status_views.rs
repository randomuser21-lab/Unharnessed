//! Connection-status computation for MCP services: ONE shared state machine
//! over the credential binding and the connection record (port of the status
//! half of `packages/coding-agent/src/core/mcp/service-catalog.ts`:
//! `httpConnectionStatus`, `accountStateFor`, `accountStatesFor`).
//!
//! Token presence alone never yields "connected": without a verified
//! connection record the state stays "pending" until the probe succeeds.
//! The former OAuth-grant and pasted-static-token branches were removed
//! with their credential shapes: a service that requires an auth
//! credential now honestly reports `not_connected` (or `setup_required`
//! at the view layer) until the MCP surface is reworked.

use std::collections::HashMap;

use super::connection_store::{McpConnectionRecord, McpRecordStatus as RecordStatus};

/// Connection status vocabulary shared with the kernel host-request
/// contract. "connected" requires a verified handshake (connection record),
/// never bare token presence; "pending" means credentials exist but
/// verification has not succeeded yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectionStatus {
    Connected,
    Pending,
    NotConnected,
    SetupRequired,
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
            McpConnectionStatus::SetupRequired => "setup_required",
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
    pub record: Option<McpConnectionRecord>,
}

fn bearer_token_present(bearer_token_env_var: &str) -> bool {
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

/// Status for an HTTP connection (TS `httpConnectionStatus`, minus the
/// removed OAuth/static-token credential branches).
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
            record,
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
                    record,
                };
            }
            return HttpStatusResult {
                status: McpConnectionStatus::NotConnected,
                login_pending: false,
                setup_hint: Some(format!(
                    "Set the {env_var} environment variable to use this server."
                )),
                record,
            };
        }
        return record_driven(record);
    }
    if options.declared_no_auth {
        // No credential is needed to dispatch, but a real record still tells
        // the truth about the last handshake: an Error or Pending verification
        // must not be reported as Connected. Reuse the SAME record-driven
        // states as the credential paths; only a connection with no record at
        // all is unconditionally Connected (the kernel handshakes).
        return match record {
            Some(record) => record_driven(Some(record)),
            None => HttpStatusResult {
                status: McpConnectionStatus::Connected,
                login_pending: false,
                setup_hint: None,
                record: None,
            },
        };
    }
    HttpStatusResult {
        status: McpConnectionStatus::NotConnected,
        login_pending: false,
        setup_hint: None,
        record,
    }
}

fn record_driven(record: Option<McpConnectionRecord>) -> HttpStatusResult {
    match record.as_ref().map(|record| record.status) {
        Some(RecordStatus::Connected) => HttpStatusResult {
            status: McpConnectionStatus::Connected,
            login_pending: false,
            setup_hint: None,
            record,
        },
        Some(RecordStatus::Pending) => HttpStatusResult {
            status: McpConnectionStatus::Pending,
            login_pending: false,
            setup_hint: record.as_ref().and_then(|r| r.last_error.clone()),
            record,
        },
        Some(RecordStatus::Error) => HttpStatusResult {
            status: McpConnectionStatus::Error,
            login_pending: false,
            setup_hint: record.as_ref().and_then(|r| r.last_error.clone()),
            record,
        },
        None => HttpStatusResult {
            status: McpConnectionStatus::Pending,
            login_pending: false,
            setup_hint: Some("Bearer token present; connection verification pending.".to_string()),
            record,
        },
    }
}

/// One account's honestly-computed state (TS `McpAccountState`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpAccountState {
    pub connection_id: String,
    pub login_pending: bool,
    pub status: McpConnectionStatus,
    pub setup_hint: Option<String>,
    pub tool_count: Option<usize>,
    pub verified_at: Option<u64>,
    pub last_error: Option<String>,
}

fn account_state_for(
    connection_id: &str,
    records: &HashMap<String, McpConnectionRecord>,
) -> McpAccountState {
    let state = http_connection_status(
        &HttpStatusOptions {
            connection_id,
            bearer_token_env_var: None,
            declared_no_auth: false,
        },
        records,
    );
    McpAccountState {
        connection_id: connection_id.to_string(),
        login_pending: state.login_pending,
        status: state.status,
        setup_hint: state.setup_hint,
        tool_count: state.record.as_ref().and_then(|r| r.tool_count),
        verified_at: state.record.as_ref().and_then(|r| r.verified_at),
        last_error: state.record.as_ref().and_then(|r| r.last_error.clone()),
    }
}

/// Every account of a service (primary first), each with its computed state
/// (TS `accountStatesFor`).
pub(crate) fn account_states_for(
    service: &super::service_catalog::McpServiceDescriptor,
    records: &HashMap<String, McpConnectionRecord>,
) -> Vec<McpAccountState> {
    if service.transport.endpoint().is_none() {
        return Vec::new();
    }
    let mut ids = vec![service.service_id.clone()];
    let mut aliases: Vec<String> = records
        .values()
        .filter(|record| {
            record.service_id == service.service_id && record.connection_id != service.service_id
        })
        .map(|record| record.connection_id.clone())
        .collect();
    aliases.sort();
    ids.extend(aliases);
    ids.into_iter()
        .map(|connection_id| account_state_for(&connection_id, records))
        .filter(|account| {
            account.status != McpConnectionStatus::NotConnected
                || records.contains_key(&account.connection_id)
        })
        .collect()
}
