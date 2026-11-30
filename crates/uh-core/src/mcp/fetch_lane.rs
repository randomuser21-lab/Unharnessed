//! The plugins service-catalog fetch lane: keeps the Marketplace's remote
//! catalog (Prime's `plugins/catalog.v2.json`) fresh. The view's resolution side
//! ([`super::remote_source`]) reads the validated last-good disk cache
//! this lane writes — fetching, cadence, and the cache write live here;
//! the reader stays read-only and fail-closed.
//!
//! The chain reuses the models-catalog machinery (uh-models'
//! [`CatalogCache`]: scope-keyed last-good snapshots, hourly gating,
//! in-flight coalescing, `ETag`, atomic 0600 writes, failure keeps the
//! last-good snapshot, `UNHARNESSED_OFFLINE` skips the network) over the plugins
//! catalog URL, with the plugins parser injected as the parse closure
//! (uh-core depends on uh-models — never the other way).
//!
//! TS parity note (the sanctioned divergence): the TS picker's
//! `SERVICE_CATALOG` is compile-time baked — TS never fetches the catalog
//! at runtime. The Rust port carries the remote chain (URL + `ETag` fetch +
//! validated disk cache) so the catalog stays fresh between releases:
//! the settings screen's MCP list refreshes it (at most hourly) before it
//! reads it; the settle log is one debug line, mirroring the models chain.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use uh_models::cache::{CatalogCache, CatalogParse, RefreshOptions, PUBLIC_SCOPE};
use uh_models::fetch::{CatalogFetcher, MCP_SERVICE_CATALOG_URL};

use super::catalog_schema::{parse_plugins_catalog, PluginsCatalog};
use super::remote_source::PLUGINS_CACHE_FILE;

/// The plugins-catalog parse seam for the generic cache: the fetched
/// payload parses through the same fail-closed validator the reader uses
/// (a snapshot that does not parse never lands on disk).
fn plugins_parse(payload: &serde_json::Value, _scope: &str) -> Result<PluginsCatalog, String> {
    let bytes = serde_json::to_vec(payload).map_err(|error| format!("payload encode: {error}"))?;
    parse_plugins_catalog(&bytes)
}

/// One plugins-catalog cache.
struct PluginsCatalogCache {
    cache: CatalogCache<PluginsCatalog>,
    /// When this process last drove a refresh (epoch millis). The observable
    /// hourly gate a warm list probes through [`Self::refresh_due`] so it
    /// does not await the catalog chain; `None` until the first refresh.
    last_attempt: Mutex<Option<u64>>,
}

impl PluginsCatalogCache {
    /// A cache writing `cache_path`, fetched from `url`.
    fn at_url(url: &str, cache_path: PathBuf) -> Self {
        Self {
            cache: CatalogCache::new(
                url,
                Some(cache_path),
                Arc::new(CatalogFetcher::new()),
                Arc::new(plugins_parse) as CatalogParse<PluginsCatalog>,
            ),
            last_attempt: Mutex::new(None),
        }
    }

    /// The observable hourly probe: whether a refresh is due (no attempt
    /// yet, or the last one is `CATALOG_REFRESH_INTERVAL_MS` old or more).
    /// A warm list reads this and skips the refresh await entirely.
    fn refresh_due(&self) -> bool {
        let now = now_ms();
        self.last_attempt
            .lock()
            .unwrap()
            .is_none_or(|at| now.saturating_sub(at) >= uh_models::CATALOG_REFRESH_INTERVAL_MS)
    }

    /// Record that this process just drove a refresh, arming the next
    /// hourly gate.
    fn mark_attempted(&self) {
        *self.last_attempt.lock().unwrap() = Some(now_ms());
    }
}

/// Epoch millis, saturating to `0` on an unreadable clock (the cache's
/// own `now_ms` shape): the gate degrades to "due" rather than wedging.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

/// The process-shared plugins-catalog caches, keyed by the cache path.
type SharedCaches = HashMap<PathBuf, Arc<PluginsCatalogCache>>;

fn shared() -> &'static Mutex<SharedCaches> {
    static SHARED: OnceLock<Mutex<SharedCaches>> = OnceLock::new();
    SHARED.get_or_init(Default::default)
}

