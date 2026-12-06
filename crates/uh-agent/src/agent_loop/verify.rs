//! System-level `verify` tool (slice A2): runs the project's type-check and
//! tests and returns a compact pass/fail the model can act on, instead of
//! relying on a prompted instruction to self-verify.
//!
//! Evidence (arXiv 2610.01618): a prompted "verify your work" nudge moved
//! pass rates ~19% -> ~22%, while a real verification tool the model can call
//! reached roughly triple that. The point of this tool is to make verification
//! a first-class, cheap action rather than a suggestion.
//!
//! The tool is deliberately small: it shells out to `cargo` (the project's
//! build/test driver), keeps only the tail of failing output, and reports one
//! compact `PASS`/`FAIL` line. A per-instance call budget caps repeated calls
//! so a model cannot spin on verification forever within a run.

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::abort::AbortSignal;
use crate::types::{AgentTool, AgentToolResult, AgentToolUpdateCallback};

/// Registry name of the tool.
const VERIFY_TOOL_NAME: &str = "verify";

/// Default cap on how many times the tool actually runs per instance (per run).
const DEFAULT_CALL_BUDGET: usize = 3;

/// How many trailing lines of a failing step's output to keep.
const FAILURE_TAIL_LINES: usize = 40;

/// The system-level verification tool.
///
/// One instance is created per session and shared across that session's runs;
/// the budget therefore caps repeated verification over the instance's life,
/// which is the per-run horizon the loop uses in practice.
pub struct VerifyTool {
    /// Calls admitted so far: monotone and unbounded (`execute` counts every
    /// call, the budget is only checked against it).
    calls: AtomicUsize,
    /// Maximum number of calls that actually run a command.
    max_calls: usize,
    /// Optional working directory the commands run in (the project root).
    directory: Option<String>,
    /// Resolves the kernel's *current* working directory at call time, so a
    /// cell's `os.chdir()` is honoured. Takes precedence over `directory`
    /// when set (the kernel's cwd is the more up-to-date answer); falls back
    /// to `directory` when the kernel is not running or errors.
    cwd_provider: Option<CwdProvider>,
    /// JSON schema for the tool parameters.
    parameters: serde_json::Value,
}

/// A callback resolving the directory `verify` should run `cargo` in, called
/// afresh on every invocation so it tracks the kernel's current cwd.
pub type CwdProvider = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = anyhow::Result<std::path::PathBuf>> + Send>>
        + Send
        + Sync,
>;

impl VerifyTool {
    /// A tool with the default budget, run in the process's current directory.
    #[must_use]
    pub fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            max_calls: DEFAULT_CALL_BUDGET,
            directory: None,
            cwd_provider: None,
            parameters: default_parameters(),
        }
    }

    /// Override the per-instance call budget.
    #[must_use]
    pub fn with_budget(mut self, max_calls: usize) -> Self {
        self.max_calls = max_calls;
        self
    }

    /// Run the commands in `directory` instead of the process's cwd.
    #[must_use]
    pub fn in_directory(mut self, directory: impl Into<String>) -> Self {
        self.directory = Some(directory.into());
        self
    }

    /// Resolve the run directory afresh on every call (the kernel's current
    /// cwd), so a cell's `os.chdir()` is honoured. Takes precedence over
    /// [`in_directory`](Self::in_directory); when it errors the fixed
    /// `directory` is used as a fallback.
    #[must_use]
    pub fn with_cwd_provider(mut self, provider: CwdProvider) -> Self {
        self.cwd_provider = Some(provider);
        self
    }
}

impl Default for VerifyTool {
    fn default() -> Self {
        Self::new()
    }
}

/// The outcome of one verification step (`check` or `test`).
struct StepResult {
    name: &'static str,
    passed: bool,
    /// Trailing output captured when the step failed; empty on success.
    tail: String,
}

/// Build the compact, model-facing summary line(s) for a set of steps.
///
/// Pure formatting so the failure cases (budget, check fail, test fail, all
/// pass) can be exercised without spawning `cargo`.
fn render_summary(steps: &[StepResult], remaining: usize) -> String {
    let budget = format_call_budget(remaining);
    let failed: Vec<&StepResult> = steps.iter().filter(|step| !step.passed).collect();
    if failed.is_empty() {
        let oks = steps
            .iter()
            .map(|step| format!("{} ok", step.name))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("verify: PASS \u{2014} {oks} ({budget})");
    }
    let names = failed
        .iter()
        .map(|step| step.name)
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = format!("verify: FAIL \u{2014} {names} failed ({budget})");
    for step in failed {
        if step.tail.is_empty() {
            continue;
        }
        let _ = write!(out, "\n--- {} (tail) ---\n{}", step.name, step.tail);
    }
    out
}

