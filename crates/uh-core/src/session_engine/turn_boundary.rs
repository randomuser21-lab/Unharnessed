//! The turn-boundary host-request surface: `model.info`, which the kernel
//! reaches through `rlm.host_request`. Port of the `model.info` handler of
//! core/agent-session.ts.

use std::sync::Arc;

use serde_json::json;

use crate::kernel::shared::{host_handler, HostRequestHandlers};

/// The model facts `model.info` reports (TS answers nulls when the session
/// has no model; the Rust engine always resolves one).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    /// Input modalities (empty when the resolved model did not declare
    /// any, e.g. harness-converted minimal models).
    pub input: Vec<uh_types::ai::ModelInput>,
}

/// The turn-boundary state: the model facts `model.info` reports, bound
/// once the session is assembled. Build it in `Arc` form so the registered
/// host handler observes the same cell.
#[derive(Default)]
pub struct TurnBoundaryRequests {
    /// The bound model facts; `bind` is first-wins (the session assembles
    /// once) and the registered handler reads through `bound()` on every
    /// request, so a re-bind follows the model the session now runs.
    runtime: std::sync::RwLock<Option<Arc<ModelInfo>>>,
}

impl TurnBoundaryRequests {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind the assembled session's model facts (first bind wins).
    pub fn bind(&self, model_info: ModelInfo) {
        let mut cell = self
            .runtime
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cell.is_none() {
            *cell = Some(Arc::new(model_info));
        }
    }

    /// The bound model facts (`None` until the session is assembled).
    pub fn bound(&self) -> Option<Arc<ModelInfo>> {
        self.runtime
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(Arc::clone)
    }

    /// Register `model.info` (always present, like the TS `_hostHandlers`
    /// default map).
    pub fn register_model_info_handler(
        self: &Arc<Self>,
        handlers: &mut HostRequestHandlers,
        model_info: ModelInfo,
    ) {
        // Weak, upgraded at request time: the kernel holds these handlers
        // for its whole life and its host graph reaches the session, so a
        // strong capture here loops the ownership graph and pins a dropped
        // session's kernel process until the process exits. The engine owns
        // this requests object (see SessionEngine::turn_boundary).
        let requests = Arc::downgrade(self);
        handlers.register(
            "model.info",
            host_handler(move |_payload| {
                let requests = requests.clone();
                let model_info = model_info.clone();
                Box::pin(async move {
                    // The bound runtime is authoritative once the session
                    // is live; the registration-time facts cover pre-bind
                    // probes AND a dropped session (model.info always
                    // answers, like the TS default map).
                    let model_info = requests
                        .upgrade()
                        .and_then(|requests| requests.bound())
                        .map_or(model_info, |facts| (*facts).clone());
                    Ok(json!({
                        "id": model_info.id,
                        "provider": model_info.provider,
                        "input": model_info.input.iter().map(|input| match input {
                            uh_types::ai::ModelInput::Text => "text",
                            uh_types::ai::ModelInput::Image => "image",
                            // Un-modeled modality: its own wire name, so a
                            // newer catalog value is surfaced not lost.
                            uh_types::ai::ModelInput::Other => "other",
                        }).collect::<Vec<&str>>(),
                    }))
                })
            }),
        );
    }
}

// The unit battery lives in the child module (turn_boundary::tests); its
// use-super glob resolves through this facade's bindings and re-exports.
#[cfg(test)]
mod tests;
