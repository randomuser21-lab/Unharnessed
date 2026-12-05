//! The unauthenticated catalog fetch layer.
//!
//! Ported from `readJsonResponse` + `CatalogCache.refresh` request handling in
//! `model-catalog-cache.ts`:
//! - unauthenticated GET, headers `accept: application/json`,
//!   `cache-control: no-cache`, `If-None-Match: <etag>` when cached;
//! - 5 s hard timeout;
//! - 8 MiB response cap enforced through content-length AND a streaming
//!   byte count;
//! - redirects refused: a moved catalog must be a client change
//!   (`redirect: "error"` in the TS reference);
//! - `304 Not Modified` keeps the snapshot (caller reuses the cached
//!   payload and updates `fetchedAt`).

use std::path::Path;
use std::time::Duration;

use thiserror::Error;

/// The provider model catalog aggregate (models side of the catalog repo).
pub const MODEL_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/PrimeIntellect-ai/prime-agent-catalog/main/models/catalog.v1.json";

/// The MCP service catalog aggregate (plugins side of the catalog repo).
pub const MCP_SERVICE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/PrimeIntellect-ai/prime-agent-catalog/main/plugins/catalog.v2.json";

/// Hard per-request timeout for catalog fetches.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Hard response size cap for catalog fetches (8 MiB).
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

/// Hard cap when reading a local catalog file (disk cache or bundled asset)
/// from disk: the network payload cap plus slack for the small JSON envelope
/// the disk snapshot wraps the payload in (`{url, scope, fetchedAt, etag?,
/// payload}`). A corrupted or oversized file is rejected instead of being
/// read whole into memory.
pub const MAX_CACHE_FILE_BYTES: usize = MAX_RESPONSE_BYTES + 64 * 1024;

/// Read a local catalog file with a hard byte `cap`. Returns `None` when the
/// file is missing, unreadable, not valid for the cap, or larger than `cap`,
/// so a damaged install falls back instead of buffering an unbounded file.
/// The reported size rejects the common case fast; the `take(cap + 1)` read
/// is the authoritative guard against a file that grows between the stat and
/// the read (it never buffers more than `cap + 1` bytes).
#[must_use]
pub fn read_capped(path: &Path, cap: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    if std::fs::metadata(path).ok()?.len() > cap as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > cap {
        return None;
    }
    Some(bytes)
}

/// Failure of a catalog HTTP request (`CatalogRequestError` in the TS).
#[derive(Debug, Error)]
pub enum FetchError {
    /// Non-success status (the response was not read).
    #[error("Catalog request failed with status {status}")]
    Status { status: u16 },
    /// Redirect refused, timeout, connection failure, or oversize body.
    #[error("{message}")]
    Transport { message: String },
}

impl FetchError {
    /// HTTP status for the 401/403 scope-clearing rule; None for transport
    /// failures and redirects.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            FetchError::Status { status } => Some(*status),
            FetchError::Transport { .. } => None,
        }
    }
}

/// The outcome of one catalog fetch.
#[derive(Debug)]
pub enum FetchOutcome {
    /// HTTP 200 with the full body and the response `ETag` (when present).
    Fresh { body: Vec<u8>, etag: Option<String> },
    /// HTTP 304: the snapshot is still current; reuse the cached payload.
    NotModified,
}

/// The shared catalog HTTP client. One instance serves both catalog URLs;
/// each request is bounded by the timeout and the byte cap.
#[derive(Debug)]
pub struct CatalogFetcher {
    client: reqwest::Client,
    timeout: Duration,
    max_bytes: usize,
}

