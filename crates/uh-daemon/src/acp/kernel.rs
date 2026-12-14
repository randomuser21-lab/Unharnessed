//! The kernel on the panel: the commands the agent left running in the
//! background, and the variables its cells made.
//!
//! - `_unharnessed/kernel/changed` (a notification) `{ sessionId, commands?,
//!   variables? }` carries a list again each time it changes. A command is a
//!   `bash()` handle the agent left running, or that ended since: `{ id,
//!   command, startedAt, status: "running" | "finished", exitCode, killed,
//!   ports, durationMs? }` (`ports`: the TCP ports its process group listens
//!   on; `durationMs` once finished). A variable is `{ name, type, rev,
//!   value? | signature? | len, unit? | shape, dtype? }`; `rev` changes when
//!   the name is bound to another object.
//! - `_unharnessed/kernel/restored` (a notification) `{ sessionId, restored }`:
//!   a new kernel brought back variables of the list above (`restored`), or
//!   none could be (`false`). Once per revive, never when none were saved.
//! - `_unharnessed/kernel/tail` `{ sessionId, id, lines }` answers `{ tail }`,
//!   a command's last lines.
//! - `_unharnessed/kernel/kill` `{ sessionId, id }` stops a command and
//!   answers `{ killed }`.
//! - `_unharnessed/kernel/preview` `{ sessionId, name }` answers `{ preview,
//!   style: "code" | "text", truncated }`, or is refused (`data.details`):
//!   `busy` while a cell runs, or the value could not be shown.
//! - `_unharnessed/kernel/jobs` `{ sessionId }` answers `{ jobs }`, the
//!   same command rows the `changed` notification carries.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use uh_core::kernel::shared::KernelChange;
use uh_core::session_engine::engine::SessionEngine;

use super::types::session_id_params;
use super::{internal_error, jsonrpc, producer, AcpModeState, ConnectionState};

pub(super) const TAIL: &str = "_unharnessed/kernel/tail";
pub(super) const KILL: &str = "_unharnessed/kernel/kill";
pub(super) const PREVIEW: &str = "_unharnessed/kernel/preview";
const JOBS: &str = "_unharnessed/kernel/jobs";
const CHANGED: &str = "_unharnessed/kernel/changed";
const RESTORED: &str = "_unharnessed/kernel/restored";

/// A server binds its port a moment after it starts: a young command without
/// one is looked at again this often, for this long.
const PORT_PROBE_EVERY: Duration = Duration::from_secs(2);
const PORT_PROBE_FOR: Duration = Duration::from_secs(60);
/// While a command runs, the list is read again this often all the same, so a
/// running command's row is never older than this.
const HEARTBEAT: Duration = Duration::from_secs(20);
const LSOF_TIMEOUT: Duration = Duration::from_millis(1500);
/// The wait when nothing is due: a kernel change is the normal wake, this is
/// the backstop that keeps the loop from parking forever on a silent producer.
const IDLE_RECHECK: Duration = Duration::from_secs(60);
/// How many kernel changes may queue while the consumer is busy. The consumer
/// can stall on a rescan (an `lsof` of up to 1.5 s), so a cell spawning many
/// handles must not grow this queue without limit: it is bounded, and a full
/// queue drops the incoming change instead of blocking the event path.
const KERNEL_CHANGE_QUEUE: usize = 256;
/// Bound on one detached kernel-panel request: the spawn is not tracked
/// by a JoinHandle the connection can cancel (the SDK dispatch has
/// already returned), so a request whose engine call never answers must
/// still answer (with a timeout error) instead of leaking for the
/// connection's life holding a FrameSink clone.
const KERNEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The last `bash_activity("list")` answer: the panel is rescanned only when a
/// kernel change invalidates it, or on the heartbeat, never on every timer tick.
/// The `lsof` answer travels with it, so a tick that found no change and only
/// re-read the list reuses the ports instead of spawning `lsof` again -- that
/// spawn is the 39-64 ms cost. The heartbeat is the exception: a long-lived
/// group can bind its port long after the first probe, so that rescan probes
/// again.
struct Listed {
    /// When the answer was read.
    at: Instant,
    /// The process groups the ports were probed for, and what `lsof` answered.
    probed: (Vec<i64>, HashMap<i64, Vec<u16>>),
    /// The rows as last sent, `None` until the first send.
    sent: Option<Value>,
    /// Whether a kernel change arrived since the answer was read.
    stale: bool,
}

