//! Scope-keyed last-good catalog cache with hourly, coalesced refresh.
//!
//! Port of `CatalogCache<T>` in `model-catalog-cache.ts`:
//! - one last-good snapshot per source URL; a scope change discards the
//!   previous view entirely (an account's models never leak across scopes);
//! - `get` serves the validated in-memory snapshot, or loads + re-validates
//!   the disk snapshot (`{url, scope, fetchedAt, etag?, payload}` written
//!   atomically at mode 0600);
//! - `refresh` is fire-and-forget safe: in-flight refreshes coalesce per
//!   source, hourly gating skips fetches attempted less than an hour ago,
//!   every failure keeps the last-good snapshot, and 401/403 clears only
//!   the requesting (non-public) scope;
//! - `UNHARNESSED_OFFLINE` skips the network entirely.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::mcp::catalog::fetch::{CatalogFetcher, FetchOutcome};
use crate::mcp::catalog::offline::is_catalog_offline;
use crate::mcp::catalog::CATALOG_REFRESH_INTERVAL_MS;

/// The unauthenticated scope shared by both remote catalog URLs.
pub const PUBLIC_SCOPE: &str = "public";

/// Parser turning a fetched payload into the cache's value type.
pub type CatalogParse<T> = Arc<dyn Fn(&serde_json::Value, &str) -> Result<T, String> + Send + Sync>;

/// One validated last-good snapshot (`Snapshot<T>` in the TS reference).
///
/// The raw JSON payload is deliberately NOT kept in memory: it is only
/// needed to (re)write the disk snapshot, which the 200 path does from the
/// freshly fetched body before the models are moved in here. Dropping it
/// keeps the resident set to the parsed models instead of the (much larger)
/// verbatim catalog document.
///
/// The models are shared (`Arc`): serving the value or reading the snapshot
/// metadata under the lock clones the `Arc`, never the catalog.
#[derive(Clone)]
struct Snapshot<T> {
    scope: String,
    fetched_at: u64,
    etag: Option<String>,
    models: Arc<T>,
}

/// The disk form of a snapshot (`{url, scope, fetchedAt, etag?, payload}`),
/// borrowed: the write path serializes the fetched document in place instead
/// of deep-cloning the whole catalog first.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotFile<'a> {
    url: &'a str,
    scope: &'a str,
    fetched_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    etag: Option<&'a str>,
    payload: &'a serde_json::Value,
}

/// The owned form of [`SnapshotFile`], read back from disk.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSnapshot {
    url: String,
    scope: String,
    fetched_at: u64,
    #[serde(default)]
    etag: Option<String>,
    payload: serde_json::Value,
}

struct InFlight<T> {
    result: OnceLock<Option<T>>,
    notify: tokio::sync::Notify,
}

impl<T> InFlight<T> {
    fn new() -> Self {
        Self {
            result: OnceLock::new(),
            notify: tokio::sync::Notify::new(),
        }
    }
}

struct CacheState<T> {
    scope: Option<String>,
    snapshot: Option<Snapshot<T>>,
    pending: Option<Arc<InFlight<T>>>,
    last_attempt: Option<u64>,
    generation: u64,
}

/// Options for [`CatalogCache::refresh`].
#[derive(Default)]
pub struct RefreshOptions {
    /// Skip the hourly gating window (startup, picker open, auth change).
    pub force: bool,
}

/// The last-good cache for one catalog source.
pub struct CatalogCache<T> {
    url: Arc<str>,
    cache_path: Option<PathBuf>,
    fetcher: Arc<CatalogFetcher>,
    parse: CatalogParse<T>,
    state: Mutex<CacheState<T>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        // Epoch millis fit u64 for any real clock; overflow degrades to the
        // same default as an unreadable clock rather than truncating.
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

impl<T: Clone + Send + Sync + 'static> CatalogCache<T> {
    /// A cache for `url`, persisted beside `cache_path` when given.
    pub fn new(
        url: &str,
        cache_path: Option<PathBuf>,
        fetcher: Arc<CatalogFetcher>,
        parse: CatalogParse<T>,
    ) -> Self {
        if let Some(path) = cache_path.as_ref() {
            sweep_orphan_temps(path);
        }
        Self {
            url: Arc::from(url),
            cache_path,
            fetcher,
            parse,
            state: Mutex::new(CacheState {
                scope: None,
                snapshot: None,
                pending: None,
                last_attempt: None,
                generation: 0,
            }),
        }
    }

