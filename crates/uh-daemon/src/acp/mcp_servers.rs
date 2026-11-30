//! The MCP servers on the settings screen: the `_unharnessed/mcp/*`
//! methods. They read the agent dir's files afresh on each call,
//! so they show what the agent will use when it next starts.
//!
//! - `_unharnessed/mcp/list` answers `{ servers }`: the `mcpServers`
//!   servers and the services of Prime's catalog (the Marketplace,
//!   refreshed first when the last try is an hour old), connected first,
//!   each `{ id, label, source, status, signIn, signedIn, description?,
//!   hint?, category?, publisher?, aliases?, token? }`. `source` is
//!   `catalog` or `user`; `status` is `connected`, `pending` (signed in,
//!   not verified yet), `not_connected`, `setup_required`, `disabled` or
//!   `error`, and `hint` says why. `signIn`: an OAuth sign-in can run now,
//!   as the provider login `mcp:<id>` (`providers.rs`). `signedIn`: a
//!   sign-in or token is stored. `token`: a catalog service connected by a
//!   pasted token, what to paste.
//! - `_unharnessed/mcp/set_token` `{ id, token }` stores a catalog
//!   service's token once a handshake with it does not refuse it, and
//!   answers like `list`.
//! - `_unharnessed/mcp/logout` `{ id }` removes the server's stored
//!   sign-in or token and connection record, and answers like `list`.
//!
//! Servers are added, changed and removed through the `mcpServers` setting
//! (`settings.rs`). The running agent keeps the servers and sign-ins it
//! started with: a change applies when it restarts.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use uh_core::auth::AuthStorage;
use uh_core::mcp::{McpManager, ViewSource, PROBE_ERROR_UNAUTHORIZED};

use super::jsonrpc;
use super::producer::FrameSink;

/// The catalog snapshot file the fetch lane writes inside the agent dir.
/// Mirrors `uh_core::mcp::remote_source::PLUGINS_CACHE_FILE` (that module
/// is private, so the `pub` const is not re-exported out of `uh_core`);
/// its mtime keys the memo so a catalog refresh is not served stale rows.
const CATALOG_SNAPSHOT_FILE: &str = "mcp-service-catalog.v2.json";

pub(super) const LIST: &str = "_unharnessed/mcp/list";
pub(super) const SET_TOKEN: &str = "_unharnessed/mcp/set_token";
pub(super) const LOGOUT: &str = "_unharnessed/mcp/logout";

/// What a request changes before the list answers it.
enum Change {
    SetToken { server: String, token: String },
    Logout(String),
}

/// Serve a `_unharnessed/mcp/*` request; `false` when `method` is not one.
pub(super) async fn handle_request(
    id: &Value,
    method: &str,
    params: &Value,
    cwd: &Arc<PathBuf>,
    agent_dir: &Arc<PathBuf>,
    tx: &FrameSink,
) -> bool {
    let change = match method {
        LIST => None,
        SET_TOKEN | LOGOUT => {
            let Some(server) = string_param(params, "id") else {
                let _ = tx
                    .send(invalid_params(id, "id must be a non-empty string"))
                    .await;
                return true;
            };
            if method == LOGOUT {
                Some(Change::Logout(server))
            } else if let Some(token) = string_param(params, "token") {
                Some(Change::SetToken { server, token })
            } else {
                let _ = tx
                    .send(invalid_params(id, "token must be a non-empty string"))
                    .await;
                return true;
            }
        }
        _ => return false,
    };
    let answer = match serve(change, Arc::clone(cwd), Arc::clone(agent_dir)).await {
        Ok(servers) => jsonrpc::response(id, &json!({ "servers": servers })),
        Err(details) => invalid_params(id, &details),
    };
    let _ = tx.send(answer).await;
    true
}

