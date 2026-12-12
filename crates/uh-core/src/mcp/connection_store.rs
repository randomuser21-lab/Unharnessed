//! Durable MCP connection records (port of
//! `packages/coding-agent/src/core/mcp/connection-store.ts`, the record
//! core): the verified connection state per connectionId — the stable alias
//! the kernel dispatches through — plus the endpoint the verification ran
//! against. Tokens never live here; a record is metadata only.
//!
//! Writes are locked read-modify-write (the auth-storage pattern:
//! lockfile + atomic temp-file rename at mode 0600).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::platform::lock_dir::LockDir;
use crate::settings::storage::atomic_write;

/// The connections file version.
const FILE_VERSION: u8 = 1;
/// Staleness for the connections lock (the settings lock's 10s).
const STALE_AFTER: Duration = Duration::from_secs(10);
/// The settings lock's retry policy: 10 attempts, 20ms apart.
const LOCK_ATTEMPTS: u32 = 10;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(20);
/// One connection's verified state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConnectionRecord {
    /// Auth key suffix (`mcp:<connectionId>`) and the kernel dispatch id.
    pub connection_id: String,
    /// Service id the connection belongs to, kept in the file format;
    /// deliberately distinct from the connectionId.
    pub service_id: String,
    /// Endpoint the record's verification ran against.
    pub endpoint: String,
    pub label: String,
    pub status: McpRecordStatus,
    pub created_at: u64,
    pub updated_at: u64,
    /// Fixed, safe failure category (never URLs or server-controlled text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpRecordStatus {
    Connected,
    Pending,
    Error,
}

/// Durable connection-record store. One instance per process is fine: every
/// mutating op re-reads the latest on-disk state under the lockfile and
/// applies only this call's change, so the interactive client and the daemon
/// worker can both mutate the file.
#[derive(Debug)]
pub struct McpConnectionStore {
    path: PathBuf,
    records: HashMap<String, McpConnectionRecord>,
}

/// Keep only structurally valid records on load: a corrupt or partial entry
/// is dropped, never served (matching the TS `sanitizeRecord`).
fn record_valid(record: &McpConnectionRecord) -> bool {
    !record.connection_id.is_empty()
        && !record.service_id.is_empty()
        && !record.endpoint.is_empty()
        && !record.label.is_empty()
        && record.created_at > 0
        && record.updated_at > 0
}

impl McpConnectionStore {
    /// Open the store at `<agent-dir>/mcp-connections.json` and load the
    /// latest records from disk. A missing file is an empty store.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let mut store = Self {
            path: path.into(),
            records: HashMap::new(),
        };
        store.load();
        store
    }

    /// Re-read the latest on-disk state (another process may have written).
    /// An unreadable or corrupt file keeps the last good snapshot: it is not
    /// an empty store, and a write over it is refused in
    /// [`Self::with_disk_state`] anyway.
    pub fn load(&mut self) {
        if let Ok(records) = read_records(&self.path) {
            self.records = records;
        } else {
            tracing::warn!(
                event = "mcp_error",
                path = %self.path.display(),
                reason = "unreadable or corrupt connections file",
                "keeping the last MCP connection records"
            );
        }
    }

    /// All records, sorted by connectionId (deterministic order).
    pub fn records(&self) -> Vec<McpConnectionRecord> {
        let mut records: Vec<McpConnectionRecord> = self.records.values().cloned().collect();
        records.sort_by(|a, b| a.connection_id.cmp(&b.connection_id));
        records
    }

    /// Remove one record entirely (disconnect keeps nothing behind).
    pub fn remove(&mut self, connection_id: &str) -> Result<(), anyhow::Error> {
        self.with_disk_state(|records| {
            records.remove(connection_id);
        })?;
        tracing::info!(event = "mcp_disconnect", server = connection_id);
        Ok(())
    }

    /// Locked read-modify-write: reload the disk state, apply the change,
    /// write back atomically. A file that exists but cannot be read or fully
    /// parsed refuses the write: an empty document must never replace
    /// records that were merely unreadable.
    fn with_disk_state(
        &mut self,
        change: impl FnOnce(&mut HashMap<String, McpConnectionRecord>),
    ) -> Result<(), anyhow::Error> {
        let lock = acquire_lock(&self.path)?;
        let mut records = read_records(&self.path)?;
        change(&mut records);
        write_records(&self.path, &records)?;
        drop(lock);
        self.records = records;
        Ok(())
    }
}

/// Acquire the file lock, retrying briefly on contention (the settings
/// lock's 10 x 20ms policy: a peer holds it for one small write).
fn acquire_lock(path: &Path) -> anyhow::Result<LockDir> {
    let mut last_error: Option<std::io::Error> = None;
    for _ in 0..LOCK_ATTEMPTS {
        match LockDir::acquire(path, STALE_AFTER) {
            Ok(guard) => return Ok(guard),
            // Only lock contention retries; open failures fail fast.
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                last_error.get_or_insert(error);
            }
            Err(error) => return Err(error.into()),
        }
        crate::platform::retry_sleep(LOCK_RETRY_DELAY);
    }
    Err(anyhow::anyhow!(
        "connection store lock: {}",
        last_error.map_or_else(|| "busy".into(), |error| error.to_string())
    ))
}

