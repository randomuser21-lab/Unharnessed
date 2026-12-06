//! Faux provider: deterministic in-process responses for tests and tooling.
//! Full port of `providers/faux.ts`, including usage estimation, per-session
//! prompt-cache simulation, token-paced streaming with aborts, and queued
//! response factories.
//!
//! Split across submodules: content-block constructors and option/step types
//! in [`helpers`], token/context/usage helpers in [`content`], the
//! registration handle and queue state in [`reg`], token-paced streaming in
//! [`stream`], and the [`register_faux_provider`] entry point in [`provider`].

mod content;
mod helpers;
mod provider;
mod reg;
mod stream;

pub use helpers::{
    faux_assistant_message, faux_assistant_text_message, faux_text, faux_thinking, faux_tool_call,
    FauxAssistantMessageOptions, FauxModelDefinition, FauxResponseFactory, FauxResponseStep,
    RegisterFauxProviderOptions,
};
pub use provider::register_faux_provider;
pub use reg::FauxProviderRegistration;

/// A random id for a scripted resource.
///
/// Not deterministic: the module's scripted *content* is, the ids (provider
/// api, source id, tool-call ids) are not.
#[must_use]
pub fn random_id(prefix: &str) -> String {
    content::random_id(prefix)
}

pub mod script;

#[cfg(test)]
mod tests;
