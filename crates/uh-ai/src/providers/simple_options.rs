//! Shared simple-stream option assembly.
//! Ported from `packages/ai/src/providers/simple-options.ts`.

use crate::types::{Model, SimpleStreamOptions, StreamOptions};

/// The output room the compaction trigger keeps free under the context
/// window (TS `buildBaseOptions` capped every request here). Requests ask for
/// the model's whole max output and are clamped to the room the context
/// leaves, so compaction only keeps this much.
const COMPACTION_OUTPUT_RESERVE: u64 = 32_000;

/// The default per-request output budget for a model: its declared max
/// output, or `None` when the model declares none (providers that default
/// server-side). Reasoning counts against it, so a lower cap cuts long
/// thinking short.
#[must_use]
pub(crate) fn default_request_max_tokens(model: &Model) -> Option<u64> {
    (model.max_tokens > 0).then_some(model.max_tokens)
}

pub(crate) fn build_base_options(
    model: &Model,
    options: Option<&SimpleStreamOptions>,
    api_key: Option<&str>,
) -> StreamOptions {
    let base = options
        .map(|options| options.base.clone())
        .unwrap_or_default();
    StreamOptions {
        temperature: base.temperature,
        max_tokens: match base.max_tokens {
            Some(tokens) => Some(tokens),
            None => default_request_max_tokens(model),
        },
        signal: base.signal,
        api_key: Some(
            api_key
                .map(std::string::ToString::to_string)
                .unwrap_or_default(),
        )
        .filter(|key| !key.is_empty())
        .or(base.api_key),
        transport: base.transport,
        service_tier: base.service_tier,
        cache_retention: base.cache_retention,
        session_id: base.session_id,
        on_payload: base.on_payload,
        on_response: base.on_response,
        headers: base.headers,
        timeout_ms: base.timeout_ms,
        metadata: base.metadata,
    }
}

/// The output room the compaction trigger reserves for a request against
/// `model`: the model's max output capped at [`COMPACTION_OUTPUT_RESERVE`].
/// OpenAI-compatible reasoning consumes the budget from within, never on
/// top of it, so no provider adds a thinking budget here. A request may ask
/// for more while the context leaves room; the streaming facade clamps it
/// to that room.
#[must_use]
pub fn compaction_output_reserve(
    model: &Model,
    _reasoning: crate::types::ModelThinkingLevel,
) -> u64 {
    model.max_tokens.min(COMPACTION_OUTPUT_RESERVE)
}
