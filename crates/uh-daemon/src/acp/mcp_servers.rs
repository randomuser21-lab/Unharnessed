//! The MCP servers on the settings screen: the `_unharnessed/mcp/*`
//! methods. They read the agent dir's files afresh on each call,
//! so they show what the agent will use when it next starts.
//!
//! - `_unharnessed/mcp/list` answers `{ servers }`: the `mcpServers`
//!   servers, connected first, each `{ id, label, source, status, hint? }`.
//!   `source` is always `user`; `status` is `connected`, `pending`,
//!   `not_connected`, `disabled` or `error`, and `hint` says why. There is
//!   no sign-in: MCP OAuth sign-in and token pasting were removed and
//!   there is no credential store, so a service that requires an auth
//!   credential is not configurable yet. (The external service catalog was
//!   removed: no Marketplace rows.)
//! - `_unharnessed/mcp/logout` `{ id }` removes the server's connection
//!   record, and answers like `list`.
//!   (`_unharnessed/mcp/set_token` was removed with the paste flow.)
//!
//! Servers are added, changed and removed through the `mcpServers` setting
//! (`settings.rs`). The running agent keeps the servers and sign-ins it
//! started with: a change applies when it restarts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};
use uh_core::mcp::McpManager;

use super::jsonrpc;
use super::producer::FrameSink;

pub(super) const LIST: &str = "_unharnessed/mcp/list";
pub(super) const LOGOUT: &str = "_unharnessed/mcp/logout";

/// What a request changes before the list answers it.
enum Change {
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
        LOGOUT => {
            let Some(server) = super::mcp::string_param(params, "id").ok() else {
                let _ = tx
                    .send(super::mcp::invalid_params(
                        id,
                        "id must be a non-empty string",
                    ))
                    .await;
                return true;
            };
            Some(Change::Logout(server))
        }
        _ => return false,
    };
    let answer = match serve(change, Arc::clone(cwd), Arc::clone(agent_dir)).await {
        Ok(servers) => jsonrpc::response(id, &json!({ "servers": servers })),
        // Past the `id` check, a failure is the task or the connection store,
        // not the caller's arguments: answer an internal error.
        Err(details) => super::internal_error(id, &details),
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
        None => {}
        Some(Change::Logout(server)) => {
            // The whole logout branch is blocking (manager construction,
            // record lock + atomic write): keep it off the async loop.
            off_loop({
                let (cwd, agent_dir) = (Arc::clone(&cwd), Arc::clone(&agent_dir));
                move || -> Result<(), String> {
                    let manager = McpManager::from_settings(&cwd, &agent_dir);
                    manager.remove_connection(&server)?;
                    // The logout cleared `mcp-connections.json`: drop any
                    // memoized list so the answer below reflects it.
                    invalidate_list_cache(&agent_dir);
                    Ok(())
                }
            })
            .await??;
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
    manager
        .plugin_views()
        .into_iter()
        .map(|view| {
            let mut server = json!({
                "id": view.service_id,
                "label": view.label,
                "source": "user",
                "status": view.connection_status.as_str(),
            });
            if let Some(hint) = view.setup_hint {
                server["hint"] = json!(hint);
            }
            server
        })
        .collect()
}

/// The memo key: the `cwd` and `agent_dir` that shape the rows, plus the
/// mtimes of the settings documents the rows are built from (the agent
/// dir's global document and the project's, which `list` merges) and the
/// connection records. A change to any of them (a logout or a settings
/// edit) moves the key and rebuilds.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ListKey {
    cwd: PathBuf,
    agent_dir: PathBuf,
    settings: Option<u64>,
    project_settings: Option<u64>,
    connections: Option<u64>,
}

/// The process-global memo of the last built `list` rows, with the
/// [`ListKey`] they were built for: one entry is enough, since a changed key
/// rebuilds and replaces it.
type ListCache = Mutex<Option<(ListKey, Vec<Value>)>>;

fn list_cache() -> &'static ListCache {
    static CACHE: OnceLock<ListCache> = OnceLock::new();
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
        project_settings: file_mtime(
            &cwd.join(uh_core::settings::CONFIG_DIR_NAME)
                .join("settings.json"),
        ),
        connections: file_mtime(&agent_dir.join("mcp-connections.json")),
    }
}

/// Drop the memoized rows when they are `agent_dir`'s: a logout changed the
/// files under the key, so the next list must rebuild even when a coarse
/// filesystem mtime did not tick.
fn invalidate_list_cache(agent_dir: &Path) {
    let mut cache = list_cache().lock().unwrap();
    if cache
        .as_ref()
        .is_some_and(|(key, _)| key.agent_dir == agent_dir)
    {
        *cache = None;
    }
}

