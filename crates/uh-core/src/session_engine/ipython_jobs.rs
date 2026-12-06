#![allow(
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::type_complexity
)]

//! Session-owned registry of detached `ipython` jobs.
//!
//! Single owner of handles, their state machine, the permits that bound
//! concurrency, the notice a wake delivers, and the child provisioners/tasks
//! that must be killed when the session ends.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::kernel::cancellation::AbortSignal;
use crate::tools::ipython::IpythonKernelProvisioner;

pub const DEFAULT_MAX_PARALLEL_CELLS: usize = 4;
pub const MAX_PARALLEL_CELLS: usize = 16;
pub const MAX_WAIT_FOR_HANDLES: usize = 64;
/// A barrier is bounded so a stuck cell can never wedge a turn forever.
pub const DEFAULT_WAIT_FOR_TIMEOUT_MS: u64 = 300_000;

/// Max characters of a single tool output kept inline before head/tail
/// truncation kicks in. Beyond this the middle is dropped and a note points
/// at the full capture, so a long cell result cannot flood the model context.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 20_000;

/// Truncate a tool's captured output for the model context.
///
/// Up to [`MAX_TOOL_OUTPUT_CHARS`] characters pass through unchanged. Beyond
/// that the head and tail are kept (split evenly) and the middle is replaced
/// by a note reporting the full capture path and the total size, so the model
/// knows how much it is missing and where to read the rest. Truncation always
/// lands on a `char` boundary, never mid-UTF8.
pub fn truncate_tool_output(
    text: &str,
    full_path: Option<&std::path::Path>,
    total_bytes: u64,
) -> String {
    let total_chars = text.chars().count();
    if total_chars <= MAX_TOOL_OUTPUT_CHARS {
        return text.to_string();
    }
    let keep = MAX_TOOL_OUTPUT_CHARS / 2;
    // Head: the first `keep` chars (byte index of the (keep+1)-th char).
    let head_end = text
        .char_indices()
        .nth(keep)
        .map_or(text.len(), |(idx, _)| idx);
    // Tail: the last `keep` chars (byte index of the (keep+1)-th char back).
    let tail_start = text
        .char_indices()
        .rev()
        .nth(keep)
        .map_or(0, |(idx, _)| idx);
    let head = &text[..head_end];
    let tail = &text[tail_start..];
    let omitted_chars = total_chars - head.chars().count() - tail.chars().count();
    let mut out = String::with_capacity(MAX_TOOL_OUTPUT_CHARS + 512);
    out.push_str(head);
    match full_path {
        Some(path) => {
            let _ = write!(
                out,
                "

[... {omitted_chars} chars omitted (total {total_bytes} bytes); full output at: {} — read it with: print(open('{}', encoding='utf-8').read()) ...]

",
                path.display(),
                path.display(),
            );
        }
        None => {
            let _ = write!(
                out,
                "

[... {omitted_chars} chars omitted (total {total_bytes} bytes) ...]

",
            );
        }
    }
    out.push_str(tail);
    out
}

pub fn resolve_max_parallel_cells(configured: Option<usize>) -> usize {
    configured
        .unwrap_or(DEFAULT_MAX_PARALLEL_CELLS)
        .clamp(1, MAX_PARALLEL_CELLS)
}

/// High-water mark (bytes) for a session's background-output directory.
///
/// The capture layer (`tools::ipython`) caps the whole session at
/// `16 * DEFAULT_MAX_OUTPUT_CHARS` (1 MiB) and *silently drops* any append
/// that would cross it. Once the directory grows past half that budget we
/// delete the oldest settled `.out` files, so finished cells never starve the
/// headroom a still-running cell needs to keep capturing.
const OUTPUT_SESSION_HIGH_WATER: u64 = 8 * crate::kernel::shared::DEFAULT_MAX_OUTPUT_CHARS as u64;

