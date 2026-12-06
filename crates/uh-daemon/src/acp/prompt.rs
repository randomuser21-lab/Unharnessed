//! The prompt turn: admission, session-command execution, the autonomous
//! continuation loop, and the correlated settlement in front of the
//! response. One prompt turn at a time; the turn runs as its own task so
//! the reader loop can keep serving session/cancel and session/close.
//!
//! The agent also starts turns on its own ([`start_wake_turn`]): a detached
//! `bash()` completion, a goal backoff or a quota reset wakes an idle
//! session (`UNHARNESSED_PLAN.md` Q7). Such a turn streams like a prompt
//! turn but answers no request; a client prompt waits for it to settle.

mod images;
mod run;
mod settle;
mod turn;

pub(crate) use images::image_refusal;
pub(crate) use turn::{handle_session_prompt, start_wake_turn};
