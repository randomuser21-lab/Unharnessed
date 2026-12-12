//! Autonomous quality gates: shell-command gates evaluated after each turn,
//! with workspace snapshots that suppress re-running a failing gate over an
//! unchanged workspace (the retry valve).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use sha2::{Digest, Sha256};

use super::{
    now_millis, AgentAutonomousGateFailure, AutonomousDecision, AutonomousDecisionReason,
    AutonomousGateResult, AutonomousRuntimeState, GitWorktreeSnapshot,
};

/// Output cap for gate results surfaced in continuation text.
const MAX_GATE_OUTPUT_CHARS: usize = 6000;
/// Output cap for gate child processes (both streams combined per stream).
const MAX_CHILD_PROCESS_OUTPUT_CHARS: usize = 1024 * 1024;
/// Timeout for the git commands that capture a worktree snapshot.
const SNAPSHOT_TIMEOUT_MS: u64 = 10_000;
/// Max bytes of one untracked file fed into the snapshot hash; beyond this
/// the file reports a unique overflow digest (see `hash_untracked_path`).
const MAX_HASH_BYTES_PER_FILE: u64 = 1024 * 1024;
/// Grace for draining a timed-out child's pipes after the kill before the
/// pipes are dropped, so a descendant holding them cannot hang the gate.
const POST_KILL_DRAIN_GRACE_MS: u64 = 500;

/// Monotonic-ish stamp making overflow digests unique per capture, so an
/// over-cap file never compares equal between two snapshots.
fn overflow_stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

/// Future returned by [`GateCommandRunner`] methods.
pub type GateRunFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = anyhow::Result<ChildProcessResult>> + Send + 'a>>;
/// Future returned by [`GateCommandRunner::capture_snapshot`].
pub type SnapshotFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = Option<GitWorktreeSnapshot>> + Send + 'a>>;

/// Runs gate commands and captures workspace evidence for them. The product
/// implementation shells out in the session cwd; tests and eval harnesses
/// implement scripted, deterministic runners.
///
/// Contract: `run_gate` always resolves (a spawn failure is an `Err`, which
/// the gate loop counts as a failed attempt), and `capture_snapshot` returns
/// `None` when the workspace state is unavailable, which means "always
/// re-run the gate" (snapshots never compare equal).
pub trait GateCommandRunner: Send + Sync {
    /// Run one gate command with the configured per-gate timeout.
    fn run_gate(&self, command: &str, timeout_ms: u64) -> GateRunFuture<'_>;

    /// Capture the workspace snapshot compared against the previous failed
    /// run to decide whether a failing gate is re-run.
    fn capture_snapshot(&self) -> SnapshotFuture<'_> {
        Box::pin(async { None })
    }
}

/// The product runner: `bash -c <command>` in the session cwd.
#[derive(Debug, Clone)]
pub struct ShellGateRunner {
    cwd: PathBuf,
}

impl ShellGateRunner {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into() }
    }
}

impl GateCommandRunner for ShellGateRunner {
    fn run_gate(&self, command: &str, timeout_ms: u64) -> GateRunFuture<'_> {
        let command = command.to_string();
        let cwd = self.cwd.clone();
        Box::pin(async move { run_gate_command(&command, &cwd, timeout_ms).await })
    }

    fn capture_snapshot(&self) -> SnapshotFuture<'_> {
        let cwd = self.cwd.clone();
        Box::pin(async move { capture_git_worktree_snapshot(&cwd).await })
    }
}

/// Result of one gate child process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChildProcessResult {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
    pub timed_out: bool,
    pub output_truncated: bool,
}

/// Decide whether an active, settled assistant turn should be followed by a
/// continuation: gates first (a pass stops the run), then the budget limits.
///
/// The caller (the [`AutonomousDriver`](super::AutonomousDriver)) is the one
/// place that checks whether autonomous mode applies at all (enabled, and a
/// settled non-error/non-aborted turn); this function assumes it does and
/// only weighs gates and limits.
pub async fn should_autonomously_continue(
    state: &mut AutonomousRuntimeState,
    gates: &dyn GateCommandRunner,
) -> AutonomousDecision {
    let gate_result = if state.gates.commands.is_empty() {
        None
    } else {
        Some(run_autonomous_quality_gates(state, gates).await)
    };
    let limit_reason = super::autonomous_limit_reason(state, now_millis());
    match gate_result {
        Some(AutonomousGateResult::Passed) => AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::NotNeeded,
        },
        Some(AutonomousGateResult::RetryExhausted) => AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::LimitReached,
        },
        None if limit_reason.is_some() => AutonomousDecision {
            should_continue: false,
            reason: AutonomousDecisionReason::LimitReached,
        },
        Some(AutonomousGateResult::Failed) => {
            if limit_reason.is_some() {
                AutonomousDecision {
                    should_continue: false,
                    reason: AutonomousDecisionReason::LimitReached,
                }
            } else {
                AutonomousDecision {
                    should_continue: true,
                    reason: AutonomousDecisionReason::GateFailed,
                }
            }
        }
        None => AutonomousDecision {
            should_continue: true,
            reason: AutonomousDecisionReason::MissingTerminalEvidence,
        },
    }
}

