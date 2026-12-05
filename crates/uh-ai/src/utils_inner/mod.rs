//! Shared provider utilities: diagnostics, stream failures, overflow, JSON
//! tolerance, SSE decoding, and HTTP plumbing.

pub mod diagnostics;
pub(crate) mod http;
pub mod json_parse;
pub mod overflow;
pub mod sse;
pub mod stream_failure;

pub use stream_failure::ProviderError;
