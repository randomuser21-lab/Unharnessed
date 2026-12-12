//! ACP MCP server admission: the wire-shape validation port of the TS
//! `resolveAcpMcpServers` (modes/acp/acp-mcp.ts) plus the tool-name
//! derivation checks from `acpMcpToolNames` (core/tools/acp-mcp.ts).
//!
//! Transport-level contract: validation failures are ACP `invalid params`
//! errors with a `reason` payload; admission failures (tool-name
//! conflicts, ownership fencing) are internal errors carrying the raw
//! message, exactly like the TS in-process connection.

use std::collections::HashSet;
use std::path::Path;

use serde_json::Value;

use uh_core::mcp::{AcpMcpServerConfig, McpServerConfig};

/// Wire shape of one `session/new` `mcpServers` entry (ACP SDK
/// `McpServer` union: stdio by `command`, http by `type`).
#[derive(Debug)]
enum WireServer {
    Stdio {
        name: String,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        name: String,
        url: String,
        headers: Vec<(String, String)>,
    },
    Unsupported {
        name: String,
        kind: String,
    },
}

/// TS `acpMcpToolNames` pattern: tool names stay within providers'
/// 64-char tool-name limits (`mcp_list_tools_<name>`).
const TOOL_NAME_PATTERN_MAX: usize = 48;

/// Node `validateHeaderName`: an RFC 7230 token, as the `http` crate
/// parses it (`HeaderName::from_bytes` rejects the separators and any
/// non-token byte, and lowercases the name).
fn valid_header_name(name: &str) -> bool {
    http::header::HeaderName::from_bytes(name.as_bytes()).is_ok()
}

/// Node `validateHeaderValue`: printable + HTAB, no NUL/CR/LF, which is
/// exactly the byte range `HeaderValue::from_str` accepts.
fn valid_header_value(value: &str) -> bool {
    http::header::HeaderValue::from_str(value).is_ok()
}

/// TS `entries()` for headers: name/value pairs with duplicate detection
/// (header identity is case-insensitive) and RFC 7230 validation. Validates
/// in place: the caller already owns the pairs.
fn header_entries(server: &str, values: &[(String, String)]) -> Result<(), String> {
    let mut seen: HashSet<String> = HashSet::new();
    for (name, value) in values {
        if name.is_empty() {
            return Err(format!("MCP server {server} has an empty header name"));
        }
        if !seen.insert(name.to_lowercase()) {
            return Err(format!("MCP server {server} has duplicate header {name}"));
        }
        if !valid_header_name(name) || !valid_header_value(value) {
            return Err(format!("MCP server {server} has an invalid HTTP header"));
        }
    }
    Ok(())
}

/// TS `entries()` for environment variables: duplicate detection is exact
/// and a name cannot carry `=` or NUL.
fn env_entries(server: &str, values: &[(String, String)]) -> Result<(), String> {
    let mut seen: HashSet<String> = HashSet::new();
    for (name, value) in values {
        if name.is_empty() {
            return Err(format!("MCP server {server} has an empty environment name"));
        }
        if !seen.insert(name.clone()) {
            return Err(format!(
                "MCP server {server} has duplicate environment {name}"
            ));
        }
        if name.contains('=') || name.contains('\0') || value.contains('\0') {
            return Err(format!(
                "MCP server {server} has an invalid environment entry"
            ));
        }
    }
    Ok(())
}

/// The SDK zod entry filter (`vecSkipError(zMcpServer)`): entries that
/// do not match the `McpServer` union are silently DROPPED before the
/// handler sees them. Required fields are strict; unknown keys (including
/// `type` on stdio entries) are stripped by the schema.
///
/// The union is tried variant by variant, not dispatched on `type`: an
/// entry whose tagged variant fails validation falls through to the next
/// one, so `{ "type": "http", "command": ... }` without a `url` is a stdio
/// server. HTTP and SSE come before stdio, so an entry valid as both parses
/// as HTTP.
fn parse_wire(server: &Value) -> Option<WireServer> {
    let object = server.as_object()?;
    let name = object.get("name")?.as_str()?.to_string();
    let server_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if server_type == "http" {
        if let (Some(url), Some(headers)) = (
            object.get("url").and_then(Value::as_str),
            pair_list(object, "headers"),
        ) {
            return Some(WireServer::Http {
                name,
                url: url.to_string(),
                headers,
            });
        }
    }
    if server_type == "sse"
        && object.get("url").and_then(Value::as_str).is_some()
        && pair_list(object, "headers").is_some()
    {
        return Some(WireServer::Unsupported {
            name,
            kind: "sse".to_string(),
        });
    }
    if server_type == "acp" && object.get("serverId").and_then(Value::as_str).is_some() {
        return Some(WireServer::Unsupported {
            name,
            kind: "acp".to_string(),
        });
    }
    let command = object.get("command")?.as_str()?.to_string();
    let args = string_list(object, "args")?;
    let env = pair_list(object, "env")?;
    Some(WireServer::Stdio {
        name,
        command,
        args,
        env,
    })
}

