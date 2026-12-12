//! The ACP wire contract, as both ends of it write it.
//!
//! `uh-daemon` serves these methods and `uh-tui` speaks them; the shapes live
//! here so neither end owns them. They are serde DTOs and nothing else: no
//! client, no state, no `uh-core` type. The daemon re-exports this module as
//! its own (`crate::acp::types`), so a field renamed here is a compile error on
//! both sides rather than a silently unread key on one.

pub mod config_options;
pub mod meta;
pub mod types;
