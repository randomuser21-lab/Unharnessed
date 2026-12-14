//! The print runtime's wall-clock run telemetry: one `run_start`, then one
//! `run_end` (or `run_error`) carrying the duration and the exit code.
//! Every run wrapper that emits that shape goes through it (the turn
//! boundary's two arms, the mode dispatch, the model list and the
//! session-command execution).

/// The exit code a successful run reports in its `run_end` event.
pub(crate) trait RunExit {
    fn exit_code(&self) -> i32;
}

impl RunExit for () {
    fn exit_code(&self) -> i32 {
        0
    }
}

impl RunExit for i32 {
    fn exit_code(&self) -> i32 {
        *self
    }
}

/// Run `fut`, tracing the run's start, then its end (or error) with the
/// wall-clock duration, and return its outcome unchanged.
pub(crate) async fn timed_run<T, Fut>(mode: &str, fut: Fut) -> Result<T, String>
where
    Fut: std::future::Future<Output = Result<T, String>>,
    T: RunExit,
{
    let started = std::time::Instant::now();
    tracing::info!(target: "harness.cli", event = "run_start", mode);
    let outcome = fut.await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &outcome {
        Ok(value) => tracing::info!(
            target: "harness.cli",
            event = "run_end",
            mode,
            duration_ms,
            exit_code = value.exit_code(),
        ),
        Err(error) => tracing::error!(
            target: "harness.cli",
            event = "run_error",
            mode,
            duration_ms,
            // Length only, never verbatim: errors can carry prompts/paths/keys.
            error_len = error.len(),
        ),
    }
    outcome
}

/// [`timed_run`] for a run that cannot fail: the same start, then a
/// `run_end` carrying the duration and the outcome's exit code.
pub(crate) async fn timed_ok<T, Fut>(mode: &str, fut: Fut) -> T
where
    Fut: std::future::Future<Output = T>,
    T: RunExit,
{
    let started = std::time::Instant::now();
    tracing::info!(target: "harness.cli", event = "run_start", mode);
    let value = fut.await;
    tracing::info!(
        target: "harness.cli",
        event = "run_end",
        mode,
        duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        exit_code = value.exit_code(),
    );
    value
}

/// The synchronous [`timed_run`]: the same telemetry around a body that
/// cannot be a future (the runtime's mode dispatch, the hook install).
pub(crate) fn timed_run_sync<T>(mode: &str, body: impl FnOnce() -> T) -> T
where
    T: RunExit,
{
    let started = std::time::Instant::now();
    tracing::info!(target: "harness.cli", event = "run_start", mode);
    let outcome = body();
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::info!(
        target: "harness.cli",
        event = "run_end",
        mode,
        duration_ms,
        exit_code = outcome.exit_code(),
    );
    outcome
}
