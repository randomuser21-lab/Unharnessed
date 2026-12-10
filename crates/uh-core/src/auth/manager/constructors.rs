//! Construction, loading, and runtime overrides.

use super::*;

use std::sync::Arc;

use super::super::storage::FileAuthStorageBackend;
use super::{
    AuthStorage, EnvCredentialSource, FallbackResolver, NoEnvCredentials, OAuthIntegration,
    ProcessEnvCredentials,
};

impl AuthStorage {
    pub fn from_storage(
        storage: Arc<dyn AuthStorageBackend>,
        oauth: Arc<dyn OAuthIntegration>,
    ) -> Self {
        let mut auth = Self {
            storage,
            oauth,
            env_credentials: Arc::new(ProcessEnvCredentials),
            data: AuthStorageData::default(),
            runtime_overrides: HashMap::new(),
            stale_namespace: None,
            stale_auth_sources: HashMap::new(),
            fallback_resolver: None,
            load_error: None,
            errors: Vec::new(),
            candidate_memos: std::sync::Mutex::new(HashMap::new()),
        };
        auth.reload();
        auth
    }

    /// File-backed storage at `agentDir/auth.json`.
    ///
    /// No subscription token refresh exists in this build: stored OAuth
    /// credentials are only surfaced (as legacy wire data) and are never
    /// used to sign requests. MCP integrations pass their own
    /// [`OAuthIntegration`] via [`Self::create_with_oauth`].
    pub fn create(agent_dir: impl AsRef<std::path::Path>) -> Self {
        Self::create_with_oauth(agent_dir, Arc::new(NoOAuth))
    }

    /// File-backed storage with an explicit OAuth integration (the MCP
    /// manager uses this so stored `mcp:*` tokens refresh on expiry).
    pub fn create_with_oauth(
        agent_dir: impl AsRef<std::path::Path>,
        oauth: Arc<dyn OAuthIntegration>,
    ) -> Self {
        let backend: Arc<dyn AuthStorageBackend> = Arc::new(FileAuthStorageBackend::new(
            agent_dir.as_ref().join("auth.json"),
        ));
        let mut auth = Self::from_storage(backend, oauth);
        auth.stale_namespace = Some(agent_dir.as_ref().to_path_buf());
        auth
    }

    pub fn in_memory(data: &AuthStorageData, oauth: Arc<dyn OAuthIntegration>) -> Self {
        Self::in_memory_with_env_source(data, oauth, Arc::new(ProcessEnvCredentials))
    }

    /// In-memory storage with no ambient environment source: hermetic
    /// resolution for embedded hosts and test harnesses that must pin the
    /// model catalog scope (an ambient provider credential variable such
    /// as `PRIME_API_KEY` cannot make models available through this
    /// storage). Otherwise behaves like [`AuthStorage::in_memory`].
    pub fn in_memory_without_env(data: &AuthStorageData, oauth: Arc<dyn OAuthIntegration>) -> Self {
        Self::in_memory_with_env_source(data, oauth, Arc::new(NoEnvCredentials))
    }

    /// In-memory storage with an injected environment source: hermetic
    /// resolution for tests and embedded hosts (no ambient env reads).
    #[cfg(test)]
    pub(crate) fn in_memory_with_env(
        data: &AuthStorageData,
        oauth: Arc<dyn OAuthIntegration>,
        env_credentials: Arc<dyn EnvCredentialSource>,
    ) -> Self {
        Self::in_memory_with_env_source(data, oauth, env_credentials)
    }

    fn in_memory_with_env_source(
        data: &AuthStorageData,
        oauth: Arc<dyn OAuthIntegration>,
        env_credentials: Arc<dyn EnvCredentialSource>,
    ) -> Self {
        let backend: Arc<dyn AuthStorageBackend> =
            Arc::new(crate::auth::storage::InMemoryAuthStorageBackend::default());
        let content = serde_json::to_string_pretty(&data.0).unwrap_or_default();
        backend
            .with_lock(&mut |current| {
                let _ = current;
                Ok(((), Some(content.clone())))
            })
            .ok();
        let mut auth = Self {
            storage: backend,
            oauth,
            env_credentials,
            data: AuthStorageData::default(),
            runtime_overrides: HashMap::new(),
            stale_namespace: None,
            stale_auth_sources: HashMap::new(),
            fallback_resolver: None,
            load_error: None,
            errors: Vec::new(),
            candidate_memos: std::sync::Mutex::new(HashMap::new()),
        };
        auth.reload();
        auth
    }

    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    pub fn drain_errors(&mut self) -> Vec<String> {
        std::mem::take(&mut self.errors)
    }

    /// Reload credentials from storage.
    pub fn reload(&mut self) {
        // The pure-read arm: a locked protocol read on any cache miss, the
        // process-cached copy on a hit (see `AuthStorageBackend::read`).
        let result = self.storage.read();
        match result.and_then(|content| parse_storage_data(content.as_deref())) {
            Ok(data) => {
                self.data = data;
                self.load_error = None;
            }
            Err(error) => {
                self.load_error = Some(error.to_string());
                self.errors.push(error.to_string());
            }
        }
    }

    /// Runtime API-key override (CLI `--api-key`); not persisted.
    pub fn set_runtime_api_key(&mut self, provider: &str, api_key: String) {
        if let Ok(provider_id) = ProviderId::new(provider) {
            self.clear_stale_auth_source(&provider_id, AuthSource::Runtime);
            self.runtime_overrides.insert(provider_id, api_key);
        }
    }

    pub fn remove_runtime_api_key(&mut self, provider: &str) {
        if let Ok(provider_id) = ProviderId::new(provider) {
            self.clear_stale_auth_source(&provider_id, AuthSource::Runtime);
            self.runtime_overrides.remove(&provider_id);
        }
    }

    /// Fallback resolver for keys from custom provider configs (models.json).
    pub fn set_fallback_resolver(&mut self, resolver: FallbackResolver) {
        self.fallback_resolver = Some(resolver);
    }

    // -- candidates ----------------------------------------------------------
}
