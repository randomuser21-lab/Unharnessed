//! The API-key lookup arm: resolution walk over the candidate sources
//! (runtime override, stored, environment, fallback) with the staleness
//! gate and the passthrough `get_api_key` (TS getApiKey). The former
//! OAuth refresh arm was removed with the OAuth credential shape.

use super::{resolve_config_value, resolve_config_value_uncached, AuthApiKeyResult, AuthCredential, AuthStorage, ProviderId};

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

        let env_key = self.env_credentials.api_key(provider_id.as_str());
        let env_candidate = self.environment_candidate(&provider_id);

        // 2. Stored credential (API keys only: legacy oauth /
        // mcp_static_token entries never reach here, they deserialize
        // to no credential in `AuthStorageData::credential`).
        if let Some(credential) = self.data.credential(provider_id.as_str()) {
            if let Some(candidate) = self.stored_candidate(&provider_id) {
                if !self.is_stale(&provider_id, &candidate) {
                    let AuthCredential::ApiKey { key } = &credential;
                    let has_stale_record =
                        !self.matching_stale(&provider_id, &candidate).is_empty();
                    let api_key = if key.starts_with('!') && has_stale_record {
                        resolve_config_value_uncached(key)
                    } else {
                        resolve_config_value(key)
                    };
                    return AuthApiKeyResult {
                        api_key,
                        source_token: Self::token_for(&provider_id, &candidate),
                        credential_type: Some("api_key"),
                    };
                }
            }
        }

        // 3. Environment.
        if let (Some(api_key), Some(candidate)) = (env_key, env_candidate) {
            if !self.is_stale(&provider_id, &candidate) {
                return AuthApiKeyResult {
                    api_key: Some(api_key),
                    source_token: Self::token_for(&provider_id, &candidate),
                    credential_type: None,
                };
            }
        }

        // 4. Fallback resolver.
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
