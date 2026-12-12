//! Wire shapes of the MCP settings surface: the user-declared
//! `mcpServers` entries, the stdio env reference, and the ACP session
//! server configs an ACP client hands the host.
//!
//! Port of the TS `core/mcp/mcp-types.ts` / `acp-mcp-types.ts` shapes.

use std::collections::HashMap;
use std::net::IpAddr;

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
        /// Env var holding a static bearer token.
        #[serde(
            rename = "bearerTokenEnvVar",
            default,
            skip_serializing_if = "Option::is_none"
        )]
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
        #[serde(
            rename = "enabledTools",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        enabled_tools: Option<Vec<String>>,
        #[serde(
            rename = "disabledTools",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        disabled_tools: Option<Vec<String>>,
        #[serde(
            rename = "startupTimeoutMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        startup_timeout_ms: Option<u64>,
        #[serde(
            rename = "callTimeoutMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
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
        #[serde(
            rename = "enabledTools",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        enabled_tools: Option<Vec<String>>,
        #[serde(
            rename = "disabledTools",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        disabled_tools: Option<Vec<String>>,
        #[serde(
            rename = "startupTimeoutMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        startup_timeout_ms: Option<u64>,
        #[serde(
            rename = "callTimeoutMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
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

    pub(crate) fn is_enabled(&self) -> bool {
        match self {
            McpServerConfig::Http { enabled, .. } | McpServerConfig::Stdio { enabled, .. } => {
                *enabled != Some(false)
            }
        }
    }

    /// The server-name shape the settings surface accepts: 1-64 ASCII
    /// letters, digits, underscores or hyphens, starting with a letter or a
    /// digit.
    #[must_use]
    pub fn is_valid_server_name(name: &str) -> bool {
        let mut chars = name.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphanumeric() => {}
            _ => return false,
        }
        name.len() <= 64 && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    /// Whether a bearer may travel in cleartext to `host`, mirroring the
    /// kernel's `_allows_plaintext_http` in `rlm/mcp_base.py`: the loopback
    /// names, and literal loopback/private/link-local addresses, are local
    /// destinations; any other hostname stays https-only.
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
                address.is_loopback() || address.is_private() || address.is_link_local()
            }
            Ok(IpAddr::V6(address)) => {
                address.is_loopback()
                    || address.is_unspecified()
                    || address.is_unique_local()
                    || address.is_unicast_link_local()
            }
            Err(_) => false,
        }
    }

    /// The shape checks every reader of a server entry shares: a valid
    /// server name, a non-empty endpoint, non-empty environment references,
    /// and timeouts within their bounds. The messages name fields only,
    /// never values, since they reach logs and terminals.
    ///
    /// # Errors
    ///
    /// Returns the first violated shape rule, as a message naming the
    /// field (never its value).
    pub fn validate(&self, name: &str) -> Result<(), String> {
        if !Self::is_valid_server_name(name) {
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
        cwd: String,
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

    // How validate can fail: a bad server name, an empty endpoint, an empty
    // bearer env var, an empty env reference, a zero or over-cap timeout.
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
        ] {
            assert!(McpServerConfig::allows_plaintext_http(host), "{host}");
        }
        for host in [
            "",
            "example.com",
            "foo.localhost",
            "8.8.8.8",
            "2001:4860:4860::8888",
        ] {
            assert!(!McpServerConfig::allows_plaintext_http(host), "{host}");
        }
    }
}
