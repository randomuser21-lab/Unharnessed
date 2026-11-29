//! Streaming provider implementations ported from `packages/ai/src/providers`.
//!
//! Only OpenAI-compatible completions and the faux test provider remain.
//! A model declaring any other `api` fails to resolve with a clear
//! "Unsupported API" error instead of panicking.

pub mod faux;
pub mod openai_completions;
pub mod simple_options;
pub mod transform_messages;
