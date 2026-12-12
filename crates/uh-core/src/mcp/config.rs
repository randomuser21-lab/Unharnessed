//! Wire shapes of the MCP settings surface: the user-declared
//! `mcpServers` entries, the stdio env reference, and the ACP session
//! server configs an ACP client hands the host.
//!
//! Port of the TS `core/mcp/mcp-types.ts` / `acp-mcp-types.ts` shapes.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

/// The longest timeout a server entry may declare: five minutes.
const MAX_TIMEOUT_MS: u64 = 300_000;

/// A user-declared MCP server config (the `mcpServers` setting).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum McpServerConfig {
    #[serde(rename_all = "camelCase")]
    Http {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headers: Option<HashMap<String, String>>,
        /// Env var holding a static bearer token. An empty value is rejected
        /// by [`McpServerConfig::validate`] and means absent everywhere: no
        /// bearer, not authenticated.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer_token_env_var: Option<String>,
        /// Legacy marker that this server expects a bound stored
        /// credential. No login flow exists (MCP OAuth was removed);
        /// `true` makes the auth gate fail closed without a bearer env
        /// var, and the kernel/python side reads a bound `mcp:<server>`
        /// credential for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        oauth: Option<bool>,
        /// Force-disable even when credentials exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        startup_timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_timeout_ms: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Environment variables resolved from the kernel environment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<HashMap<String, EnvRef>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disabled_tools: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        startup_timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_timeout_ms: Option<u64>,
    },
}

impl McpServerConfig {
    /// Decode the `mcpServers` container one entry at a time: a malformed
    /// entry is dropped instead of hiding its siblings. The warning names
    /// the server and a fixed reason only - the serde message quotes the
    /// offending value, which may be a credential, and this line reaches
    /// logs and terminals.
    #[must_use]
    pub fn parse_server_entries(
        entries: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Vec<(String, McpServerConfig)> {
        let Some(entries) = entries else {
            return Vec::new();
        };
        entries
            .iter()
            .filter_map(|(server, config)| {
                if let Ok(parsed) = serde_json::from_value(config.clone()) {
                    return Some((server.clone(), parsed));
                }
                tracing::warn!(
                    event = "mcp_error",
                    server = %server,
                    reason = "invalid config",
                    "ignoring invalid MCP server config"
                );
                None
            })
            .collect()
    }

    /// Parse and validate an HTTP(S) MCP endpoint: an absolute http(s) URL
    /// with no embedded credentials, and - for plain http - a loopback or
    /// private host (the kernel's cleartext rule). Returns the WHATWG
    /// normalization of the URL, i.e. the form stored in settings.
    ///
    /// # Errors
    ///
    /// Returns a message naming the violated rule, never the raw URL (it
    /// may carry embedded credentials).
    pub fn parse_http_url(raw: &str) -> Result<url::Url, String> {
        let parsed = url::Url::parse(raw).map_err(|_| "Invalid MCP URL".to_string())?;
        if !matches!(parsed.scheme(), "http" | "https")
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err("MCP URL must be an http(s) URL without embedded credentials.".to_string());
        }
        if parsed.scheme() == "http"
            && !Self::allows_plaintext_http(parsed.host_str().unwrap_or_default())
        {
            return Err(
                "MCP endpoint requires https:// (plain http is only allowed for loopback or private hosts)."
                    .to_string(),
            );
        }
        Ok(parsed)
    }