/// Per-gate timeout capped at the remaining overall budget, or `None` when
/// an autonomous limit has already been reached. The gates-before-limits
/// precedence in [`should_autonomously_continue`] holds only within this
/// remaining budget: no gate may run past the overall `timeout_ms` deadline.
fn gate_timeout_within_overall_budget(
    state: &AutonomousRuntimeState,
    gate_timeout_ms: u64,
) -> Option<u64> {
    let now = now_millis();
    if super::autonomous_limit_reason(state, now).is_some() {
        return None;
    }
    let remaining = state.started_at.map(|started_at| {
        started_at
            .saturating_add(state.limits.timeout_ms)
            .saturating_sub(now)
    });
    Some(remaining.map_or(gate_timeout_ms, |remaining| remaining.min(gate_timeout_ms)))
}

/// Evaluate every configured gate in order; the first failure wins.
async fn run_autonomous_quality_gates(
    state: &mut AutonomousRuntimeState,
    gates: &dyn GateCommandRunner,
) -> AutonomousGateResult {
    let commands = state.gates.commands.clone();
    let max_retries = state.gates.max_retries;
    let gate_timeout_ms = state.gates.timeout_ms;
    // A limit already reached before any gate runs ends the run without
    // spending the (expired) budget on gate commands.
    if gate_timeout_within_overall_budget(state, gate_timeout_ms).is_none() {
        return AutonomousGateResult::Failed;
    }
    for command in &commands {
        // Between commands: stop checking further gates once the budget is
        // spent (the snapshot/run below may have consumed the remainder).
        if gate_timeout_within_overall_budget(state, gate_timeout_ms).is_none() {
            return AutonomousGateResult::Failed;
        }
        // A failed gate is not re-run over an unchanged workspace: the
        // snapshot taken after the failure must differ first. Without a
        // previous failure for this command there is nothing to compare
        // against, so skip the (expensive) pre-gate snapshot entirely.
        let has_previous_failure = state
            .last_gate_failure
            .as_ref()
            .is_some_and(|failure| &failure.command == command)
            && state.last_gate_failure_snapshot.is_some();
        let current_snapshot = if has_previous_failure {
            gates.capture_snapshot().await
        } else {
            None
        };
        let same_failure = has_previous_failure
            && snapshots_equal(
                current_snapshot.as_ref(),
                state.last_gate_failure_snapshot.as_ref(),
            );
        if same_failure {
            let attempt = state.gate_attempts.get(command).copied().unwrap_or(
                state
                    .last_gate_failure
                    .as_ref()
                    .map_or(0, |failure| failure.attempt),
            ) + 1;
            state.gate_attempts.insert(command.clone(), attempt);
            let mut failure = state.last_gate_failure.clone().unwrap();
            failure.attempt = attempt;
            failure.exit_text =
                "not rerun: workspace unchanged since previous failed gate".to_string();
            failure.output = "The autonomous gate was not rerun because the workspace has not changed since this failure. Edit source files, tests, or a blocker artifact before attempting to finish again.".to_string();
            state.last_gate_failure = Some(failure);
            tracing::debug!(
                event = "autonomous_gate",
                gate = %truncate_gate_command(command),
                attempt,
                outcome = "not_rerun",
            );
            return gate_attempt_result(attempt, max_retries);
        }
        // Re-check after the snapshot above and cap this gate at the time
        // remaining until the overall deadline.
        let Some(effective_gate_timeout_ms) =
            gate_timeout_within_overall_budget(state, gate_timeout_ms)
        else {
            return AutonomousGateResult::Failed;
        };
        let result = gates.run_gate(command, effective_gate_timeout_ms).await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                // A spawn/IO failure counts as a failed attempt. There is
                // no child output, so the (truncated) error chain is the
                // failure detail, mirroring `format_process_exit`.
                let attempt = state.gate_attempts.get(command).copied().unwrap_or(0) + 1;
                state.gate_attempts.insert(command.clone(), attempt);
                let error_text = truncate_gate_output(&format!("{error:#}"), false);
                state.last_gate_failure = Some(AgentAutonomousGateFailure {
                    command: command.clone(),
                    attempt,
                    exit_text: error_text.clone(),
                    output: error_text,
                });
                state.last_gate_failure_snapshot = None;
                tracing::debug!(
                    event = "autonomous_gate",
                    gate = %truncate_gate_command(command),
                    attempt,
                    outcome = "spawn_error",
                );
                return gate_attempt_result(attempt, max_retries);
            }
        };
        if result.status == Some(0) && result.error.is_none() && !result.timed_out {
            state.gate_attempts.insert(command.clone(), 0);
            if state
                .last_gate_failure
                .as_ref()
                .is_some_and(|failure| &failure.command == command)
            {
                state.last_gate_failure = None;
                state.last_gate_failure_snapshot = None;
            }
            tracing::debug!(
                event = "autonomous_gate",
                gate = %truncate_gate_command(command),
                attempt = 0,
                outcome = "pass",
            );
            continue;
        }
        let attempt = state.gate_attempts.get(command).copied().unwrap_or(0) + 1;
        state.gate_attempts.insert(command.clone(), attempt);
        let output = [result.stdout.clone(), result.stderr.clone()]
            .into_iter()
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        state.last_gate_failure = Some(AgentAutonomousGateFailure {
            command: command.clone(),
            attempt,
            exit_text: format_process_exit(&result),
            output: truncate_gate_output(&output, result.output_truncated),
        });
        state.last_gate_failure_snapshot = gates.capture_snapshot().await;
        tracing::debug!(
            event = "autonomous_gate",
            gate = %truncate_gate_command(command),
            attempt,
            outcome = "fail",
        );
        return gate_attempt_result(attempt, max_retries);
    }
    state.last_gate_failure = None;
    state.last_gate_failure_snapshot = None;
    AutonomousGateResult::Passed
}

