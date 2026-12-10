//! Faux registration handle: the queued-response state and the public
//! [`FauxProviderRegistration`] accessors.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use crate::registry::unregister_api_providers;
use crate::types::Model;

use super::helpers::FauxResponseStep;

/// Shared queue/cache state behind a registration and its provider.
#[derive(Default)]
pub(super) struct FauxSharedState {
    pub(super) call_count: Mutex<u64>,
    pub(super) received_api_keys: Mutex<Vec<Option<String>>>,
    pub(super) pending: Mutex<VecDeque<FauxResponseStep>>,
    pub(super) prompt_cache: Mutex<HashMap<String, Arc<String>>>,
    /// The last served step, recorded on every serve: an exhausted queue
    /// re-serves it in repeat-last mode instead of erroring (the record
    /// is kept regardless of the mode, so repeat-last switched on after
    /// serving still has a step to re-serve). Verification harness only;
    /// see [`FauxProviderRegistration::set_repeat_last_response`].
    pub(super) last_served: Mutex<Option<FauxResponseStep>>,
    /// Repeat-last mode (verification harness only): `false` by default,
    /// so an exhausted queue keeps erroring with "No more faux responses
    /// queued" — the response-budget contract every existing harness
    /// scripts against.
    pub(super) repeat_last_response: AtomicBool,
}

impl FauxSharedState {
    /// The next scripted step: the queued front, or — in repeat-last mode
    /// — the last served step again once the queue ran dry, or `None`
    /// (the caller's exhaustion error). The dequeue and the last-served
    /// publish share one hold of the pending `Mutex`, so overlapping
    /// stream calls cannot observe an emptied queue with a stale or
    /// missing last-served step.
    ///
    /// # Panics
    ///
    /// Panics if the pending or last-served `Mutex` is poisoned (a thread
    /// panicked while holding it).
    pub(super) fn next_step(&self) -> Option<FauxResponseStep> {
        let repeat = self
            .repeat_last_response
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut pending = self.pending.lock().unwrap();
        match if pending.is_empty() {
            None
        } else {
            pending.pop_front()
        } {
            Some(step) => {
                *self.last_served.lock().unwrap() = Some(step.clone());
                Some(step)
            }
            None if repeat => self.last_served.lock().unwrap().clone(),
            None => None,
        }
    }
}

/// Registration handle returned by `register_faux_provider`.
pub struct FauxProviderRegistration {
    pub api: String,
    pub models: Vec<Model>,
    pub(super) source_id: String,
    pub(super) state: std::sync::Arc<FauxSharedState>,
}

impl FauxProviderRegistration {
    /// Default (first) model.
    ///
    /// # Panics
    ///
    /// Panics if the registration was built with an empty model list.
    #[must_use]
    pub fn get_model(&self) -> Model {
        self.models
            .first()
            .cloned()
            .expect("a faux registration always has at least one model")
    }

    /// Look up a model by id.
    #[must_use]
    pub fn get_model_by_id(&self, model_id: &str) -> Option<Model> {
        self.models
            .iter()
            .find(|model| model.id == model_id)
            .cloned()
    }

    /// Call count across all requests against this registration.
    ///
    /// # Panics
    ///
    /// Panics if the counter `Mutex` is poisoned (a thread panicked while
    /// holding the lock).
    #[must_use]
    pub fn call_count(&self) -> u64 {
        *self.state.call_count.lock().unwrap()
    }

    /// The API key each recorded request carried (per call, in order):
    /// summarizer arms that must follow the session's live key pin on it.
    ///
    /// # Panics
    ///
    /// Panics if the recorded-keys `Mutex` is poisoned (a thread panicked
    /// while holding the lock).
    #[must_use]
    pub fn received_api_keys(&self) -> Vec<Option<String>> {
        self.state.received_api_keys.lock().unwrap().clone()
    }

    /// Replace the queued responses.
    ///
    /// # Panics
    ///
    /// Panics if the pending `Mutex` is poisoned (a thread panicked while
    /// holding the lock).
    pub fn set_responses(&self, responses: Vec<FauxResponseStep>) {
        *self.state.pending.lock().unwrap() = responses.into();
    }

    /// Append to the queued responses.
    ///
    /// # Panics
    ///
    /// Panics if the pending `Mutex` is poisoned (a thread panicked while
    /// holding the lock).
    pub fn append_responses(&self, responses: Vec<FauxResponseStep>) {
        self.state.pending.lock().unwrap().extend(responses);
    }

    /// Number of queued responses.
    ///
    /// # Panics
    ///
    /// Panics if the pending `Mutex` is poisoned (a thread panicked while
    /// holding the lock).
    #[must_use]
    pub fn get_pending_response_count(&self) -> usize {
        self.state.pending.lock().unwrap().len()
    }

    /// Switch the registration into repeat-last mode: once the queued
    /// responses run out, the provider serves the last response again on
    /// every further call instead of erroring with "No more faux
    /// responses queued". Verification harness only — the goal-continuation
    /// churn of a scripted session can mint one model turn per natural
    /// turn end for as long as an arrival latency keeps a pause in
    /// flight, so a harness that must never run dry opts in
    /// (`register_faux_provider_from_script`, the `repeatLastResponse`
    /// script key). The last served step is recorded on every serve, so
    /// switching the mode on after responses have already been served
    /// still has a step to re-serve. The default stays `false`: the
    /// finite queue and its exhaustion error are the response-budget
    /// contract the existing harnesses script against.
    pub fn set_repeat_last_response(&self, repeat: bool) {
        self.state
            .repeat_last_response
            .store(repeat, std::sync::atomic::Ordering::Relaxed);
    }

    /// Unregister the provider from the api registry.
    pub fn unregister(&self) {
        unregister_api_providers(&self.source_id);
    }
}