fn string_list(object: &serde_json::Map<String, Value>, key: &str) -> Option<Vec<String>> {
    let list = object.get(key)?.as_array()?;
    list.iter()
        .map(|item| Some(item.as_str()?.to_string()))
        .collect()
}

/// z.array(zHttpHeader)/z.array(zEnvVariable): a single invalid item fails
/// the whole entry (unlike the top-level vecSkipError).
fn pair_list(object: &serde_json::Map<String, Value>, key: &str) -> Option<Vec<(String, String)>> {
    let list = object.get(key)?.as_array()?;
    list.iter()
        .map(|entry| {
            let name = entry.get("name")?.as_str()?.to_string();
            let value = entry.get("value")?.as_str()?.to_string();
            Some((name, value))
        })
        .collect()
}

/// Validate an http(s) URL without embedded credentials (TS `new URL`
/// parsing plus the protocol/username/password checks), using the WHATWG
/// parser of the `url` crate. Returns the parser's serialization (TS
/// `new URL(url).toString()`), the stored form: lowercase scheme/host, no
/// default port, resolved dot segments, encoded space.
fn validate_http_url(server: &str, raw: &str) -> Result<String, String> {
    // `Url::parse` fails on a missing or malformed scheme exactly where the
    // hand-rolled split used to return `None`.
    let invalid = || format!("MCP server {server} has an invalid HTTP URL");
    let parsed = url::Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(format!(
            "MCP server {server} must use an HTTP(S) URL without embedded credentials"
        ));
    }
    Ok(parsed.to_string())
}

/// The kernel's transport rule (`_require_secure_url` in `mcp_base.py`):
/// https anywhere, plain http only to a loopback/private host, so a bearer
/// never travels in cleartext to the public internet. The shared
/// [`McpServerConfig::parse_http_url`] is that rule (plus scheme and
/// credential checks the admission already applied).
fn require_secure_url(server: &str, url: &str) -> Result<(), String> {
    McpServerConfig::parse_http_url(url)
        .map(|_| ())
        .map_err(|_| {
            format!(
                "MCP server {server} must use an HTTPS URL (plain http is only allowed for loopback or private hosts)"
            )
        })
}

/// Resolve the wire `mcpServers` array into session server configs,
/// porting the TS validation exactly (error text included). The session
/// cwd is attached to every stdio server.
pub fn resolve_acp_mcp_servers(
    servers: &[Value],
    cwd: &Path,
) -> Result<Vec<AcpMcpServerConfig>, String> {
    let mut names: HashSet<String> = HashSet::new();
    let mut resolved = Vec::new();
    for server in servers {
        // Schema-invalid entries are dropped before validation (SDK
        // `vecSkipError`): admission never reports them.
        let Some(parsed) = parse_wire(server) else {
            continue;
        };
        let name = match &parsed {
            WireServer::Stdio { name, .. }
            | WireServer::Http { name, .. }
            | WireServer::Unsupported { name, .. } => name.clone(),
        };
        if !McpServerConfig::is_valid_server_name(&name, McpServerConfig::SERVER_NAME_MAX) {
            return Err(
                "MCP server names must start with an alphanumeric character and contain at most 64 alphanumeric, underscore, or hyphen characters"
                    .to_string(),
            );
        }
        if names.contains(&name) {
            return Err(format!("duplicate MCP server name: {name}"));
        }
        names.insert(name);
        match parsed {
            WireServer::Unsupported { name, kind } => {
                return Err(format!(
                    "MCP server {name} uses unsupported {kind} transport"
                ));
            }
            WireServer::Stdio {
                name,
                command,
                args,
                env,
            } => {
                if command.is_empty() {
                    return Err(format!("MCP server {name} has no stdio command"));
                }
                if command.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
                    return Err(format!("MCP server {name} has an invalid stdio command"));
                }
                env_entries(&name, &env)?;
                resolved.push(AcpMcpServerConfig::Stdio {
                    name,
                    command,
                    args,
                    cwd: cwd.to_str().map(str::to_string),
                    env: env.into_iter().collect(),
                });
            }
            WireServer::Http { name, url, headers } => {
                let url = validate_http_url(&name, &url)?;
                header_entries(&name, &headers)?;
                resolved.push(AcpMcpServerConfig::Http {
                    name,
                    url,
                    headers: headers.into_iter().collect(),
                });
            }
        }
    }
    Ok(resolved)
}

