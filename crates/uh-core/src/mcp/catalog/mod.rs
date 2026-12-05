//! Shared catalog fetch/transport machinery, moved here from the former
//! `uh-models` crate. The model catalog itself is gone (the only models that
//! exist are the user's `models.json` entries); what remains is the generic,
//! catalog-agnostic machinery the MCP service catalog reuses:
//! - [`cache`]: the scope-keyed last-good disk cache + hourly coalesced
//!   refresh (`model-catalog-cache.ts`);
//! - [`fetch`]: the unauthenticated fetch layer (`readJsonResponse`);
//! - [`offline`]: the `UNHARNESSED_OFFLINE` flag;
//! - [`bundled`]: the packaged-asset directory (the MCP services snapshot).

pub(crate) mod bundled;
pub(crate) mod cache;
pub(crate) mod fetch;
pub(crate) mod offline;

/// Refresh cadence: hourly — every [`CATALOG_REFRESH_INTERVAL_MS`]
/// milliseconds.
pub(crate) const CATALOG_REFRESH_INTERVAL_MS: u64 = 60 * 60_000;
