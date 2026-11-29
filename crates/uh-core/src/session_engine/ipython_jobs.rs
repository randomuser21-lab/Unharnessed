#![allow(
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use
)]

//! Session-owned registry of detached `ipython` jobs.
//!
//! This is the single owner of background-job state: handles, their state
//! machine, the permits that bound concurrency, the `oneshot` a `wait_for`
//! barrier awaits, and the notices a wake delivers. The kernel provisioners
//! and the wakes layer only hold handles into this registry.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

/// Default bound on simultaneously live isolated cells (`settings.json`).
pub const DEFAULT_MAX_PARALLEL_CELLS: usize = 4;
/// Hard ceiling for the setting.
pub const MAX_PARALLEL_CELLS: usize = 16;
/// Bound on the number of handles one `wait_for` may name.
pub const MAX_WAIT_FOR_HANDLES: usize = 64;

/// Resolve the configured bound: invalid types load as `None` (the settings
/// loader's lenient path), numeric values are clamped to `[1, 16]`.
pub fn resolve_max_parallel_cells(configured: Option<usize>) -> usize {
    configured
        .unwrap_or(DEFAULT_MAX_PARALLEL_CELLS)
        .clamp(1, MAX_PARALLEL_CELLS)
}

/// Lifecycle of one handle. Terminal states are `Ok`, `Error`, `Aborted`,
/// `Killed`, `Lost`; `Consumed` and `Expired` are post-delivery bookkeeping.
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
    Expired,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Ok | Self::Error | Self::Aborted | Self::Killed | Self::Lost
        )
    }
}

/// What a barrier or a wake learns when a job settles.
#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub state: JobState,
    pub summary: String,
    pub output_path: Option<PathBuf>,
    pub duration_ms: u64,
}

/// A finish notice queued for the wakes layer.
#[derive(Debug, Clone)]
pub struct JobNotice {
    pub handle: String,
    pub outcome: JobOutcome,
}

#[derive(Debug)]
struct JobRecord {
    state: JobState,
    source_index: usize,
    code: String,
    cancel: CancellationToken,
    outcome: Option<JobOutcome>,
    started_at: Option<Instant>,
}

#[derive(Default)]
struct RegistryState {
    jobs: HashMap<String, JobRecord>,
    notices: Vec<JobNotice>,
}