/// Gate commands are shell lines: log a truncated copy, never the whole script.
fn truncate_gate_command(command: &str) -> String {
    command.chars().take(GATE_LOG_COMMAND_CHARS).collect()
}

/// Log truncation bound for one gate command.
const GATE_LOG_COMMAND_CHARS: usize = 200;

/// Failed attempts within the retry window continue; past it, exhausted.
fn gate_attempt_result(attempt: u64, max_retries: u64) -> AutonomousGateResult {
    if attempt > max_retries {
        AutonomousGateResult::RetryExhausted
    } else {
        AutonomousGateResult::Failed
    }
}

fn snapshots_equal(a: Option<&GitWorktreeSnapshot>, b: Option<&GitWorktreeSnapshot>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a.status == b.status && a.diff == b.diff && a.untracked_hash == b.untracked_hash)
}

fn format_process_exit(result: &ChildProcessResult) -> String {
    if result.timed_out {
        return "timed out".to_string();
    }
    if let Some(error) = &result.error {
        return error.clone();
    }
    match result.status {
        Some(code) => format!("exited with code {code}"),
        None => "killed by signal".to_string(),
    }
}

fn truncate_gate_output(output: &str, was_truncated: bool) -> String {
    if output.chars().count() <= MAX_GATE_OUTPUT_CHARS && !was_truncated {
        return output.to_string();
    }
    let prefix: String = output.chars().take(MAX_GATE_OUTPUT_CHARS).collect();
    format!("{prefix}\n... [truncated]")
}

/// Pathspec entries excluded from gate snapshots: harness workspaces churn
/// in these paths between attempts, and none of them is gate-relevant work.
const SNAPSHOT_EXCLUDES: [&str; 6] = [
    "verification",
    "target",
    ".vf-unharnessed",
    "Cargo.lock",
    "submission.tar.gz",
    "runner_args.log",
];