/// Total size in bytes of the regular files directly inside `dir`.
fn dir_size(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries.flatten().fold(0u64, |total, entry| {
            total + std::fs::metadata(entry.path()).map_or(0, |m| m.len())
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Ok,
    Error,
    Aborted,
    Killed,
    Lost,
    Consumed,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Ok | Self::Error | Self::Aborted | Self::Killed | Self::Lost
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Aborted => "aborted",
            Self::Killed => "killed",
            Self::Lost => "lost",
            Self::Consumed => "consumed",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "ok" => Self::Ok,
            "error" => Self::Error,
            "aborted" => Self::Aborted,
            "killed" => Self::Killed,
            "consumed" => Self::Consumed,
            _ => Self::Lost,
        }
    }
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub state: JobState,
    pub summary: String,
    pub output_path: Option<PathBuf>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone)]
pub struct JobNotice {
    pub handle: String,
    pub outcome: JobOutcome,
}

#[derive(Debug, Clone)]
pub struct JobView {
    pub handle: String,
    pub state: JobState,
    pub source_index: usize,
    pub duration_ms: u64,
}

struct JobRecord {
    state: JobState,
    source_index: usize,
    cancel: CancellationToken,
    provisioner: Option<Arc<dyn IpythonKernelProvisioner>>,
    task: Option<JoinHandle<()>>,
    output_path: Option<PathBuf>,
    outcome: Option<JobOutcome>,
    started_at: Option<Instant>,
}

#[derive(Default)]
struct RegistryState {
    jobs: HashMap<String, JobRecord>,
    notices: Vec<JobNotice>,
}

