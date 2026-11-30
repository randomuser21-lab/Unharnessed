//! The remote plugins-catalog snapshot source for resolution: the validated
//! last-good disk cache (written by the fetch lane at
//! `<agent-dir>/mcp-service-catalog.v2.json`), else the packaged bundled
//! snapshot (`<package-dir>/mcp-services.bundled.json`), else nothing (no
//! catalog services). Read-only: fetching,
//! cadence, and cache writing live in the fetch lane; this module only
//! parses what is already on disk, fail-closed.
//!
//! The cache read mirrors TS `CatalogCache.get` over the fetch lane's disk
//! form (`{url, scope, fetchedAt, etag?, payload}`): the snapshot must
//! belong to THIS catalog url and the public scope, `fetchedAt` must be a
//! finite number, and it serves at ANY age — last-good, because a failed
//! refresh keeps yesterday's truth instead of inventing absence.
//! Historical cache locations (beside the agent files, and the
//! intermediate `catalog/` directory) stay readable so an upgrade never
//! costs a cold fetch.
//!
//! Parsed snapshots are cached per agent dir (keyed by the primary cache
//! path) together with the identity of every candidate file at the time of
//! parsing. An unchanged identity is a fast path that neither reads nor
//! parses the file; any change — including an atomic rename-in by the fetch
//! lane — invalidates the entry and forces a fresh read. A corrupt or
//! foreign file is cached as `None`, so the caller falls straight to the
//! bundled asset just as it did before the cache existed.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use serde::Deserialize;

use super::catalog_schema::{
    parse_plugins_catalog, CatalogCounts, McpServiceEntry, PluginsCatalog,
};
use uh_models::cache::PUBLIC_SCOPE;
use uh_models::fetch::MCP_SERVICE_CATALOG_URL;

/// The validated last-good disk cache the fetch lane (uh-models) writes;
/// the plugins side only reads it — fetching, cadence, and the cache write
/// live with the fetch layer.
pub const PLUGINS_CACHE_FILE: &str = "mcp-service-catalog.v2.json";

/// The snapshot envelope the fetch lane writes atomically (uh-models
/// `SnapshotFile`, the TS `CatalogCache` disk `Snapshot<T>`): `url`,
/// `scope`, `fetchedAt`, and the catalog document as `payload`. Keys the
/// reader does not need (the refresh `etag`) are tolerated, like the TS
/// reader.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotEnvelope {
    url: String,
    scope: String,
    fetched_at: f64,
    payload: serde_json::Value,
}

/// The catalog document shape (the private
/// `catalog_schema::CatalogFileEnvelope`, mirrored here with the same public
/// field types and `deny_unknown_fields`). Deserializing it straight from
/// the already-decoded snapshot `payload` removes the `Value -> Vec<u8> ->
/// Value` round trip the disk-cache read used to pay.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogPayload {
    version: u8,
    counts: CatalogCounts,
    entries: Vec<McpServiceEntry>,
}

/// Parse an already-decoded catalog payload with the same whole-file
/// fail-closed validation as `catalog_schema::parse_plugins_catalog`:
/// supported version, every entry valid, unique ids, sorted by server id.
/// Only the acceptance decision matters to the snapshot reader (it returns
/// `Option`, not the parser's human-readable error), so no error text is
/// produced here.
fn parse_plugins_catalog_value(value: serde_json::Value) -> Option<PluginsCatalog> {
    let envelope: CatalogPayload = serde_json::from_value(value).ok()?;
    if envelope.version != 1 && envelope.version != 2 {
        return None;
    }
    let mut entries = envelope.entries;
    for entry in &entries {
        entry.validate().ok()?;
    }
    let mut seen = HashSet::new();
    for entry in &entries {
        if !seen.insert(entry.server.clone()) {
            return None;
        }
    }
    entries.sort_by(|a, b| a.server.cmp(&b.server));
    Some(PluginsCatalog {
        version: envelope.version,
        counts: envelope.counts,
        entries,
    })
}