async fn serve(
    change: Option<Change>,
    cwd: Arc<PathBuf>,
    agent_dir: Arc<PathBuf>,
) -> Result<Vec<Value>, String> {
    match change {
        None => uh_core::mcp::refresh_plugins_catalog_for(&agent_dir).await,
        Some(Change::SetToken { server, token }) => {
            let (inputs, handles) = off_loop({
                let (cwd, agent_dir) = (Arc::clone(&cwd), Arc::clone(&agent_dir));
                move || {
                    let manager = McpManager::from_settings(&cwd, &agent_dir);
                    manager
                        .paste_install_inputs(&server)
                        .map(|inputs| (inputs, manager.connection_handles()))
                }
            })
            .await??;
            let (server, label) = (inputs.server.clone(), inputs.label.clone());
            let installed = uh_core::mcp::install_static_token(inputs, &token).await?;
            // A refused token is not kept: the service stays to add.
            if installed.error.as_deref() == Some(PROBE_ERROR_UNAUTHORIZED) {
                uh_core::mcp::remove_mcp_connection(&handles, &server).await?;
                return Err(format!("{label} refused this token."));
            }
            // The token landed in `auth.json` / `mcp-connections.json`: drop
            // any memoized list so the answer below reflects it.
            invalidate_list_cache(&agent_dir);
        }
        Some(Change::Logout(server)) => {
            let handles = off_loop({
                let (cwd, agent_dir) = (Arc::clone(&cwd), Arc::clone(&agent_dir));
                move || McpManager::from_settings(&cwd, &agent_dir).connection_handles()
            })
            .await?;
            uh_core::mcp::remove_mcp_connection(&handles, &server).await?;
            // The logout cleared `auth.json` / `mcp-connections.json`: drop
            // any memoized list so the answer below reflects it.
            invalidate_list_cache(&agent_dir);
        }
    }
    memoized_list(cwd, agent_dir).await
}

/// The manager reads the files and locks its stores: off the async loop.
async fn off_loop<T: Send + 'static>(
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|_| "MCP task failed".to_string())
}

/// The servers, as `list` answers them.
fn list(cwd: &Path, agent_dir: &Path) -> Vec<Value> {
    let manager = McpManager::from_settings(cwd, agent_dir);
    let stored = AuthStorage::create(agent_dir).get_all();
    manager
        .service_catalog_views()
        .into_iter()
        .map(|view| {
            let signed_in = stored
                .credential(&format!("mcp:{}", view.service_id))
                .is_some();
            let mut server = json!({
                "id": view.service_id,
                "label": view.label,
                "source": if view.source == ViewSource::User { "user" } else { "catalog" },
                "status": view.connection_status.as_str(),
                "signIn": view.connectable && view.uses_oauth,
                "signedIn": signed_in,
            });
            if let Some(description) = view.description {
                server["description"] = json!(description);
            }
            if let Some(hint) = view.setup_hint {
                server["hint"] = json!(hint);
            }
            if let Some(category) = view.category {
                server["category"] = json!(category);
            }
            if let Some(publisher) = view.publisher {
                server["publisher"] = json!(publisher);
            }
            if let Some(aliases) = view.aliases {
                server["aliases"] = json!(aliases);
            }
            let catalog = view.source != ViewSource::User;
            if let Some(token) = catalog
                .then(|| manager.paste_token_label(&view.service_id))
                .flatten()
            {
                server["token"] = json!(token);
            }
            server
        })
        .collect()
}

/// The memo key: the `cwd` and `agent_dir` that shape the rows, plus the
/// mtimes of the files the rows are built from. A change to any of them (a
/// token, a logout, a settings edit, a local `mcp-services.json` edit, or a
/// catalog snapshot refresh) moves the key and rebuilds.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ListKey {
    cwd: PathBuf,
    agent_dir: PathBuf,
    settings: Option<u64>,
    connections: Option<u64>,
    auth: Option<u64>,
    services: Option<u64>,
    catalog: Option<u64>,
    /// The mtimes of the declared `mcpCatalogSources` files, in the
    /// declared order (a missing file is a stable `None` component): the
    /// resolved catalog rows are built from them, so an edit to any one
    /// must move the key. Over-invalidation is fine; a stale row is not.
    catalog_sources: Vec<Option<u64>>,
}

