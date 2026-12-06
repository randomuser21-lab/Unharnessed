//! Deferred wake-ups of an idle in-process session (`-p` and ACP): a
//! detached `bash()` completion, a quota park's reset, the goal's no-progress
//! backoff, and the goal continuation owed behind a running `bash()`. The daemon worker owned them before
//! (`bash_notices`, the quota-resume and goal-backoff cron jobs); the
//! in-process hosts now drive them through [`SessionEngine::next_wake`].
//!
//! The kernel sends `bash.completed` when a background `bash()` outlives
//! the cell that started it and nobody read its result (`bash.py`). The
//! notice waits here until the host reaches a settled boundary, and a read
//! that reaches the model first (`bash.consumed`) withdraws it. Unlike the
//! daemon, a notice is never steered into a running turn: the host
//! delivers it once the run settles.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::engine::SessionEngine;
use super::goal_driver::GOAL_BACKOFF_WAKE_MARKER_TEXT;
use super::messages::{create_async_bash_completion_message, mark_async_bash_timeout};
use super::provider_park::QUOTA_RESUME_MARKER_TEXT;
use crate::kernel::shared::{host_handler, HostRequestHandlers};

/// How long a finished command's notice may wait for the commands still
/// running beside it: the notices then go together, in one turn.
const NOTICE_BATCH_MS: u64 = 2 * 60 * 1000;

/// Cap on the completion notices queued per kind. A goal that stays blocked
/// for a long time keeps producing `bash.completed`/`ipython` notices that
/// nothing drains (`take_due_wake_inner` returns early while blocked); without
/// a cap they pile up without bound and then deliver in one huge turn at
/// unblock. Past the cap the oldest notices drop and a single coalescing
/// marker row reports how many went (added at delivery, so markers cannot
/// accumulate either).
const MAX_PENDING_NOTICES: usize = 256;

/// What wakes an idle session.
#[derive(Debug, Clone)]
pub enum Wake {
    /// Detached `bash()` commands finished: the turn runs on these injected
    /// `[bash-done ...]` rows (`AgentSession::prompt_injected_messages`).
    BashDone(Vec<uh_types::session::CustomMessage>),
    /// Detached `ipython` cells finished: injected as `[ipython-done]` rows.
    IpythonDone(Vec<uh_types::session::CustomMessage>),
    /// A timed wake (quota reset, goal backoff): the turn runs on this
    /// marker prompt.
    Marker(&'static str),
    /// The goal's wait on a command is over: the turn runs on the continuation
    /// the host takes at admission
    /// ([`SessionEngine::take_owed_goal_continuation`]).
    GoalContinuation,
}

impl Wake {
    /// What woke the session: `bash`, `quota` or `goal`.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Wake::BashDone(_) => "bash",
            Wake::IpythonDone(_) => "ipython",
            Wake::Marker(text) if *text == QUOTA_RESUME_MARKER_TEXT => "quota",
            Wake::Marker(_) | Wake::GoalContinuation => "goal",
        }
    }
}

/// The session's pending wakes; the `bash.*` host handlers and the retry
/// chain's quota park feed it, the host drains it.
#[derive(Default)]
pub struct SessionWakes {
    state: Mutex<WakeState>,
    changed: Notify,
}

#[derive(Default)]
struct WakeState {
    /// Wakes a host took but could not run yet (ACP: a prompt turn held
    /// the session); they come first.
    requeued: std::collections::VecDeque<Wake>,
    /// Undelivered completions, oldest first, with the pid and command
    /// `bash.consumed` matches on (pids are reused across handles).
    notices: Vec<(u32, String, uh_types::session::CustomMessage)>,
    /// Finished detached ipython cells, oldest first.
    ipython_notices: Vec<uh_types::session::CustomMessage>,
    /// Completion notices dropped because the queues were full while the
    /// session could not drain them (a blocked goal); reported once as a
    /// coalescing marker at the next delivery.
    notices_dropped: usize,
    ipython_notices_dropped: usize,
    /// Set by the engine from the session's job registry so `-p` keeps waiting
    /// while a detached cell is alive.
    ipython_running: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// The quota park's resume instant (epoch ms).
    quota_resume_at_ms: Option<u64>,
    /// Parks of the current quota episode; a turn that succeeds ends it.
    quota_parks_used: u32,
    /// The goal backoff deadline last seen open; due once it passes.
    goal_wake_at_ms: Option<u64>,
}

impl SessionWakes {
    /// Wake a waiting [`SessionEngine::next_wake`]: something it waits on
    /// may have changed (a stored permit covers a waiter that has not
    /// started waiting yet).
    pub fn poke(&self) {
        self.changed.notify_one();
    }