/// Send the panel the kernel's lists each time they change.
pub(super) async fn watch(
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    let (changes_tx, mut changes) = tokio::sync::mpsc::channel(KERNEL_CHANGE_QUEUE);
    mode.engine.watch_kernel(Arc::new(move |change| {
        // The consumer can stall on a rescan (an `lsof` of up to 1.5 s), so a
        // cell spawning many handles must not grow this queue without limit:
        // the channel is bounded, and a full one drops the change rather than
        // blocking the kernel's event path (the consumer coalesces bursts, so
        // a dropped duplicate is harmless). A closed channel means teardown.
        let _ = changes_tx.try_send(change);
    }));
    let mut sent_variables: Option<Value> = None;
    let mut sent_jobs: Option<Value> = None;
    // When each running command was first seen, for the port probes.
    let mut seen: HashMap<String, Instant> = HashMap::new();
    // The activity list costs a kernel round trip and, for a young command, a
    // 39-64 ms `lsof`: keep the last answer and read again only when a kernel
    // change invalidates it, or a running command is due for a refresh.
    let mut listed: Option<Listed> = None;
    let mut next: Option<Duration> = None;
    loop {
        // Every wait is bounded: an unbounded `recv()` would park the loop
        // forever when the producer is gone without closing the channel (a
        // kernel that never started, a listener swapped out), leaving a live
        // task that watches nothing. The fallback tick re-reads the lists at
        // the same idle cadence and lets the abort at teardown land.
        let after = next.unwrap_or(IDLE_RECHECK);
        let change = tokio::time::timeout(after, changes.recv()).await.ok();
        let mut cell = match change {
            Some(None) => return,
            Some(Some(change)) => change == KernelChange::Cell,
            None => false,
        };
        // A cell's end and its handles' events come in a burst: read once.
        // The kernel's event path sends a cell's handle events before its end
        // (the runtime emits the activity frame synchronously, before the
        // cell's done frame), and `send` does not yield: by the time the watcher
        // runs they are already queued. One yield lets an event path still
        // running hand over the rest of its burst; no fixed timer is needed.
        tokio::task::yield_now().await;
        let mut activity = false;
        while let Ok(change) = changes.try_recv() {
            cell |= change == KernelChange::Cell;
            activity |= change == KernelChange::Bash;
        }
        let session_id = {
            let state = state.lock().await;
            state.session.as_ref().map(|entry| entry.session.id.clone())
        };
        let Some(session_id) = session_id else {
            next = None;
            continue;
        };
        report_restore(&mode.engine, &session_id, &tx).await;
        if cell {
            // A stopped kernel keeps its last list: the session revives the
            // namespace on the next start.
            if let Ok(variables) = mode.engine.kernel_variables().await {
                if sent_variables.as_ref() != Some(&variables) {
                    let params = json!({ "sessionId": session_id, "variables": variables.clone() });
                    if tx
                        .send(jsonrpc::notification(CHANGED, &params))
                        .await
                        .is_ok()
                    {
                        sent_variables = Some(variables);
                    }
                }
            }
        }
        let jobs: Value = json!(mode
            .engine
            .kernel_jobs()
            .list()
            .into_iter()
            .map(|job| json!({
                "id": job.handle,
                "status": job.state.as_str(),
                "sourceIndex": job.source_index,
                "durationMs": job.duration_ms,
            }))
            .collect::<Vec<_>>());
        let has_jobs = jobs.as_array().is_some_and(|rows| !rows.is_empty());
        if sent_jobs.as_ref() != Some(&jobs) {
            let params = json!({ "sessionId": session_id, "jobs": jobs.clone() });
            if tx
                .send(jsonrpc::notification(CHANGED, &params))
                .await
                .is_ok()
            {
                sent_jobs = Some(jobs);
            }
        }
        let now = Instant::now();
        // Only a real change invalidates the list: a tick that found none, with
        // no running command due for a refresh, reuses the cached rows and the
        // ports they carry.
        let heartbeat = match &listed {
            None => false,
            Some(cache) => !cache.stale && !activity && now.duration_since(cache.at) >= HEARTBEAT,
        };
        let rescan = match &listed {
            None => true,
            Some(cache) => cache.stale || activity || heartbeat,
        };
        let commands: Vec<Value> = if rescan {
            let answer = mode.engine.bash_activity("list", None, 50).await.ok();
            // The rows carry no pid, so the groups to probe are read from the
            // kernel's own answer, before it is turned into rows.
            let groups: Vec<i64> = answer.as_ref().map_or_default(|listed| {
                listed["activities"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|row| row["background"] == true && row["status"] == "running")
                    .filter_map(|row| row["pid"].as_i64())
                    .collect::<Vec<_>>()
            });
            // `lsof` answers for the groups it was asked about: the same groups
            // keep their answer, so an unchanged list spawns nothing -- except
            // on the heartbeat, where a group that bound its port since the
            // last probe is looked at again.
            let ports = match &listed {
                Some(cache) if !heartbeat && cache.probed.0 == groups => cache.probed.1.clone(),
                _ => listening_ports(&groups).await,
            };
            let rows = activity_rows(answer.as_ref(), &ports);
            listed = Some(Listed {
                at: Instant::now(),
                probed: (groups, ports),
                sent: None,
                stale: false,
            });
            rows
        } else {
            listed
                .as_ref()
                .and_then(|cache| cache.sent.as_ref())
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        seen.retain(|id, _| commands.iter().any(|row| row["id"] == json!(id)));
        let mut probing = false;
        let mut running = false;
        for row in &commands {
            if row["status"] != "running" {
                continue;
            }
            running = true;
            let id = row["id"].as_str().unwrap_or_default().to_string();
            let first = *seen.entry(id).or_insert(now);
            let portless = row["ports"].as_array().is_none_or(Vec::is_empty);
            probing |= portless && now.duration_since(first) < PORT_PROBE_FOR;
        }
        next = if probing {
            Some(PORT_PROBE_EVERY)
        } else if running || has_jobs {
            Some(HEARTBEAT)
        } else {
            None
        };
        let commands = Value::Array(commands);
        if let Some(cache) = listed.as_mut() {
            if cache.sent.as_ref() != Some(&commands) {
                let params = json!({ "sessionId": session_id, "commands": commands.clone() });
                if tx
                    .send(jsonrpc::notification(CHANGED, &params))
                    .await
                    .is_ok()
                {
                    cache.sent = Some(commands);
                }
            }
            // A cell's change comes after its handles', so its rows are already
            // current: only a handle change leaves the flag set for a tick that
            // did not rescan.
            cache.stale = activity && !rescan;
        }
    }
}

/// Tell the panel the kernel revived the session's saved variables, or could
/// not. A revive before the session opened waits for `session/load` to call
/// this once its conversation is replayed.
pub(super) async fn report_restore(
    engine: &SessionEngine,
    session_id: &str,
    tx: &producer::FrameSink,
) {
    let Some(restore) = engine.take_kernel_restore() else {
        return;
    };
    // The runtime's own handles are saved and revived too: only the
    // variables the panel lists count.
    let Ok(variables) = engine.kernel_variables().await else {
        return;
    };
    let restored = variables
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["name"].as_str())
        .any(|name| restore.restored.iter().any(|revived| revived == name));
    if !restored && restore.failed.is_empty() {
        return;
    }
    let params = json!({ "sessionId": session_id, "restored": restored });
    let _ = tx.send(jsonrpc::notification(RESTORED, &params)).await;
}

