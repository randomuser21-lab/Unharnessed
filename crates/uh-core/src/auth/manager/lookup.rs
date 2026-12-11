//! The API-key lookup arm: resolution walk over the candidate sources
//! (runtime override, stored, fallback) with the staleness
//! gate and the passthrough `get_api_key` (TS getApiKey). The former
//! OAuth refresh arm was removed with the OAuth credential shape.

use super::{AuthApiKeyResult, AuthCredential, AuthStorage, ProviderId};

impl AuthStorage {
    pub fn get_api_key_with_source_token(
        &mut self,
        provider_id: &str,
        include_fallback: bool,
    ) -> AuthApiKeyResult {
        let provider_id = match ProviderId::new(provider_id) {
            Ok(p) => p,
            Err(_) => return AuthApiKeyResult::default(),
        };
        // 1. Runtime override.
        if let Some(candidate) = self.runtime_candidate(&provider_id) {
            if !self.is_stale(&provider_id, &candidate) {
                if let Some(api_key) = self.runtime_overrides.get(&provider_id).cloned() {
                    return AuthApiKeyResult {
                        api_key: Some(api_key),
                        source_token: Self::token_for(&provider_id, &candidate),
                        credential_type: Some("api_key"),
                    };
                }
            }
        }

        // 2. Stored credential (API keys only: legacy oauth /
        // mcp_static_token entries never reach here, they deserialize
        // to no credential in `AuthStorageData::credential`).
        if let Some(credential) = self.data.credential(provider_id.as_str()) {
            if let Some(candidate) = self.stored_candidate(&provider_id) {
                if !self.is_stale(&provider_id, &candidate) {
                    let AuthCredential::ApiKey { key } = &credential;
                    // Literal only: no command execution, no env lookup.
                    let api_key = Some(key.clone());
                    return AuthApiKeyResult {
                        api_key,
                        source_token: Self::token_for(&provider_id, &candidate),
                        credential_type: Some("api_key"),
                    };
                }
            }
        }

        // 3. Fallback resolver.
        if include_fallback {
            if let Some(candidate) = self.fallback_candidate(&provider_id) {
                if !self.is_stale(&provider_id, &candidate) {
                    let api_key = self
                        .fallback_resolver
                        .as_ref()
                        .and_then(|resolver| resolver(provider_id.as_str()));
                    return AuthApiKeyResult {
                        api_key,
                        source_token: Self::token_for(&provider_id, &candidate),
                        credential_type: None,
                    };
                }
            }
        }

        AuthApiKeyResult::default()
    }

    pub fn get_api_key(&mut self, provider_id: &str) -> Option<String> {
        self.get_api_key_with_source_token(provider_id, true)
            .api_key
    }

}