pub struct IpythonJobRegistry {
    state: Mutex<RegistryState>,
    changed: Notify,
    pub semaphore: Arc<Semaphore>,
    next_id: AtomicU64,
    journal_path: Option<PathBuf>,
    on_settled: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    on_consume: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl IpythonJobRegistry {
    pub fn new(cap: usize, journal_path: Option<PathBuf>) -> Self {
        let registry = Self {
            state: Mutex::new(RegistryState::default()),
            changed: Notify::new(),
            semaphore: Arc::new(Semaphore::new(cap)),
            next_id: AtomicU64::new(0),
            journal_path,
            on_settled: Mutex::new(None),
            on_consume: Mutex::new(None),
            on_change: Mutex::new(None),
        };
        registry.load_journal();
        registry
    }

    fn load_journal(&self) {
        let Some(path) = &self.journal_path else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let next = value.get("nextId").and_then(Value::as_u64).unwrap_or(0);
        self.next_id.store(next, Ordering::SeqCst);
        let mut state = self.state.lock().expect("registry state lock");
        if let Some(jobs) = value.get("jobs").and_then(Value::as_object) {
            for (handle, row) in jobs {
                let state_name = row.get("state").and_then(Value::as_str).unwrap_or("lost");
                let parsed = JobState::parse(state_name);
                let final_state = if parsed.is_terminal() || parsed == JobState::Consumed {
                    parsed
                } else {
                    JobState::Lost
                };
                state.jobs.insert(
                    handle.clone(),
                    JobRecord {
                        state: final_state,
                        source_index: row.get("sourceIndex").and_then(Value::as_u64).unwrap_or(0)
                            as usize,
                        cancel: CancellationToken::new(),
                        provisioner: None,
                        task: None,
                        output_path: row
                            .get("outputPath")
                            .and_then(Value::as_str)
                            .map(PathBuf::from),
                        outcome: None,
                        started_at: None,
                    },
                );
            }
        }
    }

    fn persist(&self) {
        let Some(path) = &self.journal_path else {
            return;
        };
        let state = self.state.lock().expect("registry state lock");
        let mut jobs = serde_json::Map::new();
        for (handle, job) in &state.jobs {
            jobs.insert(
                handle.clone(),
                json!({
                    "state": job.state.as_str(),
                    "sourceIndex": job.source_index,
                    "outputPath": job.output_path,
                }),
            );
        }
        let document = json!({
            "nextId": self.next_id.load(Ordering::SeqCst),
            "jobs": jobs,
        });
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("tmp");
        if std::fs::write(&tmp, serde_json::to_vec(&document).unwrap_or_default()).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    pub fn set_on_settled(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self.on_settled.lock().expect("registry callback lock") = Some(callback);
    }

    /// Called when a barrier consumes a handle so the wakes layer can withdraw
    /// its notice and avoid delivering the same result twice.
    pub fn set_on_consume(&self, callback: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.on_consume.lock().expect("registry callback lock") = Some(callback);
    }

    pub fn set_on_change(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self.on_change.lock().expect("registry callback lock") = Some(callback);
    }

    fn notify_change(&self) {
        if let Some(callback) = self
            .on_change
            .lock()
            .expect("registry callback lock")
            .clone()
        {
            callback();
        }
    }

    pub fn next_handle(&self) -> String {
        format!("bg:{}", self.next_id.fetch_add(1, Ordering::SeqCst) + 1)
    }

    pub fn register(
        &self,
        handle: &str,
        source_index: usize,
        cancel: CancellationToken,
        provisioner: Arc<dyn IpythonKernelProvisioner>,
        output_path: Option<PathBuf>,
    ) {
        let mut state = self.state.lock().expect("registry state lock");
        state.jobs.insert(
            handle.to_string(),
            JobRecord {
                state: JobState::Queued,
                source_index,
                cancel,
                provisioner: Some(provisioner),
                task: None,
                output_path,
                outcome: None,
                started_at: None,
            },
        );
        drop(state);
        // `Queued` is not a terminal state, so it is not journaled (same
        // reasoning as `mark_running`): persisting every registration was
        // pure write amplification. Reap settled output that now overflows
        // the session budget before the new cell starts writing.
        self.reap_finished_outputs();
        self.notify_change();
    }

    pub fn set_task(&self, handle: &str, task: JoinHandle<()>) {
        let mut state = self.state.lock().expect("registry state lock");
        if let Some(job) = state.jobs.get_mut(handle) {
            job.task = Some(task);
        }
    }

    pub fn mark_running(&self, handle: &str) {
        let mut state = self.state.lock().expect("registry state lock");
        if let Some(job) = state.jobs.get_mut(handle) {
            if job.state == JobState::Queued {
                job.state = JobState::Running;
                job.started_at = Some(Instant::now());
            }
        }
        // `Running` is not journaled: a crash reloads any non-terminal job as
        // `Lost` regardless, so persisting every queued→running transition
        // bought no crash safety and amplified writes. Terminal states are
        // still persisted by `finish`/`kill`, and `Consumed` by `wait_for`.
        drop(state);
    }

    pub fn finish(&self, handle: &str, outcome: JobOutcome) {
        let callback = {
            let mut state = self.state.lock().expect("registry state lock");
            let Some(job) = state.jobs.get_mut(handle) else {
                return;
            };
            if job.state.is_terminal() || job.state == JobState::Consumed {
                return;
            }
            job.state = outcome.state;
            if job.outcome.is_none() {
                job.outcome = Some(outcome.clone());
            }
            state.notices.push(JobNotice {
                handle: handle.to_string(),
                outcome,
            });
            self.on_settled
                .lock()
                .expect("registry callback lock")
                .clone()
        };
        // The just-finished job's notice is still queued, so `reap_finished_outputs`
        // skips it; only settled jobs whose result was already delivered are
        // reaped. This runs before the terminal `persist` so the journal never
        // points at a file we just deleted.
        self.reap_finished_outputs();
        self.persist();
        self.changed.notify_waiters();
        self.notify_change();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// Release a settled job's child kernel and task handle.
    ///
    /// `finish` keeps the record (its outcome stays readable and journaled),
    /// but a finished job no longer needs a live provisioner. Without this,
    /// every background cell left its Python child resident until session
    /// teardown, even after its result had been consumed.
    pub async fn reap(&self, handle: &str) {
        let (provisioner, task, removed) = {
            let mut state = self.state.lock().expect("registry state lock");
            if let Some((provisioner, task)) = self.take_consumed_locked(&mut state, handle) {
                (provisioner, task, true)
            } else {
                let Some(job) = state.jobs.get_mut(handle) else {
                    return;
                };
                (job.provisioner.take(), job.task.take(), false)
            }
        };
        if let Some(provisioner) = provisioner {
            provisioner.kill().await;
        }
        // Dropping the JoinHandle detaches it: the calling task is reaping
        // itself, so awaiting it here would deadlock.
        drop(task);
        // A consumed record is fully delivered; drop it from the journal too so
        // a long session does not grow one row per background cell forever.
        if removed {
            self.persist();
        }
    }

    /// Remove a job record whose outcome has already been consumed, handing
    /// back any child kernel and task the caller must still release.
    ///
    /// A record is only dropped once it is `Consumed` (`wait_for` already
    /// returned its outcome and withdrew the wake notice) and no notice is
    /// still queued for it, so removing it can never strand a pending notice
    /// or an in-flight `wait_for`. Keeping the registry bounded is what stops
    /// the journal and RAM from growing without limit over a long session.
    fn take_consumed_locked(
        &self,
        state: &mut RegistryState,
        handle: &str,
    ) -> Option<(
        Option<Arc<dyn IpythonKernelProvisioner>>,
        Option<JoinHandle<()>>,
    )> {
        let job = state.jobs.get(handle)?;
        if job.state != JobState::Consumed
            || state.notices.iter().any(|notice| notice.handle == handle)
        {
            return None;
        }
        let job = state.jobs.remove(handle)?;
        Some((job.provisioner, job.task))
    }

    /// Delete settled jobs' `.out` files once the session output directory
    /// grows past [`OUTPUT_SESSION_HIGH_WATER`], oldest first.
    ///
    /// The capture layer caps the whole session at 1 MiB and silently drops
    /// any append that would cross it, so finished files left behind would
    /// eventually starve a still-running cell of headroom. A job whose notice
    /// is still queued is skipped: its summary has not been delivered yet, so
    /// its file must survive until the wake layer takes the notice.
    fn reap_finished_outputs(&self) {
        let output_dir = self.lock_state().jobs.values().find_map(|job| {
            job.output_path
                .as_ref()?
                .parent()
                .map(std::path::Path::to_path_buf)
        });
        let Some(output_dir) = output_dir else {
            return;
        };
        let mut session_used = dir_size(&output_dir);
        if session_used <= OUTPUT_SESSION_HIGH_WATER {
            return;
        }
        let settled: Vec<(Option<Instant>, String, PathBuf)> = {
            let state = self.lock_state();
            let mut settled: Vec<(Option<Instant>, String, PathBuf)> = state
                .jobs
                .iter()
                .filter(|(handle, job)| {
                    !matches!(job.state, JobState::Queued | JobState::Running)
                        && !state
                            .notices
                            .iter()
                            .any(|notice| notice.handle.as_str() == handle.as_str())
                })
                .filter_map(|(handle, job)| {
                    job.output_path
                        .clone()
                        .map(|path| (job.started_at, handle.clone(), path))
                })
                .collect();
            settled.sort_by(|(s1, h1, _), (s2, h2, _)| s1.cmp(s2).then_with(|| h1.cmp(h2)));
            settled
        };
        for (_started, handle, path) in settled {
            if session_used <= OUTPUT_SESSION_HIGH_WATER {
                break;
            }
            let size = std::fs::metadata(&path).map_or(0, |m| m.len());
            if std::fs::remove_file(&path).is_ok() {
                session_used = session_used.saturating_sub(size);
                if let Some(job) = self.lock_state().jobs.get_mut(&handle) {
                    job.output_path = None;
                }
            }
        }
    }

    pub fn mark_lost(&self, handle: &str, reason: String) {
        self.finish(
            handle,
            JobOutcome {
                state: JobState::Lost,
                summary: reason,
                output_path: None,
                duration_ms: 0,
            },
        );
    }

    pub fn state(&self, handle: &str) -> Option<JobState> {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .get(handle)
            .map(|job| job.state)
    }

    pub fn any_running(&self) -> bool {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .values()
            .any(|job| matches!(job.state, JobState::Queued | JobState::Running))
    }

    pub fn list(&self) -> Vec<JobView> {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .iter()
            .map(|(handle, job)| JobView {
                handle: handle.clone(),
                state: job.state,
                source_index: job.source_index,
                duration_ms: job
                    .started_at
                    .map_or(0, |started| started.elapsed().as_millis() as u64),
            })
            .collect()
    }

    pub fn take_notices(&self) -> Vec<JobNotice> {
        std::mem::take(&mut self.state.lock().expect("registry state lock").notices)
    }

    /// Kill one job: cancel the token, kill its child kernel and abort its task.
    pub async fn kill(&self, handle: &str) {
        let entry = {
            let mut state = self.state.lock().expect("registry state lock");
            let Some(job) = state.jobs.get_mut(handle) else {
                return;
            };
            if job.state.is_terminal() {
                return;
            }
            job.state = JobState::Killed;
            (
                job.cancel.clone(),
                job.provisioner.clone(),
                job.task.take(),
                job.output_path.clone(),
            )
        };
        entry.0.cancel();
        if let Some(provisioner) = entry.1 {
            provisioner.kill().await;
        }
        if let Some(task) = entry.2 {
            task.abort();
            let _ = task.await;
        }
        if let Some(path) = entry.3 {
            let _ = std::fs::remove_file(path);
        }
        // The child is gone and the job is terminal (`Killed`); drop the record
        // so a killed cell does not linger in the registry or journal. A queued
        // notice (never produced for a job killed mid-flight) would keep it.
        {
            let mut state = self.state.lock().expect("registry state lock");
            if !state.notices.iter().any(|notice| notice.handle == handle) {
                state.jobs.remove(handle);
            }
        }
        self.persist();
        self.changed.notify_waiters();
        self.notify_change();
    }

    pub async fn kill_all(&self) {
        // Capture the output directory before `kill` starts removing records,
        // so the purge below still runs once every record is gone.
        let output_dir = self.lock_state().jobs.values().find_map(|job| {
            job.output_path
                .as_ref()
                .and_then(|path| path.parent())
                .map(std::path::Path::to_path_buf)
        });
        let handles = self
            .lock_state()
            .jobs
            .iter()
            .filter(|(_, job)| !job.state.is_terminal())
            .map(|(handle, _)| handle.clone())
            .collect::<Vec<_>>();
        for handle in handles {
            self.kill(&handle).await;
        }
        // A job can settle (state becomes terminal) before its task reaches
        // `reap`. Teardown must still kill that child kernel: an open stdout
        // pipe from a surviving kernel keeps the host process alive.
        self.reap_all().await;
        // Purge the session-scoped output directory once all jobs are gone.
        if let Some(first) = output_dir {
            if first
                .file_name()
                .is_some_and(|name| name == "ipython-output")
            {
                let _ = std::fs::remove_dir_all(first);
            }
        }
    }

    /// Reap every job that still holds a child kernel, including ones that
    /// already reached a terminal state.
    pub async fn reap_all(&self) {
        let entries: Vec<(
            Option<Arc<dyn IpythonKernelProvisioner>>,
            Option<JoinHandle<()>>,
        )> = {
            let mut state = self.state.lock().expect("registry state lock");
            state
                .jobs
                .values_mut()
                .map(|job| (job.provisioner.take(), job.task.take()))
                .collect()
        };
        for (provisioner, task) in entries {
            if let Some(provisioner) = provisioner {
                provisioner.kill().await;
            }
            drop(task);
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.state.lock().expect("registry state lock")
    }

    /// Await handles, consume them, and return their outcomes.
    pub async fn wait_for(
        &self,
        handles: &[String],
        signal: Option<AbortSignal>,
        timeout: Duration,
    ) -> Result<Vec<JobOutcome>, String> {
        if handles.is_empty() || handles.len() > MAX_WAIT_FOR_HANDLES {
            return Err(format!(
                "wait_for accepts 1..={MAX_WAIT_FOR_HANDLES} handles"
            ));
        }
        if handles
            .iter()
            .enumerate()
            .any(|(index, handle)| handles[..index].contains(handle))
        {
            return Err("duplicate wait_for handle".to_string());
        }
        let cancelled = async {
            match &signal {
                Some(signal) => signal.cancelled().await,
                None => std::future::pending().await,
            }
        };
        // Children of records consumed below are killed after the lock is
        // released; collect them here so removal stays synchronous with the
        // state transition.
        let mut reaped: Vec<(
            Option<Arc<dyn IpythonKernelProvisioner>>,
            Option<JoinHandle<()>>,
        )> = Vec::new();
        let wait = async {
            loop {
                // Register the notification BEFORE checking the state so a
                // completion between check and await cannot be missed.
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let outcomes = {
                    let mut state = self.state.lock().expect("registry state lock");
                    let mut outcomes = Vec::with_capacity(handles.len());
                    let mut pending = false;
                    for handle in handles {
                        let digits = handle.strip_prefix("bg:").filter(|digits| {
                            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                        });
                        if digits.is_none() {
                            return Err(format!(
                                "invalid wait_for handle {handle:?}; expected bg:<number>"
                            ));
                        }
                        let Some(job) = state.jobs.get(handle) else {
                            return Err(format!("unknown wait_for handle {handle:?}"));
                        };
                        if matches!(
                            job.state,
                            JobState::Consumed | JobState::Killed | JobState::Lost
                        ) {
                            return Err(format!(
                                "wait_for handle {handle:?} is {}",
                                job.state.as_str()
                            ));
                        }
                        if job.state.is_terminal() {
                            outcomes.push(job.outcome.clone().unwrap_or(JobOutcome {
                                state: job.state,
                                summary: String::new(),
                                output_path: None,
                                duration_ms: 0,
                            }));
                        } else {
                            pending = true;
                        }
                    }
                    if pending {
                        None
                    } else {
                        for handle in handles {
                            if let Some(job) = state.jobs.get_mut(handle) {
                                job.state = JobState::Consumed;
                            }
                            state
                                .notices
                                .retain(|notice| notice.handle.as_str() != handle.as_str());
                            // The outcome was just handed to the caller and the
                            // wake notice withdrawn, so the record is safe to
                            // drop; release its child kernel after unlocking.
                            if let Some(entry) = self.take_consumed_locked(&mut state, handle) {
                                reaped.push(entry);
                            }
                        }
                        Some(outcomes)
                    }
                };
                if let Some(outcomes) = outcomes {
                    return Ok(outcomes);
                }
                notified.await;
            }
        };
        let result = tokio::select! {
            result = tokio::time::timeout(timeout, wait) => {
                result.map_err(|_| "wait_for timed out".to_string())?
            }
            () = cancelled => return Err("wait_for cancelled by turn abort".to_string()),
        };
        if let Some(callback) = self
            .on_consume
            .lock()
            .expect("registry callback lock")
            .clone()
        {
            for handle in handles {
                callback(handle);
            }
        }
        self.persist();
        for (provisioner, task) in reaped {
            if let Some(provisioner) = provisioner {
                provisioner.kill().await;
            }
            drop(task);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_max_parallel_cells_clamps_and_defaults() {
        assert_eq!(resolve_max_parallel_cells(None), 4);
        assert_eq!(resolve_max_parallel_cells(Some(0)), 1);
        assert_eq!(resolve_max_parallel_cells(Some(2)), 2);
        assert_eq!(resolve_max_parallel_cells(Some(16)), 16);
        assert_eq!(resolve_max_parallel_cells(Some(99)), 16);
    }

    #[test]
    fn wait_for_rejects_unknown_malformed_and_duplicate_handles() {
        let registry = IpythonJobRegistry::new(4, None);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            assert!(registry
                .wait_for(&[], None, Duration::from_secs(1))
                .await
                .is_err());
            assert!(registry
                .wait_for(&["1".to_string()], None, Duration::from_secs(1))
                .await
                .is_err());
            assert!(registry
                .wait_for(&["bg:abc".to_string()], None, Duration::from_secs(1))
                .await
                .is_err());
            assert!(registry
                .wait_for(&["bg:1".to_string()], None, Duration::from_secs(1))
                .await
                .is_err());
            // The duplicate guard: the same handle twice must be refused.
            assert!(registry
                .wait_for(
                    &["bg:1".to_string(), "bg:1".to_string()],
                    None,
                    Duration::from_secs(1)
                )
                .await
                .is_err());
        });
    }

    #[test]
    fn finish_is_idempotent_and_notices_are_drained_once() {
        let registry = IpythonJobRegistry::new(4, None);
        registry.lock_state().jobs.insert(
            "bg:1".to_string(),
            JobRecord {
                state: JobState::Queued,
                source_index: 0,
                cancel: CancellationToken::new(),
                provisioner: None,
                task: None,
                output_path: None,
                outcome: None,
                started_at: None,
            },
        );
        registry.mark_running("bg:1");
        assert!(registry.any_running());
        let outcome = JobOutcome {
            state: JobState::Ok,
            summary: "done".to_string(),
            output_path: None,
            duration_ms: 1,
        };
        registry.finish("bg:1", outcome.clone());
        registry.finish("bg:1", outcome);
        assert!(!registry.any_running());
        assert_eq!(registry.take_notices().len(), 1);
        assert!(registry.take_notices().is_empty());
    }
}
