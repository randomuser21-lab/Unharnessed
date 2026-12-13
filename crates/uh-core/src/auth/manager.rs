//! `AuthStorage`: a trivial in-memory shim for the surfaces that still
//! expect one.
//!
//! There is no credential store anymore: nothing here reads or writes
//! `auth.json` (a pre-existing file is ignored, warned once per
//! process), there is no environment source, no fallback resolver and
//! no stale-marking. The only key a production `AuthStorage` can
//! resolve is none at all — real API keys live in `models.toml` and are
//! read by `ModelRegistry` directly. Production callers construct it
//! empty (CLI model listing and image routing, daemon provider auth and
//! ACP config options, the auxiliary-model resolver, turn retry, and
//! `ModelRegistry`), while tests carry an `AuthStorageData` snapshot
//! through [`AuthStorage::in_memory`]; writes through [`AuthStorage::set`]
//! mutate that snapshot only and persist nothing.

use std::path::Path;

use super::types::{AuthCredential, AuthSource, AuthStatus, AuthStorageData};

/// Warn once per process (per agent dir) that a legacy `auth.json` is
/// ignored: keys now live as literals in `models.toml`.
fn warn_auth_json_ignored(agent_dir: &Path) {
    static WARNED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
    > = std::sync::OnceLock::new();
    let auth_path = agent_dir.join("auth.json");
    if !auth_path.exists() {
        return;
    }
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

/// Credential snapshot with no backing store (see module docs). The
/// production constructor is [`AuthStorage::create`], which resolves
/// nothing; [`AuthStorage::in_memory`] carries a caller-supplied
/// in-process snapshot for tests and embedded hosts.
#[derive(Clone, Default)]
pub struct AuthStorage {
    data: AuthStorageData,
}

/// Provider ids are non-empty ASCII alphanumerics plus `-`, `_`, `:`
/// (the validation the deleted `ProviderId` type enforced; kept because
/// [`AuthStorage::set`] still validates caller-supplied ids).
fn valid_provider_id(provider: &str) -> bool {
    !provider.is_empty()
        && provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ':')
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
    #[must_use]
    pub fn in_memory(data: &AuthStorageData) -> Self {
        Self { data: data.clone() }
    }

    /// Errors are never recorded (nothing is persisted). Kept for
    /// callers built against the deleted file store.
    pub fn drain_errors(&mut self) -> Vec<String> {
        Vec::new()
    }

    /// Provider ids present in the in-memory snapshot.
    #[must_use]
    pub fn list(&self) -> Vec<String> {
        self.data.keys()
    }

    /// Whether the snapshot carries a usable API-key credential for
    /// `provider`. Production snapshots are empty: configured
    /// providers come from `models.toml`, not from here.
    #[must_use]
    pub fn has_auth(&self, provider: &str) -> bool {
        self.data.credential(provider).is_some()
    }

    /// Status without credential values, from the snapshot only.
    /// Never stale, never environment-sourced.
    #[must_use]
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
    #[must_use]
    pub fn get_all(&self) -> AuthStorageData {
        self.data.clone()
    }

    /// Insert into the in-memory snapshot only. Nothing is written to
    /// disk: the deleted login flows that called this are removed
    /// with the surfaces at the merge.
    // By value for signature compatibility with the deleted store
    // callers, which pass an owned credential.
    #[allow(clippy::needless_pass_by_value)]
    pub fn set(&mut self, provider: &str, credential: AuthCredential) {
        if valid_provider_id(provider) {
            self.data.insert(provider, &credential);
        }
    }

    /// Remove from the in-memory snapshot only (see [`Self::set`]).
    pub fn remove(&mut self, provider: &str) {
        self.data.remove(provider);
    }

    /// Alias of [`Self::remove`], kept for callers built against the
    /// file store (tests).
    pub fn logout(&mut self, provider: &str) {
        self.remove(provider);
    }

    /// Resolve the snapshot credential for `provider`, if any. There
    /// is no fallback, environment, runtime or stale arm anymore.
    pub fn get_api_key(&mut self, provider_id: &str) -> Option<String> {
        self.data
            .credential(provider_id)
            .map(|AuthCredential::ApiKey { key }| key)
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
        assert_eq!(auth.get_all().keys(), Vec::<String>::new());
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
        assert_eq!(other.get_all().keys(), Vec::<String>::new());
    }
    #[test]
    fn set_ignores_an_invalid_provider_id() {
        // How it can fail: a surfaces caller passes unchecked input; a
        // malformed id must not enter the snapshot.
        let mut auth = AuthStorage::default();
        auth.set(
            "bad provider",
            AuthCredential::ApiKey {
                key: "sk".to_string(),
            },
        );
        auth.set(
            "",
            AuthCredential::ApiKey {
                key: "sk".to_string(),
            },
        );
        assert_eq!(auth.list(), Vec::<String>::new());
        auth.set(
            "legacy:fixture-1_ok",
            AuthCredential::ApiKey {
                key: "sk".to_string(),
            },
        );
        assert_eq!(auth.list(), vec!["legacy:fixture-1_ok".to_string()]);
    }
}
