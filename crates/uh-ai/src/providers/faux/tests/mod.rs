//! Faux provider tests mirroring `packages/ai/test/faux-provider.test.ts`.
//!
//! Split across submodules: registration/usage estimation in [`registers`],
//! queued responses and factories in [`queue`], token/cache usage in [`usage`],
//! event streaming in [`streaming`], and abort/paced-stream behaviour in
//! [`abort`]. Shared helpers live in [`support`].

mod abort;
mod queue;
mod registers;
mod streaming;
mod support;
mod usage;