/// The validated catalog inside one snapshot file, when the file is a
/// well-formed snapshot of THIS catalog: the url and scope must match and
/// the payload must parse as a plugins catalog. Any age serves
/// (last-good); a snapshot for anything else is not this catalog's truth.
fn snapshot_catalog(bytes: &[u8]) -> Option<PluginsCatalog> {
    let envelope: SnapshotEnvelope = serde_json::from_slice(bytes).ok()?;
    if envelope.url != MCP_SERVICE_CATALOG_URL
        || envelope.scope != PUBLIC_SCOPE
        || !envelope.fetched_at.is_finite()
    {
        return None;
    }
    parse_plugins_catalog_value(envelope.payload)
}

/// File identity used for cache invalidation: device + inode catch an
/// atomic rename-in of a fresh snapshot, while length + mtime catch an
/// in-place rewrite. `None` means the candidate file was absent.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    mtime: SystemTime,
    #[cfg(unix)]
    ctime: SystemTime,
}

impl FileIdentity {
    fn of(meta: &std::fs::Metadata) -> Self {
        Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.modified().unwrap_or(UNIX_EPOCH),
            #[cfg(unix)]
            ctime: UNIX_EPOCH + Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32),
        }
    }
}

/// One process-global slot per agent dir's primary cache path. `identities`
/// are the identities of ALL candidates (in `cache_candidates` order) at
/// the moment `catalog` was parsed; a `None` catalog means none of them
/// validated. Keeping every candidate's identity — not just the primary's —
/// makes a change to a historical file fail closed too.
struct CachedCatalog {
    identities: Vec<Option<FileIdentity>>,
    catalog: Option<Arc<PluginsCatalog>>,
}

fn catalog_cache() -> &'static Mutex<HashMap<PathBuf, CachedCatalog>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, CachedCatalog>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The cache file candidates in TS order: the primary path inside the
/// agent dir first, then the historical locations beside the agent files
/// and in the intermediate `catalog/` directory (read-only fallbacks).
fn cache_candidates(agent_dir: &Path) -> Vec<PathBuf> {
    let mut candidates = vec![agent_dir.join(PLUGINS_CACHE_FILE)];
    if let Some(parent) = agent_dir.parent() {
        candidates.push(parent.join(PLUGINS_CACHE_FILE));
        candidates.push(parent.join("catalog").join(PLUGINS_CACHE_FILE));
    }
    candidates
}

/// Read and parse the first usable candidate. An unusable candidate falls
/// through to the next one, mirroring TS `CatalogCache.get`.
fn read_candidates_and_parse(candidates: &[PathBuf]) -> Option<PluginsCatalog> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if let Some(catalog) = snapshot_catalog(&bytes) {
                return Some(catalog);
            }
            // An unusable candidate falls through to the next one.
        }
    }
    None
}

/// Read the best available remote snapshot (the validated disk cache, then
/// the bundled asset). Every parse error yields `None` — the caller
/// resolves no catalog services and never surfaces the error into a
/// session.
pub fn remote_plugins_snapshot(agent_dir: &Path) -> Option<PluginsCatalog> {
    // The cross-crate seam (`RemoteCatalogSourceFn`) hands the catalog back
    // by value; clone the resolved `Arc` once here, at the boundary, so the
    // cache and bundled paths only ever clone an `Arc` internally.
    cache_plugins_snapshot(agent_dir)
        .or_else(bundled_plugins_snapshot)
        .map(|catalog| (*catalog).clone())
}