    /// Install the probe used by `background_work()` to keep an idle session
    /// alive while detached ipython cells run.
    pub fn set_ipython_running_probe(&self, probe: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.state().ipython_running = Some(probe);
    }

    /// Withdraw a notice already delivered to the queue: the model saw the
    /// handle through a `wait_for` barrier first. A wake the host took but
    /// could not run carries the same rows in `requeued`; purge those too,
    /// or the next boundary re-delivers the notice the model already saw.
    pub fn withdraw_ipython_notice(&self, handle: &str) {
        let mut state = self.state();
        state
            .ipython_notices
            .retain(|row| !ipython_notice_matches(row, handle));
        state.requeued.retain_mut(|wake| match wake {
            Wake::IpythonDone(rows) => {
                rows.retain(|row| !ipython_notice_matches(row, handle));
                !rows.is_empty()
            }
            _ => true,
        });
    }

    /// Queue finish notices produced by the job registry.
    pub fn push_ipython_notices(&self, notices: Vec<uh_types::session::CustomMessage>) {
        if notices.is_empty() {
            return;
        }
        let mut state = self.state();
        state.ipython_notices.extend(notices);
        // Past the cap the oldest drop: a blocked goal must not let the queue
        // grow without bound. The dropped count becomes one marker at delivery.
        if state.ipython_notices.len() > MAX_PENDING_NOTICES {
            let excess = state.ipython_notices.len() - MAX_PENDING_NOTICES;
            state.ipython_notices.drain(..excess);
            state.ipython_notices_dropped += excess;
        }
        drop(state);
        self.poke();
    }

    /// Wait until [`SessionWakes::poke`] signals a change.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    /// Hand back a wake the host took but cannot run now: the next
    /// [`SessionEngine::take_due_wake`] returns it first. An owed continuation
    /// needs no keeping: it stays owed until a boundary delivers it, and is
    /// judged due again.
    pub fn requeue(&self, wake: Wake) {
        if !matches!(wake, Wake::GoalContinuation) {
            self.state().requeued.push_front(wake);
        }
    }

    fn state(&self) -> MutexGuard<'_, WakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The `bash.completed`/`bash.consumed` kernel host handlers, with the
    /// TS validation: a positive integer pid, a non-empty command, and an
    /// integer exit code (plus, for a command its timeout stopped, a
    /// positive `timeoutSeconds`).
    pub(crate) fn register_host_handlers(wakes: &Arc<Self>, handlers: &mut HostRequestHandlers) {
        let completed = Arc::clone(wakes);
        handlers.register(
            "bash.completed",
            host_handler(move |payload| {
                let wakes = Arc::clone(&completed);
                async move {
                    let (pid, command) = bash_notice_identity(&payload.data)?;
                    let exit_code = payload
                        .data
                        .get("exitCode")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            anyhow::anyhow!("bash.completed exitCode must be an integer")
                        })?;
                    // Present only when the kernel stopped the command at its timeout.
                    let timeout_seconds = match payload.data.get("timeoutSeconds") {
                        None | Some(Value::Null) => None,
                        Some(value) => {
                            Some(value.as_f64().filter(|seconds| *seconds > 0.0).ok_or_else(
                                || {
                                    anyhow::anyhow!(
                                        "bash.completed timeoutSeconds must be a positive number"
                                    )
                                },
                            )?)
                        }
                    };
                    let mut message =
                        create_async_bash_completion_message(pid, &command, exit_code, now_ms());
                    if let Some(seconds) = timeout_seconds {
                        mark_async_bash_timeout(&mut message, seconds);
                    }
                    {
                        let mut state = wakes.state();
                        state.notices.push((pid, command, message));
                        // Past the cap the oldest drop (see push_ipython_notices).
                        if state.notices.len() > MAX_PENDING_NOTICES {
                            let excess = state.notices.len() - MAX_PENDING_NOTICES;
                            state.notices.drain(..excess);
                            state.notices_dropped += excess;
                        }
                    }
                    wakes.poke();
                    Ok(serde_json::json!({}))
                }
            }),
        );
        let consumed = Arc::clone(wakes);
        handlers.register(
            "bash.consumed",
            host_handler(move |payload| {
                let wakes = Arc::clone(&consumed);
                async move {
                    let (pid, command) = bash_notice_identity(&payload.data)?;
                    let mut state = wakes.state();
                    state.notices.retain(|(notice_pid, notice_command, _)| {
                        *notice_pid != pid || *notice_command != command
                    });
                    // The same rows may sit in a wake the host requeued
                    // while a prompt turn held the session: drop them there
                    // as well, or the completion is delivered twice.
                    state.requeued.retain_mut(|wake| match wake {
                        Wake::BashDone(rows) => {
                            rows.retain(|row| !bash_notice_matches(row, pid, &command));
                            !rows.is_empty()
                        }
                        _ => true,
                    });
                    Ok(serde_json::json!({}))
                }
            }),
        );
    }

    /// Park the session until `resume_at_ms`: the quota resume marker
    /// becomes due then.
    pub(crate) fn park_quota(&self, resume_at_ms: u64) {
        {
            let mut state = self.state();
            state.quota_resume_at_ms = Some(resume_at_ms);
            state.quota_parks_used += 1;
        }
        self.poke();
    }

    pub(crate) fn quota_parks_used(&self) -> u32 {
        self.state().quota_parks_used
    }

    /// A turn succeeded: the quota episode (and its park budget) ends.
    pub(crate) fn end_quota_episode(&self) {
        self.state().quota_parks_used = 0;
    }

    /// Drop the queued completion notices (the work they report is over).
    pub(crate) fn drop_notices(&self) {
        let mut state = self.state();
        state.notices.clear();
        state.notices_dropped = 0;
    }
}

