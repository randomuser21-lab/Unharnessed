//! Auth subsystem: merge-compat shim over `models.toml` literals.
//!
//! The credential store is deleted: no `auth.json` is read or written
//! (a legacy file is ignored with a one-time warning), no environment
//! keys, no `!command` resolution, no stale-marking. API keys are
//! literals in `models.toml`, read by `crate::models` directly.
//!
//! What remains here is the credential surface ([`AuthStorage`] and the
//! credential types), reduced to an in-memory snapshot with no
//! persistence. Legacy entries of any removed shape in a caller-supplied
//! snapshot are ignored at read time (see `AuthStorageData::credential`),
//! never submitted as credentials.

pub(crate) mod manager;
pub(crate) mod types;

pub use manager::AuthStorage;
pub use types::{AuthCredential, AuthSource, AuthStatus, AuthStorageData};