/// The validated last-good disk cache: the primary path inside the agent
/// dir, then the historical locations. The packaged bundle is deliberately
/// NOT part of this read — the cache alone answers whether the fetch
/// lane's truth is on disk.
///
/// Cheap identity checks guard the expensive read/parse. A hit with an
/// unchanged identity returns the cached parse; a miss (first read, or an
/// out-of-band change to any candidate) re-reads and replaces the slot,
/// caching `None` when nothing validates so the bundled fallback still
/// applies without a repeated parse.
fn cache_plugins_snapshot(agent_dir: &Path) -> Option<Arc<PluginsCatalog>> {
    let candidates = cache_candidates(agent_dir);
    let primary = candidates[0].clone();
    let identities: Vec<Option<FileIdentity>> = candidates
        .iter()
        .map(|path| std::fs::metadata(path).ok().as_ref().map(FileIdentity::of))
        .collect();

    let mut cache = catalog_cache().lock().unwrap();
    if let Some(hit) = cache.get(&primary) {
        if hit.identities == identities {
            return hit.catalog.clone();
        }
    }
    let catalog = read_candidates_and_parse(&candidates).map(Arc::new);
    cache.insert(
        primary,
        CachedCatalog {
            identities,
            catalog: catalog.clone(),
        },
    );
    catalog
}

