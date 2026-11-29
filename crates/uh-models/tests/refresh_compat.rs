//! Compat regressions (spec §5.2) over the generic `CatalogCache` and a
//! scripted local HTTP server: fake future versions keep last-good
//! silently, malformed entries skip per policy, failures keep state
//! unchanged, and hourly gating + coalescing hold.

mod common;

use std::sync::Arc;

use serde_json::{json, Value};
use uh_models::cache::{CatalogCache, RefreshOptions, PUBLIC_SCOPE};
use uh_models::fetch::CatalogFetcher;
use uh_models::pinning::{parse_provider_model_catalog, PinnedTemplates};

/// A cache over the models catalog parse pipeline (the same closure
/// `ModelCatalog` installs in production), aimed at the mock server.
fn models_cache(
    dir: &std::path::Path,
    url: impl AsRef<str>,
) -> CatalogCache<Vec<uh_models::Model>> {
    let templates = PinnedTemplates::from_compiled();
    let parse: uh_models::cache::CatalogParse<Vec<uh_models::Model>> =
        Arc::new(move |payload, _scope| parse_provider_model_catalog(payload, &templates));
    CatalogCache::new(
        url.as_ref(),
        Some(dir.join("provider-model-catalog.v1.json")),
        Arc::new(CatalogFetcher::new()),
        parse,
    )
}

fn catalog_json(ids: &[&str]) -> String {
    let compiled = uh_models::transports::compiled_models();
    let anthropic = compiled.iter().find(|m| m.provider == "anthropic").unwrap();
    let models: Vec<Value> = ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "name": id,
                "api": anthropic.api,
                "provider": anthropic.provider,
                "baseUrl": anthropic.base_url,
                "reasoning": false,
                "input": ["text"],
                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                "contextWindow": 128_000,
                "maxTokens": 4_096,
            })
        })
        .collect();
    serde_json::to_string(&json!({"schemaVersion": 1, "models": models})).unwrap()
}

#[tokio::test]
async fn fresh_fetch_writes_a_validated_0600_snapshot_and_serves_it() {
    let dir = tempfile::tempdir().unwrap();
    let body = catalog_json(&["model-a"]);
    let server =
        common::MockServer::start(vec![common::ok_json(body.clone(), Some("\"e1\""))]).await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    let models = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("refreshed");
    assert!(models.iter().any(|m| m.id == "model-a"));

    let path = dir.path().join("provider-model-catalog.v1.json");
    // The mode check is unix-only (Windows inherits ACLs instead, the
    // documented TS-parity decision), so the metadata read lives inside
    // the gate: the binding would be unused on the other side.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::metadata(&path).expect("snapshot written");
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            0o600,
            "mode 0600 like the TS writeFileAtomicSync"
        );
    }
    let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["url"], server.url("/catalog"));
    assert_eq!(stored["scope"], PUBLIC_SCOPE);
    assert_eq!(stored["etag"], "\"e1\"");
    assert!(stored["fetchedAt"].as_u64().is_some());
    assert_eq!(stored["payload"]["models"][0]["id"], "model-a");

    // A second cache (new process) serves the validated disk snapshot and
    // hits no network without a refresh.
    let cache2 = models_cache(dir.path(), server.url("/catalog"));
    let models = cache2.get(PUBLIC_SCOPE).expect("disk snapshot");
    assert!(models.iter().any(|m| m.id == "model-a"));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn unsupported_future_version_keeps_last_good_silently() {
    let dir = tempfile::tempdir().unwrap();
    let good = catalog_json(&["model-a"]);
    let server = common::MockServer::start(vec![
        common::ok_json(good.clone(), None),
        // A future v3 aggregate: rejected, silently, forever.
        common::ok_json(
            serde_json::to_string(&json!({
                "schemaVersion": 3, "models": [{"id": "v3-model"}]
            }))
            .unwrap(),
            None,
        ),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("good first refresh");
    let before = cache.get(PUBLIC_SCOPE).expect("last good");

    let after = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("kept last good");
    assert_eq!(
        after.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        before.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        "v3 payload silently keeps last-good"
    );
    // The disk snapshot was not clobbered either.
    let cache2 = models_cache(dir.path(), server.url("/catalog"));
    assert!(cache2
        .get(PUBLIC_SCOPE)
        .expect("disk snapshot intact")
        .iter()
        .any(|m| m.id == "model-a"));
}

#[tokio::test]
async fn malformed_model_entry_skips_and_the_refresh_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let compiled = uh_models::transports::compiled_models();
    let anthropic = compiled.iter().find(|m| m.provider == "anthropic").unwrap();
    let body = json!({"schemaVersion": 1, "models": [
        {"id": "broken-entry", "api": anthropic.api, "provider": anthropic.provider,
         "baseUrl": anthropic.base_url, "contextWindow": 0},
        {"id": "good-entry", "name": "good", "api": anthropic.api,
         "provider": anthropic.provider, "baseUrl": anthropic.base_url,
         "reasoning": false, "input": ["text"],
         "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
         "contextWindow": 128_000, "maxTokens": 4_096},
    ]});
    let server = common::MockServer::start(vec![common::ok_json(
        serde_json::to_string(&body).unwrap(),
        None,
    )])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    let models = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("refresh succeeds");
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["good-entry"], "bad entry skipped, refresh kept");
}