/// The process-shared plugins-catalog cache for `agent_dir`: one cache per
/// agent dir, so every refresh shares the same snapshots, hourly gating,
/// and in-flight coalescing (the models chain's `catalog_for` shape).
fn plugins_catalog_cache_for(agent_dir: &Path) -> Arc<PluginsCatalogCache> {
    let cache_path = agent_dir.join(PLUGINS_CACHE_FILE);
    let mut shared = shared().lock().unwrap();
    Arc::clone(shared.entry(cache_path.clone()).or_insert_with(move || {
        Arc::new(PluginsCatalogCache::at_url(
            MCP_SERVICE_CATALOG_URL,
            cache_path,
        ))
    }))
}

/// Refresh the agent dir's catalog cache when the last attempt is an hour
/// old or more (none yet included), and wait for it: the reader then sees
/// the fresh snapshot. The cache keeps the last-good snapshot on every
/// failure path (`UNHARNESSED_OFFLINE` included, where it serves without
/// the network).
pub async fn refresh_plugins_catalog_for(agent_dir: &Path) {
    let cache = plugins_catalog_cache_for(agent_dir);
    // The observable hourly probe: a warm list (last refresh under an hour
    // old) returns here without awaiting the catalog chain, so the list
    // call never blocks on the network once the cache is warm.
    if !cache.refresh_due() {
        return;
    }
    let fresh = cache
        .cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: false,
                headers: Vec::new(),
                is_current: None,
            },
        )
        .await;
    cache.mark_attempted();
    tracing::debug!(
        event = "model_catalog_cache",
        entries = fresh.as_ref().map(|catalog| catalog.entries.len()),
        "plugins service catalog refresh settled"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The real shipped catalog payload (the fixture the schema's parity
    /// tests parse): what a fetch from the catalog repo returns.
    const REAL_CATALOG: &str = include_str!("../../tests/fixtures/mcp/plugins-catalog.v2.json");

    /// The production cache pins the reader's contract: the catalog-repo
    /// URL the reader's url gate requires, the cache file the reader
    /// reads, and one shared instance per agent dir (every refresh drives
    /// the same cache).
    #[test]
    fn the_production_cache_pins_the_readers_contract() {
        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        let cache = plugins_catalog_cache_for(&agent_dir);
        assert_eq!(cache.cache.url(), MCP_SERVICE_CATALOG_URL);
        assert_eq!(
            cache.cache.cache_path(),
            Some(agent_dir.join(PLUGINS_CACHE_FILE).as_path()),
        );
        assert!(Arc::ptr_eq(&cache, &plugins_catalog_cache_for(&agent_dir),));
    }

    /// A fetched catalog lands as the reader's disk envelope: the
    /// `SnapshotFile` form (`url` + public scope + `fetchedAt` + the
    /// payload), with the payload intact, at the reader's cache path.
    /// (The reader's url/scope/age gates over that envelope are the
    /// reader's own tests.)
    #[tokio::test]
    async fn a_fetched_catalog_lands_as_the_readers_envelope() {
        let dir = tempfile::tempdir().expect("temp dir");
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).expect("agent dir");
        // A hermetic one-shot fetch server over the real payload.
        let server = one_shot_server(REAL_CATALOG.to_string()).await;
        let cache = PluginsCatalogCache::at_url(server.uri(), agent_dir.join(PLUGINS_CACHE_FILE));
        let fresh = cache
            .cache
            .refresh(
                PUBLIC_SCOPE,
                RefreshOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .expect("the fixture fetch parses");
        assert_eq!(fresh.version, 2);
        assert_eq!(fresh.entries.len(), 68);

        let written: Value = serde_json::from_slice(
            &std::fs::read(agent_dir.join(PLUGINS_CACHE_FILE)).expect("snapshot written"),
        )
        .expect("the written file is the snapshot envelope");
        assert_eq!(written["url"], server.uri());
        assert_eq!(written["scope"], PUBLIC_SCOPE);
        assert!(written["fetchedAt"].as_u64().is_some());
        assert_eq!(
            written["payload"],
            serde_json::from_str::<Value>(REAL_CATALOG).expect("fixture parses"),
        );
    }

    /// A one-request local HTTP server answering the catalog payload: an
    /// async task (not a blocking accept), so the runtime never hangs on
    /// shutdown, and exactly the one GET a forced refresh performs.
    async fn one_shot_server(body: String) -> TestServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("the one request arrives");
            let mut head = Vec::new();
            let mut buffer = [0u8; 1024];
            loop {
                let read = socket.read(&mut buffer).await.expect("read the head");
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buffer[..read]);
                if head.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("respond");
        });
        TestServer {
            uri: format!("http://{addr}/catalog.v2.json"),
            _handle: handle,
        }
    }

    struct TestServer {
        uri: String,
        _handle: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        fn uri(&self) -> &str {
            &self.uri
        }
    }
}
