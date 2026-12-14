//! Faux provider registration: the [`Provider`] impl, response resolution,
//! and [`register_faux_provider`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::event_stream::{
    create_assistant_message_event_stream, linked_cancellation, AssistantMessageEventStream,
};
use crate::registry::{register_api_provider, Provider};
use crate::types::{
    zero_model_cost, AssistantMessageEvent, Context, ErrorStopReason, Model, ModelInput,
    SimpleStreamOptions, StreamOptions,
};

use super::content::{clone_message, create_error_message, random_id, with_usage_estimate};
use super::helpers::{
    FauxModelDefinition, FauxResponseStep, RegisterFauxProviderOptions, DEFAULT_API,
    DEFAULT_BASE_URL, DEFAULT_MAX_TOKEN_SIZE, DEFAULT_MIN_TOKEN_SIZE, DEFAULT_MODEL_ID,
    DEFAULT_MODEL_NAME, DEFAULT_PROVIDER,
};
use super::reg::{FauxProviderRegistration, FauxSharedState};
use super::stream::{abort_or, stream_with_deltas};

/// Register a faux provider and return its handle.
#[must_use]
// Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
#[allow(clippy::too_many_lines)]
pub fn register_faux_provider(options: RegisterFauxProviderOptions) -> FauxProviderRegistration {
    struct FauxStream {
        api: String,
        provider: String,
        state: Arc<FauxSharedState>,
        min_token_size: usize,
        max_token_size: usize,
        tokens_per_second: Option<f64>,
    }

    impl Provider for FauxStream {
        fn api(&self) -> &str {
            &self.api
        }

        // Long by design (a 1:1 port of the upstream provider shape); refactoring is out of scope for the zero-behavior pedantic sweep.
        #[allow(clippy::too_many_lines)]
        fn stream(
            &self,
            model: &Model,
            context: &Context,
            options: Option<&StreamOptions>,
        ) -> AssistantMessageEventStream {
            let (writer, reader) = create_assistant_message_event_stream();
            let step = self.state.next_step();
            *self.state.call_count.lock().unwrap() += 1;
            self.state
                .received_api_keys
                .lock()
                .unwrap()
                .push(options.and_then(|options| options.api_key.clone()));

            let state = self.state.clone();
            let api = self.api.clone();
            let provider = self.provider.clone();
            let model = model.clone();
            let context = context.clone();
            let options = options.cloned();
            let min_token_size = self.min_token_size;
            let max_token_size = self.max_token_size;
            let tokens_per_second = self.tokens_per_second;

            // Dropping the reader cancels the faux stream too (linked
            // with the caller's signal), so an abandoned test/tooling
            // stream stops pacing chunks nobody reads.
            let signal = linked_cancellation(
                Some(writer.cancellation_token()),
                options.as_ref().and_then(|options| options.signal.clone()),
            );

            tokio::spawn(async move {
                if let Some(options) = options.as_ref() {
                    if let Some(on_response) = &options.on_response {
                        on_response(
                            crate::types::ProviderResponse {
                                status: 200,
                                headers: BTreeMap::default(),
                            },
                            &model,
                        );
                    }
                }
                let Some(step) = step else {
                    let mut message = create_error_message(
                        "No more faux responses queued",
                        &api,
                        &provider,
                        &model.id,
                    );
                    message = with_usage_estimate(
                        message,
                        &model,
                        &context,
                        options.as_ref(),
                        &state.prompt_cache,
                    );
                    writer.push(AssistantMessageEvent::Error {
                        reason: ErrorStopReason::Error,
                        error: message.clone(),
                    });
                    writer.end(Some(message));
                    signal.cancel();
                    return;
                };

                let resolved = match step {
                    FauxResponseStep::Message(message) => Ok(message),
                    // The harness pacing delay holds the stream closed
                    // before the first delta: in-flight states (loaders,
                    // spinners) stay visible for the harness's capture
                    // window. The token races the hold, so a turn abort
                    // mid-wait cancels the request like the real transport
                    // (the fetch dies before any event streams).
                    FauxResponseStep::Delayed { message, delay_ms } => {
                        if delay_ms > 0 {
                            let hold =
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms));
                            let cancelled = tokio::select! {
                                () = hold => false,
                                () = signal.cancelled() => true,
                            };
                            if cancelled {
                                // The real providers' abort path: the request
                                // dies mid-flight (ProviderError::Aborted),
                                // the stream settles on the aborted message.
                                let mut partial = message.clone();
                                partial.content = Vec::new();
                                abort_or(&writer, &partial);
                                signal.cancel();
                                return;
                            }
                        }
                        Ok(message)
                    }
                    FauxResponseStep::Factory(factory) => {
                        let call_count = *state.call_count.lock().unwrap();
                        factory(&context, options.as_ref(), call_count, &model)
                    }
                };
                match resolved {
                    Ok(resolved) => {
                        let mut message = clone_message(&resolved, &api, &provider, &model.id);
                        message = with_usage_estimate(
                            message,
                            &model,
                            &context,
                            options.as_ref(),
                            &state.prompt_cache,
                        );
                        stream_with_deltas(
                            &writer,
                            &message,
                            min_token_size,
                            max_token_size,
                            tokens_per_second,
                            Some(&signal),
                        )
                        .await;
                    }
                    Err(error) => {
                        let message = create_error_message(&error, &api, &provider, &model.id);
                        writer.push(AssistantMessageEvent::Error {
                            reason: ErrorStopReason::Error,
                            error: message.clone(),
                        });
                        writer.end(Some(message));
                    }
                }
                signal.cancel();
            });

            reader
        }

        fn stream_simple(
            &self,
            model: &Model,
            context: &Context,
            options: Option<&SimpleStreamOptions>,
        ) -> AssistantMessageEventStream {
            let options = options.map(|simple| simple.base.clone());
            self.stream(model, context, options.as_ref())
        }
    }

    let api = options.api.unwrap_or_else(|| random_id(DEFAULT_API));
    let provider_name = options
        .provider
        .unwrap_or_else(|| DEFAULT_PROVIDER.to_string());
    let source_id = random_id("faux-provider");
    let max = options
        .token_size_max
        .unwrap_or(DEFAULT_MAX_TOKEN_SIZE)
        .max(1);
    let min = options
        .token_size_min
        .unwrap_or(DEFAULT_MIN_TOKEN_SIZE)
        .clamp(1, max);
    let state = Arc::new(FauxSharedState {
        call_count: Mutex::new(0),
        received_api_keys: Mutex::new(Vec::new()),
        pending: Mutex::new(VecDeque::new()),
        prompt_cache: Mutex::new(HashMap::new()),
        ..Default::default()
    });
    let tokens_per_second = options.tokens_per_second;

    let model_definitions = options.models.unwrap_or_else(|| {
        vec![FauxModelDefinition {
            id: DEFAULT_MODEL_ID.to_string(),
            name: Some(DEFAULT_MODEL_NAME.to_string()),
            reasoning: Some(false),
            input: Some(vec![ModelInput::Text, ModelInput::Image]),
            cost: None,
            context_window: Some(128_000),
            max_tokens: Some(16_384),
        }]
    });
    let models: Vec<Model> = model_definitions
        .iter()
        .map(|definition| Model {
            id: definition.id.clone(),
            name: definition
                .name
                .clone()
                .unwrap_or_else(|| definition.id.clone()),
            api: api.clone(),
            provider: provider_name.clone(),
            base_url: DEFAULT_BASE_URL.to_string(),
            reasoning: definition.reasoning.unwrap_or(false),
            thinking_level_map: None,
            input: definition
                .input
                .clone()
                .unwrap_or_else(|| vec![ModelInput::Text, ModelInput::Image]),
            cost: definition.cost.unwrap_or_else(zero_model_cost),
            context_window: definition.context_window.unwrap_or(128_000),
            max_tokens: definition.max_tokens.unwrap_or(16_384),
            featured: None,
            headers: None,
            compat: None,
        })
        .collect();

    let stream_impl = FauxStream {
        api: api.clone(),
        provider: provider_name,
        state: state.clone(),
        min_token_size: min,
        max_token_size: max,
        tokens_per_second,
    };
    register_api_provider(Arc::new(stream_impl), Some(&source_id));

    FauxProviderRegistration {
        api,
        models,
        source_id,
        state,
    }
}