/// The session-scoped job registry.
pub struct IpythonJobRegistry {
    state: Mutex<RegistryState>,
    changed: Notify,
    pub semaphore: Arc<Semaphore>,
    next_id: AtomicU64,
    on_settled: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl IpythonJobRegistry {
    pub fn new(cap: usize) -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
            changed: Notify::new(),
            semaphore: Arc::new(Semaphore::new(cap)),
            next_id: AtomicU64::new(0),
            on_settled: Mutex::new(None),
        }
    }

    /// Install the host callback fired on every terminal transition (`poke()`
    /// plus the embedding's background-work-settled hook).
    pub fn set_on_settled(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self.on_settled.lock().expect("registry callback lock") = Some(callback);
    }

    /// A globally unique, never-reused handle for this session.
    pub fn next_handle(&self) -> String {
        format!("bg:{}", self.next_id.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Register a job before its kernel is spawned.
    pub fn register(
        &self,
        handle: &str,
        source_index: usize,
        code: String,
        cancel: CancellationToken,
    ) {
        let mut state = self.state.lock().expect("registry state lock");
        state.jobs.insert(
            handle.to_string(),
            JobRecord {
                state: JobState::Queued,
                source_index,
                code,
                cancel,
                outcome: None,
                started_at: None,
            },
        );
    }

    /// Mark a job as actually executing, so `any_running()` and the wakes
    /// layer can keep an idle session alive.
    pub fn mark_running(&self, handle: &str) {
        let mut state = self.state.lock().expect("registry state lock");
        if let Some(job) = state.jobs.get_mut(handle) {
            if job.state == JobState::Queued {
                job.state = JobState::Running;
                job.started_at = Some(Instant::now());
            }
        }
    }

    /// Terminal transition. Idempotent: a late duplicate completion is
    /// ignored. Wakes waiters and fires the host callback exactly once.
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
            job.outcome = Some(outcome.clone());
            state.notices.push(JobNotice {
                handle: handle.to_string(),
                outcome,
            });
            self.on_settled
                .lock()
                .expect("registry callback lock")
                .clone()
        };
        self.changed.notify_waiters();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// Fail a handle whose kernel was lost before it could report a result.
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

    /// True while at least one handle is queued or running.
    pub fn any_running(&self) -> bool {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .values()
            .any(|job| matches!(job.state, JobState::Queued | JobState::Running))
    }

    pub fn handle_count(&self) -> usize {
        self.state.lock().expect("registry state lock").jobs.len()
    }

    pub fn source_index(&self, handle: &str) -> Option<usize> {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .get(handle)
            .map(|job| job.source_index)
    }

    pub fn code(&self, handle: &str) -> Option<String> {
        self.state
            .lock()
            .expect("registry state lock")
            .jobs
            .get(handle)
            .map(|job| job.code.clone())
    }

    /// Drain finish notices for the wakes layer.
    pub fn take_notices(&self) -> Vec<JobNotice> {
        std::mem::take(&mut self.state.lock().expect("registry state lock").notices)
    }

    /// Withdraw a notice once the model has already seen the handle's output
    /// through a `wait_for` barrier (the `ipython.consumed` equivalent).
    pub fn withdraw_notice(&self, handle: &str) {
        let mut state = self.state.lock().expect("registry state lock");
        state.notices.retain(|notice| notice.handle != handle);
    }

    /// Kill every live job, silently (session teardown).
    pub fn kill_all(&self) {
        let tokens: Vec<CancellationToken> = {
            let mut state = self.state.lock().expect("registry state lock");
            state
                .jobs
                .values_mut()
                .filter(|job| !job.state.is_terminal() && job.state != JobState::Consumed)
                .map(|job| {
                    job.state = JobState::Killed;
                    job.cancel.clone()
                })
                .collect()
        };
        for token in tokens {
            token.cancel();
        }
        self.changed.notify_waiters();
    }

    /// Await a set of handles and consume them.
    ///
    /// Unknown, malformed, killed, lost or already consumed handles are
    /// rejected before any side effect. The barrier waits on the registry's
    /// own `Notify` — never on the wakes queue, which only delivers at a
    /// settled turn boundary and would deadlock a running turn.
    pub async fn wait_for(&self, handles: &[String]) -> Result<Vec<JobOutcome>, String> {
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
        loop {
            // Subscribe before checking so a completion between check and
            // await cannot be missed.
            let notified = self.changed.notified();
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
                        JobState::Consumed | JobState::Expired | JobState::Killed | JobState::Lost
                    ) {
                        return Err(format!(
                            "wait_for handle {handle:?} is {}",
                            match job.state {
                                JobState::Consumed => "already consumed",
                                JobState::Expired => "expired",
                                JobState::Killed => "killed",
                                JobState::Lost => "lost",
                                _ => "unavailable",
                            }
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
                    // Transaction: consume every handle and withdraw every
                    // queued notice together, so no result is delivered twice.
                    for handle in handles {
                        if let Some(job) = state.jobs.get_mut(handle) {
                            job.state = JobState::Consumed;
                        }
                        state
                            .notices
                            .retain(|notice| notice.handle.as_str() != handle.as_str());
                    }
                    Some(outcomes)
                }
            };
            if let Some(outcomes) = outcomes {
                return Ok(outcomes);
            }
            notified.await;
        }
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
        let registry = IpythonJobRegistry::new(4);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            assert!(registry.wait_for(&[]).await.is_err());
            assert!(registry.wait_for(&["1".to_string()]).await.is_err());
            assert!(registry.wait_for(&["bg:abc".to_string()]).await.is_err());
            assert!(registry.wait_for(&["bg:1".to_string()]).await.is_err());
            let token = CancellationToken::new();
            registry.register("bg:1", 0, "x=1".to_string(), token);
            assert!(registry
                .wait_for(&["bg:1".to_string(), "bg:1".to_string()])
                .await
                .is_err());
        });
    }

    #[test]
    fn finish_is_idempotent_and_notices_are_drained_once() {
        let registry = IpythonJobRegistry::new(4);
        let token = CancellationToken::new();
        registry.register("bg:1", 0, "x=1".to_string(), token);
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