    #[must_use]
    pub fn server_type(&self) -> &'static str {
        match self {
            McpServerConfig::Http { .. } => "http",
            McpServerConfig::Stdio { .. } => "stdio",
        }
    }

    #[must_use]
    pub(crate) fn is_enabled(&self) -> bool {
        match self {
            McpServerConfig::Http { enabled, .. } | McpServerConfig::Stdio { enabled, .. } => {
                *enabled != Some(false)
            }
        }
    }

    /// The longest server name the settings surface and ACP admission
    /// accept (the tool-name derivation has its own, tighter limit).
    pub const SERVER_NAME_MAX: usize = 64;

    /// The server-name shape every reader accepts: 1 to `max` ASCII
    /// letters, digits, underscores or hyphens, starting with a letter or a
    /// digit.
    #[must_use]
    pub fn is_valid_server_name(name: &str, max: usize) -> bool {
        let mut chars = name.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphanumeric() => {}
            _ => return false,
        }
        name.len() <= max && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    /// Whether a bearer may travel in cleartext to `host`, mirroring the
    /// kernel's `_allows_plaintext_http` in `rlm/mcp_base.py`: the loopback
    /// names, and literal loopback/private/link-local addresses, are local
    /// destinations; any other hostname stays https-only.
    ///
    /// The address classes are `CPython`'s `ipaddress` predicates, not the
    /// narrower std ones (`Ipv4Addr::is_private` is RFC1918 only): the
    /// kernel decides with the Python it ships, so this mirror tracks that
    /// interpreter's tables.
    #[must_use]
    pub fn allows_plaintext_http(host: &str) -> bool {
        // The URL parser keeps an IPv6 literal's brackets; the kernel's
        // `urlsplit().hostname` does not.
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") {
            return true;
        }
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(address)) => {
                address.is_loopback() || python_private_v4(address) || address.is_link_local()
            }
            Ok(IpAddr::V6(address)) => {
                // `ipaddress` decides an IPv4-mapped address with the
                // semantics of the IPv4 address underneath it.
                if let Some(mapped) = address.to_ipv4_mapped() {
                    return mapped.is_loopback()
                        || python_private_v4(mapped)
                        || mapped.is_link_local();
                }
                address.is_loopback()
                    || python_private_v6(address)
                    || address.is_unicast_link_local()
            }
            Err(_) => false,
        }
    }

    /// The shape checks every reader of a server entry shares: a valid
    /// server name, a non-empty and valid http(s) endpoint, non-empty
    /// environment references, and timeouts within their bounds. The messages
    /// name fields only, never values, since they reach logs and terminals.
    ///
    /// # Errors
    ///
    /// Returns the first violated shape rule, as a message naming the
    /// field (never its value).
    pub fn validate(&self, name: &str) -> Result<(), String> {
        if !Self::is_valid_server_name(name, Self::SERVER_NAME_MAX) {
            return Err("invalid server name".to_string());
        }
        let (startup_timeout_ms, call_timeout_ms) = match self {
            McpServerConfig::Http {
                url,
                bearer_token_env_var,
                startup_timeout_ms,
                call_timeout_ms,
                ..
            } => {
                if url.trim().is_empty() {
                    return Err("the URL is empty".to_string());
                }
                Self::parse_http_url(url)?;
                if bearer_token_env_var
                    .as_deref()
                    .is_some_and(|value| value.trim().is_empty())
                {
                    return Err("bearerTokenEnvVar is empty".to_string());
                }
                (startup_timeout_ms, call_timeout_ms)
            }
            McpServerConfig::Stdio {
                command,
                env,
                startup_timeout_ms,
                call_timeout_ms,
                ..
            } => {
                if command.trim().is_empty() {
                    return Err("the command is empty".to_string());
                }
                for (child, source) in env.iter().flatten() {
                    if child.trim().is_empty() || source.env.trim().is_empty() {
                        return Err("an environment variable reference is empty".to_string());
                    }
                }
                (startup_timeout_ms, call_timeout_ms)
            }
        };
        for (field, timeout) in [
            ("startupTimeoutMs", startup_timeout_ms),
            ("callTimeoutMs", call_timeout_ms),
        ] {
            if let Some(timeout) = timeout {
                if *timeout == 0 || *timeout > MAX_TIMEOUT_MS {
                    return Err(format!(
                        "{field} must be between 1 and {MAX_TIMEOUT_MS} milliseconds"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// `CPython`'s `ipaddress` IPv4 `_private_networks`, exactly as the kernel
/// venv's interpreter lists them (not RFC1918: documentation, benchmarking
/// and reserved ranges are private there too).
const PYTHON_V4_PRIVATE: &[(Ipv4Addr, u32)] = &[
    (Ipv4Addr::UNSPECIFIED, 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 0, 170), 31),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::BROADCAST, 32),
];

/// The IPv4 addresses `ipaddress` carves out of the table above.
const PYTHON_V4_PRIVATE_EXCEPTIONS: &[(Ipv4Addr, u32)] = &[
    (Ipv4Addr::new(192, 0, 0, 9), 32),
    (Ipv4Addr::new(192, 0, 0, 10), 32),
];

/// `CPython`'s `ipaddress` IPv6 `_private_networks` for the kernel venv's
/// interpreter.
const PYTHON_V6_PRIVATE: &[(Ipv6Addr, u32)] = &[
    (Ipv6Addr::LOCALHOST, 128),
    (Ipv6Addr::UNSPECIFIED, 128),
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
];

/// The IPv6 addresses `ipaddress` carves out of the table above.
const PYTHON_V6_PRIVATE_EXCEPTIONS: &[(Ipv6Addr, u32)] = &[
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1), 128),
    (Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2), 128),
    (Ipv6Addr::new(0x2001, 3, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2001, 4, 0x112, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x2001, 0x20, 0, 0, 0, 0, 0, 0), 28),
    (Ipv6Addr::new(0x2001, 0x30, 0, 0, 0, 0, 0, 0), 28),
];

fn v4_in(address: Ipv4Addr, networks: &[(Ipv4Addr, u32)]) -> bool {
    networks.iter().any(|(network, prefix)| {
        let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or_default();
        (u32::from(address) & mask) == (u32::from(*network) & mask)
    })
}

fn v6_in(address: Ipv6Addr, networks: &[(Ipv6Addr, u32)]) -> bool {
    networks.iter().any(|(network, prefix)| {
        let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or_default();
        (u128::from(address) & mask) == (u128::from(*network) & mask)
    })
}

/// `ipaddress.ip_address(ip).is_private` for an IPv4 address.
fn python_private_v4(address: Ipv4Addr) -> bool {
    v4_in(address, PYTHON_V4_PRIVATE) && !v4_in(address, PYTHON_V4_PRIVATE_EXCEPTIONS)
}

/// `ipaddress.ip_address(ip).is_private` for a non-mapped IPv6 address.
fn python_private_v6(address: Ipv6Addr) -> bool {
    v6_in(address, PYTHON_V6_PRIVATE) && !v6_in(address, PYTHON_V6_PRIVATE_EXCEPTIONS)
}

/// `{ "env": "<name>" }` stdio env reference: the kernel environment
/// variable the child's value is resolved from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvRef {
    pub env: String,
}

