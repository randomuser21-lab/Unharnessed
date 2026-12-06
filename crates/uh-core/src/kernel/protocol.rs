//! Wire types of the REPL runtime protocol (version 3).
//!
//! Requests are newline-delimited JSON objects written to the kernel's stdin;
//! events arrive as newline-delimited JSON objects on the runtime's private
//! protocol dup of fd 1. See `unharnessed-runtime/src/rlm/repl.md`.
//!
//! Layout: outbound frames in [`request`], inbound frames and their parser in
//! [`event`].

mod event;
mod request;

pub use event::{parse_event, Event};
pub use request::Request;

/// Protocol version the manager speaks; the runtime announces its own in the
/// `ready` event and the handshake must match exactly.
pub const REPL_PROTOCOL_VERSION: u64 = 3;

#[cfg(test)]
mod tests;
