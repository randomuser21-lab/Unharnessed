//! `AuthStorage`: a trivial in-memory shim kept until the merge that
//! deletes the surfaces still holding one (provider login/logout flows,
//! the MCP manager).
//!
//! There is no credential store anymore: nothing here reads or writes
//! `auth.json` (a pre-existing file is ignored, warned once per
//! process), there is no environment source, no fallback resolver and
//! no stale-marking. The only key a production `AuthStorage` can
//! resolve is none at all — real keys live as literals in
//! `models.toml` and are read by `ModelRegistry` directly. The
//! in-memory snapshot below exists for constructors that carry an
//! `AuthStorageData` value in process (tests, embedded hosts); writes
//! through [`AuthStorage::set`] mutate that snapshot only and persist
//! nothing.

use std::path::Path;

use super::types::{AuthCredential, AuthSource, AuthSourceToken, AuthStatus, AuthStorageData};

/// Warn once per process (per agent dir) that a legacy `auth.json` is
/// ignored: keys now live as literals in `models.toml`.
fn warn_auth_json_ignored(agent_dir: &Path) {
    let auth_path = agent_dir.join("auth.json");
    if !auth_path.exists() {
        return;
    }
    static WARNED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    let warned = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let first = warned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(auth_path.clone());
    if first {
        tracing::warn!(
            event = "auth_json_ignored",
            path = %auth_path.display(),
            "auth.json is ignored; API keys now live in models.toml (no automatic migration)"
        );
    }
}

/// The result of an API-key lookup.
#[derive(Default, Clone)]
pub struct AuthApiKeyResult {
    pub api_key: Option<String>,
    pub source_token: Option<AuthSourceToken>,
    pub credential_type: Option<&'static str>,
}

// Manual `Debug`: the derived impl would print the resolved API key
// into logs and panics.
impl std::fmt::Debug for AuthApiKeyResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthApiKeyResult")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("source_token", &self.source_token)
            .field("credential_type", &self.credential_type)
            .finish()
    }
}

/// Credential snapshot with no backing store (see module docs). The
/// production constructor is [`AuthStorage::create`], which resolves
/// nothing; [`AuthStorage::in_memory`] carries a caller-supplied
/// in-process snapshot for tests and embedded hosts.
#[derive(Clone, Default)]
pub struct AuthStorage {
    data: AuthStorageData,
}

impl AuthStorage {
    /// An empty storage for `agent_dir`. A legacy `auth.json` in that
    /// directory is ignored (warned once per process), never read.
    pub fn create(agent_dir: impl AsRef<Path>) -> Self {
        warn_auth_json_ignored(agent_dir.as_ref());
        Self::default()
    }

    /// A storage over an in-memory snapshot. The snapshot is
    /// process-local: [`Self::set`]/[`Self::remove`] mutate it and
    /// persist nothing.
    pub fn in_memory(data: &AuthStorageData) -> Self {
        Self {
            data: data.clone(),
        }
    }

    /// There is no load step anymore, so there is never a load error.
    /// Kept for callers built against the deleted file store.
    pub fn load_error(&self) -> Option<&str> {
        None
    }