/// Session-scoped server supplied by the active ACP client. This is the
/// TS `AcpMcpServerConfig` wire shape (core/mcp/acp-mcp-types.ts): literal
/// environment values and headers, no settings-only fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AcpMcpServerConfig {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        /// The session cwd, when it is valid UTF-8: a non-UTF-8 path is left
        /// out and the kernel child inherits the kernel's own cwd. `None`
        /// stays off the wire (the kernel reads a missing cwd as inherit).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
    },
}

impl AcpMcpServerConfig {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            AcpMcpServerConfig::Stdio { name, .. } | AcpMcpServerConfig::Http { name, .. } => name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(value: serde_json::Value) -> McpServerConfig {
        serde_json::from_value(value).unwrap()
    }

    // How validate can fail: a bad server name, an empty endpoint, a
    // non-http(s) endpoint, a cleartext non-local endpoint, embedded URL
    // credentials, an empty bearer env var, an empty env reference, a zero or
    // over-cap timeout.
    #[test]
    fn validate_covers_the_entry_shape() {
        let http = |extra: serde_json::Value| {
            let mut value = serde_json::json!({"type": "http", "url": "https://example.com/mcp"});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parsed(value)
        };
        assert_eq!(http(serde_json::json!({})).validate("docs"), Ok(()));
        for name in ["", "-docs", "a b", "a".repeat(65).as_str()] {
            assert!(
                http(serde_json::json!({})).validate(name).is_err(),
                "{name}"
            );
        }
        assert!(http(serde_json::json!({"url": " "}))
            .validate("docs")
            .is_err());
        for url in [
            "notaurl",
            "ftp://example.com/mcp",
            "https://user:pass@example.com/mcp",
            "http://example.com/mcp",
        ] {
            assert!(
                http(serde_json::json!({"url": url}))
                    .validate("docs")
                    .is_err(),
                "{url}"
            );
        }
        assert!(
            http(serde_json::json!({"url": "http://localhost:8080/mcp"}))
                .validate("docs")
                .is_ok()
        );
        assert!(http(serde_json::json!({"bearerTokenEnvVar": ""}))
            .validate("docs")
            .is_err());
        assert!(http(serde_json::json!({"bearerTokenEnvVar": "TOKEN"}))
            .validate("docs")
            .is_ok());
        assert!(http(serde_json::json!({"startupTimeoutMs": 0}))
            .validate("docs")
            .is_err());
        assert!(http(serde_json::json!({"startupTimeoutMs": 300_001}))
            .validate("docs")
            .is_err());
        assert!(
            http(serde_json::json!({"startupTimeoutMs": 300_000, "callTimeoutMs": 1}))
                .validate("docs")
                .is_ok()
        );

        let stdio = |extra: serde_json::Value| {
            let mut value = serde_json::json!({"type": "stdio", "command": "npx"});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            parsed(value)
        };
        assert_eq!(stdio(serde_json::json!({})).validate("fs"), Ok(()));
        assert!(stdio(serde_json::json!({"command": " "}))
            .validate("fs")
            .is_err());
        assert!(
            stdio(serde_json::json!({"env": {"TOKEN": {"env": "API_TOKEN"}}}))
                .validate("fs")
                .is_ok()
        );
        assert!(stdio(serde_json::json!({"env": {"TOKEN": {"env": ""}}}))
            .validate("fs")
            .is_err());
        // A reference without its source name is not a valid wire shape.
        assert!(serde_json::from_value::<McpServerConfig>(
            serde_json::json!({"type": "stdio", "command": "npx", "env": {"TOKEN": {}}})
        )
        .is_err());
    }

