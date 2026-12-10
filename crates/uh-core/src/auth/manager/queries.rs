//! The public query/mutation surface: listing, status, staleness marks,
//! and credential writes.

use super::super::types::AuthStatus;

use super::{
    parse_storage_data, shared_stale_sources, AuthCredential, AuthSource, AuthSourceToken,
    AuthStorage, AuthStorageData, ProviderId,
};

impl AuthStorage {
    pub fn list(&self) -> Vec<String> {
        self.data.keys()
    }

    pub fn has(&self, provider: &str) -> bool {
        self.data.get(provider).is_some()
    }

    /// Any form of auth configured (never refreshes tokens).
    pub fn has_auth(&self, provider: &str) -> bool {
        ProviderId::new(provider).ok().and_then(|p| self.available_candidate(&p, true)).is_some()
    }

    /// Status without credential values.
    pub fn get_auth_status(&self, provider: &str) -> AuthStatus {
        let provider_id = match ProviderId::new(provider) {
            Ok(p) => p,
            Err(_) => return AuthStatus::default(),
        };
        let candidates = self.auth_source_candidates(&provider_id, true);
        let mut has_stale = false;
        for candidate in &candidates {
            if self.is_stale(&provider_id, candidate) {
                has_stale = true;
                continue;
            }
            return AuthStatus {
                configured: candidate.configured,
                source: Some(candidate.source),
                label: candidate.label.clone(),
            };
        }
        if has_stale {
            AuthStatus {
                configured: false,
                source: Some(AuthSource::Stale),
                label: Some("expired".to_string()),
            }
        } else {
            AuthStatus::default()
        }
    }

    pub fn get_all(&self) -> AuthStorageData {
        self.data.clone()
    }

    /// Mark the current credential stale (e.g. the server rejected it).
    pub fn mark_auth_stale(&mut self, provider: &str) -> bool {
        let provider_id = match ProviderId::new(provider) {
            Ok(p) => p,
            Err(_) => return false,
        };
        let Some(candidate) = self.available_candidate(&provider_id, true) else {
            return false;
        };
        let Some(token) = Self::token_for(&provider_id, &candidate) else {
            return false;
        };
        self.mark_auth_source_stale(token)
    }

    pub fn mark_auth_source_stale(&mut self, token: AuthSourceToken) -> bool {
        // ProviderId is never empty by construction
        let _ = &token.provider;
        let stale = self
            .stale_auth_sources
            .entry(token.provider.clone())
            .or_default();
        if !stale.contains(&token) {
            stale.push(token.clone());
        }
        if let Some(namespace) = self.stale_namespace.clone() {
            let mut shared = shared_stale_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let shared = shared
                .entry((Some(namespace), token.provider.clone()))
                .or_default();
            if !shared.contains(&token) {
                shared.push(token);
            }
        }
        true
    }

    /// Forget every stale marking for a provider.
    pub fn clear_auth_stale(&mut self, provider: &str) {
        if let Ok(provider_id) = ProviderId::new(provider) {
            self.stale_auth_sources.remove(&provider_id);
        }
        if let Some(namespace) = self.stale_namespace.clone() {
            if let Ok(provider_id) = ProviderId::new(provider) {
                shared_stale_sources()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&(Some(namespace), provider_id));
            }
        }
    }

    pub(super) fn clear_stale_auth_source(&mut self, provider: &ProviderId, source: AuthSource) {
        if let Some(stale) = self.stale_auth_sources.get_mut(provider) {
            stale.retain(|token| token.source != source);
            if stale.is_empty() {
                self.stale_auth_sources.remove(provider);
            }
        }
        if let Some(namespace) = self.stale_namespace.clone() {
            let mut shared = shared_stale_sources()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (Some(namespace), provider.clone());
            if let Some(stale) = shared.get_mut(&key) {
                stale.retain(|token| token.source != source);
                if stale.is_empty() {
                    shared.remove(&key);
                }
            }
        }
    }

    /// Store a credential for a provider.
    pub fn set(&mut self, provider: &str, credential: AuthCredential) {
        if ProviderId::new(provider).is_ok() {
            self.persist_provider_change(provider, Some(credential));
        }
    }

    /// Remove a provider's stored credential.
    pub fn remove(&mut self, provider: &str) {
        if ProviderId::new(provider).is_ok() {
            self.persist_provider_change(provider, None);
        }
    }

    pub fn logout(&mut self, provider: &str) {
        self.remove(provider);
    }

    fn persist_provider_change(&mut self, provider: &str, credential: Option<AuthCredential>) {
        if self.load_error.is_some() {
            return;
        }
        let provider_id = match ProviderId::new(provider) {
            Ok(p) => p,
            Err(_) => return,
        };
        let outcome = if credential.is_some() {
            "stored"
        } else {
            "removed"
        };
        let mut next_credential = credential;
        let result = self.storage.with_lock(&mut |current| {
            let mut data = parse_storage_data(current.as_deref())?;
            match next_credential.take() {
                Some(credential) => data.insert(provider_id.as_str(), &credential),
                None => data.remove(provider_id.as_str()),
            }
            let content = serde_json::to_string_pretty(&data.0)?;
            Ok(((), Some(content)))
        });
        if let Err(error) = result {
            tracing::error!(
                event = "auth_error",
                provider = provider_id.as_str(),
                outcome = "write_failed",
                error = crate::platform::brief(&error.to_string(), 200)
            );
            self.errors.push(error.to_string());
            return;
        }
        tracing::info!(event = "auth_login", provider = provider_id.as_str(), outcome);
        // Reload from what we wrote.
        self.reload();
    }
}