    /// Errors are never recorded (nothing is persisted). Kept for
    /// callers built against the deleted file store.
    pub fn drain_errors(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// No reload: a production snapshot is always empty and an
    /// in-memory one is owned by this value. Kept for callers built
    /// against the deleted file store.
    pub fn reload(&mut self) {}

    /// Provider ids present in the in-memory snapshot.
    pub fn list(&self) -> Vec<String> {
        self.data.keys()
    }

    /// Whether the in-memory snapshot carries an entry (any shape)
    /// for `provider`.
    pub fn has(&self, provider: &str) -> bool {
        self.data.get(provider).is_some()
    }

    /// Whether the snapshot carries a usable API-key credential for
    /// `provider`. Production snapshots are empty: configured
    /// providers come from `models.toml`, not from here.
    pub fn has_auth(&self, provider: &str) -> bool {
        self.data.credential(provider).is_some()
    }

    /// Status without credential values, from the snapshot only.
    /// Never stale, never environment-sourced.
    pub fn get_auth_status(&self, provider: &str) -> AuthStatus {
        if self.data.credential(provider).is_some() {
            AuthStatus {
                configured: true,
                source: Some(AuthSource::Stored),
                label: None,
            }
        } else {
            AuthStatus::default()
        }
    }

    /// The in-memory snapshot (usually empty in production).
    pub fn get_all(&self) -> AuthStorageData {
        self.data.clone()
    }

    /// Insert into the in-memory snapshot only. Nothing is written to
    /// disk: the deleted login flows that called this are removed
    /// with the surfaces at the merge.
    pub fn set(&mut self, provider: &str, credential: AuthCredential) {
        if super::types::ProviderId::new(provider).is_ok() {
            self.data.insert(provider, &credential);
        }
    }

    /// Remove from the in-memory snapshot only (see [`Self::set`]).
    pub fn remove(&mut self, provider: &str) {
        self.data.remove(provider);
    }

    /// Alias of [`Self::remove`], kept for the not-yet-deleted
    /// surfaces built against the file store.
    pub fn logout(&mut self, provider: &str) {
        self.remove(provider);
    }

    /// Resolve the snapshot credential for `provider`, if any. There
    /// is no fallback, environment, runtime or stale arm anymore;
    /// `include_fallback` is accepted for signature compatibility
    /// and ignored.
    pub fn get_api_key_with_source_token(
        &mut self,
        provider_id: &str,
        _include_fallback: bool,
    ) -> AuthApiKeyResult {
        match self.data.credential(provider_id) {
            Some(AuthCredential::ApiKey { key }) => AuthApiKeyResult {
                api_key: Some(key),
                source_token: None,
                credential_type: Some("api_key"),
            },
            None => AuthApiKeyResult::default(),
        }
    }

    /// [`Self::get_api_key_with_source_token`] without the token.
    pub fn get_api_key(&mut self, provider_id: &str) -> Option<String> {
        self.get_api_key_with_source_token(provider_id, true)
            .api_key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_ignores_a_legacy_auth_json_on_disk() {
        // How it can fail: the shim reads the old store and resurrects
        // a key that must now come from models.toml (or nothing).
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("auth.json"),
            r#"{ "openai": { "type": "api_key", "key": "sk-legacy" } }"#,
        )
        .unwrap();
        let mut auth = AuthStorage::create(dir.path());
        assert_eq!(auth.get_api_key("openai"), None);
        assert!(!auth.has_auth("openai"));
        assert!(auth.get_all().keys().is_empty());
        assert_eq!(auth.get_auth_status("openai"), AuthStatus::default());
    }

    #[test]
    fn in_memory_snapshot_resolves_and_writes_stay_instance_local() {
        let mut data = AuthStorageData::default();
        data.insert(
            "openai",
            &AuthCredential::ApiKey {
                key: "sk-snap".to_string(),
            },
        );
        let mut auth = AuthStorage::in_memory(&data);
        assert_eq!(auth.get_api_key("openai").as_deref(), Some("sk-snap"));
        assert!(auth.has_auth("openai"));
        assert_eq!(
            auth.get_auth_status("openai").source,
            Some(AuthSource::Stored)
        );
        auth.set(
            "custom",
            AuthCredential::ApiKey {
                key: "sk-new".to_string(),
            },
        );
        let mut listed = auth.list();
        listed.sort();
        assert_eq!(listed, vec!["custom".to_string(), "openai".to_string()]);
        auth.logout("openai");
        assert_eq!(auth.get_api_key("openai"), None);
        // A second instance over a legacy agent dir sees none of it:
        // set/remove never persist.
        let dir = tempfile::tempdir().unwrap();
        let other = AuthStorage::create(dir.path());
        assert!(other.get_all().keys().is_empty());
    }
}