fn ipython_notice_matches(row: &uh_types::session::CustomMessage, handle: &str) -> bool {
    row.details
        .as_ref()
        .and_then(|details| details.get("handle"))
        .and_then(Value::as_str)
        == Some(handle)
}

fn bash_notice_matches(row: &uh_types::session::CustomMessage, pid: u32, command: &str) -> bool {
    let Some(details) = row.details.as_ref() else {
        return false;
    };
    details.get("pid").and_then(Value::as_u64) == Some(u64::from(pid))
        && details.get("command").and_then(Value::as_str) == Some(command)
}

fn bash_notice_identity(data: &Value) -> anyhow::Result<(u32, String)> {
    let pid = data
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0)
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(|| anyhow::anyhow!("bash.completed pid must be a positive integer"))?;
    let command = data
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| anyhow::anyhow!("bash.completed command must be a non-empty string"))?
        .to_string();
    Ok((pid, command))
}

/// One coalescing row that stands in for the completion notices dropped while
/// the session was blocked and could not drain them. It carries no pid/handle,
/// so `bash.consumed`/`withdraw_ipython_notice` never match it.
fn create_dropped_notices_marker(
    kind: &str,
    dropped: usize,
    timestamp: u64,
) -> uh_types::session::CustomMessage {
    uh_types::session::CustomMessage {
        custom_type: if kind == "ipython" {
            super::messages::IPYTHON_DONE_CUSTOM_TYPE.to_string()
        } else {
            super::messages::ASYNC_BASH_COMPLETION_CUSTOM_TYPE.to_string()
        },
        content: uh_types::ai::UserContent::Text(format!(
            "[{kind}-done] {dropped} earlier completion notice(s) were dropped while the session was blocked"
        )),
        display: true,
        details: None,
        timestamp,
        rest: serde_json::Map::default(),
    }
}

fn now_ms() -> u64 {
    crate::autonomous::now_millis()
}

impl SessionEngine {
    /// The session's pending wakes.
    #[must_use]
    pub fn wakes(&self) -> &Arc<SessionWakes> {
        &self.wakes
    }

    /// The cleanup after the goal completed (since the last call): the
    /// commands it left running stop without a notice and the queued notices
    /// drop, so nothing wakes a session whose work is done. Returns whether
    /// the goal had completed.
    pub async fn stop_after_completed_goal(&self) -> bool {
        if !self.goal_driver.lock().await.take_completed() {
            return false;
        }
        // No kernel running: no command is left either.
        if let Err(error) = self.bash_activity("kill_all", None, 50).await {
            tracing::debug!("no commands to stop after the goal completed: {error:#}");
        }
        if let Err(error) = self.task_activity("kill_all", None).await {
            tracing::debug!("no background tasks to stop after the goal completed: {error:#}");
        }
        self.wakes.drop_notices();
        true
    }

    /// Whether a `bash()` command of this session still runs, as the kernel
    /// lists them (the goal's wait reads the same list). A failed list or a
    /// dead kernel counts as none.
    async fn any_command_running(&self) -> bool {
        let Ok(listed) = self.bash_activity("list", None, 50).await else {
            return false;
        };
        listed["activities"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|row| row["status"] == "running")
    }

