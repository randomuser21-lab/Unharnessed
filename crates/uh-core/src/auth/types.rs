//! Auth credential types (auth-storage.ts).

use serde::{Deserialize, Serialize};

/// A validated provider identifier. Provider IDs are non-empty strings
/// containing only ASCII alphanumerics, hyphens, and underscores.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderId(String);

impl ProviderId {
    /// Create a new ProviderId, validating the format.
    pub fn new(id: impl Into<String>) -> Result<Self, &'static str> {
        let id = id.into();
        if id.is_empty() {
            return Err("provider_id must not be empty");
        }
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':') {
            return Err("provider_id must contain only ASCII alphanumerics, hyphens, underscores, and colons");
        }
        Ok(Self(id))
    }

    /// Create a new ProviderId without validation (for internal use with known-good values).
    pub(crate) fn new_unchecked(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Get the underlying string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::borrow::Borrow<str> for ProviderId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl From<ProviderId> for String {
    fn from(id: ProviderId) -> String {
        id.0
    }
}

/// The only credential shape this build issues or accepts: an API key
/// (`openai-completions` configuration). The former `oauth` and
/// `mcp_static_token` variants were removed (MCP OAuth removed; see
/// `AuthStorageData::credential` for how legacy entries are handled).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthCredential {
    #[serde(rename = "api_key")]
    ApiKey { key: String },
}

// Manual `Debug`: the derived impl would print raw secret values
// (`key` / `bearer` / `access` / `refresh`) into logs and panics.
impl std::fmt::Debug for AuthCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthCredential::ApiKey { .. } => f
                .debug_struct("ApiKey")
                .field("key", &"[redacted]")
                .finish(),
        }
    }
}

impl AuthCredential {
    #[must_use]
    pub fn credential_type(&self) -> &'static str {
        match self {
            AuthCredential::ApiKey { .. } => "api_key",
        }
    }
}

/// In-memory credential snapshot: provider id -> credential. This is
/// no longer read from any file (the `auth.json` store is deleted);
/// entries that are not API-key credentials (legacy `oauth` /
/// `mcp_static_token` shapes from earlier builds, or otherwise
/// unrecognised) are ignored by [`AuthStorageData::credential`] with a
/// one-time-per-provider warning, and removed credential shapes are
/// never silently submitted as a credential.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct AuthStorageData(pub serde_json::Map<String, serde_json::Value>);

// Manual `Debug`: the derived impl would print the whole auth.json
// document (every stored API key) into logs and panics. Provider ids
// only — they are not secret.
impl std::fmt::Debug for AuthStorageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthStorageData")
            .field("providers", &self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl AuthStorageData {
    #[must_use]
    pub fn get(&self, provider: &str) -> Option<&serde_json::Value> {
        self.0.get(provider)
    }

    #[must_use]
    pub fn credential(&self, provider: &str) -> Option<AuthCredential> {
        let value = self.0.get(provider)?;
        if let Ok(credential) = serde_json::from_value(value.clone()) {
            return Some(credential);
        }
        // Warn once per provider per process: a legacy snapshot
        // full of removed `oauth` / `mcp_static_token` entries
        // must not spam the log on every lookup.
        static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::OnceLock::new();
        let warned = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        let first = warned
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider.to_string());
        if first {
            tracing::warn!(
                event = "auth_legacy_credential_ignored",
                provider = provider,
                "ignoring stored credential that is not an api_key (legacy oauth/mcp_static_token entries are no longer accepted)"
            );
        }
        None
    }

    pub fn insert(&mut self, provider: &str, credential: &AuthCredential) {
        if let Ok(value) = serde_json::to_value(credential) {
            self.0.insert(provider.to_string(), value);
        }
    }

    pub fn remove(&mut self, provider: &str) {
        self.0.remove(provider);
    }

    #[must_use]
    pub fn keys(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
}

/// Where a usable credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthSource {
    Stored,
    Runtime,
    // No producer: environment-variable keys were deleted with
    // the env-key resolution in uh-ai. The variant is retained only so the
    // not-yet-deleted surfaces' exhaustive matches keep compiling
    // until the merge that removes them; new code must not produce it.
    Environment,
    Fallback,
    /// Marked stale in the deleted store. No producer remains; the
    /// variant is retained only so the not-yet-deleted surfaces'
    /// exhaustive matches keep compiling until the merge.
    Stale,
}

/// Auth status without credential values.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatus {
    pub configured: bool,
    pub source: Option<AuthSource>,
    pub label: Option<String>,
}

/// A stale-marking token for one credential source value.
#[derive(Clone, PartialEq)]
pub struct AuthSourceToken {
    pub provider: ProviderId,
    pub source: AuthSource,
    pub identity_fingerprint: String,
    pub value_fingerprint: String,
}

impl std::fmt::Debug for AuthSourceToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthSourceToken")
            .field("provider", &self.provider.as_str())
            .field("source", &self.source)
            .field("identity_fingerprint", &"[redacted]")
            .field("value_fingerprint", &"[redacted]")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_wire_shapes() {
        let api_key: AuthCredential =
            serde_json::from_value(serde_json::json!({ "type": "api_key", "key": "sk" })).unwrap();
        assert!(matches!(api_key, AuthCredential::ApiKey { .. }));
        let emitted = serde_json::to_value(&api_key).unwrap();
        assert_eq!(emitted, serde_json::json!({ "type": "api_key", "key": "sk" }));
    }

    #[test]
    fn legacy_oauth_and_mcp_static_token_entries_are_ignored_not_accepted() {
        // How it can fail: a legacy entry is silently accepted as a
        // credential (OAuth access token submitted as a key), or its
        // presence breaks startup instead of being skipped.
        assert!(serde_json::from_value::<AuthCredential>(
            serde_json::json!({ "type": "oauth", "access": "a", "refresh": "r", "expires": 123 })
        )
        .is_err());
        assert!(serde_json::from_value::<AuthCredential>(
            serde_json::json!({ "type": "mcp_static_token", "bearer": "tok" })
        )
        .is_err());
        let data = AuthStorageData(
            serde_json::json!({
                "openai": { "type": "api_key", "key": "sk" },
                "legacy": { "type": "oauth", "access": "a", "refresh": "r", "expires": 123 },
                "mcp:fixture": { "type": "mcp_static_token", "bearer": "tok" }
            })
            .as_object()
            .cloned()
            .unwrap_or_default(),
        );
        assert!(matches!(
            data.credential("openai"),
            Some(AuthCredential::ApiKey { .. })
        ));
        assert_eq!(data.credential("legacy"), None);
        assert_eq!(data.credential("mcp:fixture"), None);
        // The raw document still round-trips (the entries are skipped at
        // read time, not a load error).
        assert_eq!(data.keys().len(), 3);
    }

    #[test]
    fn provider_id_validation() {
        assert!(ProviderId::new("openai").is_ok());
        assert!(ProviderId::new("google-vertex").is_ok());
        assert!(ProviderId::new("amazon-bedrock").is_ok());
        assert!(ProviderId::new("custom_provider").is_ok());
        assert!(ProviderId::new("mcp:fixture").is_ok());
        assert!(ProviderId::new("").is_err());
        assert!(ProviderId::new("invalid provider").is_err());
        assert!(ProviderId::new("invalid@provider").is_err());
    }
}