/// `N call(s) left` fragment.
fn format_call_budget(remaining: usize) -> String {
    if remaining == 1 {
        "1 call left".to_string()
    } else {
        format!("{remaining} calls left")
    }
}

/// Keep the last [`FAILURE_TAIL_LINES`] lines of combined output.
fn output_tail(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = String::from_utf8_lossy(stdout).into_owned();
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(stderr));
    }
    let lines: Vec<&str> = combined.lines().collect();
    let start = lines.len().saturating_sub(FAILURE_TAIL_LINES);
    lines[start..].join("\n")
}

/// Run one `cargo` sub-command, returning its pass/fail and tail.
///
/// The child is killed and an abort error returned if `signal` fires while the
/// command runs: `kill_on_drop` makes aborting the waiter task terminate the
/// process, so no `cargo` is left running after an abort.
async fn run_step(
    name: &'static str,
    args: &[&str],
    directory: Option<&str>,
    signal: &AbortSignal,
) -> anyhow::Result<StepResult> {
    let mut command = tokio::process::Command::new("cargo");
    command
        .args(args)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = directory {
        command.current_dir(dir);
    }
    let child = command
        .spawn()
        .map_err(|error| anyhow::anyhow!("failed to spawn `cargo {}`: {error}", args.join(" ")))?;
    // `wait_with_output` owns the child; dropping this future on abort drops the
    // child, and `kill_on_drop` terminates the process. No `cargo` survives an
    // abort.
    let fut = child.wait_with_output();
    tokio::pin!(fut);
    let output = tokio::select! {
        biased;
        () = signal.aborted() => return Err(crate::abort::aborted_error()),
        out = &mut fut => out
            .map_err(|error| anyhow::anyhow!("failed to await `cargo {}`: {error}", args.join(" ")))?,
    };
    let passed = output.status.success();
    let tail = if passed {
        String::new()
    } else {
        output_tail(&output.stdout, &output.stderr)
    };
    Ok(StepResult { name, passed, tail })
}

impl AgentTool for VerifyTool {
    fn name(&self) -> &str {
        VERIFY_TOOL_NAME
    }

    fn description(&self) -> &'static str {
        "Run the project's type-check and tests, then return a compact PASS/FAIL. \
         Use this to verify a change before reporting done. Optional args: \
         `crate` (scope to one package, e.g. \"uh-agent\") and `scope` \
         (\"check\", \"test\" or \"both\"; default \"both\"). Repeated calls are \
         capped per run; once the budget is spent the tool refuses to run again."
    }

    fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }

    fn execute(
        self: Arc<Self>,
        _tool_call_id: String,
        params: serde_json::Value,
        signal: AbortSignal,
        _on_update: AgentToolUpdateCallback,
    ) -> crate::BoxFut<'static, anyhow::Result<AgentToolResult>> {
        Box::pin(async move {
            let used = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if used > self.max_calls {
                return Ok(AgentToolResult {
                    content: vec![crate::types::ToolResultContent::text(format!(
                        "verify: SKIPPED \u{2014} call budget exhausted (call {used}, limit {}). \
                         Stop verifying and rely on the earlier verify results.",
                        self.max_calls
                    ))],
                    details: serde_json::json!({ "status": "budget_exhausted", "limit": self.max_calls }),
                    terminate: None,
                    is_error: true,
                });
            }
            let remaining = self.max_calls.saturating_sub(used);

            let crate_name = params
                .get("crate")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string);
            let scope = params
                .get("scope")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("both");
            // The kernel's current cwd wins (tracks `os.chdir()`); the fixed
            // session directory is the fallback when there is no provider or
            // the kernel is not running.
            let directory = match &self.cwd_provider {
                Some(provider) => match provider().await {
                    Ok(dir) => Some(dir.to_string_lossy().into_owned()),
                    Err(_) => self.directory.clone(),
                },
                None => self.directory.clone(),
            };

            let mut steps: Vec<StepResult> = Vec::new();
            if scope != "check" && scope != "test" && scope != "both" {
                return Ok(AgentToolResult {
                    content: vec![crate::types::ToolResultContent::text(format!(
                        "invalid scope {scope:?}: expected check, test or both"
                    ))],
                    details: serde_json::json!({ "status": "invalid_scope" }),
                    terminate: None,
                    is_error: true,
                });
            }
            let want_check = scope == "check" || scope == "both";
            let want_test = scope == "test" || scope == "both";

            if want_check {
                let mut args: Vec<&str> = vec!["check"];
                if let Some(name) = crate_name.as_deref() {
                    args.push("-p");
                    args.push(name);
                }
                steps.push(run_step("check", &args, directory.as_deref(), &signal).await?);
            }

            let check_ok = steps.iter().all(|step| step.passed);
            if want_test && check_ok {
                let mut args: Vec<&str> = vec!["test", "--lib"];
                if let Some(name) = crate_name.as_deref() {
                    args.push("-p");
                    args.push(name);
                } else {
                    args.push("--workspace");
                }
                steps.push(run_step("test", &args, directory.as_deref(), &signal).await?);
            }

            let passed = steps.iter().all(|step| step.passed);
            let summary = render_summary(&steps, remaining);
            let status = if passed { "ok" } else { "error" };
            Ok(AgentToolResult {
                content: vec![crate::types::ToolResultContent::text(summary)],
                details: serde_json::json!({ "status": status, "remaining": remaining }),
                terminate: None,
                is_error: !passed,
            })
        })
    }
}