    // How parse_server_entries can fail: one malformed entry hides its
    // siblings, or an absent container is not an empty one.
    #[test]
    fn server_entries_are_parsed_one_by_one() {
        let entries = serde_json::json!({
            "valid": {"type": "http", "url": "https://e.example/mcp"},
            "invalid": {"type": "http"},
            "also-valid": {"type": "stdio", "command": "npx"}
        });
        let mut names: Vec<String> = McpServerConfig::parse_server_entries(entries.as_object())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        assert_eq!(names, ["also-valid", "valid"]);
        assert_eq!(McpServerConfig::parse_server_entries(None), Vec::new());
    }

    // How the cleartext rule can fail: a loopback name (or not, a suffix
    // is not a loopback name), a literal address's class, a hostname that
    // is not an address.
    //
    // The discriminating addresses below were checked against the kernel
    // venv's Python `_require_secure_url` as the oracle: the kernel's
    // `ipaddress` treats documentation, benchmarking and reserved ranges as
    // private, so they are cleartext destinations, while an IPv4-compatible
    // (not -mapped) IPv6 address is not.
    #[test]
    fn plaintext_http_is_only_for_local_destinations() {
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "::1",
            "[::1]",
            "127.1.2.3",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.1.1",
            "::",
            "fd00::1",
            "fe80::1",
            // Accepted by `ipaddress.is_private`, refused by std's
            // RFC1918-only `Ipv4Addr::is_private`.
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
            "[::ffff:10.0.0.1]",
            "2001:db8::1",
        ] {
            assert!(McpServerConfig::allows_plaintext_http(host), "{host}");
        }
        for host in [
            "",
            "example.com",
            "foo.localhost",
            "8.8.8.8",
            "2001:4860:4860::8888",
            // IPv4-compatible, not IPv4-mapped: `Ipv6Addr::to_ipv4` would
            // read it as 10.0.0.1, the kernel does not.
            "[::10.0.0.1]",
            "::ffff:8.8.8.8",
            // A `_private_networks_exceptions` entry.
            "192.0.0.9",
            // CGNAT is neither private nor global in `ipaddress`.
            "100.64.0.1",
        ] {
            assert!(!McpServerConfig::allows_plaintext_http(host), "{host}");
        }
    }
}