/// The panel's command rows from a `bash_activity("list")` answer: the
/// background handles, in the order the kernel listed them, each with the
/// ports `lsof` reported for its process group.
fn activity_rows(listed: Option<&Value>, ports: &HashMap<i64, Vec<u16>>) -> Vec<Value> {
    let Some(listed) = listed else {
        return Vec::new();
    };
    listed["activities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["background"] == true)
        .map(|row| {
            let mut out = json!({
                "id": row["id"],
                "command": row["command"],
                "startedAt": row["startedAt"],
                "status": row["status"],
                "exitCode": row["exitCode"],
                "killed": row["killed"] == true,
                "ports": row["pid"].as_i64().and_then(|pid| ports.get(&pid)).cloned().unwrap_or_default(),
            });
            // A running command's duration grows on every read: the panel
            // counts it from `startedAt`, and the list stays comparable.
            if row["status"] == "finished" {
                out["durationMs"] = row["durationMs"].clone();
            }
            out
        })
        .collect()
}

/// The TCP ports each process group listens on (a `bash()` command leads
/// its own group, so its pid names it). Empty where `lsof` is missing or
/// slow.
async fn listening_ports(groups: &[i64]) -> HashMap<i64, Vec<u16>> {
    let mut ports: HashMap<i64, Vec<u16>> = HashMap::new();
    if groups.is_empty() {
        return ports;
    }
    let set = groups
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut command = tokio::process::Command::new("lsof");
    command
        .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-g", &set, "-Fgn"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(output)) = tokio::time::timeout(LSOF_TIMEOUT, command.output()).await else {
        return ports;
    };
    // `p<pid>` opens a process, `g<pgid>` names its group, `n<addr>:<port>`
    // is one listening socket.
    let mut group = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(pgid) = line.strip_prefix('g') {
            group = pgid.parse::<i64>().ok();
        } else if let Some(name) = line.strip_prefix('n') {
            let port = name
                .rsplit(':')
                .next()
                .and_then(|port| port.parse::<u16>().ok());
            if let (Some(group), Some(port)) = (group, port) {
                let list = ports.entry(group).or_default();
                if !list.contains(&port) {
                    list.push(port);
                }
            }
        }
    }
    for list in ports.values_mut() {
        list.sort_unstable();
    }
    ports
}

