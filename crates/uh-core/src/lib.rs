// The Tier-C/D ruling (fleet-uniform, 2026-09-28): stack-resident futures
// by design on hot paths (boxing the 27 flagged fns is allocation-churn
// with zero correctness gain); the fn-length threshold is a style gate,
// not correctness (the session-engine fns are intentionally linear); 64-bit
// targets - the narrowing sits at OS/protocol boundaries where the values
// are bounded (pid syscalls, epoch/elapsed milliseconds, calendar math,
// guarded parses), and checked conversions would add panic paths where
// silent wrap was deliberate. `too_many_lines`/`large_futures` belong to
// the same ruling: the length signal is traded for the linear-fns shape.
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
// Test-only: the exact-float `assert_eq!`s assert parsed fixture values
// (the byte-identity contract - values written as JSON literals); an
// epsilon compare would weaken the assertions, not fix a lint.
#![cfg_attr(test, allow(clippy::float_cmp))]

//! Session engine: tools, skills, prompts, compaction, kernel/RLM
//! manager, session manager, settings.
//!
//! Public API (crate facade): the tool-definition contract for the
//! model-facing surface, plus the subsystem modules (`auth`,
//! `platform`, `prompts`, `session`, `settings`, ...) which
//! are public facades in their own right - their items are consumed by the
//! CLI/daemon layers, not only inside this crate. `SessionEngine`
//! (message in -> events out) is the future single facade per the crate
//! README. The tools subsystem itself stays `pub(crate)`; its only public
//! surface is what other layers legitimately consume: the tool definitions
//! (name, schema, executor) and the pluggable operation seams.

pub(crate) mod tools;

// Path-resolution helper the CLI's `@file` expansion shares with the
// tools (cwd-relative resolve with the macOS filename variants). It is the
// only tool-subsystem item another crate consumes through the facade; every
// other tool/ipython type is reached through its own module path.
pub use tools::path_utils::resolve_read_path;

// The ACP tool contract, executor-free: the prompt guards compare the prose
// in `prompts::compress_tools` against the registered schemas from an
// integration test, and that comparison must use the real schema, not a
// recopied list.
pub use tools::acp::{acp_tool_contracts, ToolContract};

// The ONE foldability predicate (T7): protection, ACP exchanges, masked rows,
// unrecoverable media, pair integrity and the coverage floor, decided once and
// consumed by every readout that recommends a range. A surface that hands the
// model a span this function would not return is recommending a fold
// `compress` then refuses.
pub use tools::compress::plan::{foldable_runs, FoldableRun, OwnedEntry, ServedEntry};
// The coverage floor the planner refuses a fold under, exported for the prose
// guard: the "1 250 tokens" in `WHEN_NOT_TO_COMPRESS` is THIS constant, and a
// test is the only thing that keeps the two from drifting apart.
pub use tools::compress::range::MIN_COVERAGE_TOKENS;

pub mod auth;
pub mod context;
pub mod removed;
pub mod kernel;
pub mod models;
pub mod platform;
pub mod prompts;
pub mod resource_paths;
pub mod resources;
pub mod search;
pub mod session;
pub mod session_engine;
pub mod settings;
pub mod skills;
pub mod todos;
