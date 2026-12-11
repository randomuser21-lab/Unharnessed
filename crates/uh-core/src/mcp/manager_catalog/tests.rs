//! The manager-catalog unit battery: the resolution order and the
//! endpoint pinning. (The paste-install and OAuth-grant tests were
//! removed with those credential flows.)
use super::*;
use crate::mcp::catalog_schema::{parse_plugins_catalog, McpServiceEntry};
use crate::mcp::connection_store::new_pending_record;
use crate::mcp::connection_store::McpRecordStatus as RecordStatus;
use crate::mcp::now_ms;
use crate::mcp::McpManagerOptions;
use crate::mcp::McpServerConfig;
use std::collections::HashMap;
use std::path::PathBuf;

/// The REAL shipped catalog payload projected to the v2 client contract.
const REAL_PAYLOAD: &str = include_str!("../../../tests/fixtures/mcp/plugins-catalog.v2.json");

fn real_catalog() -> crate::mcp::catalog_schema::PluginsCatalog {
    parse_plugins_catalog(REAL_PAYLOAD.as_bytes()).expect("fixture parses")
}

fn entry_json(server: &str, url: &str) -> serde_json::Value {
    serde_json::json!({
        "server": server, "service": server, "label": server, "url": url,
        "aliases": [],
        "transport": { "type": "http", "url": url },
        "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
        "setup": { "status": "ready" },
        "verification": { "status": "unverified" },
        "legacyBuiltin": false, "provenance": [{ "source": "prime" }],
        "oauth": { "kind": "oauth" }
    })
}

fn catalog_from_entries(entries: &[serde_json::Value]) -> Vec<McpServiceEntry> {
    let doc = serde_json::json!({ "version": 2, "counts": {}, "entries": entries });
    parse_plugins_catalog(doc.to_string().as_bytes())
        .expect("test catalog parses")
        .entries
}

fn no_user_servers() -> Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync> {
    Box::new(|| None)
}

fn manager_with_remote(agent_dir: PathBuf, remote: Vec<McpServiceEntry>) -> McpManager {
    McpManager::new(McpManagerOptions {
        // File-backed store in the agent dir: credentials persist across
        // manager instances like the product paths.
        auth_storage: crate::auth::AuthStorage::create(&agent_dir),
        get_user_servers: no_user_servers(),
        agent_dir: Some(agent_dir),
        get_catalog_sources: None,
        remote_source: Some(Box::new(move || {
            let entries = remote.clone();
            Some(crate::mcp::catalog_schema::PluginsCatalog {
                version: 2,
                counts: crate::mcp::catalog_schema::CatalogCounts::default(),
                entries,
            })
        })),
    })
}

/// Resolution order, first wins per id: local > remote.
#[test]
fn resolution_order_local_remote() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let local = serde_json::json!({
        "version": 1,
        "entries": [
            {
                "server": "my-local", "service": "my-local", "label": "My Local",
                "url": "https://my-local.example/mcp", "aliases": [],
                "transport": { "type": "http", "url": "https://my-local.example/mcp" },
                "auth": { "strategy": "oauth", "clientRegistration": "dynamic" },
                "setup": { "status": "ready" },
                "verification": { "status": "unverified" },
                "legacyBuiltin": false,
                "provenance": [{ "source": "user" }]
            }
        ]
    });
    std::fs::write(
        agent_dir.path().join("mcp-services.json"),
        local.to_string(),
    )
    .expect("write local source");
    let remote = catalog_from_entries(&[
        entry_json("my-local", "https://remote-wins.example/mcp"),
        entry_json("remote-only", "https://remote-only.example/mcp"),
    ]);
    let manager = manager_with_remote(agent_dir.path().to_path_buf(), remote);
    let descriptors = manager.service_descriptors();
    // Local source wins per id over the remote catalog; the shadowed
    // remote entry surfaces as a diagnostic (never silently rebinds).
    let my_local = descriptors
        .iter()
        .find(|service| service.service_id == "my-local")
        .expect("local entry resolved");
    assert!(
        my_local.local_source,
        "diagnostics: {:?}",
        manager.service_catalog_diagnostics()
    );
    assert_eq!(
        my_local.transport.endpoint(),
        Some("https://my-local.example/mcp")
    );
    assert!(
        manager
            .service_catalog_diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.contains("my-local")),
        "the id collision is visible: {:?}",
        manager.service_catalog_diagnostics()
    );
    // Remote entries resolve as discovery-only.
    assert!(descriptors
        .iter()
        .any(|service| service.service_id == "remote-only"));
    // The remote-only entry is never connectable through a user server
    // shadow until the user owns the id (dead shadows are dropped in
    // views).
    assert!(descriptors
        .iter()
        .find(|service| service.service_id == "remote-only")
        .expect("remote-only")
        .transport
        .endpoint()
        .is_some());
}

