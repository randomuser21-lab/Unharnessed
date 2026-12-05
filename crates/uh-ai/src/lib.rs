//! Provider APIs and model registry for Unharnessed.
//!
//! Rust port of the TypeScript `packages/ai` reference implementation. The
//! wire/domain types live in `uh-types` and are re-exported from [`types`];
//! everything else here is provider machinery.
//!
//! ## Ownership
//! One owned area: providers, model registry, streaming. `uh-types` is the only
//! dependency (one-way). Per-provider internals are `pub(crate)`; the public
//! surface is the streaming facade ([`stream`]/[`complete`]/[`stream_simple`]/
//! [`complete_simple`]), the [`Provider`] trait, the
//! faux provider for tests/tooling, model helpers, env-key resolution, and the
//! overflow / stream-failure / JSON-repair utilities consumed by the agent
//! layer.
//!
//! Wire-shape enums mirror the TS tagged unions 1:1, so `large_enum_variant`
//! and `result_large_err` are allowed crate-wide rather than boxing payloads.
#![allow(clippy::large_enum_variant, clippy::result_large_err)]

pub mod env_api_keys;
pub mod models;
pub mod models_generated;
pub mod registry;
pub mod types;

mod event_stream;
mod providers;
mod stream;

pub use event_stream::{AssistantMessageEventExt, AssistantMessageEventStream};
pub use providers::faux;
pub use providers::simple_options::{compaction_output_reserve, default_request_max_tokens};
pub use registry::Provider;
pub use stream::{complete, complete_simple, stream, stream_simple};

// Cross-crate surface consumed by the agent layer (uh-ai owned).
pub mod utils {
    //! Overflow detection, stream-failure classification, JSON repair parsing,
    //! and structured diagnostics — the parts of the TS `utils/` the agent
    //! layer calls. SSE decoding is re-exported for consumers; HTTP plumbing
    //! and the hash helpers stay crate-internal.
    pub use crate::utils_inner::diagnostics;
    pub use crate::utils_inner::json_parse;
    pub use crate::utils_inner::overflow;
    pub use crate::utils_inner::sse;
    pub use crate::utils_inner::stream_failure;
}
mod utils_inner;

pub use utils::overflow::is_context_overflow;
