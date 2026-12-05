# uh-agent

The agent loop.

## Scope
Turn loop: drives a provider stream, dispatches tool calls, enforces max-turn and sequencing semantics, handles partial streams, retries on stream failure, propagates aborts.

## Non-goals
No tool implementations (uh-core), no providers (uh-ai), no session persistence, no UI. The loop is tool-agnostic: it receives an `AgentTool` boundary.

## Public API
`run_agent_loop` / `run_agent_loop_continue` (session inputs -> stream of loop events), the `AgentTool` trait, and the `Agent` class. Loop internals are `pub(crate)`.

## Depends on
uh-types (one-way).