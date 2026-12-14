//! The git-context concern (moved with its concern): the quiet git
//! probes and the header's git-context capture (TS captureGitContext).

use super::{GitContext, Path};

/// Common argument vector for both probe twins: the quiet lock flag followed
/// by the subcommand, so the sync and async constructors share one definition.
fn git_probe_args<'a>(args: &'a [&'a str]) -> Vec<&'a str> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--no-optional-locks");
    full.extend_from_slice(args);
    full
}

/// Bound on one git probe: a hung probe (a wedged repo, a FUSE stall) must
/// not block `new_session` forever; on expiry the child is killed and the
/// probe reads as absent, like any other failure.
const GIT_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// One quiet git probe: `--no-optional-locks`, stdio ignore/pipe/ignore,
/// `None` on any failure or empty output (TS `runGit` in utils/git.ts).
fn run_git_probe(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut child = std::process::Command::new("git")
        .args(git_probe_args(args))
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + GIT_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
    child
        .wait_with_output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|stdout| stdout.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The async twin of [`run_git_probe`]: same quiet flags, same best-effort
/// `None`, but spawned through tokio so the three probes of one capture can
/// run concurrently.
async fn run_git_probe_async(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = match tokio::time::timeout(
        GIT_PROBE_TIMEOUT,
        tokio::process::Command::new("git")
            .args(git_probe_args(args))
            .current_dir(cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output(),
    )
    .await
    {
        Ok(output) => output,
        Err(_) => return None,
    }
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .map(|stdout| stdout.trim().to_string())
    .filter(|value| !value.is_empty());
    output
}

/// Shared assembly of the three independently optional probe results.
fn git_context(
    commit: Option<String>,
    branch: Option<String>,
    remote: Option<String>,
) -> Option<GitContext> {
    if commit.is_none() && branch.is_none() && remote.is_none() {
        return None;
    }
    Some(GitContext {
        repo_url: remote.map(|url| {
            crate::resource_paths::parse_git_url(&url)
                .map(|source| source.repo)
                .unwrap_or(url)
        }),
        commit,
        branch,
    })
}

/// Capture git context for the header (best effort; None outside a repo).
///
/// Contract (TS `captureGitContext`): every field is independently optional;
/// the context exists when at least one probe succeeds. `branch` is
/// `--show-current`, so a detached HEAD yields no branch. The remote URL is
/// normalized through the git-source parser when it parses, else kept
/// verbatim.
#[must_use]
pub fn capture_git_context(cwd: &Path) -> Option<GitContext> {
    git_context(
        run_git_probe(cwd, &["rev-parse", "HEAD"]),
        run_git_probe(cwd, &["branch", "--show-current"]),
        run_git_probe(cwd, &["remote", "get-url", "origin"]),
    )
}

/// Async turn-boundary capture: the three quiet probes are spawned at once
/// (`join!` rather than `try_join!` because each probe is independently
/// optional and cannot fail the whole capture) and joined here. The context
/// is byte-identical to [`capture_git_context`]'s.
pub async fn capture_git_context_async(cwd: &Path) -> Option<GitContext> {
    let (commit, branch, remote) = futures::join!(
        run_git_probe_async(cwd, &["rev-parse", "HEAD"]),
        run_git_probe_async(cwd, &["branch", "--show-current"]),
        run_git_probe_async(cwd, &["remote", "get-url", "origin"]),
    );
    git_context(commit, branch, remote)
}