/// Snapshot the git worktree state: porcelain status, the HEAD diff, and a
/// content hash of untracked files. `None` when any capture step fails (the
/// gate loop then treats the workspace as always-changed).
pub async fn capture_git_worktree_snapshot(cwd: &Path) -> Option<GitWorktreeSnapshot> {
    if !cwd.is_dir() {
        return None;
    }
    let mut pathspec: Vec<String> = vec!["--".to_string(), ".".to_string()];
    for exclude in SNAPSHOT_EXCLUDES {
        pathspec.push(format!(":(exclude){exclude}"));
    }
    let status = run_git(
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "-uall",
            "--no-renames",
        ],
        &pathspec,
        cwd,
    )
    .await?;
    let diff = run_git(
        &[
            "--no-optional-locks",
            "diff",
            "--no-ext-diff",
            "--binary",
            "HEAD",
        ],
        &pathspec,
        cwd,
    )
    .await?;
    // Hashing reads every untracked file: keep it off the async workers.
    let untracked_hash = {
        let cwd = cwd.to_path_buf();
        let status_for_hash = status.clone();
        tokio::task::spawn_blocking(move || hash_untracked_files(&cwd, &status_for_hash))
            .await
            .unwrap_or_else(|_| format!("hash-error:{:x}", overflow_stamp()))
    };
    Some(GitWorktreeSnapshot {
        status,
        diff,
        untracked_hash,
    })
}

/// One git invocation: `None` on any non-zero exit, timeout, or truncation.
async fn run_git(prefix: &[&str], pathspec: &[String], cwd: &Path) -> Option<String> {
    let mut args: Vec<String> = prefix
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    args.extend(pathspec.iter().cloned());
    let result = run_child_process("git", &args, cwd, SNAPSHOT_TIMEOUT_MS)
        .await
        .ok()?;
    if result.status != Some(0)
        || result.error.is_some()
        || result.timed_out
        || result.output_truncated
    {
        return None;
    }
    Some(result.stdout)
}

/// Aggregate content hash over the untracked files named in a porcelain
/// status stream: path, then file/symlink/other digest, NUL-separated.
fn hash_untracked_files(cwd: &Path, status: &str) -> String {
    let mut aggregate = Sha256::new();
    for path in untracked_paths_from_status(status) {
        aggregate.update(path.as_bytes());
        aggregate.update([0]);
        aggregate.update(hash_untracked_path(&cwd.join(path)).as_bytes());
        aggregate.update([0]);
    }
    format!("{:x}", aggregate.finalize())
}

fn untracked_paths_from_status(status: &str) -> Vec<String> {
    let mut paths: Vec<String> = status
        .split('\0')
        .filter(|entry| entry.starts_with("?? "))
        .map(|entry| entry[3..].to_string())
        .collect();
    paths.sort();
    paths
}

/// Digest of one untracked path: symlink target, file content, or metadata
/// for everything else; capture failures hash their message (a partial
/// digest is still a stable comparison basis between attempts).
fn hash_untracked_path(path: &Path) -> String {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return "missing".to_string();
    };
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_or_else(
            |error| error.to_string(),
            |target| target.to_string_lossy().to_string(),
        );
        return format!("symlink:{target}");
    }
    if !metadata.is_file() {
        return format!(
            "other:{}:{}",
            metadata.len(),
            metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |duration| duration.as_millis())
        );
    }
    // Over the per-file cap the content is not hashed at all: report a
    // unique overflow digest so the snapshot compares as changed (the gate
    // re-runs) instead of spending unbounded time reading a huge file.
    if metadata.len() > MAX_HASH_BYTES_PER_FILE {
        return format!("file-overflow:{:x}", overflow_stamp());
    }
    match std::fs::File::open(path) {
        Ok(mut file) => {
            // Stream the file through the hasher: an untracked path can be
            // large and only its digest is kept.
            let mut hasher = Sha256::new();
            let mut buffer = vec![0u8; 64 * 1024].into_boxed_slice();
            let mut hashed: u64 = 0;
            loop {
                let read = match file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) => return format!("error:{error}"),
                };
                hashed = hashed.saturating_add(read as u64);
                if hashed > MAX_HASH_BYTES_PER_FILE {
                    return format!("file-overflow:{:x}", overflow_stamp());
                }
                hasher.update(&buffer[..read]);
            }
            format!("file:{:x}", hasher.finalize())
        }
        Err(error) => format!("error:{error}"),
    }
}