/// The tool names an ACP MCP server adds (TS `acpMcpToolNames`):
/// `mcp_list_tools_<name>` and `mcp_call_<name>` per server. Names that
/// pass admission but overflow the tool-name limit fail here.
pub fn acp_mcp_tool_names(servers: &[AcpMcpServerConfig]) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for server in servers {
        if !McpServerConfig::is_valid_server_name(server.name(), TOOL_NAME_PATTERN_MAX) {
            return Err(format!("Invalid ACP MCP server name: {}", server.name()));
        }
        if seen.contains(server.name()) {
            return Err(format!("Duplicate ACP MCP server: {}", server.name()));
        }
        seen.insert(server.name().to_string());
        names.push(format!("mcp_list_tools_{}", server.name()));
        names.push(format!("mcp_call_{}", server.name()));
    }
    Ok(names)
}

/// Why a session's `mcpServers` were not admitted.
///
/// The two kinds map to the two JSON-RPC errors the ACP handlers send:
/// a wire-shape rejection is `invalid params` (with a `reason` payload),
/// a registration failure is an internal error (with `details`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    /// The wire shape (or the kernel's transport policy) rejected the list.
    InvalidParams(String),
    /// The resolved servers could not be registered on the manager.
    Internal(String),
}

impl AdmissionError {
    /// The JSON-RPC error response for this failure, addressed to `id`:
    /// the caller owns the request id and never rewrites it by hand.
    #[must_use]
    pub fn into_response(self, id: &Value) -> Value {
        match self {
            AdmissionError::InvalidParams(reason) => invalid_params_reason(id, &reason),
            AdmissionError::Internal(details) => super::internal_error(id, &details),
        }
    }
}

/// Admit one session's `mcpServers` through the full TS pipeline:
/// zod entry dropping, `resolveAcpMcpServers` validation, tool-name
/// derivation, owner-scoped replace with cleanup on failure.
///
/// The typed form: the caller turns the error into its JSON-RPC response
/// with [`AdmissionError::into_response`] and the request's own id.
pub fn admit_session_servers_typed(
    servers: &[Value],
    mode: &super::AcpModeState,
) -> std::result::Result<(), AdmissionError> {
    let resolved = match resolve_acp_mcp_servers(servers, &mode.actual_cwd) {
        Ok(resolved) => resolved,
        Err(reason) => return Err(AdmissionError::InvalidParams(reason)),
    };
    // The kernel's transport policy on top of the wire shape: a server it
    // would refuse to open is refused here, not at connect time.
    for server in &resolved {
        if let AcpMcpServerConfig::Http { name, url, .. } = server {
            if let Err(reason) = require_secure_url(name, url) {
                return Err(AdmissionError::InvalidParams(reason));
            }
        }
    }
    if let Err(details) = acp_mcp_tool_names(&resolved) {
        return Err(AdmissionError::Internal(details));
    }
    // A second admission first clears the previous session's servers, even
    // when the new list is empty.
    let previous_names = std::mem::take(&mut *mode.mcp_server_names.lock().unwrap());
    if previous_names.is_empty() && resolved.is_empty() {
        return Ok(());
    }
    // The manager guard must not cross an await: scope it tightly.
    let failure = {
        let manager = mode.mcp.lock().unwrap();
        manager
            .replace_acp_servers(&resolved, &mode.mcp_owner_id)
            .err()
            .map(|error| {
                // The daemon may have applied the configuration before its
                // acknowledgement was lost: always attempt owner-scoped
                // cleanup before rejecting admission.
                if manager.can_release_acp_servers(&mode.mcp_owner_id) {
                    let _ = manager.replace_acp_servers(&[], &mode.mcp_owner_id);
                }
                error.to_string()
            })
    };
    if let Some(failure) = failure {
        return Err(AdmissionError::Internal(failure));
    }
    if !resolved.is_empty() {
        *mode.mcp_server_names.lock().unwrap() = resolved
            .iter()
            .map(AcpMcpServerConfig::name)
            .map(str::to_string)
            .collect();
    }
    Ok(())
}