    /// The source URL this cache fetches.
    #[cfg(test)]
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    /// The disk cache path, when persistence is enabled.
    #[cfg(test)]
    pub(crate) fn cache_path(&self) -> Option<&Path> {
        self.cache_path.as_deref()
    }

    /// Serve the last-good snapshot for `scope`, loading and re-validating the
    /// disk snapshot on first access. A scope change discards the previous
    /// account's view entirely.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned (another thread panicked while
    /// holding the lock).
    #[allow(dead_code)] // kept for the cache API parity; only the test module drives it
    pub(crate) fn get(&self, scope: &str) -> Option<T> {
        self.get_shared(scope).map(|models| models.as_ref().clone())
    }

    /// [`Self::get`] without cloning the catalog: the shared snapshot value.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned (another thread panicked while
    /// holding the lock).
    #[allow(dead_code)] // kept for the cache API parity; only `get` drives it
    pub(crate) fn get_shared(&self, scope: &str) -> Option<Arc<T>> {
        let mut state = self.state.lock().unwrap();
        self.prepare_scope(&mut state, scope);
        let snapshot = state
            .snapshot
            .as_ref()
            .map(|snapshot| Arc::clone(&snapshot.models));
        drop(state);
        // Served from memory or the disk snapshot; never under the lock.
        tracing::debug!(
            event = "model_catalog_cache",
            source = &*self.url,
            scope,
            hit = snapshot.is_some(),
            path = ?self.cache_path,
        );
        snapshot
    }

    /// Move `state` to `scope`, loading and re-validating its disk snapshot
    /// on first access. Split from [`Self::get`] so a caller that only needs
    /// the snapshot metadata under the lock (the refresh etag) does not pay
    /// for a full clone of the catalog's models.
    fn prepare_scope(&self, state: &mut CacheState<T>, scope: &str) {
        if state.scope.as_deref() == Some(scope) {
            return;
        }
        state.scope = Some(scope.to_string());
        state.generation += 1;
        state.pending = None;
        state.snapshot = None;
        state.last_attempt = None;
        let Some(path) = self.cache_path.clone() else {
            return;
        };
        // Invalid or missing disk state falls back to the bundled catalog.
        match self.read_snapshot(&path, scope) {
            Ok(snapshot) => state.snapshot = Some(snapshot),
            Err(error) => tracing::debug!(
                event = "model_catalog_cache",
                path = %path.display(),
                message = crate::mcp::catalog::fetch::log_message(&error),
                "catalog cache snapshot rejected",
            ),
        }
    }

    /// Drop the snapshot for `scope` (401/403 revocation); other scopes keep
    /// their own snapshots.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned (another thread panicked while
    /// holding the lock).
    pub fn clear(&self, scope: &str) {
        let mut state = self.state.lock().unwrap();
        if state.scope.as_deref() != Some(scope) {
            return;
        }
        state.snapshot = None;
        if let Some(path) = &self.cache_path {
            if let Err(error) = std::fs::remove_file(path) {
                // Read-only cache directories do not prevent model discovery.
                tracing::debug!(path = %path.display(), %error, "catalog cache clear failed");
            }
        }
    }

