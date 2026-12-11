//! Auth subsystem: credential storage, resolution priority, stale-marking.
//!
//! Only API-key credentials (OpenAI-compatible configuration) are issued
//! or accepted by this build. Legacy `oauth` / `mcp_static_token`
//! entries in an existing `auth.json` are ignored at read time (see
//! `AuthStorageData::credential`), never submitted as credentials and
//! never a startup failure.

pub(crate) mod manager;
pub(crate) mod resolve_config_value;
pub(crate) mod storage;
pub(crate) mod types;

pub use manager::{AuthApiKeyResult, AuthStorage};
pub use storage::{
    parse_storage_data, AuthStorageBackend, FileAuthStorageBackend, InMemoryAuthStorageBackend,
};
pub use types::{
    AuthCredential, AuthSource, AuthSourceToken, AuthStatus, AuthStorageData, ProviderId,
};
