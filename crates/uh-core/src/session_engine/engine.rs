//! `SessionEngine` assembly: build a running agent session from a config.
//! This is the facade uh-cli/uh-daemon call — the Rust equivalent of the
//! `createAgentSession` wiring: resources, prompt, model, tools, loop, and
//! persistence. The session subscribes persistence listeners on the caller's
//! reactor, so `create_session` is async.

use std::path::PathBuf;
use std::sync::Arc;

use uh_agent::stream::StreamFn;
use uh_agent::types::{Model, ThinkingLevel};

use crate::session::manager::SessionManager;
use crate::skills::PromptTemplate;

use super::AgentSession;

/// Everything needed to assemble a session.
#[derive(Default)]
pub struct SessionEngineConfig {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    /// Resolved model (registry output).
    pub model: Option<Model>,
    /// Thinking level for the session.
    pub thinking_level: Option<ThinkingLevel>,
    /// Provider seam for the loop (required; wire a real provider here).
    pub stream_fn: Option<StreamFn>,
    /// Pre-bridged loop tools (bash/edit/ipython).
    pub tools: Vec<Arc<dyn uh_agent::types::AgentTool>>,
    /// Override the default system prompt.
    pub custom_system_prompt: Option<String>,
    /// Prompt guideline bullets.
    pub prompt_guidelines: Vec<String>,
    /// Session persistence (in-memory when None).
    pub session_manager: Option<SessionManager>,
    /// Extra skill paths.
    pub additional_skill_paths: Vec<String>,
    /// Extra prompt-template paths.
    pub additional_prompt_paths: Vec<String>,
    /// Force-exclude patterns for built-in skills (e.g. unauthenticated
    /// integrations); the MCP manager seam.
    pub extra_builtin_skill_overrides: Vec<String>,
    /// The full registry model (input modalities for `model.info`); the
    /// engine derives minimal facts from `model` when absent.
    pub model_info: Option<uh_types::ai::Model>,
    /// The embedding's queued-goal-context purge (TS
    /// `_clearQueuedGoalContexts`, invoked at the pause/clear/start command
    /// sites and after a kernel `goal.complete` settles the goal): the
    /// daemon worker's queue purge.
    pub queued_goal_context_purge: Option<super::runtime::QueuedGoalContextPurge>,
    /// TS `_steeringStopPending` (the session's `shouldStopAfterTurn`/
    /// `shouldStopBeforeTurn` hooks): `true` while steering-lane session
    /// actions are queued or mid-selection, so the running turn stops at
    /// the next turn boundary and the queued steer delivers as the next
    /// input (TS agent-session.ts's `_steeringStopPending`; the follow-up
    /// lane never stops the run — `when_run_idle` waits for the settle).
    pub queued_steering_probe: Option<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Boot the session's kernel in the background at creation (TS
    /// `prewarmIpythonKernel` from `createDefaultRuntimeFactory`): a
    /// session whose `ipython` tool is active starts its kernel without
    /// waiting for the first tool call. Boot failures are swallowed (they
    /// surface on the next `ensure()`), and the lazy first-call start
    /// stays intact.
    pub prewarm_ipython_kernel: Option<bool>,
    /// An externally owned MCP manager (the daemon worker's session store):
    /// the engine adopts it instead of building its own, so ACP-admitted
    /// servers reach the prompt's MCP gating through the same store the
    /// `replace_acp_mcp_servers` command writes.
    pub mcp_manager: Option<std::sync::Arc<std::sync::Mutex<crate::mcp::McpManager>>>,
    /// The image-model routing host seam (TS agent-session's settings +
    /// registry reads at dispatch): the headless surfaces install theirs;
    /// the daemon worker stays `None` because its turn dispatch owns
    /// routing (its queued lanes re-dispatch every batch).
    pub image_model_router: Option<super::image_model_routing::ImageModelRouter>,
}

/// An assembled, running session.
pub struct SessionEngine {
    pub session: AgentSession,
    pub skills: Vec<crate::skills::Skill>,
    /// `enableSkillCommands`: `/skill:<name>` expands into the skill.
    pub skill_commands: bool,
    /// Skill-loading diagnostics (TS `getSkills().diagnostics`; the
    /// connection resource snapshot surfaces them).
    pub skill_diagnostics: Vec<crate::skills::ResourceDiagnostic>,
    pub prompt_templates: Vec<PromptTemplate>,
    pub agents_files: Vec<crate::resources::ContextFile>,
    pub system_prompt: String,
    /// The session's goal driver: the same instance the kernel `goal.*`
    /// host handlers reach, so `/goal` and `goal.complete()` in the kernel
    /// observe one state machine.
    pub goal_driver: std::sync::Arc<tokio::sync::Mutex<super::goal_driver::GoalDriver>>,
    /// The same shared todo driver the kernel `todo.*` handlers reach, so
    /// rewinds can adopt the plan of the branch they switch to.
    pub todo_driver: std::sync::Arc<tokio::sync::Mutex<crate::todos::TodoDriver>>,
    /// The same shared task-ledger driver the kernel `ledger.*` handlers
    /// reach, so rewinds and compaction guidance observe one state.
    pub ledger_driver: std::sync::Arc<tokio::sync::Mutex<crate::ledger::LedgerDriver>>,
    /// The embedding's queued-goal-context purge (TS
    /// `_clearQueuedGoalContexts`): the session-command surfaces
    /// (`/goal` pause/clear/start) and the kernel's `goal.complete`
    /// withdraw queued goal-context turns through it. `None` when the
    /// embedding owns no queue (the in-session engines).
    pub queued_goal_context_purge: Option<super::runtime::QueuedGoalContextPurge>,
    /// The session's MCP manager: host-side auth gating and the source the
    /// `mcp.*` kernel host handlers (config/refresh) resolve against. The
    /// daemon's `replace_acp_mcp_servers` wire command reaches it through
    /// this field (shared handle: the daemon worker and the engine gate
    /// prompts through one store).
    pub mcp_manager: std::sync::Arc<std::sync::Mutex<crate::mcp::McpManager>>,
    /// The session's kernel provisioner. The engine is the STRONG owner on
    /// purpose: the `ipython` tool on the agent and the compaction
    /// kernel-state probe on the session hold weak references, because the
    /// kernel's host handlers reach back into the session (goal state,
    /// turn-boundary requests) — a strong edge anywhere on that return path
    /// loops the graph and keeps a dropped session's kernel process alive
    /// until the process exits.
    pub(crate) provisioner: std::sync::Arc<crate::kernel::provisioner::IpythonKernelProvisioner>,
    /// The deferred wakes of the idle session (detached `bash()`
    /// completions, a quota park, the goal backoff): the in-process
    /// hosts drain them through [`SessionEngine::next_wake`].
    pub(crate) wakes: std::sync::Arc<super::wakes::SessionWakes>,
    /// Session-owned registry of detached `ipython` jobs: handles, barriers,
    /// permits and finish notices. The single owner of background-job state.
    pub(crate) ipython_jobs: std::sync::Arc<super::ipython_jobs::IpythonJobRegistry>,
}

// The assembly and the handle are concern children of this facade: the
// build path (`create_session`) and the assembled engine's own methods.
mod create;
mod handle;

pub use create::create_session;

// The unit battery lives in the child module (engine::tests); its use-super
// glob resolves through this facade's bindings and re-exports.
#[cfg(test)]
mod tests;