/// ENDPOINT PINNING: an installed connection keeps its approved record
/// endpoint even when the catalog URL changes afterwards — for config
/// serving (dispatch), for views, and for management.
#[test]
fn installed_connections_are_endpoint_pinned_across_catalog_url_changes() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let endpoint_a = "https://service-a.example/mcp";
    let endpoint_b = "https://service-b.example/mcp";
    // Install a connected record at endpoint A.
    let mut manager = manager_with_remote(
        agent_dir.path().to_path_buf(),
        catalog_from_entries(&[entry_json("pinned-service", endpoint_a)]),
    );
    let mut store = manager.connection_store.lock().unwrap();
    store
        .upsert(&new_pending_record(
            "pinned-service",
            "pinned-service",
            "pinned-service",
            endpoint_a,
        ))
        .map_err(|_| ())
        .unwrap();
    // Make the record connected (a verified handshake in the past).
    {
        let mut record = store.get("pinned-service").cloned().unwrap();
        record.status = RecordStatus::Connected;
        record.verified_at = Some(now_ms());
        store.upsert(&record).map_err(|_| ()).unwrap();
    }
    drop(store);
    // Re-resolve at endpoint A: the integration serves A.
    manager.refresh();
    assert_eq!(
        manager.integration_endpoint("pinned-service").as_deref(),
        Some(endpoint_a),
        "dispatch config serves the installed endpoint"
    );
    // The catalog moves to endpoint B.
    let manager = {
        std::mem::drop(manager);
        manager_with_remote(
            agent_dir.path().to_path_buf(),
            catalog_from_entries(&[entry_json("pinned-service", endpoint_b)]),
        )
    };
    // The connection keeps its approved endpoint for BOTH dispatch and
    // management — even though the catalog URL changed.
    assert_eq!(
        manager.integration_endpoint("pinned-service").as_deref(),
        Some(endpoint_a),
        "the pin survives the catalog URL change"
    );
    // And the record remains manageable: the live view still lists it.
    let _pinned_view = manager
        .service_catalog_views()
        .into_iter()
        .find(|view| view.service_id == "pinned-service")
        .expect("the pinned connection stays manageable");
}

/// A vanished source keeps a durable pin built from the record: the
/// connection stays manageable and is NEVER one-click connectable.
#[test]
fn vanished_sources_pin_from_the_record_and_stay_manageable() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let endpoint = "https://vanished.example/mcp";
    let manager = manager_with_remote(
        agent_dir.path().to_path_buf(),
        catalog_from_entries(&[entry_json("vanished-service", endpoint)]),
    );
    let mut store = manager.connection_store.lock().unwrap();
    store
        .upsert(&new_pending_record(
            "vanished-service",
            "vanished-service",
            "Vanished",
            endpoint,
        ))
        .map_err(|_| ())
        .unwrap();
    drop(store);
    // The catalog source vanishes entirely.
    let manager = manager_with_remote(agent_dir.path().to_path_buf(), Vec::new());
    let pinned = manager
        .service_descriptor("vanished-service")
        .expect("pinned from the record");
    assert!(pinned.pinned_from_record);
    assert_eq!(pinned.transport.endpoint(), Some(endpoint));
    // Still manageable (live view row below).
    let vanished_view = manager
        .service_catalog_views()
        .into_iter()
        .find(|view| view.service_id == "vanished-service")
        .expect("the pinned connection stays manageable (verify/disconnect)");
    assert_eq!(vanished_view.connection_status.as_str(), "not_connected");
}

