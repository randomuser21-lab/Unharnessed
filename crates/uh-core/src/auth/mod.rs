//! Auth subsystem: credential storage, resolution priority, stale-marking.
//!
//! Only API keys and MCP credentials are issued by this build. The stored
//! credential wire shape (`AuthCredential`, including the legacy OAuth and
//! `primeTeam` fields) is intentionally preserved so existing `auth.json`
//! files and sessions keep round-tripping; no subscription provider reads
//! or refreshes those credentials anymore.

pub(crate) mod manager;
pub(crate) mod resolve_config_value;
pub(crate) mod storage;
pub(crate) mod types;

pub use manager::{AuthApiKeyResult, AuthStorage, NoOAuth, OAuthIntegration};
pub use storage::{
    parse_storage_data, AuthStorageBackend, FileAuthStorageBackend, InMemoryAuthStorageBackend,
};
pub use types::{
    AuthCredential, AuthSource, AuthSourceToken, AuthStatus, AuthStorageData, ProviderId,
    SERPER_CREDENTIAL_ID, SERPER_CREDENTIAL_NAME,
};
