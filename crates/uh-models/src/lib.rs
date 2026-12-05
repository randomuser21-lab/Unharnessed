//! Shared catalog fetch/transport machinery for Unharnessed.
//!
//! The model catalog (compiled providers, remote model catalog, bundled model
//! assets, transport pinning) has been removed: the only models that exist are
//! the user's `models.json` entries. What remains here is the generic,
//! catalog-agnostic machinery the MCP service catalog reuses:
//! - [`cache`]: the scope-keyed last-good disk cache + hourly coalesced
//!   refresh (`model-catalog-cache.ts`);
//! - [`fetch`]: the unauthenticated fetch layer (`readJsonResponse`);
//! - [`offline`]: the `UNHARNESSED_OFFLINE` flag;
//! - [`bundled`]: the packaged-asset directory (the MCP services snapshot).
//!
//! Ownership: uh-models depends on uh-types (shared wire types). Nothing above
//! uh-agent may be depended on.

pub mod bundled;
pub mod cache;
pub mod fetch;
pub mod offline;

pub use uh_types::ai::Model;

/// Refresh cadence: hourly — every [`CATALOG_REFRESH_INTERVAL_MS`]
/// milliseconds.
pub const CATALOG_REFRESH_INTERVAL_MS: u64 = 60 * 60_000;