/// The pinned-definition hint needs PROOF: a record whose service is
/// missing from a VALIDATED remote snapshot is genuinely gone (TS's
/// always-in-hand catalog proves the same absence), so the card shows
/// the byte-exact TS hint.
#[test]
fn pinned_hint_shows_when_a_snapshot_proves_the_service_gone() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let endpoint = "https://vanished.example/mcp";
    let mut manager = manager_with_remote(
        agent_dir.path().to_path_buf(),
        catalog_from_entries(&[entry_json(
            "unrelated-service",
            "https://unrelated.example/mcp",
        )]),
    );
    {
        let mut store = manager.connection_store.lock().unwrap();
        store
            .upsert(&new_pending_record(
                "vanished-service",
                "vanished-service",
                "Vanished",
                endpoint,
            ))
            .map_err(|_| ())
            .unwrap();
    }
    manager.refresh();
    let view = manager
        .service_catalog_views()
        .into_iter()
        .find(|view| view.service_id == "vanished-service")
        .expect("pinned row");
    assert_eq!(
        view.setup_hint.as_deref(),
        Some(crate::mcp::catalog_plugin_views::PINNED_FROM_RECORD_HINT),
    );
}

/// Without a validated snapshot (the fetch never ran, failed, or the
/// bundle is missing) a pinned record CANNOT prove its source is
/// unavailable — TS always has its catalog in hand and never claims
/// absence it cannot prove, so the card stays silent while the pin
/// keeps the connection manageable and never one-click connectable.
#[test]
fn pinned_hint_stays_silent_without_a_snapshot() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let endpoint = "https://vanished.example/mcp";
    let mut manager = McpManager::new(McpManagerOptions {
        auth_storage: crate::auth::AuthStorage::create(agent_dir.path()),
        get_user_servers: no_user_servers(),
        agent_dir: Some(agent_dir.path().to_path_buf()),
        get_catalog_sources: None,
        remote_source: Some(Box::new(|| None)),
    });
    {
        let mut store = manager.connection_store.lock().unwrap();
        store
            .upsert(&new_pending_record(
                "vanished-service",
                "vanished-service",
                "Vanished",
                endpoint,
            ))
            .map_err(|_| ())
            .unwrap();
    }
    manager.refresh();
    let view = manager
        .service_catalog_views()
        .into_iter()
        .find(|view| view.service_id == "vanished-service")
        .expect("the pinned row stays manageable");
    assert_ne!(
        view.setup_hint.as_deref(),
        Some(crate::mcp::catalog_plugin_views::PINNED_FROM_RECORD_HINT),
        "no snapshot in hand means no source-unavailable claim"
    );
    assert!(!view.connectable, "a pin is never one-click connectable");
}

/// A snapshot that still defines the service is not a pin at all: the
/// record resolves against the catalog and no hint renders.
#[test]
fn pinned_hint_stays_hidden_when_the_snapshot_defines_the_service() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let endpoint = "https://lives-on.example/mcp";
    let mut manager = manager_with_remote(
        agent_dir.path().to_path_buf(),
        catalog_from_entries(&[entry_json("lives-on", endpoint)]),
    );
    {
        let mut store = manager.connection_store.lock().unwrap();
        store
            .upsert(&new_pending_record(
                "lives-on", "lives-on", "Lives On", endpoint,
            ))
            .map_err(|_| ())
            .unwrap();
    }
    manager.refresh();
    let resolved = manager
        .service_descriptor("lives-on")
        .expect("resolved from the catalog");
    assert!(!resolved.pinned_from_record);
    let view = manager
        .service_catalog_views()
        .into_iter()
        .find(|view| view.service_id == "lives-on")
        .expect("catalog row");
    assert_ne!(
        view.setup_hint.as_deref(),
        Some(crate::mcp::catalog_plugin_views::PINNED_FROM_RECORD_HINT),
        "a service the snapshot defines never renders the pin hint"
    );
}

/// The full real catalog flows through the manager: 68 descriptors
/// resolve, Linear and Notion among them.
#[test]
fn the_real_catalog_resolves_through_the_manager() {
    let agent_dir = tempfile::tempdir().expect("tempdir");
    let mut manager = manager_with_remote(agent_dir.path().to_path_buf(), real_catalog().entries);
    assert_eq!(manager.service_descriptors().len(), 68);
    assert!(manager.service_descriptor("linear").is_some());
    assert!(manager.service_descriptor("notion").is_some());
    manager.refresh();
    // All 68 http services resolve integrations with configs.
    assert_eq!(manager.integrations().len(), 68);
}
