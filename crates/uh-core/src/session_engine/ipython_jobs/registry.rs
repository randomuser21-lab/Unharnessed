#![allow(
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::type_complexity
)]

//! The job registry: handle bookkeeping, the permit gate, the wait/collect
//! surface, and the kill-all a session dispose runs.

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

use super::{
    dir_size, IpythonJobRegistry, JobNotice, JobOutcome, JobRecord, JobState, JobView,
    RegistryState, MAX_WAIT_FOR_HANDLES, OUTPUT_SESSION_HIGH_WATER,
};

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
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "ipython job journal unreadable; starting with an empty journal"
                );
                return;
            }
        };
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                // Quarantine the corrupt journal instead of silently
                // resetting nextId to 0 (which would reuse handles a
                // previous session may still reference). The corrupt
                // bytes stay on disk for diagnosis, and the id counter
                // restarts from a time-based floor no earlier small
                // handle can collide with.
                let quarantine = {
                    let mut name = path.as_os_str().to_os_string();
                    name.push(".corrupt");
                    PathBuf::from(name)
                };
                if let Err(rename_error) = std::fs::rename(path, &quarantine) {
                    tracing::warn!(
                        path = %path.display(),
                        quarantine = %quarantine.display(),
                        error = %rename_error,
                        "failed to quarantine corrupt ipython job journal"
                    );
                }
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "ipython job journal is corrupt; quarantined it and restarted handle ids from a time-based floor"
                );
                let floor = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(1, |d| d.as_millis() as u64);
                self.next_id.store(floor.max(1), Ordering::SeqCst);
                return;
            }
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut max_handle_id: u64 = 0;
        if let Some(jobs) = value.get("jobs").and_then(Value::as_object) {
            for (handle, row) in jobs {
                if let Some(id) = handle
                    .strip_prefix("bg:")
                    .and_then(|n| n.parse::<u64>().ok())
                {
                    max_handle_id = max_handle_id.max(id);
                }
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
        drop(state);
        // A missing/invalid nextId must never go backwards past a handle
        // the journal still names: that would reuse a live handle.
        let stored = value.get("nextId").and_then(Value::as_u64).unwrap_or(0);
        self.next_id
            .store(stored.max(max_handle_id), Ordering::SeqCst);
    }

    fn persist(&self) {
        let Some(path) = &self.journal_path else {
            return;
        };
        // Snapshot under the lock, then release it BEFORE any filesystem
        // IO: holding the registry mutex across create/write/rename
        // stalls every job operation behind disk latency.
        let document = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
            json!({
                "nextId": self.next_id.load(Ordering::SeqCst),
                "jobs": jobs,
            })
        };
        let bytes = match serde_json::to_vec(&document) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "failed to serialize ipython job journal"
                );
                return;
            }
        };
        if let Some(parent) = path.parent() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                tracing::warn!(
                    path = %parent.display(),
                    error = %error,
                    "failed to create ipython job journal directory"
                );
                return;
            }
        }
        // A fixed `.tmp` name races when two processes share one journal
        // directory; make the temp name unique per process + call.
        static PERSIST_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = PERSIST_SEQ.fetch_add(1, Ordering::SeqCst);
        let tmp = path.with_extension(format!("tmp{}-{seq}", std::process::id()));
        let write_result = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&tmp);
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "failed to persist ipython job journal"
            );
        }
    }

    pub fn set_on_settled(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_settled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
    }

    /// Called when a barrier consumes a handle so the wakes layer can withdraw
    /// its notice and avoid delivering the same result twice.
    pub fn set_on_consume(&self, callback: Arc<dyn Fn(&str) + Send + Sync>) {
        *self
            .on_consume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
    }

    pub fn set_on_change(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(callback);
    }

    fn notify_change(&self) {
        if let Some(callback) = self
            .on_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
                .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    #[allow(clippy::unused_self)]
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

    /// The output file a job captures to, if it has one (background cells do).
    pub fn output_path(&self, handle: &str) -> Option<PathBuf> {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .get(handle)
            .and_then(|job| job.output_path.clone())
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

    pub(super) fn lock_state(&self) -> std::sync::MutexGuard<'_, RegistryState> {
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