/// Run a child process with a timeout, draining both output pipes
/// concurrently (a chatty command cannot wedge the wait on a full pipe).
async fn run_child_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    timeout_ms: u64,
) -> anyhow::Result<ChildProcessResult> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Own process group (pgid == pid): a timeout then kills the whole tree
    // the gate spawned, not just the direct `bash` child.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    // Spawned, not merely constructed: the readers must actually run while
    // the wait below is pending, or a child filling the OS pipe buffer
    // (~64 KiB) blocks on write and never exits before the timeout.
    let mut stdout = tokio::spawn(read_pipe_capped(child.stdout.take()));
    let mut stderr = tokio::spawn(read_pipe_capped(child.stderr.take()));
    let timeout = tokio::time::Duration::from_millis(timeout_ms.max(1));
    let (status, timed_out) = tokio::select! {
        result = child.wait() => {
            let status = result.map_err(|error| anyhow::anyhow!("{error}"))?;
            (status.code(), false)
        }
        () = tokio::time::sleep(timeout) => {
            if let Some(pid) = child.id() {
                if let Ok(pid) = i32::try_from(pid) {
                    // Best-effort kill: the awaited `child.kill()` below is
                    // the authoritative reap.
                    let _ = crate::platform::process::kill_process_group_or_pid(pid);
                }
            }
            let _ = child.kill().await;
            (None, true)
        }
    };
    let (stdout, stdout_truncated, stderr, stderr_truncated) = if timed_out {
        // Bound the post-kill drain: descendants that survived (or hold the
        // pipes open) must not hang the gate. Past the grace, abort the
        // readers, which drops the pipes.
        let grace = tokio::time::Duration::from_millis(POST_KILL_DRAIN_GRACE_MS);
        let (out, err) = tokio::join!(
            tokio::time::timeout(grace, &mut stdout),
            tokio::time::timeout(grace, &mut stderr),
        );
        let (stdout, stdout_truncated) = match out {
            Ok(joined) => joined.unwrap_or_else(|_| (String::new(), true)),
            Err(_) => {
                stdout.abort();
                let _ = (&mut stdout).await;
                (String::new(), true)
            }
        };
        let (stderr, stderr_truncated) = match err {
            Ok(joined) => joined.unwrap_or_else(|_| (String::new(), true)),
            Err(_) => {
                stderr.abort();
                let _ = (&mut stderr).await;
                (String::new(), true)
            }
        };
        (stdout, stdout_truncated, stderr, stderr_truncated)
    } else {
        let (stdout, stdout_truncated) = stdout.await.unwrap_or_else(|_| (String::new(), true));
        let (stderr, stderr_truncated) = stderr.await.unwrap_or_else(|_| (String::new(), true));
        (stdout, stdout_truncated, stderr, stderr_truncated)
    };
    Ok(ChildProcessResult {
        status,
        stdout,
        stderr,
        error: None,
        timed_out,
        output_truncated: stdout_truncated || stderr_truncated,
    })
}

/// Run a shell gate command with the configured timeout and output caps.
pub async fn run_gate_command(
    command: &str,
    cwd: &Path,
    timeout_ms: u64,
) -> anyhow::Result<ChildProcessResult> {
    let args = ["-c".to_string(), command.to_string()];
    run_child_process("bash", &args, cwd, timeout_ms).await
}

/// Read one output pipe to EOF, keeping at most `cap` characters; the
/// remainder is drained so a full pipe never blocks the child.
async fn read_pipe_capped<R: tokio::io::AsyncRead + Unpin>(mut pipe: Option<R>) -> (String, bool) {
    use tokio::io::AsyncReadExt;
    let mut kept = String::new();
    let mut truncated = false;
    let mut pending: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 8192];
    if let Some(pipe) = pipe.as_mut() {
        loop {
            match pipe.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let chunk = decode_utf8_incremental(&mut pending, &buffer[..read]);
                    push_capped(&mut kept, &mut truncated, &chunk);
                }
            }
        }
    }
    let tail = flush_utf8_incremental(&mut pending);
    push_capped(&mut kept, &mut truncated, &tail);
    (kept, truncated)
}

/// Append `chunk` to `kept` up to the output cap, flagging truncation once
/// anything is dropped. The cap is a byte count and may fall inside a
/// multi-byte character: slice at the last char boundary that fits instead
/// of panicking (the pre-existing truncation semantics).
fn push_capped(kept: &mut String, truncated: &mut bool, chunk: &str) {
    let cap = MAX_CHILD_PROCESS_OUTPUT_CHARS;
    if kept.len() < cap {
        let remaining = cap - kept.len();
        if chunk.len() <= remaining {
            kept.push_str(chunk);
        } else {
            let boundary = chunk
                .char_indices()
                .take_while(|(byte, ch)| byte + ch.len_utf8() <= remaining)
                .map(|(byte, _)| byte)
                .last()
                .unwrap_or(0);
            kept.push_str(&chunk[..boundary]);
            *truncated = true;
        }
    } else {
        *truncated = true;
    }
}

