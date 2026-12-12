//! Tool implementations ported from `packages/coding-agent/src/core/tools/`.
//!
//! All modules are `pub(crate)` internals of the tools subsystem; the
//! crate facade (crate root) re-exports only the public tool surface.

pub(crate) mod acp;
pub(crate) mod compress;
pub(crate) mod ipython;
pub(crate) mod path_utils;
pub(crate) mod tool_definition;