    /// Whether a `bash()` command of this session still runs in the background.
    fn background_work(&self) -> bool {
        let ipython = self
            .wakes
            .state()
            .ipython_running
            .as_ref()
            .is_some_and(|probe| probe());
        ipython
            || self
                .provisioner
                .manager()
                .is_some_and(|manager| manager.has_background_work())
    }

    /// The next wake due now, if any: a requeued wake first, then the queued
    /// `bash()` completions, a quota resume, the goal backoff (dropped when
    /// the goal is no longer active), and the continuation owed behind a
    /// command (after the completions: they say what ended). Completions go
    /// together once no command runs any more, or once the oldest has waited
    /// [`NOTICE_BATCH_MS`]: a batch of commands wakes the model once, not
    /// once per command. A blocked goal waits for the user: nothing wakes the
    /// session, and the completions stay queued until the goal resumes.
    pub async fn take_due_wake(&self) -> Option<Wake> {
        let wake = self.take_due_wake_inner().await;
        if let Some(wake) = &wake {
            // A wake is a state change: the kind says what ran.
            tracing::info!(event = "wake", kind = wake.kind(), outcome = "due");
        }
        wake
    }

    async fn take_due_wake_inner(&self) -> Option<Wake> {
        if self.goal_driver.lock().await.state().status == uh_types::goal::GoalStatus::Blocked {
            return None;
        }
        let owed = self.goal_driver.lock().await.owes_continuation();
        let notices_queued = !self.wakes.state().notices.is_empty();
        // One view of the running commands for the notices and the owed
        // continuation (the kernel's list): the notices then always come
        // before the continuation that the same command's end released.
        let command_running = (owed || notices_queued) && self.any_command_running().await;
        let (goal_window, goal_active, owed_due) = {
            let driver = self.goal_driver.lock().await;
            (
                driver.backoff_wake_at(),
                driver.owns_continuation_wakeup(),
                driver.owed_continuation_due(command_running),
            )
        };
        let now = now_ms();
        let mut state = self.wakes.state();
        if let Some(wake) = state.requeued.pop_front() {
            return Some(wake);
        }
        match goal_window {
            Some(at) => state.goal_wake_at_ms = Some(at),
            // The window closed early (a turn made progress): no wake.
            None if state.goal_wake_at_ms.is_some_and(|at| at > now) => {
                state.goal_wake_at_ms = None;
            }
            None => {}
        }
        // Delivery mode is fixed by job state: immediate when nothing else
        // runs, otherwise batched like the bash notices.
        let ipython_running = state.ipython_running.as_ref().is_some_and(|probe| probe());
        let jobs_running = command_running || ipython_running;
        if state
            .ipython_notices
            .first()
            .is_some_and(|oldest| !jobs_running || now >= oldest.timestamp + NOTICE_BATCH_MS)
        {
            let dropped = std::mem::take(&mut state.ipython_notices_dropped);
            let mut rows = std::mem::take(&mut state.ipython_notices);
            if dropped > 0 {
                rows.insert(0, create_dropped_notices_marker("ipython", dropped, now));
            }
            return Some(Wake::IpythonDone(rows));
        }
        if state.notices.first().is_some_and(|(_, _, oldest)| {
            !command_running || now >= oldest.timestamp + NOTICE_BATCH_MS
        }) {
            let dropped = std::mem::take(&mut state.notices_dropped);
            let mut rows: Vec<_> = state
                .notices
                .drain(..)
                .map(|(_, _, notice)| notice)
                .collect();
            if dropped > 0 {
                rows.insert(0, create_dropped_notices_marker("bash", dropped, now));
            }
            return Some(Wake::BashDone(rows));
        }
        if state.quota_resume_at_ms.is_some_and(|at| at <= now) {
            state.quota_resume_at_ms = None;
            return Some(Wake::Marker(QUOTA_RESUME_MARKER_TEXT));
        }
        if state.goal_wake_at_ms.is_some_and(|at| at <= now) {
            state.goal_wake_at_ms = None;
            if goal_active {
                return Some(Wake::Marker(GOAL_BACKOFF_WAKE_MARKER_TEXT));
            }
        }
        owed_due.then_some(Wake::GoalContinuation)
    }