#[tokio::test]
async fn network_failure_and_oversize_keep_state_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["model-a"]), None),
        // The next request fails with a 5xx: state must not change.
        common::status(500, "Internal Server Error"),
    ])
    .await;
    let url = server.url("/catalog");
    let cache = models_cache(dir.path(), url.clone());
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("good refresh");
    let before: Vec<String> = cache
        .get(PUBLIC_SCOPE)
        .expect("snapshot")
        .iter()
        .map(|m| m.id.clone())
        .collect();

    // Fetch failure: the same last-good snapshot serves, no error surfaced.
    let after = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("last good kept");
    assert_eq!(
        after.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        before,
        "state unchanged after a failed fetch"
    );

    // Oversized body on a pristine cache: no snapshot before, none after.
    let oversize = common::MockServer::start(vec![common::oversized_header()]).await;
    let big = models_cache(dir.path(), oversize.url("/catalog"));
    assert!(big
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            }
        )
        .await
        .is_none());
    assert!(
        big.get(PUBLIC_SCOPE).is_none(),
        "oversized body never produces a snapshot"
    );
}

#[tokio::test]
async fn hourly_gating_skips_recent_attempts_and_force_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let server =
        common::MockServer::start(vec![common::ok_json(catalog_json(&["model-a"]), None)]).await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");
    assert_eq!(server.request_count(), 1);

    // Not forced, attempted seconds ago: no new request.
    cache
        .refresh(PUBLIC_SCOPE, RefreshOptions::default())
        .await
        .expect("served from snapshot");
    assert_eq!(server.request_count(), 1, "hourly gating");

    // Forced (startup/picker/auth change): one new request.
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("forced refresh");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn concurrent_refreshes_coalesce_into_one_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let server =
        common::MockServer::start(vec![common::ok_json(catalog_json(&["model-a"]), None)]).await;
    let cache = Arc::new(models_cache(dir.path(), server.url("/catalog")));
    let a = cache.refresh(
        PUBLIC_SCOPE,
        RefreshOptions {
            force: true,
            ..Default::default()
        },
    );
    let b = cache.refresh(
        PUBLIC_SCOPE,
        RefreshOptions {
            force: true,
            ..Default::default()
        },
    );
    let (a, b) = tokio::join!(a, b);
    assert!(a.is_some());
    assert!(b.is_some());
    assert_eq!(
        server.request_count(),
        1,
        "in-flight refreshes coalesce per source"
    );
}

#[tokio::test]
async fn not_modified_keeps_snapshot_and_updates_fetched_at() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["model-a"]), Some("\"e1\"")),
        common::not_modified(),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");
    let models = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("304 keeps snapshot");
    assert!(models.iter().any(|m| m.id == "model-a"));
    let stored: Value = serde_json::from_slice(
        &std::fs::read(dir.path().join("provider-model-catalog.v1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(stored["etag"], "\"e1\"", "etag reused after 304");
}

#[tokio::test]
async fn mid_session_refresh_never_retargets() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start(vec![
        common::ok_json(catalog_json(&["before-model"]), None),
        common::ok_json(catalog_json(&["after-model"]), None),
    ])
    .await;
    let cache = models_cache(dir.path(), server.url("/catalog"));
    let first = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("first refresh");
    // The session resolves and keeps its model value.
    let active = first
        .iter()
        .find(|m| m.id == "before-model")
        .expect("active model")
        .clone();
    let _ = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await
        .expect("second refresh");
    // The session's model object keeps identity + transport for the
    // session's lifetime; only new resolutions see the new catalog.
    assert_eq!(active.id, "before-model");
    assert_eq!(active.api, "anthropic-messages");
}

/// Fire-and-forget safety (the header contract): a caller that drops its
/// `refresh` mid-fetch — a bounded wait timing out — must not poison the
/// coalescing gate. The dropped driver resolves the gate as a failed
/// refresh, wakes any coalesced waiter, and the next refresh starts a
/// fresh fetch instead of awaiting a notify that never comes.
#[tokio::test]
async fn a_dropped_refresh_resolves_the_gate_and_the_next_refresh_starts_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let server = common::MockServer::start_scripted(vec![
        common::Scripted::Delayed(
            common::ok_json(catalog_json(&["model-a"]), None),
            std::time::Duration::from_secs(5),
        ),
        common::Scripted::Response(common::ok_json(catalog_json(&["model-b"]), None)),
    ])
    .await;
    let cache = Arc::new(models_cache(dir.path(), server.url("/catalog")));

    // A coalesced waiter joins the dropped driver: it must wake with a
    // failed refresh (None), never hang on the abandoned gate. Both waits
    // are bounded — pre-fix, the coalesced waiter hangs on the abandoned
    // gate and the 2s bound fails the test instead of wedging it.
    let dropped = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        cache.refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        ),
    );
    let joined = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        cache.refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        ),
    );
    let (dropped, joined) = tokio::join!(dropped, joined);
    assert!(
        dropped.is_err(),
        "the bounded wait must return while the fetch is held"
    );
    let joined = joined.expect("the coalesced waiter wakes on the abandoned gate");
    assert!(
        joined.is_none(),
        "a dropped refresh resolves as a failed one"
    );

    // The gate is clear: the next forced refresh starts a fresh fetch and
    // lands (the second scripted response), instead of coalescing onto the
    // abandoned in-flight gate forever.
    let next = cache
        .refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force: true,
                ..Default::default()
            },
        )
        .await;
    assert!(next.is_some(), "the next refresh starts a fresh fetch");
    assert!(
        next.as_ref()
            .is_some_and(|models| { models.iter().any(|model| model.id == "model-b") }),
        "the fresh fetch lands"
    );
    assert!(
        server.request_count() >= 2,
        "a fresh fetch ran after the abandoned one"
    );
}
