//! The `compress` planning seam: what one `compress` call means, decided
//! without touching a session (ranges, gates, notes) so the session engine can
//! apply it atomically later.
//!
//! Design from billion-context (MIT, github.com/ranxianglei/billion-context
//! @935d3ae); no code is ported.

// Nothing in the crate calls the planners yet: the session engine's executor
// wires them in phase C (C7). Keeping the modules unused-with-a-reason is the
// alternative to a fake caller.
#[allow(dead_code)]
pub(crate) mod plan;
#[allow(dead_code)]
pub(crate) mod range;