/// Decode one pipe chunk as UTF-8 lossily, holding back a trailing
/// incomplete multi-byte sequence in `pending` so a character split across
/// reads decodes whole instead of becoming replacement characters (as a
/// per-chunk `from_utf8_lossy` would produce at every 8 KiB boundary).
/// Genuinely invalid bytes become `U+FFFD`, exactly as in `from_utf8_lossy`
/// on the whole stream.
fn decode_utf8_incremental(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    let mut owned: Vec<u8> = Vec::new();
    let mut data: &[u8] = chunk;
    if !pending.is_empty() {
        owned.extend_from_slice(pending);
        pending.clear();
        owned.extend_from_slice(chunk);
        data = &owned;
    }
    let mut decoded = String::new();
    while !data.is_empty() {
        match std::str::from_utf8(data) {
            Ok(valid) => {
                decoded.push_str(valid);
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                let valid = data.get(..valid_up_to).unwrap_or(&[]);
                decoded.push_str(std::str::from_utf8(valid).unwrap_or(""));
                if let Some(invalid_len) = error.error_len() {
                    decoded.push('\u{FFFD}');
                    data = data.get(valid_up_to + invalid_len..).unwrap_or(&[]);
                } else {
                    // Incomplete sequence at the end of this chunk: keep
                    // its bytes for the next read (or the EOF flush).
                    pending.extend_from_slice(data.get(valid_up_to..).unwrap_or(&[]));
                    break;
                }
            }
        }
    }
    decoded
}

