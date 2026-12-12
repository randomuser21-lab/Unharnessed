//! The `compress` tool end to end: the call's `content` string, the range
//! grammar, the fold decision, and the executor that journals one block.
//!
//! Design from billion-context (MIT, github.com/ranxianglei/billion-context
//! @935d3ae); no code is ported.
//!
//! The four modules are the four stages of one call, in order, and each is
//! pure except [`exec`]:
//! - [`content`] splits the model's single string into a range list and the
//!   summary it wrote (no ref is validated there);
//! - [`range`] resolves the ranges over the served branch: unknown refs, the
//!   already-folded no-op, the coverage floor, the net-shrink gate;
//! - [`plan`] applies protection, tool-pair widening, media and the
//!   thresholds, and returns the exact coverage to mask;
//! - [`exec`] reads the served branch, runs the three stages, and commits ONE
//!   `compression_block` row — or a receipt that left the session untouched.

pub(crate) mod content;
pub(crate) mod exec;
pub(crate) mod plan;
pub(crate) mod range;