    /// Refresh the snapshot for `scope`: coalesces with an in-flight refresh,
    /// skips fetches attempted less than an hour ago unless forced, and
    /// returns the last-good value on every failure path.
    ///
    /// # Panics
    ///
    /// Panics if the cache mutex is poisoned (another thread panicked while
    /// holding the lock). In debug builds, also panics if a refresh
    /// settles its shared result twice, which the current code never does.
    pub async fn refresh(&self, scope: &str, opts: RefreshOptions) -> Option<T> {
        enum Gate<T> {
            Coalesced(Arc<InFlight<T>>),
            Gated,
            // Only the etag is needed up front. The full snapshot is cloned
            // lazily on the 304 path in `drive_refresh`; the 200 path never
            // needs it.
            Start(Arc<InFlight<T>>, Option<String>, u64),
        }
        // The first-access disk load must still precede the gate, but the
        // models clone is only paid on the paths that serve the cached
        // value (offline / gated) — the fetch path used to discard it.
        let mut cached = None;
        // The mutex guard must never live across an await: decide under the
        // lock, then act outside it.
        let gate = {
            let mut state = self.state.lock().unwrap();
            self.prepare_scope(&mut state, scope);
            if is_catalog_offline() {
                cached = state
                    .snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.models.as_ref().clone());
                Gate::Gated
            } else {
                let coalesced = state
                    .pending
                    .clone()
                    .filter(|_| state.scope.as_deref() == Some(scope));
                if let Some(pending) = coalesced {
                    Gate::Coalesced(pending)
                } else {
                    let checked_at = state
                        .last_attempt
                        .or_else(|| state.snapshot.as_ref().map(|snapshot| snapshot.fetched_at));
                    let within_the_hour = checked_at.is_some_and(|at| {
                        let now = now_ms();
                        now >= at && now - at < CATALOG_REFRESH_INTERVAL_MS
                    });
                    if !opts.force && within_the_hour {
                        cached = state
                            .snapshot
                            .as_ref()
                            .map(|snapshot| snapshot.models.as_ref().clone());
                        Gate::Gated
                    } else {
                        state.last_attempt = Some(now_ms());
                        let inflight = Arc::new(InFlight::new());
                        state.pending = Some(Arc::clone(&inflight));
                        let etag = state
                            .snapshot
                            .as_ref()
                            .and_then(|snapshot| snapshot.etag.clone());
                        Gate::Start(inflight, etag, state.generation)
                    }
                }
            }
        };
        let (inflight, etag, generation) = match gate {
            Gate::Coalesced(pending) => return await_inflight(pending).await,
            Gate::Gated => return cached,
            Gate::Start(inflight, etag, generation) => (inflight, etag, generation),
        };
        // The driver owns the gate's settlement: a caller that drops
        // `refresh` mid-fetch (a bounded wait timing out) must not leave
        // the shared `pending` gate set with no settle left to run —
        // coalesced callers would await a notify that never comes. The
        // guard resolves the gate as a failed refresh and wakes every
        // waiter, keeping the fire-and-forget-safe contract.
        let _driver = SettleOnDrop {
            cache: self,
            inflight: Arc::clone(&inflight),
        };
        let result = self.drive_refresh(scope, etag, generation).await;
        {
            let mut state = self.state.lock().unwrap();
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| Arc::ptr_eq(pending, &inflight))
            {
                state.pending = None;
            }
        }
        if inflight.result.set(result.clone()).is_err() {
            // Only reachable if a future revision settles twice; the first
            // result stays authoritative for all coalesced callers.
            debug_assert!(false, "catalog refresh settled twice");
        }
        inflight.notify.notify_waiters();
        result
    }

    fn is_current(&self, scope: &str, generation: u64) -> bool {
        let state = self.state.lock().unwrap();
        state.scope.as_deref() == Some(scope) && state.generation == generation
    }

    async fn drive_refresh(&self, scope: &str, etag: Option<String>, generation: u64) -> Option<T> {
        let fetch = self.fetcher.fetch(&self.url, etag.as_deref());
        match fetch.await {
            Ok(FetchOutcome::NotModified) => {
                if !self.is_current(scope, generation) {
                    return None;
                }
                // A 304 has no body: reuse the snapshot behind the lock.
                // The in-memory snapshot no longer carries the raw payload,
                // so the disk file's `fetchedAt` is refreshed from the
                // stored payload (re-read from disk) to keep the on-disk
                // freshness marker advancing exactly as before.
                let previous = {
                    let state = self.state.lock().unwrap();
                    state.snapshot.clone()
                };
                let mut snapshot = previous?;
                snapshot.fetched_at = now_ms();
                let models = snapshot.models.as_ref().clone();
                let stored_payload = self
                    .cache_path
                    .as_ref()
                    .and_then(|path| {
                        crate::mcp::catalog::fetch::read_capped(
                            path,
                            crate::mcp::catalog::fetch::MAX_CACHE_FILE_BYTES,
                        )
                    })
                    .and_then(|bytes| serde_json::from_slice::<StoredSnapshot>(&bytes).ok())
                    .map(|stored| stored.payload);
                self.store_snapshot(scope, generation, snapshot, stored_payload.as_ref());
                Some(models)
            }
            Ok(FetchOutcome::Fresh { body, etag }) => {
                let payload: serde_json::Value = match serde_json::from_slice(&body) {
                    Ok(payload) => payload,
                    Err(error) => {
                        tracing::warn!(
                            event = "model_catalog_error",
                            source = &*self.url,
                            message = crate::mcp::catalog::fetch::log_message(&error.to_string()),
                        );
                        return self.keep_last_good(scope, generation);
                    }
                };
                let models = match (self.parse)(&payload, scope) {
                    Ok(models) => models,
                    Err(error) => {
                        tracing::warn!(
                            event = "model_catalog_error",
                            source = &*self.url,
                            path = ?self.cache_path,
                            message = crate::mcp::catalog::fetch::log_message(&error),
                        );
                        return self.keep_last_good(scope, generation);
                    }
                };
                if !self.is_current(scope, generation) {
                    return None;
                }
                let snapshot = Snapshot {
                    scope: scope.to_string(),
                    fetched_at: now_ms(),
                    etag,
                    models: Arc::new(models),
                };
                let served = snapshot.models.as_ref().clone();
                // Persist the disk snapshot from the freshly fetched body;
                // the in-memory snapshot keeps only the parsed models.
                self.store_snapshot(scope, generation, snapshot, Some(&payload));
                Some(served)
            }
            Err(error) => {
                if self.is_current(scope, generation)
                    && scope != PUBLIC_SCOPE
                    && matches!(error.status(), Some(401 | 403))
                {
                    self.clear(scope);
                    return None;
                }
                self.keep_last_good(scope, generation)
            }
        }
    }

    /// Every parse/fetch failure keeps the prior snapshot and returns it.
    fn keep_last_good(&self, scope: &str, generation: u64) -> Option<T> {
        if !self.is_current(scope, generation) {
            return None;
        }
        let state = self.state.lock().unwrap();
        state
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.models.as_ref().clone())
    }

    /// Publish a validated snapshot in memory and, when `payload` is given,
    /// on disk (mode 0600). The in-memory snapshot never carries the raw
    /// payload: `payload` is the document to persist (the 200 path passes the
    /// freshly fetched body; the 304 path re-reads it from disk so the
    /// on-disk `fetchedAt` keeps advancing). `generation` is re-checked under
    /// the lock: a concurrent scope switch that came back to `scope` must not
    /// let a stale snapshot be published.
    fn store_snapshot(
        &self,
        scope: &str,
        generation: u64,
        snapshot: Snapshot<T>,
        payload: Option<&serde_json::Value>,
    ) {
        // Serialize before the lock: the borrowed form writes the fetched
        // document without cloning the catalog.
        let write = match (&self.cache_path, payload) {
            (Some(path), Some(payload)) => {
                let stored = SnapshotFile {
                    url: &self.url,
                    scope: &snapshot.scope,
                    fetched_at: snapshot.fetched_at,
                    etag: snapshot.etag.as_deref(),
                    payload,
                };
                serde_json::to_vec(&stored).ok().map(|bytes| (path, bytes))
            }
            _ => None,
        };
        {
            let mut state = self.state.lock().unwrap();
            // A scope switch that came back to `scope` bumps the generation:
            // publishing then would resurrect a stale snapshot.
            if state.scope.as_deref() != Some(scope) || state.generation != generation {
                return;
            }
            state.snapshot = Some(snapshot);
        }
        if let Some((path, bytes)) = write {
            if let Err(error) = write_atomic(path, &bytes) {
                // Keep the validated in-memory snapshot if persistence fails.
                tracing::warn!(
                    event = "model_catalog_cache",
                    path = %path.display(),
                    message = crate::mcp::catalog::fetch::log_message(&error.to_string()),
                    "catalog cache write failed",
                );
            }
        }
    }

    /// Load + validate a disk snapshot through the parse function; only fully
    /// validated payloads are ever served.
    fn read_snapshot(&self, path: &Path, scope: &str) -> Result<Snapshot<T>, String> {
        let bytes = crate::mcp::catalog::fetch::read_capped(
            path,
            crate::mcp::catalog::fetch::MAX_CACHE_FILE_BYTES,
        )
        .ok_or_else(|| "catalog cache missing or exceeds the size cap".to_string())?;
        let stored: StoredSnapshot =
            serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        if stored.url.as_str() != self.url.as_ref() || stored.scope != scope {
            return Err("catalog cache belongs to another source or scope".into());
        }
        let models = (self.parse)(&stored.payload, scope)?;
        Ok(Snapshot {
            scope: stored.scope,
            fetched_at: stored.fetched_at,
            etag: stored.etag,
            models: Arc::new(models),
        })
    }
}