/// The packaged bundled snapshot (`UNHARNESSED_PACKAGE_DIR` override included): the
/// build-time asset the packer ships beside the executable, read through
/// the fetch lane's asset reader (same package-dir resolution).
pub fn bundled_plugins_snapshot() -> Option<Arc<PluginsCatalog>> {
    // Parse the packaged asset once per process and hand out cheap `Arc`
    // clones: a cold call with no disk cache clones an `Arc` (~0.02 ms)
    // instead of re-reading and re-parsing the whole catalog (~1.3-2.3 ms).
    static BUNDLED: OnceLock<Option<Arc<PluginsCatalog>>> = OnceLock::new();
    BUNDLED
        .get_or_init(|| {
            let assets = uh_models::bundled::BundledAssets::at_package_root();
            let raw = assets.read_mcp_services()?;
            parse_plugins_catalog(raw.as_bytes()).ok().map(Arc::new)
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real shipped catalog fixture (the same payload the fetch lane
    /// caches), wrapped in the fetch lane's snapshot envelope.
    fn snapshot_file(entries: &serde_json::Value) -> Vec<u8> {
        let snapshot = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1_790_082_036_135_u64,
            "etag": "W/\"abc\"",
            "payload": {
                "version": 2,
                "counts": { "total": 1 },
                "entries": entries.clone(),
            }
        });
        serde_json::to_vec(&snapshot).expect("serialize snapshot")
    }

    fn cache_only_entry() -> serde_json::Value {
        serde_json::json!({
            "server": "cache-only", "service": "cache-only", "label": "Cache Only",
            "url": "https://cache-only.example/mcp", "aliases": [],
            "transport": { "type": "http", "url": "https://cache-only.example/mcp" },
            "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
            "setup": { "status": "ready" },
            "verification": { "status": "unverified" },
            "legacyBuiltin": false, "provenance": [{ "source": "prime" }]
        })
    }

    /// The fetch lane's disk form serves: the `~/.unharnessed/
    /// mcp-service-catalog.v2.json` the fetch writes is this snapshot
    /// envelope, NOT the bare catalog document — a reader that expects
    /// the bare shape finds nothing and every installed service pins as
    /// "catalog source unavailable".
    #[test]
    fn snapshot_envelope_serves() {
        let bytes = snapshot_file(&serde_json::json!([cache_only_entry()]));
        let snapshot = snapshot_catalog(&bytes).expect("the fetch lane's snapshot serves");
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.server == "cache-only"));
    }

    /// Last-good: TS `CatalogCache.get` serves a snapshot at ANY age — the
    /// refresh cadence belongs to the fetch lane, and an old snapshot is
    /// yesterday's truth, never invented absence.
    #[test]
    fn snapshot_serves_at_any_age() {
        let ancient = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": {
                "version": 2,
                "counts": {},
                "entries": [cache_only_entry()],
            }
        });
        let bytes = serde_json::to_vec(&ancient).expect("serialize snapshot");
        assert!(snapshot_catalog(&bytes).is_some());
    }

    /// A snapshot for another url or scope, a document that is not a
    /// snapshot at all (a bare catalog file dropped at the cache path),
    /// a non-number `fetchedAt`, or a payload that is not a catalog:
    /// never this catalog's truth — the reader falls to the next
    /// candidate and the bundled asset.
    #[test]
    fn foreign_snapshots_never_serve() {
        let entries = serde_json::json!([cache_only_entry()]);
        let other_url = serde_json::json!({
            "url": "https://example.com/other-catalog.json",
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": { "version": 2, "counts": {}, "entries": entries }
        });
        assert!(snapshot_catalog(&other_url.to_string().into_bytes()).is_none());
        let other_scope = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": "private",
            "fetchedAt": 1,
            "payload": { "version": 2, "counts": {}, "entries": entries }
        });
        assert!(snapshot_catalog(&other_scope.to_string().into_bytes()).is_none());
        // A bare catalog document is not the fetch lane's snapshot form.
        let bare = serde_json::json!({ "version": 2, "counts": {}, "entries": entries });
        assert!(snapshot_catalog(&bare.to_string().into_bytes()).is_none());
        let stringy_fetched_at = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": "1790082036135",
            "payload": { "version": 2, "counts": {}, "entries": entries }
        });
        assert!(snapshot_catalog(&stringy_fetched_at.to_string().into_bytes()).is_none());
        let broken_payload = serde_json::json!({
            "url": MCP_SERVICE_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": { "version": 2, "counts": {}, "entries": [{ "server": "nope" }] }
        });
        assert!(snapshot_catalog(&broken_payload.to_string().into_bytes()).is_none());
        assert!(snapshot_catalog(b"not json").is_none());
    }

    /// The primary path wins; only when it is unusable do the historical
    /// locations beside the agent files and under `catalog/` serve (an
    /// upgrade never costs a cold fetch).
    #[test]
    fn historical_locations_read_after_the_primary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        // No cache anywhere: nothing serves from disk, so the resolution
        // sees no remote slice (the compiled built-ins still resolve, and
        // the packaged bundle is a separate fallback).
        assert!(cache_plugins_snapshot(&agent).is_none());

        // A snapshot at the historical location beside the agent files serves.
        std::fs::write(
            dir.path().join(PLUGINS_CACHE_FILE),
            snapshot_file(&serde_json::json!([cache_only_entry()])),
        )
        .expect("write the historical-location snapshot");
        let snapshot = cache_plugins_snapshot(&agent).expect("the historical location serves");
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.server == "cache-only"));

        // The primary path wins over the historical ones.
        std::fs::write(
            agent.join(PLUGINS_CACHE_FILE),
            snapshot_file(&serde_json::json!([cache_only_entry(), {
                "server": "primary-only", "service": "primary-only",
                "label": "Primary Only", "url": "https://primary-only.example/mcp",
                "aliases": [],
                "transport": { "type": "http", "url": "https://primary-only.example/mcp" },
                "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
                "setup": { "status": "ready" },
                "verification": { "status": "unverified" },
                "legacyBuiltin": false, "provenance": [{ "source": "prime" }]
            }])),
        )
        .expect("write primary snapshot");
        let snapshot = cache_plugins_snapshot(&agent).expect("the primary path serves");
        assert!(snapshot
            .entries
            .iter()
            .any(|entry| entry.server == "primary-only"));
    }

    /// Pure parser parity: the decoded-Value path used by the disk cache
    /// accepts exactly the payloads the byte path (fetch lane / bundled
    /// asset) accepts. The failures enumerated here are the real fixture,
    /// an unsupported version, a duplicate id, a broken entry, an unknown
    /// envelope key, and a non-object document.
    #[test]
    fn value_parser_matches_byte_parser() {
        let fixture = include_str!("../../tests/fixtures/mcp/plugins-catalog.v2.json");
        let from_bytes = parse_plugins_catalog(fixture.as_bytes()).expect("fixture parses");
        let value: serde_json::Value = serde_json::from_str(fixture).expect("fixture is JSON");
        let from_value = parse_plugins_catalog_value(value).expect("value parses");
        assert_eq!(from_value.version, from_bytes.version);
        assert_eq!(from_value.counts.total, from_bytes.counts.total);
        assert_eq!(from_value.entries, from_bytes.entries);

        let bad_payloads = [
            serde_json::json!({ "version": 3, "counts": {}, "entries": [] }),
            serde_json::json!({ "version": 2, "counts": {}, "entries": [
                cache_only_entry(), cache_only_entry()
            ] }),
            serde_json::json!({ "version": 2, "counts": {}, "entries": [{ "server": "nope" }] }),
            serde_json::json!({ "version": 2, "counts": {}, "entries": [], "surprise": 1 }),
            serde_json::json!("not an object"),
        ];
        for payload in bad_payloads {
            let bytes = serde_json::to_vec(&payload).expect("serialize payload");
            assert_eq!(
                parse_plugins_catalog(&bytes).is_ok(),
                parse_plugins_catalog_value(payload).is_some(),
                "byte path and decoded-Value path must agree"
            );
        }
    }

    /// A rewrite (or atomic rename-in) changes the file identity, so a
    /// cached parse can never survive an out-of-band write.
    #[test]
    fn identity_changes_on_rewrite() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join(PLUGINS_CACHE_FILE);
        std::fs::write(&file, b"first").expect("write");
        let first = FileIdentity::of(&std::fs::metadata(&file).expect("metadata"));
        std::fs::write(&file, b"a considerably longer second snapshot").expect("rewrite");
        let second = FileIdentity::of(&std::fs::metadata(&file).expect("metadata"));
        assert_ne!(first, second, "a rewritten file must invalidate the cache");
    }

    /// End-to-end cache behavior on the real `cache_plugins_snapshot` path:
    /// a stable file hits the cached parse, an out-of-band rewrite replaces
    /// it with the new truth, and a corrupt rewrite fails closed instead of
    /// serving the stale entry.
    #[test]
    fn cached_snapshot_tracks_out_of_band_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = dir.path().join("agent");
        std::fs::create_dir_all(&agent).expect("agent dir");
        let path = agent.join(PLUGINS_CACHE_FILE);

        std::fs::write(
            &path,
            snapshot_file(&serde_json::json!([cache_only_entry()])),
        )
        .expect("write first snapshot");
        let first = cache_plugins_snapshot(&agent).expect("first snapshot serves");
        let cached = cache_plugins_snapshot(&agent).expect("cached snapshot serves");
        assert_eq!(first.entries, cached.entries);

        // Two entries make the rewrite unmistakably different in length (and
        // therefore identity), even on coarse-mtime filesystems.
        let rewritten = snapshot_file(&serde_json::json!([
            cache_only_entry(),
            {
                "server": "rewritten", "service": "rewritten", "label": "Rewritten",
                "url": "https://rewritten.example/mcp", "aliases": [],
                "transport": { "type": "http", "url": "https://rewritten.example/mcp" },
                "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
                "setup": { "status": "ready" },
                "verification": { "status": "unverified" },
                "legacyBuiltin": false, "provenance": [{ "source": "prime" }]
            }
        ]));
        std::fs::write(&path, rewritten).expect("rewrite snapshot out of band");
        let fresh = cache_plugins_snapshot(&agent).expect("rewritten snapshot serves");
        assert!(fresh
            .entries
            .iter()
            .any(|entry| entry.server == "rewritten"));
        assert_eq!(fresh.entries.len(), 2);

        // A corrupt rewrite must not surface the previous value.
        std::fs::write(&path, b"not json").expect("corrupt snapshot out of band");
        assert!(cache_plugins_snapshot(&agent).is_none());
    }
}