impl Default for CatalogFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl CatalogFetcher {
    /// The production client: 5 s timeout, no redirects, 8 MiB cap.
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(FETCH_TIMEOUT, MAX_RESPONSE_BYTES)
    }

    /// A client with explicit bounds (tests, bounded waits).
    ///
    /// # Panics
    ///
    /// Panics if the reqwest client fails to build.
    #[must_use]
    pub fn with_limits(timeout: Duration, max_bytes: usize) -> Self {
        let client = reqwest::Client::builder()
            // A moved catalog must be a client change, never a silent hop.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("catalog reqwest client");
        Self {
            client,
            timeout,
            max_bytes,
        }
    }

    /// GET `url` with catalog headers and the optional cached `ETag`.
    ///
    /// # Errors
    ///
    /// Returns `FetchError::Transport` on request failure, refused
    /// redirects (any 3xx besides 304), or a body over the byte cap;
    /// `FetchError::Status` on any other non-2xx status (304 returns
    /// `Ok(FetchOutcome::NotModified)`).
    pub async fn fetch(&self, url: &str, etag: Option<&str>) -> Result<FetchOutcome, FetchError> {
        let started = std::time::Instant::now();
        let result = self.fetch_inner(url, etag).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &result {
            Ok(FetchOutcome::Fresh { body, .. }) => tracing::info!(
                event = "model_catalog_fetch",
                source = url,
                status = 200,
                bytes = body.len(),
                duration_ms,
            ),
            Ok(FetchOutcome::NotModified) => tracing::info!(
                event = "model_catalog_fetch",
                source = url,
                status = 304,
                duration_ms,
            ),
            Err(error) => tracing::warn!(
                event = "model_catalog_error",
                source = url,
                status = error.status(),
                message = log_message(&error.to_string()),
                duration_ms,
            ),
        }
        result
    }

    async fn fetch_inner(&self, url: &str, etag: Option<&str>) -> Result<FetchOutcome, FetchError> {
        let mut request = self
            .client
            .get(url)
            .timeout(self.timeout)
            .header("accept", "application/json")
            .header("cache-control", "no-cache");
        if let Some(etag) = etag {
            request = request.header("if-none-match", etag);
        }
        let response = request
            .send()
            .await
            .map_err(|error| FetchError::Transport {
                message: format!("Catalog request failed: {error}"),
            })?;
        let status = response.status().as_u16();
        if status == 304 {
            return Ok(FetchOutcome::NotModified);
        }
        if (300..400).contains(&status) {
            // Redirects are refused: a moved catalog must be a client
            // change (`redirect: "error"` in the TS reference).
            return Err(FetchError::Transport {
                message: "Catalog request refused a redirect".into(),
            });
        }
        if !(200..300).contains(&status) {
            return Err(FetchError::Status { status });
        }
        if let Some(length) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<usize>().ok())
        {
            if length > self.max_bytes {
                return Err(FetchError::Transport {
                    message: "Catalog is too large".into(),
                });
            }
        }
        let mut body = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| FetchError::Transport {
                message: format!("Catalog request failed: {error}"),
            })?
        {
            body.extend_from_slice(&chunk);
            if body.len() > self.max_bytes {
                return Err(FetchError::Transport {
                    message: "Catalog is too large".into(),
                });
            }
        }
        Ok(FetchOutcome::Fresh {
            body,
            etag: response
                .headers()
                .get(reqwest::header::ETAG)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        })
    }
}

/// Short, char-boundary-safe error text for the JSONL log (never a body).
pub(crate) fn log_message(message: &str) -> &str {
    const MAX_LOG_MESSAGE: usize = 200;
    if message.len() <= MAX_LOG_MESSAGE {
        return message;
    }
    let mut end = MAX_LOG_MESSAGE;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_bounds_match_the_contract() {
        let fetcher = CatalogFetcher::new();
        assert_eq!(fetcher.timeout, FETCH_TIMEOUT);
        assert_eq!(fetcher.max_bytes, MAX_RESPONSE_BYTES);
    }

    #[test]
    fn catalog_urls_are_the_frozen_contract() {
        assert_eq!(
            MODEL_CATALOG_URL,
            "https://raw.githubusercontent.com/PrimeIntellect-ai/prime-agent-catalog/main/models/catalog.v1.json"
        );
        assert_eq!(
            MCP_SERVICE_CATALOG_URL,
            "https://raw.githubusercontent.com/PrimeIntellect-ai/prime-agent-catalog/main/plugins/catalog.v2.json"
        );
    }
}