/// The driving refresh's settle guard: when the driver future is dropped
/// before settling, the shared gate is resolved as a failed refresh
/// (`None`) and every waiter is woken, so dropped refreshes can never
/// poison the coalescing gate for later callers.
struct SettleOnDrop<'a, T: Clone + Send + Sync + 'static> {
    cache: &'a CatalogCache<T>,
    inflight: Arc<InFlight<T>>,
}

impl<T: Clone + Send + Sync + 'static> Drop for SettleOnDrop<'_, T> {
    fn drop(&mut self) {
        // The happy path settles before dropping (no await between the
        // settle and the scope exit), so an unset result means the driver
        // was cancelled mid-fetch.
        if self.inflight.result.get().is_some() {
            return;
        }
        {
            let mut state = self.cache.state.lock().unwrap();
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| Arc::ptr_eq(pending, &self.inflight))
            {
                state.pending = None;
            }
        }
        let _ = self.inflight.result.set(None);
        self.inflight.notify.notify_waiters();
    }
}

/// Await an in-flight refresh's shared result.
async fn await_inflight<T: Clone>(inflight: Arc<InFlight<T>>) -> Option<T> {
    // `Notified` registers only on its first poll and `notify_waiters`
    // stores no permit: `enable()` before the result test closes the window
    // where the driver settles between the test and the first poll, which
    // would otherwise strand a coalesced waiter forever.
    let mut notified = Box::pin(inflight.notify.notified());
    loop {
        notified.as_mut().enable();
        if let Some(result) = inflight.result.get() {
            return result.clone();
        }
        notified.as_mut().await;
        if let Some(result) = inflight.result.get() {
            return result.clone();
        }
        notified.set(inflight.notify.notified());
    }
}