/// Read and sanitize the file's records.
///
/// A missing file is an empty store (legitimate); a file that exists but
/// cannot be read, is not valid JSON, or carries a foreign version is an
/// error. Entries are parsed one by one from the generic map, so one invalid
/// record is dropped with a warning instead of taking its siblings down.
fn read_records(path: &Path) -> anyhow::Result<HashMap<String, McpConnectionRecord>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(anyhow::anyhow!("read {}: {error}", path.display())),
    };
    let document: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&content)
        .map_err(|error| anyhow::anyhow!("parse {}: {error}", path.display()))?;
    if document.get("version").and_then(serde_json::Value::as_u64) != Some(u64::from(FILE_VERSION))
    {
        return Err(anyhow::anyhow!(
            "{}: unsupported connections file version",
            path.display()
        ));
    }
    let mut records = HashMap::new();
    let Some(connections) = document.get("connections") else {
        return Ok(records);
    };
    let connections = connections
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("{}: connections is not an object", path.display()))?;
    for (id, value) in connections {
        match serde_json::from_value::<McpConnectionRecord>(value.clone()) {
            Ok(record) if id == &record.connection_id && record_valid(&record) => {
                records.insert(id.clone(), record);
            }
            Ok(_) => tracing::warn!(
                event = "mcp_error",
                server = %id,
                "dropping invalid MCP connection record"
            ),
            Err(_) => tracing::warn!(
                event = "mcp_error",
                server = %id,
                reason = "unparsable record",
                "dropping unparsable MCP connection record"
            ),
        }
    }
    Ok(records)
}

/// Write the file atomically (temp + rename, mode 0600).
fn write_records(
    path: &Path,
    records: &HashMap<String, McpConnectionRecord>,
) -> Result<(), anyhow::Error> {
    let ordered: std::collections::BTreeMap<&String, &McpConnectionRecord> =
        records.iter().collect();
    let doc = serde_json::json!({
        "version": FILE_VERSION,
        "connections": ordered,
    });
    atomic_write(path, &serde_json::to_string_pretty(&doc)?)?;
    Ok(())
}

/// A fresh pending record for one connection (verification fills the rest).
/// Test-only: the install path that created these went away with the
/// external service catalog.
#[cfg(test)]
pub fn new_pending_record(
    connection_id: &str,
    service_id: &str,
    label: &str,
    endpoint: &str,
) -> McpConnectionRecord {
    let now = super::now_ms();
    McpConnectionRecord {
        connection_id: connection_id.to_string(),
        service_id: service_id.to_string(),
        endpoint: endpoint.to_string(),
        label: label.to_string(),
        status: McpRecordStatus::Pending,
        created_at: now,
        updated_at: now,
        last_error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How it can fail: a field the file format drops or renames on the way
    /// out/in (the optional `lastError` in particular) is silently lost
    /// across a daemon restart.
    #[test]
    fn records_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let mut records = HashMap::new();
        let mut connected = new_pending_record("c1", "acme", "Acme", "https://acme.example/mcp");
        connected.status = McpRecordStatus::Connected;
        connected.last_error = Some("handshake failed".to_string());
        records.insert(connected.connection_id.clone(), connected);
        let pending = new_pending_record("c2", "beta", "Beta", "https://beta.example/mcp");
        records.insert(pending.connection_id.clone(), pending);
        write_records(&path, &records).unwrap();
        assert_eq!(read_records(&path).unwrap(), records);
    }

    /// How it can fail: one malformed entry fails the whole map's
    /// deserialization, so every other stored record silently disappears.
    #[test]
    fn one_invalid_entry_does_not_drop_its_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let mut good = new_pending_record("good", "acme", "Acme", "https://acme.example/mcp");
        good.status = McpRecordStatus::Connected;
        std::fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "connections": {
                    "good": good,
                    // Missing every required record field.
                    "broken": { "connectionId": "broken" },
                    // Structurally valid, but filed under another id.
                    "mislabeled": {
                        "connectionId": "other",
                        "serviceId": "s",
                        "endpoint": "https://e.example",
                        "label": "L",
                        "status": "connected",
                        "createdAt": 1,
                        "updatedAt": 2
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let records = read_records(&path).unwrap();
        assert_eq!(records.keys().collect::<Vec<_>>(), vec!["good"]);
    }

    /// How it can fail: a corrupt file reads as an empty store, and the next
    /// write persists that emptiness over the user's records.
    #[test]
    fn a_corrupt_file_is_not_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        std::fs::write(&path, "{ not json").unwrap();
        let mut store = McpConnectionStore::open(&path);
        let error = store.remove("anything").unwrap_err();
        assert!(error.to_string().contains("parse"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    /// How it can fail: a corrupt file empties the store's snapshot, so the
    /// views lose every record until a restart (the next write refuses the
    /// file anyway, so the records are not lost on disk - only hidden).
    #[test]
    fn load_keeps_the_last_snapshot_when_the_file_is_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let record = new_pending_record("c1", "acme", "Acme", "https://acme.example/mcp");
        write_records(
            &path,
            &HashMap::from([(record.connection_id.clone(), record.clone())]),
        )
        .unwrap();
        let mut store = McpConnectionStore::open(&path);
        assert_eq!(store.records(), vec![record.clone()]);
        std::fs::write(&path, "{ not json").unwrap();
        store.load();
        assert_eq!(store.records(), vec![record]);
    }

    /// How it can fail: a short lock contention (a peer mid-write) is
    /// treated as a hard failure instead of being retried, so this process's
    /// record change is dropped.
    #[test]
    fn a_write_retries_through_a_short_lock_contention() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let record = new_pending_record("c1", "acme", "Acme", "https://acme.example/mcp");
        write_records(
            &path,
            &HashMap::from([(record.connection_id.clone(), record)]),
        )
        .unwrap();
        let mut store = McpConnectionStore::open(&path);
        let holder = LockDir::acquire(&path, STALE_AFTER).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(holder);
        });
        // The peer's lock is fresh (not stale), so this succeeds only by
        // retrying until the release.
        store.remove("c1").unwrap();
        release.join().unwrap();
        assert!(read_records(&path).unwrap().is_empty());
    }
}