/// Flush bytes held back by [`decode_utf8_incremental`] at EOF: an incomplete
/// trailing sequence becomes a replacement character, as in `from_utf8_lossy`.
fn flush_utf8_incremental(pending: &mut Vec<u8>) -> String {
    let flushed = String::from_utf8_lossy(pending.as_slice()).into_owned();
    pending.clear();
    flushed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomous::{
        create_autonomous_runtime_state, AgentAutonomousConfig, AgentAutonomousGateConfig,
        AutonomousDecisionReason,
    };

    fn config(enabled: bool) -> AgentAutonomousConfig {
        AgentAutonomousConfig {
            enabled: Some(enabled),
            ..Default::default()
        }
    }

    /// A scripted runner: fixed results per command, optional snapshots
    /// (an absent snapshot never suppresses a re-run).
    struct ScriptedRunner {
        results: Vec<ChildProcessResult>,
        snapshots: Vec<Option<GitWorktreeSnapshot>>,
    }

    impl GateCommandRunner for ScriptedRunner {
        fn run_gate(&self, _command: &str, _timeout_ms: u64) -> GateRunFuture<'_> {
            let result = self.results.first().cloned().unwrap_or_default();
            Box::pin(async move { Ok(result) })
        }

        fn capture_snapshot(&self) -> SnapshotFuture<'_> {
            let snapshot = self.snapshots.first().cloned().flatten();
            Box::pin(async { snapshot })
        }
    }

    fn ok_gates() -> ScriptedRunner {
        ScriptedRunner {
            results: vec![ChildProcessResult {
                status: Some(0),
                ..Default::default()
            }],
            snapshots: vec![None],
        }
    }

    fn failing_gates() -> ScriptedRunner {
        ScriptedRunner {
            results: vec![ChildProcessResult {
                status: Some(1),
                stdout: "boom\n".to_string(),
                stderr: String::new(),
                ..Default::default()
            }],
            snapshots: vec![Some(GitWorktreeSnapshot::default())],
        }
    }

    #[tokio::test]
    async fn decisions_without_gates() {
        // The enabled / error / aborted guard lives in the driver (the one
        // place that decides whether autonomous mode applies); here the turn
        // is active and settled, so no gates means missing terminal evidence.
        let mut state = create_autonomous_runtime_state(Some(&config(true)), None);
        let decision = should_autonomously_continue(&mut state, &ok_gates()).await;
        assert!(decision.should_continue);
        assert_eq!(
            decision.reason,
            AutonomousDecisionReason::MissingTerminalEvidence
        );
    }

    #[tokio::test]
    async fn gate_results_drive_decisions() {
        let mut state = create_autonomous_runtime_state(
            Some(&AgentAutonomousConfig {
                enabled: Some(true),
                gates: Some(AgentAutonomousGateConfig {
                    commands: Some(vec!["make check".to_string()]),
                    max_retries: Some(1),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            None,
        );
        // Failing gate -> continue with gate_failed.
        let failed = should_autonomously_continue(&mut state, &failing_gates()).await;
        assert!(failed.should_continue);
        assert_eq!(failed.reason, AutonomousDecisionReason::GateFailed);
        let failure = state.last_gate_failure.clone().unwrap();
        assert_eq!(failure.command, "make check");
        assert_eq!(failure.attempt, 1);
        assert_eq!(failure.exit_text, "exited with code 1");
        assert_eq!(failure.output, "boom");
        // Passing gate -> stop with not_needed.
        let passed = should_autonomously_continue(&mut state, &ok_gates()).await;
        assert!(!passed.should_continue);
        assert_eq!(passed.reason, AutonomousDecisionReason::NotNeeded);
        // The pass reset the retry counter, so this failure starts a fresh
        // retry window.
        let failed_again = should_autonomously_continue(&mut state, &failing_gates()).await;
        assert!(failed_again.should_continue);
        assert_eq!(failed_again.reason, AutonomousDecisionReason::GateFailed);
        // Without a pass in between, the next failure exhausts the window.
        let exhausted = should_autonomously_continue(&mut state, &failing_gates()).await;
        assert!(!exhausted.should_continue);
        assert_eq!(exhausted.reason, AutonomousDecisionReason::LimitReached);
    }

    #[tokio::test]
    async fn unchanged_workspace_is_not_rerun() {
        let mut state = create_autonomous_runtime_state(
            Some(&AgentAutonomousConfig {
                enabled: Some(true),
                gates: Some(AgentAutonomousGateConfig {
                    commands: Some(vec!["make check".to_string()]),
                    max_retries: Some(2),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            None,
        );
        // Same snapshot on every consult: the first failure records it, the
        // next consult must not re-run the gate.
        let runner = failing_gates();
        let failed = should_autonomously_continue(&mut state, &runner).await;
        assert!(failed.should_continue);
        assert_eq!(state.last_gate_failure.as_ref().unwrap().attempt, 1);
        let mut runner = failing_gates();
        runner.snapshots = vec![state.last_gate_failure_snapshot.clone()];
        let held = should_autonomously_continue(&mut state, &runner).await;
        assert!(held.should_continue);
        let failure = state.last_gate_failure.as_ref().unwrap();
        assert_eq!(failure.attempt, 2);
        assert_eq!(
            failure.exit_text,
            "not rerun: workspace unchanged since previous failed gate"
        );
        assert!(failure
            .output
            .starts_with("The autonomous gate was not rerun"));
        // Past the retry window the held failure exhausts the run.
        let exhausted = should_autonomously_continue(&mut state, &runner).await;
        assert!(!exhausted.should_continue);
        assert_eq!(exhausted.reason, AutonomousDecisionReason::LimitReached);
    }

    #[tokio::test]
    async fn shell_runner_runs_gates_and_snapshots() {
        let dir = tempfile::TempDir::new().unwrap();
        let runner = ShellGateRunner::new(dir.path());
        let passing = runner.run_gate("exit 0", 5_000).await.unwrap();
        assert_eq!(passing.status, Some(0));
        let failing = runner
            .run_gate("echo boom >&2; exit 3", 5_000)
            .await
            .unwrap();
        assert_eq!(failing.status, Some(3));
        assert_eq!(failing.stderr.trim(), "boom");
        assert_eq!(format_process_exit(&failing), "exited with code 3");
        // Timeout: a sleeping gate is killed and reported as timed out.
        let timed_out = runner.run_gate("sleep 5", 50).await.unwrap();
        assert!(timed_out.timed_out);
        assert_eq!(format_process_exit(&timed_out), "timed out");
        // Outside a git worktree no snapshot is captured.
        assert!(runner.capture_snapshot().await.is_none());
    }

    #[tokio::test]
    async fn shell_runner_drains_chatty_pipes_before_waiting() {
        let dir = tempfile::TempDir::new().unwrap();
        let runner = ShellGateRunner::new(dir.path());
        // More than the ~64 KiB OS pipe buffer on each stream: the readers
        // must drain concurrently with the wait or the child wedges until
        // the gate timeout instead of exiting.
        let chatty = runner
            .run_gate(
                "{ head -c 150000 /dev/zero | tr '\\0' x; head -c 150000 /dev/zero | tr '\\0' y >&2; }",
                5_000,
            )
            .await
            .unwrap();
        assert_eq!(chatty.status, Some(0));
        assert!(!chatty.timed_out);
        assert!(!chatty.output_truncated);
        assert_eq!(chatty.stdout.len(), 150_000);
        assert_eq!(chatty.stderr.len(), 150_000);
        // Beyond the output cap the surplus is still drained (and flagged),
        // so an over-producing gate completes instead of blocking.
        let over_cap = runner
            .run_gate("head -c 1200000 /dev/zero | tr '\\0' x", 5_000)
            .await
            .unwrap();
        assert_eq!(over_cap.status, Some(0));
        assert!(!over_cap.timed_out);
        assert!(over_cap.output_truncated);
        assert!(over_cap.stdout.len() <= MAX_CHILD_PROCESS_OUTPUT_CHARS);
    }

    #[test]
    fn utf8_incremental_decode_matches_lossy_for_every_split() {
        // Failure cases, derived from the per-chunk lossy bug: every split
        // offset of multi-byte characters (2-, 3- and 4-byte), invalid bytes
        // between valid text, an incomplete sequence followed by a
        // non-continuation byte, and incomplete sequences at EOF. The
        // reference is `from_utf8_lossy` on the whole byte string, plus a
        // flush of any held-back bytes at EOF.
        let cases: Vec<Vec<u8>> = vec![
            "a\u{e9}\u{20ac}\u{1f980}b".as_bytes().to_vec(),
            b"a\xff\x80b\xe2\x82c".to_vec(),
            b"\xed\xa0\x80surrogate".to_vec(),
            b"trailing-incomplete\xe2\x82".to_vec(),
            b"trailing-4byte\xf0\x9f\xa6".to_vec(),
            Vec::new(),
        ];
        for case in &cases {
            let expected = String::from_utf8_lossy(case).into_owned();
            for split in 0..=case.len() {
                let mut pending = Vec::new();
                let mut decoded = decode_utf8_incremental(&mut pending, &case[..split]);
                decoded.push_str(&decode_utf8_incremental(&mut pending, &case[split..]));
                decoded.push_str(&flush_utf8_incremental(&mut pending));
                assert_eq!(decoded, expected, "split {split} of {case:?}");
            }
            // Byte-at-a-time reads exercise the carry-over maximally.
            let mut pending = Vec::new();
            let mut decoded = String::new();
            for byte in case {
                decoded.push_str(&decode_utf8_incremental(
                    &mut pending,
                    std::slice::from_ref(byte),
                ));
            }
            decoded.push_str(&flush_utf8_incremental(&mut pending));
            assert_eq!(decoded, expected, "bytewise {case:?}");
        }
    }

    #[tokio::test]
    async fn shell_runner_snapshot_tracks_workspace_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let mut command = std::process::Command::new("git");
            command.args(args).current_dir(dir.path());
            command
                .output()
                .map(|output| {
                    (
                        output.status.success(),
                        String::from_utf8_lossy(&output.stderr).to_string(),
                    )
                })
                .unwrap()
        };
        assert!(run(&["init", "-q"]).0);
        run(&["config", "user.email", "t@example.com"]);
        run(&["config", "user.name", "t"]);
        std::fs::write(dir.path().join("tracked.txt"), "one\n").unwrap();
        assert!(run(&["add", "."]).0);
        assert!(run(&["commit", "-q", "-m", "init"]).0);
        let runner = ShellGateRunner::new(dir.path());
        let empty = runner.capture_snapshot().await.unwrap();
        // An untracked file changes the snapshot (content-hashed).
        std::fs::write(dir.path().join("untracked.txt"), "hello\n").unwrap();
        let with_file = runner.capture_snapshot().await.unwrap();
        assert!(with_file.status.contains("?? untracked.txt"));
        assert_ne!(with_file.untracked_hash, empty.untracked_hash);
        // Same content again: an identical snapshot (the comparison basis).
        let same = runner.capture_snapshot().await.unwrap();
        assert_eq!(same, with_file);
        // A tracked modification changes the diff instead.
        std::fs::write(dir.path().join("tracked.txt"), "two\n").unwrap();
        let modified = runner.capture_snapshot().await.unwrap();
        assert!(modified.diff.contains("+two"));
        assert_ne!(modified, with_file);
        assert_eq!(
            untracked_paths_from_status(&modified.status),
            vec!["untracked.txt".to_string()]
        );
        let digest = hash_untracked_path(&dir.path().join("untracked.txt"));
        assert!(digest.starts_with("file:"));
    }
}