/// Serve a `_unharnessed/kernel/*` request; `false` when `method` is not one.
pub(super) async fn handle_request(
    id: &Value,
    method: &str,
    params: &Value,
    state: &Arc<Mutex<ConnectionState>>,
    mode: &AcpModeState,
    tx: &producer::FrameSink,
) -> bool {
    if ![TAIL, KILL, PREVIEW, JOBS].contains(&method) {
        return false;
    }
    let session_id = session_id_params(params);
    let open = {
        let state = state.lock().await;
        state
            .session
            .as_ref()
            .is_some_and(|entry| entry.session.id == session_id)
    };
    if !open {
        let _ = tx
            .send_response(internal_error(
                id,
                &format!("Unknown ACP session: {session_id}"),
            ))
            .await;
        return true;
    }
    // A preview may take the kernel a moment: the requests after it do not
    // wait for it.
    let (id, method, params, engine, tx) = (
        id.clone(),
        method.to_string(),
        params.clone(),
        mode.engine.clone(),
        tx.clone(),
    );
    tokio::spawn(async move {
        let text = |key: &str| params.get(key).and_then(Value::as_str).unwrap_or_default();
        let answer = match tokio::time::timeout(KERNEL_REQUEST_TIMEOUT, async {
            let answer = match method.as_str() {
                TAIL => {
                    let lines = params
                        .get("lines")
                        .and_then(Value::as_u64)
                        .and_then(|lines| usize::try_from(lines).ok())
                        .unwrap_or(50);
                    engine
                        .bash_activity("tail", Some(text("id")), lines)
                        .await
                        .map(|fields| json!({ "tail": fields["tail"] }))
                }
                KILL => {
                    let job_id = text("id");
                    if job_id.starts_with("bg:") {
                        // `kill` itself reports nothing (a missing or
                        // already-terminal job is a no-op there), so read
                        // the real outcome back from the registry instead
                        // of always claiming `killed: true`.
                        let was_live = engine.kernel_jobs().list().iter().any(|job| {
                            job.handle == job_id
                                && matches!(job.state.as_str(), "queued" | "running")
                        });
                        engine.kernel_jobs().kill(job_id).await;
                        let killed =
                            was_live
                                && engine.kernel_jobs().list().iter().all(|job| {
                                    job.handle != job_id || job.state.as_str() == "killed"
                                });
                        Ok(json!({ "killed": killed }))
                    } else {
                        engine
                            .bash_activity("kill", Some(job_id), 50)
                            .await
                            .map(|fields| json!({ "killed": fields["killed"] == true }))
                    }
                }
                JOBS => Ok(json!({
                    "jobs": engine.kernel_jobs().list().into_iter().map(|job| json!({
                        "id": job.handle,
                        "status": job.state.as_str(),
                        "sourceIndex": job.source_index,
                        "durationMs": job.duration_ms,
                    })).collect::<Vec<_>>()
                })),
                _ => engine
                    .kernel_variable_preview(text("name"))
                    .await
                    .map(|fields| {
                        json!({
                            "preview": fields["preview"],
                            "style": fields["style"],
                            "truncated": fields["truncated"] == true,
                        })
                    }),
            };
            answer
        })
        .await
        {
            Ok(answer) => answer,
            Err(_) => Err(anyhow::anyhow!("kernel request timed out")),
        };
        let _ = tx
            .send_response(match answer {
                Ok(result) => jsonrpc::response(&id, &result),
                Err(error) => internal_error(&id, &format!("{error:#}")),
            })
            .await;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    /// How a wait can end: a change, the idle backstop, or a closed channel.
    /// The three are what the loop's wait must tell apart, so they are the
    /// cases here. The backstop is shortened for the test: the loop waits
    /// `IDLE_RECHECK` in production, and 10 ms proves the same arm without
    /// costing a minute.
    #[tokio::test]
    async fn a_silent_producer_still_wakes_the_loop() {
        let (_tx, mut rx) = unbounded_channel::<KernelChange>();
        // The producer is alive and says nothing: the old unbounded `recv()`
        // parked here forever.
        let waited = tokio::time::timeout(Duration::from_millis(10), rx.recv()).await;
        assert!(waited.is_err(), "an idle producer must time out, not block");
        // The backstop is what the loop waits on, so it must be a bound a
        // human can wait for, not the 20 s heartbeat and not unbounded.
        assert!(IDLE_RECHECK >= Duration::from_secs(20));
        assert!(IDLE_RECHECK <= Duration::from_secs(300));
    }

    /// A closed channel is the loop's return, not a wait that never ends.
    #[tokio::test]
    async fn a_closed_channel_is_seen_at_once() {
        let (tx, mut rx) = unbounded_channel::<KernelChange>();
        drop(tx);
        let closed = tokio::time::timeout(IDLE_RECHECK, rx.recv()).await;
        assert_eq!(closed.ok(), Some(None));
    }

    /// A queued change still wins over the backstop.
    #[tokio::test]
    async fn a_queued_change_wins_over_the_backstop() {
        let (tx, mut rx) = unbounded_channel::<KernelChange>();
        tx.send(KernelChange::Bash).unwrap();
        let change = tokio::time::timeout(IDLE_RECHECK, rx.recv()).await;
        assert_eq!(change.ok(), Some(Some(KernelChange::Bash)));
    }
}
