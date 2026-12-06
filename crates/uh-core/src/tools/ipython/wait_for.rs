//! The `wait_for` barrier: resolve handles once, render a bounded prefix.

use std::fmt::Write as _;
use std::time::Duration;

use crate::kernel::cancellation::AbortSignal as KernelAbortSignal;
use crate::session_engine::ipython_jobs::{JobOutcome, DEFAULT_WAIT_FOR_TIMEOUT_MS};
use crate::tools::tool_definition::AbortSignal;

use super::text::truncate_utf8;
use super::types::IpythonToolOptions;

/// Bound on the combined `wait_for` prefix prepended to a batch's result:
/// many waited handles, each summarised up to 8 KiB, would otherwise flood
/// the model context.
const MAX_WAIT_FOR_PREFIX_CHARS: usize = 16 * 1024;

/// Resolve the `wait_for` barrier once, pairing each handle with its outcome.
///
/// `wait_for` consumes handles (marks them consumed, withdraws their notices),
/// so it must be resolved exactly once per call: resolving it inside every
/// detached task made all but the first fail with "is consumed" and lose their
/// result.
pub(super) async fn resolve_wait_for(
    options: &IpythonToolOptions,
    handles: &[String],
    signal: Option<&AbortSignal>,
) -> anyhow::Result<Vec<(String, JobOutcome)>> {
    if handles.is_empty() {
        return Ok(Vec::new());
    }
    let outcomes = options
        .jobs
        .wait_for(
            handles,
            signal.map(|token| KernelAbortSignal::from_token(token.clone())),
            Duration::from_millis(DEFAULT_WAIT_FOR_TIMEOUT_MS),
        )
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    Ok(outcomes
        .into_iter()
        .zip(handles.iter().cloned())
        .map(|(outcome, handle)| (handle, outcome))
        .collect::<Vec<(String, JobOutcome)>>())
}

/// Render the `wait_for` outcomes as a bounded prefix block.
pub(super) fn wait_for_prefix(waited: &[(String, JobOutcome)]) -> String {
    let joined = waited
        .iter()
        .map(|(handle, outcome)| {
            format!(
                "[{handle}] status={}\n{}",
                outcome.state.as_str(),
                outcome.summary
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let (head, omitted) = truncate_utf8(&joined, MAX_WAIT_FOR_PREFIX_CHARS);
    let mut text = head.to_string();
    if omitted > 0 {
        let _ = write!(
            text,
            "\n[truncated — {omitted} bytes omitted from wait_for output]"
        );
    }
    text
}