/// Atomic snapshot write: temp file + rename at mode 0600. The temp file
/// is unique per writer (`pid` + an in-process counter): the Rust daemon
/// runs one supervisor and many worker processes against one agent dir,
/// and a shared temp path would let concurrent fire-and-forget refreshes
/// truncate each other's temp file and publish a malformed snapshot. With
/// unique temps every rename publishes one writer's complete bytes (the
/// TS single-process reference never races here; the multi-process port
/// must).
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    #[cfg(unix)]
    let write = || {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)
    };
    #[cfg(not(unix))]
    let write = || {
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
    };
    // A failed write/rename must not leave `…-<pid>-<n>.tmp` debris beside
    // the snapshot.
    let _temp_guard = TempGuard(temp.clone());
    let mut file = write()?;
    file.write_all(bytes)?;
    file.flush()?;
    file.sync_all()?;
    std::fs::rename(&temp, path)
}

/// Removes the snapshot temp file on drop. After a successful rename the
/// path is already gone, so the removal is a no-op.
struct TempGuard(PathBuf);

impl Drop for TempGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Remove orphaned `…-<pid>-<n>.tmp` snapshots left behind by a writer that
/// died before its rename. `TempGuard` only covers the current process, so a
/// crashed worker's temp survives; sweep temps older than a day on cache open.
/// A day is far longer than any live write, so a concurrent writer's temp is
/// never mistaken for debris.
fn sweep_orphan_temps(path: &Path) {
    let Some(dir) = path.parent() else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(24 * 60 * 60))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().ends_with(".tmp") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified < cutoff);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The multi-process snapshot-write invariant (Macroscope on #2576):
    /// concurrent `write_atomic` writers publish one writer's complete
    /// bytes each (unique temp + atomic rename), so a reader racing the
    /// writers always parses a full document. The pre-fix shared temp path
    /// let one writer truncate another's temp file after the rename had
    /// already published it, tearing the published snapshot in place.
    #[test]
    fn concurrent_writers_never_publish_a_malformed_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        write_atomic(&path, br#"{"writer":0}"#).unwrap();
        std::thread::scope(|scope| {
            for writer in 0..4u8 {
                let path = &path;
                scope.spawn(move || {
                    for round in 0..200usize {
                        let payload = format!(
                            r#"{{"writer":{writer},"round":{round},"padding":"{}"}}"#,
                            "x".repeat(round % 7 * 512)
                        );
                        write_atomic(path, payload.as_bytes()).unwrap();
                    }
                });
            }
            scope.spawn(|| {
                for _ in 0..500usize {
                    let bytes = std::fs::read(&path).unwrap();
                    let parsed: serde_json::Value = serde_json::from_slice(&bytes)
                        .expect("the published snapshot always parses");
                    assert!(parsed.get("writer").is_some());
                    std::hint::spin_loop();
                }
            });
        });
        // Every rename consumed its temp: no writer litter remains.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }
}
