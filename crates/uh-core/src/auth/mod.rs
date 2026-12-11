//! Auth subsystem: merge-compat shim over `models.toml` literals.
//!
//! The credential store is deleted: no `auth.json` is read or written
//! (a legacy file is ignored with a one-time warning), no environment
//! keys, no `!command` resolution, no stale-marking. API keys are
//! literals in `models.toml`, read by `crate::models` directly.
//!
//! What remains here is the surface the not-yet-deleted login/logout
//! flows and the MCP manager were built against ([`AuthStorage`] and
//! the credential types), reduced to an in-memory snapshot with no
//! persistence, so the tree keeps compiling until the merge that
//! removes those callers. Legacy `oauth` / `mcp_static_token` entries
//! in a caller-supplied snapshot are ignored at read time (see
//! `AuthStorageData::credential`), never submitted as credentials.

pub(crate) mod manager;
pub(crate) mod types;

pub use manager::{AuthApiKeyResult, AuthStorage};
pub use types::{
    AuthCredential, AuthSource, AuthSourceToken, AuthStatus, AuthStorageData, ProviderId,
};