/// The process-global memo of built `list` rows, keyed by [`ListKey`].
type ListCache = HashMap<ListKey, Vec<Value>>;

fn list_cache() -> &'static Mutex<ListCache> {
    static CACHE: OnceLock<Mutex<ListCache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The mtime of `path` as epoch nanos, or `None` when it is missing or
/// unreadable (a missing file is a stable key component, not a rebuild
/// trigger on its own).
fn file_mtime(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|since| u64::try_from(since.as_nanos()).ok())
}

fn list_cache_key(cwd: &Path, agent_dir: &Path) -> ListKey {
    ListKey {
        cwd: cwd.to_path_buf(),
        agent_dir: agent_dir.to_path_buf(),
        settings: file_mtime(&agent_dir.join("settings.json")),
        connections: file_mtime(&agent_dir.join("mcp-connections.json")),
        auth: file_mtime(&agent_dir.join("auth.json")),
        services: file_mtime(&agent_dir.join("mcp-services.json")),
        catalog: file_mtime(&agent_dir.join(CATALOG_SNAPSHOT_FILE)),
        catalog_sources: declared_catalog_source_mtimes(cwd, agent_dir),
    }
}

/// The mtimes of the declared `mcpCatalogSources` files, in declared order.
/// Mirrors the resolution in `uh_core::mcp` (`SettingsManager::create(cwd,
/// agent_dir).settings().mcp_catalog_sources`, each path tilde-expanded):
/// the memo must move when any file the rows are built from changes, not
/// only when the five well-known files do.
fn declared_catalog_source_mtimes(cwd: &Path, agent_dir: &Path) -> Vec<Option<u64>> {
    let declared = uh_core::settings::SettingsManager::create(cwd, agent_dir)
        .settings()
        .mcp_catalog_sources
        .clone()
        .unwrap_or_default();
    declared
        .iter()
        .map(|path| file_mtime(&expand_declared_path(path)))
        .collect()
}

/// The `~`-relative expansion the catalog resolution applies to a declared
/// source path (`uh_core::mcp::manager_catalog::expand_tilde`, private).
fn expand_declared_path(path: &str) -> PathBuf {
    if path == "~" {
        return std::env::var("HOME").map_or_else(|_| PathBuf::from("~"), PathBuf::from);
    }
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

/// Drop any memoized rows for `agent_dir`: a token or logout changed the
/// files under the key, so the next list must rebuild even when a coarse
/// filesystem mtime did not tick.
fn invalidate_list_cache(agent_dir: &Path) {
    list_cache()
        .lock()
        .unwrap()
        .retain(|key, _| key.agent_dir != agent_dir);
}

/// The `list` rows, memoized per [`ListKey`]: a warm list (the three files
/// unchanged) returns the cached rows without rebuilding the whole
/// [`McpManager`]. The cached rows are exactly what [`list`] produced, so
/// the answer stays byte-identical to a fresh build.
async fn memoized_list(cwd: Arc<PathBuf>, agent_dir: Arc<PathBuf>) -> Result<Vec<Value>, String> {
    let key = list_cache_key(&cwd, &agent_dir);
    if let Some(rows) = list_cache().lock().unwrap().get(&key) {
        return Ok(rows.clone());
    }
    let rows = off_loop(move || list(&cwd, &agent_dir)).await?;
    // Bound the memo: keep only the key just built. A warm list returns
    // above without reaching here, so a single entry still serves the
    // common case, while repeated settings saves cannot grow the map.
    let mut cache = list_cache().lock().unwrap();
    cache.clear();
    cache.insert(key, rows.clone());
    Ok(rows)
}

fn string_param(params: &Value, name: &str) -> Option<String> {
    params
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

fn invalid_params(id: &Value, details: &str) -> Value {
    jsonrpc::error_response(
        id,
        jsonrpc::INVALID_PARAMS,
        "Invalid params",
        Some(&json!({ "details": details })),
    )
}
