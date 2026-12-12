//! The low-level agent loop, porting `packages/agent/src/agent-loop.ts` line
//! by line where possible.
//!
//! The loop works with [`types::AgentMessage`] throughout and converts to
//! LLM-bound [`types::Message`] values only at the model call boundary.
//! Model streaming goes through the minimal local [`crate::stream::ModelStream`]
//! trait.
//!
//! Split across submodules: the hook types and [`AgentLoopConfig`] live here,
//! abort/settlement helpers and aborted-message construction in [`abort`],
//! the public entry points in [`entry`], the turn loop in [`run`], streaming
//! one assistant response in [`response`], and tool execution in [`tools`]
//! and [`tool_call`].

use std::sync::Arc;

use crate::abort::AbortSignal;
use crate::types::{
    AgentEvent, AgentMessage, BeforeToolCallContext, BeforeToolCallResult,
    GetContinuationMessagesContext, Message, Model, ShouldStopAfterTurnContext, ThinkingLevel,
    ToolExecutionMode,
};

/// Sink receiving the loop's events. The loop awaits every emission, so
/// listeners see events strictly in order (TS `AgentEventSink`).
pub type AgentEventSink =
    Arc<dyn Fn(AgentEvent) -> crate::BoxFut<'static, anyhow::Result<()>> + Send + Sync>;

// ---------------------------------------------------------------------------
// Hook types (AgentLoopConfig)
// ---------------------------------------------------------------------------

/// `convertToLlm`: converts `AgentMessage`s to the wire-level
/// `uh_types::ai::Message`s before each call. Must not fail (TS contract); a
/// returned `Err` interrupts the loop like a `throw` in the TS reference.
///
/// The conversion lands on the shared AI wire type here (not at the provider
/// seam) so the provider can move the finished message array straight into
/// the request instead of converting the whole conversation a second time.
pub type ConvertToLlmFn = Arc<
    dyn Fn(Vec<AgentMessage>) -> crate::BoxFut<'static, anyhow::Result<Vec<uh_types::ai::Message>>>
        + Send
        + Sync,
>;