    /// Wait for the next wake.
    ///
    /// With a `limit` (`-p`), the wait returns `None` once the limit passes,
    /// and at once when nothing can wake the session any more: no queued
    /// notice, no live background `bash()`, no quota park, no open goal
    /// backoff. A goal waiting on a command has its own window and outlasts
    /// the limit: it would otherwise die with the command it waits for.
    /// Without a limit (ACP) it never gives up and sleeps until something
    /// changes.
    pub async fn next_wake(&self, limit: Option<Duration>) -> Option<Wake> {
        let limit_at = limit.map(|limit| Instant::now() + limit);
        loop {
            if let Some(wake) = self.take_due_wake().await {
                return Some(wake);
            }
            let owed_wake_at = self.goal_driver.lock().await.owed_continuation_wake_at();
            let give_up_at = limit_at.filter(|_| owed_wake_at.is_none());
            // `background_work()` probes `wakes.state()` internally. Computing
            // it before taking the guard below avoids a re-entrant std::sync
            // Mutex lock, which deadlocked the wake loop as soon as an
            // ipython notice arrived while background work was still running.
            let background = self.background_work();
            let deadline_ms = {
                let state = self.wakes.state();
                let ipython_deadline = state.ipython_notices.first().map(|oldest| {
                    if background {
                        oldest.timestamp + NOTICE_BATCH_MS
                    } else {
                        now_ms()
                    }
                });
                [
                    ipython_deadline,
                    state.quota_resume_at_ms,
                    state.goal_wake_at_ms,
                    owed_wake_at,
                    state
                        .notices
                        .first()
                        .map(|(_, _, oldest)| oldest.timestamp + NOTICE_BATCH_MS),
                ]
                .into_iter()
                .flatten()
                .min()
            };
            if give_up_at.is_some() && deadline_ms.is_none() && !background {
                return None;
            }
            let deadline = deadline_ms
                .map(|at| Instant::now() + Duration::from_millis(at.saturating_sub(now_ms())));
            let sleep_until = match (give_up_at, deadline) {
                (Some(give_up), Some(deadline)) => Some(give_up.min(deadline)),
                (give_up, deadline) => give_up.or(deadline),
            };
            match sleep_until {
                Some(at) => {
                    tokio::select! {
                        () = self.wakes.changed.notified() => {}
                        () = tokio::time::sleep_until(at) => {}
                    }
                }
                None => self.wakes.changed.notified().await,
            }
            if give_up_at.is_some_and(|at| Instant::now() >= at) {
                return self.take_due_wake().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::shared::HostRequestPayload;

    fn ipython_row(handle: &str) -> uh_types::session::CustomMessage {
        uh_types::session::CustomMessage {
            custom_type: "ipython_done".to_string(),
            content: uh_types::ai::UserContent::Text(format!("[ipython-done {handle}]")),
            display: true,
            details: Some(serde_json::json!({ "handle": handle })),
            timestamp: 0,
            rest: serde_json::Map::default(),
        }
    }

    /// The ACP host takes the batch, cannot start the wake turn behind a
    /// prompt, requeues it, and the cell is then consumed by `wait_for`: the
    /// requeued copy must not deliver the same `[ipython-done]` twice.
    #[test]
    fn consumed_ipython_notice_is_not_redelivered_from_requeue() {
        let wakes = SessionWakes::default();
        wakes.push_ipython_notices(vec![ipython_row("cell-1"), ipython_row("cell-2")]);
        let taken = {
            let mut state = wakes.state();
            Wake::IpythonDone(std::mem::take(&mut state.ipython_notices))
        };
        wakes.requeue(taken);
        wakes.withdraw_ipython_notice("cell-1");

        let mut state = wakes.state();
        assert!(state.ipython_notices.is_empty());
        let Some(Wake::IpythonDone(rows)) = state.requeued.pop_front() else {
            panic!("the unconsumed notice must stay requeued");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].details.as_ref().unwrap()["handle"], "cell-2");
        assert!(state.requeued.is_empty());
    }

    /// Same sequence through the kernel's `bash.completed` / `bash.consumed`
    /// handlers: the requeued `[bash-done]` row must go with the consumed one.
    #[tokio::test]
    async fn consumed_bash_notice_is_not_redelivered_from_requeue() {
        let wakes = Arc::new(SessionWakes::default());
        let mut handlers = HostRequestHandlers::new();
        SessionWakes::register_host_handlers(&wakes, &mut handlers);
        let payload = HostRequestPayload {
            data: serde_json::json!({
                "pid": 42,
                "command": "sleep 1",
                "exitCode": 0,
            }),
            cell_source_code: None,
        };
        handlers.get("bash.completed").unwrap()(payload.clone())
            .await
            .unwrap();
        let taken = {
            let mut state = wakes.state();
            let rows = state.notices.drain(..).map(|(_, _, row)| row).collect();
            Wake::BashDone(rows)
        };
        wakes.requeue(taken);
        handlers.get("bash.consumed").unwrap()(payload)
            .await
            .unwrap();
        assert!(wakes.state().requeued.is_empty());
    }
}