/// The `list` rows, memoized per [`ListKey`]: a warm list (the three files
/// unchanged) returns the cached rows without rebuilding the whole
/// [`McpManager`]. The cached rows are exactly what [`list`] produced, so
/// the answer stays byte-identical to a fresh build.
async fn memoized_list(cwd: Arc<PathBuf>, agent_dir: Arc<PathBuf>) -> Result<Vec<Value>, String> {
    // The key stats the settings/connection files and a miss rebuilds the
    // whole manager: one blocking task does the stat, the cache check and
    // the build.
    off_loop(move || {
        let key = list_cache_key(&cwd, &agent_dir);
        if let Some((cached_key, rows)) = list_cache().lock().unwrap().as_ref() {
            if *cached_key == key {
                return rows.clone();
            }
        }
        let rows = list(&cwd, &agent_dir);
        // Keep only the key just built: repeated settings saves replace the
        // entry instead of growing a map.
        *list_cache().lock().unwrap() = Some((key, rows.clone()));
        rows
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    /// The list memo is process-global: serialize the tests that touch it.
    async fn cache_guard() -> tokio::sync::MutexGuard<'static, ()> {
        static GUARD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        GUARD.lock().await
    }

    fn temp_dirs() -> (tempfile::TempDir, Arc<PathBuf>, Arc<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let (cwd, agent_dir) = (dir.path().join("project"), dir.path().join("agent"));
        std::fs::create_dir_all(&agent_dir).unwrap();
        (dir, Arc::new(cwd), Arc::new(agent_dir))
    }

    fn project_settings(cwd: &Path) -> PathBuf {
        cwd.join(uh_core::settings::CONFIG_DIR_NAME)
            .join("settings.json")
    }

    /// Write `content` and pin its mtime, so the memo key moves even on a
    /// filesystem with a coarse clock.
    fn write_with_mtime(path: &Path, content: &str, seconds: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
            .unwrap();
    }

    /// How it can fail: the memo key ignores the project settings document,
    /// so editing `cwd/.unharnessed/settings.json` keeps serving stale rows.
    #[tokio::test]
    async fn memoized_list_rebuilds_after_a_project_settings_edit() {
        let _guard = cache_guard().await;
        let (_dir, cwd, agent_dir) = temp_dirs();
        // The server is declared globally; the project can only tune it.
        write_with_mtime(
            &agent_dir.join("settings.json"),
            &json!({ "mcpServers": { "before": { "type": "stdio", "command": "run" } } })
                .to_string(),
            1,
        );
        let rows = memoized_list(Arc::clone(&cwd), Arc::clone(&agent_dir))
            .await
            .unwrap();
        assert_eq!(rows[0]["id"], json!("before"));
        assert_eq!(rows[0]["status"], json!("connected"));
        write_with_mtime(
            &project_settings(&cwd),
            &json!({ "mcpServers": { "before": { "enabled": false } } }).to_string(),
            2,
        );
        let rows = memoized_list(Arc::clone(&cwd), Arc::clone(&agent_dir))
            .await
            .unwrap();
        assert_eq!(rows[0]["id"], json!("before"));
        assert_eq!(
            rows[0]["status"],
            json!("disabled"),
            "the project edit rebuilt the rows"
        );
    }

    /// How it can fail: logout leaves the record behind, so the relisted
    /// rows keep reporting the old verification state.
    #[tokio::test]
    async fn logout_removes_the_record_and_relists() {
        let _guard = cache_guard().await;
        let (_dir, cwd, agent_dir) = temp_dirs();
        // A declared no-auth HTTP server: its status follows the record.
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({ "mcpServers": { "remote": { "type": "http", "url": "https://example.test/mcp" } } })
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            agent_dir.join("mcp-connections.json"),
            json!({
                "version": 1,
                "connections": { "remote": {
                    "connectionId": "remote",
                    "serviceId": "remote",
                    "endpoint": "https://example.test/mcp",
                    "label": "Remote",
                    "status": "error",
                    "createdAt": 1,
                    "updatedAt": 2,
                    "lastError": "handshake failed"
                }}
            })
            .to_string(),
        )
        .unwrap();
        let rows = memoized_list(Arc::clone(&cwd), Arc::clone(&agent_dir))
            .await
            .unwrap();
        assert_eq!(rows[0]["status"], json!("error"));
        let rows = serve(
            Some(Change::Logout("remote".to_string())),
            Arc::clone(&cwd),
            Arc::clone(&agent_dir),
        )
        .await
        .unwrap();
        assert_eq!(rows[0]["status"], json!("connected"));
        let stored = std::fs::read_to_string(agent_dir.join("mcp-connections.json")).unwrap();
        assert!(
            !stored.contains("\"remote\""),
            "the record is gone: {stored}"
        );
    }

    /// How it can fail: invalidation drops another agent dir's memoized list,
    /// or keeps its own.
    #[tokio::test]
    async fn invalidate_list_cache_drops_only_the_agent_dirs_rows() {
        let _guard = cache_guard().await;
        let key = |agent_dir: &str| ListKey {
            cwd: PathBuf::from("project"),
            agent_dir: PathBuf::from(agent_dir),
            settings: None,
            project_settings: None,
            connections: None,
        };
        *list_cache().lock().unwrap() = Some((key("a"), vec![]));
        invalidate_list_cache(Path::new("b"));
        assert!(
            list_cache().lock().unwrap().is_some(),
            "another agent dir's rows stay"
        );
        invalidate_list_cache(Path::new("a"));
        assert!(list_cache().lock().unwrap().is_none());
    }
}