/// `transformContext`: AgentMessage-level transform applied before
/// `convert_to_llm` (context pruning, external injection).
pub type TransformContextFn = Arc<
    dyn Fn(
            Vec<AgentMessage>,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
        + Send
        + Sync,
>;

/// Resolves an API key dynamically for each LLM call.
pub type GetApiKeyFn =
    Arc<dyn Fn(String) -> crate::BoxFut<'static, anyhow::Result<Option<String>>> + Send + Sync>;

/// Called after each turn fully completes and `turn_end` was emitted; return
/// true to stop the run before polling steering/follow-up queues.
pub type ShouldStopAfterTurnFn = Arc<
    dyn Fn(ShouldStopAfterTurnContext) -> crate::BoxFut<'static, anyhow::Result<bool>>
        + Send
        + Sync,
>;

/// Called synchronously after a completed turn and before polling for another
/// turn; never checked before the initial assistant turn.
pub type ShouldStopBeforeTurnFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Returns steering messages to inject mid-run.
pub type PollMessagesFn =
    Arc<dyn Fn() -> crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>> + Send + Sync>;

/// Returns continuation messages when the agent would otherwise stop.
pub type GetContinuationMessagesFn = Arc<
    dyn Fn(
            GetContinuationMessagesContext,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Vec<AgentMessage>>>
        + Send
        + Sync,
>;

/// The message that asks the model to go on after the provider cut its
/// response at the output limit (`None`: the run ends on the cut).
pub type OutputLimitMessageFn = Arc<dyn Fn() -> Option<AgentMessage> + Send + Sync>;

/// Returns the agent's current transcript, when the run should serve it
/// instead of its own private copy. A rebuild that lands MID-RUN (an in-run
/// `compress` fold, a `decompress` expansion, the base compaction) writes the
/// agent state, not the loop's `current_context`, so without this seam the
/// rest of the run keeps serving the pre-rebuild rows while every session-side
/// readout already announces the new shape. Read once per turn, after the
/// steering/follow-up drain and before the request is built; `None` keeps the
/// loop's own list (no rebuild landed).
pub type RefreshContextFn =
    Arc<dyn Fn() -> crate::BoxFut<'static, Option<Arc<Vec<AgentMessage>>>> + Send + Sync>;

/// `beforeToolCall`: return `{ block: true }` to prevent execution.
pub type BeforeToolCallFn = Arc<
    dyn Fn(
            BeforeToolCallContext,
            AbortSignal,
        ) -> crate::BoxFut<'static, anyhow::Result<Option<BeforeToolCallResult>>>
        + Send
        + Sync,
>;

/// Configuration for the agent loop (TS `AgentLoopConfig`).
#[derive(Clone)]
pub struct AgentLoopConfig {
    pub model: Model,
    pub api_key: Option<String>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub reasoning: ThinkingLevel,
    pub session_id: Option<String>,
    /// TS `AgentLoopConfig extends SimpleStreamOptions` — the requested
    /// service tier rides the loop config into every stream request
    /// (`None` until a host supplies one; the daemon's live sessions own
    /// their tier in the provider target instead).
    pub service_tier: Option<crate::types::ServiceTier>,
    pub convert_to_llm: ConvertToLlmFn,
    pub transform_context: Option<TransformContextFn>,
    pub get_api_key: Option<GetApiKeyFn>,
    pub should_stop_after_turn: Option<ShouldStopAfterTurnFn>,
    pub should_stop_before_turn: Option<ShouldStopBeforeTurnFn>,
    pub get_steering_messages: Option<PollMessagesFn>,
    pub get_follow_up_messages: Option<PollMessagesFn>,
    pub get_continuation_messages: Option<GetContinuationMessagesFn>,
    /// A response cut at the output limit goes on with this message, a few
    /// times in a row at most; `None` ends the run there.
    pub output_limit_message: Option<OutputLimitMessageFn>,
    /// The agent's current transcript, read at each turn boundary so a rebuild
    /// installed mid-run is actually served (see [`RefreshContextFn`]).
    pub refresh_context: Option<RefreshContextFn>,
    /// Tool execution mode. Defaults to parallel (TS default).
    pub tool_execution: ToolExecutionMode,
    pub before_tool_call: Option<BeforeToolCallFn>,
}

impl AgentLoopConfig {
    /// Config with a pass-through `convert_to_llm` (keeps user/assistant/
    /// toolResult messages, filters everything else) and no hooks, matching
    /// the TS defaults where hooks are optional.
    pub fn new(model: Model, convert_to_llm: ConvertToLlmFn) -> Self {
        AgentLoopConfig {
            model,
            api_key: None,
            temperature: None,
            max_tokens: None,
            reasoning: ThinkingLevel::Off,
            session_id: None,
            service_tier: None,
            convert_to_llm,
            transform_context: None,
            get_api_key: None,
            should_stop_after_turn: None,
            should_stop_before_turn: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            get_continuation_messages: None,
            output_limit_message: None,
            refresh_context: None,
            tool_execution: ToolExecutionMode::Parallel,
            before_tool_call: None,
        }
    }

    #[must_use]
    pub fn default_convert_to_llm() -> ConvertToLlmFn {
        Arc::new(|messages: Vec<AgentMessage>| {
            Box::pin(async move {
                let mut out = Vec::new();
                for message in messages.into_iter().filter(|m| {
                    matches!(
                        m,
                        AgentMessage::Standard(
                            Message::User(_) | Message::Assistant(_) | Message::ToolResult(_),
                        )
                    )
                }) {
                    match message {
                        AgentMessage::Standard(message) => {
                            out.push(
                                uh_types::ai::Message::try_from(&message)
                                    .map_err(anyhow::Error::from)?,
                            );
                        }
                        AgentMessage::Custom(_) => unreachable!("filtered above"),
                    }
                }
                Ok(out)
            })
        })
    }
}

mod abort;
mod entry;
mod lazy_tools;
mod response;
mod run;
mod tool_call;
mod tools;

pub use entry::{run_agent_loop, run_agent_loop_continue};
pub use lazy_tools::{
    LazyToolRegistry, LoadedTool, SearchHit, SearchToolsTool, DESCRIPTION_PREVIEW_CHARS,
    SEARCH_TOOLS_TOOL_NAME,
};

/// Short, char-boundary-safe error text for the JSONL log (never a body).
pub(crate) fn log_message(message: &str) -> &str {
    const MAX_LOG_MESSAGE: usize = 200;
    if message.len() <= MAX_LOG_MESSAGE {
        return message;
    }
    let mut end = MAX_LOG_MESSAGE;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}
