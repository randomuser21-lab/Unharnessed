# uh-ai

Provider APIs and model registry.

## Scope
Provider trait + one streaming client for the OpenAI-compatible `openai-completions` API, plus the faux provider for offline tests. Model lookup/resolution, usage accounting, stream-failure retry, provider-error shapes, overflow handling and JSON repair parsing. No provider-specific SDKs, no OAuth, no subscription clients.

## Non-goals
No agent loop, no tool execution, no session state, no UI. Receives/returns `uh-types` messages.

## Public API
`Provider` trait, the streaming facade (`stream`/`complete`/`stream_simple`/`complete_simple`), model lookup/resolution, faux provider, and the `utils` surface (overflow, stream-failure, JSON repair, SSE, diagnostics). Per-provider internals are `pub(crate)`.

## Depends on
uh-types (one-way).