/// The `Value`-returning admission the current `handler.rs` calls: it has no
/// typed error yet, so the response is built with a null id (handler.rs
/// rewrites it). Kept as a thin wrapper until that caller switches to
/// [`admit_session_servers_typed`] + [`AdmissionError::into_response`].
pub fn admit_session_servers(
    servers: &[Value],
    mode: &super::AcpModeState,
) -> std::result::Result<(), Value> {
    admit_session_servers_typed(servers, mode).map_err(|error| error.into_response(&Value::Null))
}

/// Release the admitted servers on `session/close` or a failed admission
/// tail (TS `clearAcpMcpServers`): owner-fenced replace-with-empty. Sync so
/// the drop guard below can run it.
pub fn release_session_servers(mode: &super::AcpModeState) {
    let names = std::mem::take(&mut *mode.mcp_server_names.lock().unwrap());
    if names.is_empty() {
        return;
    }
    let manager = mode.mcp.lock().unwrap();
    if manager.can_release_acp_servers(&mode.mcp_owner_id) {
        let _ = manager.replace_acp_servers(&[], &mode.mcp_owner_id);
    }
}

/// Releases the session's admitted servers when it drops, unless the session
/// was admitted ([`Self::disarm`]): every failing or cancelled exit past
/// admission releases them, not just the ones an explicit call covers.
pub struct SessionServersGuard<'a> {
    mode: &'a super::AcpModeState,
    armed: bool,
}

impl<'a> SessionServersGuard<'a> {
    pub fn new(mode: &'a super::AcpModeState) -> Self {
        Self { mode, armed: true }
    }

    /// The session owns the servers now: keep them past this guard.
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for SessionServersGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            release_session_servers(self.mode);
        }
    }
}

/// The JSON-RPC `-32602` reply the ACP handlers share for a params detail:
/// the detail rides under `data.details`.
pub(super) fn invalid_params(id: &Value, details: &str) -> Value {
    super::jsonrpc::error_response(
        id,
        super::jsonrpc::INVALID_PARAMS,
        "Invalid params",
        Some(&serde_json::json!({ "details": details })),
    )
}

/// One non-empty string `params` field, else the `-32602` detail naming it.
pub(super) fn string_param(params: &Value, name: &str) -> Result<String, String> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{name} must be a non-empty string"))
}

pub(super) fn invalid_params_reason(id: &Value, reason: &str) -> Value {
    super::jsonrpc::error_response(
        id,
        super::jsonrpc::INVALID_PARAMS,
        "Invalid params",
        Some(&serde_json::json!({ "reason": reason })),
    )
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)] // the faux-provider lock serializes whole async tests
mod tests {
    use super::*;
    use serde_json::json;

    fn stdio(name: &str) -> Value {
        json!({ "name": name, "type": "stdio", "command": "cat", "args": [], "env": [] })
    }

    fn http(name: &str, url: &str, headers: &Value) -> Value {
        json!({ "name": name, "type": "http", "url": url, "headers": headers })
    }