fn default_parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "crate": {
                "type": "string",
                "description": "Optional package name to scope the run to (e.g. uh-agent)."
            },
            "scope": {
                "type": "string",
                "enum": ["check", "test", "both"],
                "description": "Which steps to run: type-check, tests, or both (default)."
            }
        }
    })
}

/// Construct a `verify` tool with an explicit budget and working directory.
#[must_use]
pub fn verify_tool_with_budget(max_calls: usize, directory: Option<String>) -> Arc<dyn AgentTool> {
    let mut tool = VerifyTool::new().with_budget(max_calls);
    if let Some(dir) = directory {
        tool = tool.in_directory(dir);
    }
    Arc::new(tool)
}

/// Construct a `verify` tool with an explicit budget, a fixed fallback
/// directory, and a cwd provider that resolves the kernel's *current* working
/// directory on every call (so `os.chdir()` is honoured).
#[must_use]
pub fn verify_tool_with_cwd(
    max_calls: usize,
    directory: Option<String>,
    cwd_provider: CwdProvider,
) -> Arc<dyn AgentTool> {
    let mut tool = VerifyTool::new()
        .with_budget(max_calls)
        .with_cwd_provider(cwd_provider);
    if let Some(dir) = directory {
        tool = tool.in_directory(dir);
    }
    Arc::new(tool)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(name: &'static str, passed: bool, tail: &str) -> StepResult {
        StepResult {
            name,
            passed,
            tail: tail.to_string(),
        }
    }

    #[test]
    fn all_pass_renders_compact_ok() {
        let steps = vec![step("check", true, ""), step("test", true, "")];
        assert_eq!(
            render_summary(&steps, 2),
            "verify: PASS \u{2014} check ok, test ok (2 calls left)"
        );
    }

    #[test]
    fn singular_budget_is_singular() {
        let steps = vec![step("check", true, "")];
        assert_eq!(
            render_summary(&steps, 1),
            "verify: PASS \u{2014} check ok (1 call left)"
        );
    }

    #[test]
    fn failing_step_carries_its_tail() {
        let steps = vec![step("check", false, "error[E0308]: mismatched types")];
        let out = render_summary(&steps, 1);
        assert!(out.starts_with("verify: FAIL \u{2014} check failed"));
        assert!(out.contains("error[E0308]: mismatched types"));
    }

    #[test]
    fn output_tail_keeps_only_the_last_lines() {
        let stdout = (1..=100)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tail = output_tail(stdout.as_bytes(), b"");
        assert!(tail.contains("line 100"));
        assert!(!tail.contains("line 1\n"));
        assert_eq!(tail.lines().count(), FAILURE_TAIL_LINES);
    }

    #[test]
    fn exhausted_budget_skips_without_running() {
        let tool = Arc::new(VerifyTool::new().with_budget(0));
        let result = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(tool.clone().execute(
                "call-1".to_string(),
                serde_json::json!({}),
                AbortSignal::default(),
                Arc::new(|_| {}),
            ))
            .unwrap();
        assert!(result.is_error);
        assert_eq!(result.details["status"], "budget_exhausted");
        assert!(matches!(
            &result.content[0],
            crate::types::ToolResultContent::Text(text) if text.text.contains("SKIPPED")
        ));
        assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    }
}