    #[test]
    fn admits_stdio_with_cwd_and_env() {
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "demo", "type": "stdio", "command": "cat", "args": ["-u"], "env": [{"name": "A", "value": "1"}] })],
            Path::new("/tmp/session"),
        )
        .unwrap();
        assert_eq!(servers.len(), 1);
        let AcpMcpServerConfig::Stdio {
            name,
            command,
            args,
            cwd,
            env,
        } = &servers[0]
        else {
            panic!("expected stdio config");
        };
        assert_eq!(name, "demo");
        assert_eq!(command, "cat");
        assert_eq!(args, &["-u".to_string()]);
        assert_eq!(cwd.as_deref(), Some("/tmp/session"));
        assert_eq!(env.get("A").map(String::as_str), Some("1"));
    }

    #[test]
    fn drops_schema_invalid_entries_like_the_sdk() {
        // Missing required env (SDK z.array(zEnvVariable)): entry dropped,
        // admission succeeds with an empty list — the live TS behavior.
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "-bad", "type": "stdio", "command": "cat", "args": [] })],
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(servers.len(), 0);
        // An invalid env item fails the whole entry.
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "b", "type": "stdio", "command": "cat", "args": [], "env": [{"name": 1, "value": "x"}] })],
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(servers.len(), 0);
        // http without headers: dropped.
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "c", "type": "http", "url": "https://user:pw@x.invalid" })],
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(servers.len(), 0);
        // http with command/args/env still parses as http (union order).
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "h2", "type": "http", "url": "https://x.invalid", "headers": [], "command": "cat", "args": [], "env": [] })],
            Path::new("/tmp"),
        )
        .unwrap();
        assert!(matches!(
            servers.first(),
            Some(AcpMcpServerConfig::Http { .. })
        ));
    }

    #[test]
    fn admission_errors_build_the_response_for_the_callers_id() {
        let id = json!(7);
        let response = AdmissionError::InvalidParams("bad shape".into()).into_response(&id);
        assert_eq!(response["id"], id);
        assert_eq!(
            response["error"]["code"],
            super::super::jsonrpc::INVALID_PARAMS
        );
        assert_eq!(response["error"]["data"]["reason"], "bad shape");
        let response = AdmissionError::Internal("boom".into()).into_response(&id);
        assert_eq!(response["id"], id);
        assert_eq!(
            response["error"]["code"],
            super::super::jsonrpc::INTERNAL_ERROR
        );
        assert_eq!(response["error"]["data"]["details"], "boom");
    }

    #[test]
    fn union_falls_through_to_stdio_when_the_tagged_variant_is_invalid() {
        // `type: "http"` without a url does not validate as http; the union
        // then tries stdio, which command/args/env satisfy.
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "fallback", "type": "http", "command": "cat", "args": [], "env": [] })],
            Path::new("/tmp"),
        )
        .unwrap();
        assert!(matches!(
            servers.first(),
            Some(AcpMcpServerConfig::Stdio { .. })
        ));
        // An entry that validates as no variant is still dropped, not an error.
        let servers = resolve_acp_mcp_servers(
            &[json!({ "name": "neither", "type": "http", "headers": [] })],
            Path::new("/tmp"),
        )
        .unwrap();
        assert_eq!(servers, Vec::<AcpMcpServerConfig>::new());
    }

    #[test]
    fn rejects_invalid_names_and_duplicates() {
        let err = resolve_acp_mcp_servers(&[stdio("-bad")], Path::new("/tmp")).unwrap_err();
        assert!(err.contains("must start with an alphanumeric"));
        let err = resolve_acp_mcp_servers(
            &[stdio("dup"), http("dup", "https://x.invalid", &json!([]))],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "duplicate MCP server name: dup");
    }

    #[test]
    fn rejects_stdio_shape_problems() {
        let err = resolve_acp_mcp_servers(
            &[json!({ "name": "n", "type": "stdio", "command": "", "args": [], "env": [] })],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server n has no stdio command");
        let err = resolve_acp_mcp_servers(
            &[json!({ "name": "n", "type": "stdio", "command": "cat\u{0}", "args": [], "env": [] })],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server n has an invalid stdio command");
    }

    #[test]
    fn rejects_environment_shape_problems() {
        let entry = |env: Value| json!({ "name": "e", "type": "stdio", "command": "cat", "args": [], "env": env });
        let err = resolve_acp_mcp_servers(
            &[entry(json!([{"name": "", "value": "1"}]))],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server e has an empty environment name");
        let err = resolve_acp_mcp_servers(
            &[entry(
                json!([{"name": "A", "value": "1"}, {"name": "A", "value": "2"}]),
            )],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server e has duplicate environment A");
        let err = resolve_acp_mcp_servers(
            &[entry(json!([{"name": "A=B", "value": "1"}]))],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server e has an invalid environment entry");
    }

    #[test]
    fn rejects_http_shape_problems() {
        let err = resolve_acp_mcp_servers(
            &[json!({ "name": "s", "type": "sse", "url": "https://x.invalid", "headers": [] })],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server s uses unsupported sse transport");
        let err = resolve_acp_mcp_servers(
            &[json!({ "name": "a2", "type": "acp", "serverId": "x" })],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server a2 uses unsupported acp transport");
        let err = resolve_acp_mcp_servers(
            &[http("c", "https://user:pw@x.invalid", &json!([]))],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "MCP server c must use an HTTP(S) URL without embedded credentials"
        );
        let err = resolve_acp_mcp_servers(&[http("h", "not a url", &json!([]))], Path::new("/tmp"))
            .unwrap_err();
        assert_eq!(err, "MCP server h has an invalid HTTP URL");
    }

    #[test]
    fn http_urls_are_stored_in_whatwg_form() {
        // The CLI stores `new URL(url).toString()`; admission must agree,
        // not just lowercase the scheme.
        let only = |raw: &str| {
            resolve_acp_mcp_servers(&[http("u", raw, &json!([]))], Path::new("/tmp"))
                .unwrap()
                .remove(0)
        };
        let AcpMcpServerConfig::Http { url, .. } = only("HTTP://Example.COM:80/a/../MCP") else {
            panic!("expected http config");
        };
        assert_eq!(url, "http://example.com/MCP");
        let AcpMcpServerConfig::Http { url, .. } = only("http://localhost:8080") else {
            panic!("expected http config");
        };
        assert_eq!(url, "http://localhost:8080/");
    }

    #[test]
    fn header_identity_is_case_insensitive() {
        let err = resolve_acp_mcp_servers(
            &[http(
                "hdr",
                "https://x.invalid",
                &json!([{"name": "X-A", "value": "1"}, {"name": "x-a", "value": "2"}]),
            )],
            Path::new("/tmp"),
        )
        .unwrap_err();
        assert_eq!(err, "MCP server hdr has duplicate header x-a");
    }

    #[test]
    fn tool_names_follow_the_tighter_limit() {
        let long = "a".repeat(51);
        let servers = resolve_acp_mcp_servers(&[stdio(&long)], Path::new("/tmp")).unwrap();
        let err = acp_mcp_tool_names(&servers).unwrap_err();
        assert_eq!(err, format!("Invalid ACP MCP server name: {long}"));
        let servers = resolve_acp_mcp_servers(&[stdio("demo")], Path::new("/tmp")).unwrap();
        assert_eq!(
            acp_mcp_tool_names(&servers).unwrap(),
            vec![
                "mcp_list_tools_demo".to_string(),
                "mcp_call_demo".to_string()
            ]
        );
    }

    /// The kernel puts a bearer on the wire only over https, or over plain
    /// http to a loopback/private host; admission applies the same rule.
    #[test]
    fn http_is_admitted_only_to_local_networks() {
        for url in [
            "https://mcp.example/x",
            "http://localhost:8080/mcp",
            "http://127.0.0.1/x",
            "http://127.0.0.2/x",
            "http://10.0.0.5/x",
            "http://192.168.1.2/x",
            "http://[::1]:9/x",
        ] {
            require_secure_url("s", url).unwrap_or_else(|err| panic!("{url}: {err}"));
        }
        for url in [
            "http://mcp.example/x",
            "http://8.8.8.8/x",
            "http://localhost.example.com/x",
        ] {
            let err = require_secure_url("s", url).unwrap_err();
            assert!(err.contains("must use an HTTPS URL"), "{url}: {err}");
        }
    }

    /// Admission registers the servers on the connection's manager and a
    /// release clears them: the property the E2E close test only assumed.
    #[tokio::test]
    async fn admission_registers_servers_and_release_clears_them() {
        let _faux = crate::FAUX_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bed = super::super::test_bed::AcpBed::new(
            json!({ "responses": [{ "text": "unused" }] }),
            1,
            10,
            super::super::test_bed::BedPersistence::None,
        )
        .await;
        let mode = bed.mode();
        let server =
            json!({ "name": "capture", "type": "stdio", "command": "cat", "args": [], "env": [] });
        admit_session_servers(&[server], mode).unwrap();
        assert_eq!(mode.mcp.lock().unwrap().get_acp_servers().len(), 1);
        assert_eq!(
            mode.mcp_server_names.lock().unwrap().as_slice(),
            ["capture".to_string()]
        );
        release_session_servers(mode);
        assert_eq!(
            mode.mcp.lock().unwrap().get_acp_servers(),
            Vec::<AcpMcpServerConfig>::new()
        );
        assert_eq!(*mode.mcp_server_names.lock().unwrap(), Vec::<String>::new());
    }
}
