// --- print-mode session wiring ---

/// The arm records the routed target it writes, so the settle
/// restores the captured session target only while the slot still
/// holds the route; a mid-run `/model` switch rewrote the slot with
/// the new session target, and the settle must leave it (the
/// regression this pins: the arm once skipped the `armed_to` write,
/// so the settle's still-routed guard always passed and dragged the
/// slot back to the pre-route session target).
#[test]
fn headless_image_router_settle_preserves_a_mid_run_model_switch() {
    fn fixture_model(id: &str) -> uh_types::ai::Model {
        uh_types::ai::Model {
            id: id.to_string(),
            name: id.to_string(),
            api: "openai-completions".to_string(),
            provider: "openai".to_string(),
            base_url: "https://x".to_string(),
            reasoning: true,
            thinking_level_map: None,
            input: vec![
                uh_types::ai::ModelInput::Text,
                uh_types::ai::ModelInput::Image,
            ],
            cost: uh_types::ai::ModelCost {
                input: 1.0.into(),
                output: 2.0.into(),
                cache_read: 0.0.into(),
                cache_write: 0.0.into(),
            },
            context_window: 200_000,
            max_tokens: 8192,
            featured: None,
            headers: None,
            compat: None,
        }
    }
    fn target(
        model: uh_types::ai::Model,
    ) -> uh_core::session_engine::provider_adapter::ProviderTarget {
        uh_core::session_engine::provider_adapter::ProviderTarget {
            api_key: None,
            headers: None,
            model,
            service_tier: None,
        }
    }
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    // An armed route carries credentials: the arm refuses one it cannot
    // authenticate, so the fixture declares both models on a signed provider.
    std::fs::write(
        agent_dir.join("models.toml"),
        r#"
[providers.openai]
base_url = "https://x/v1"
api = "openai-completions"
api_key = "test-key"
models = [{ id = "session-model" }, { id = "image-model" }]
"#,
    )
    .unwrap();
    let session_model = fixture_model("session-model");
    let provider_target =
        std::sync::Arc::new(std::sync::RwLock::new(Some(target(session_model.clone()))));
    let armed_target: std::sync::Arc<
        parking_lot::Mutex<Option<uh_core::session_engine::provider_adapter::ProviderTarget>>,
    > = std::sync::Arc::new(parking_lot::Mutex::new(None));
    let settings = std::sync::Arc::new(uh_core::settings::SettingsManager::create(
        home.path(),
        &agent_dir,
    ));
    let router = crate::print_image_route::headless_image_model_router(
        &provider_target,
        std::sync::Arc::clone(&armed_target),
        settings,
        agent_dir,
        session_model,
    );
    let expected_route = uh_core::models::ResolvedImageModel {
        model: fixture_model("image-model"),
        thinking_level: uh_types::ai::ModelThinkingLevel::High,
        service_tier: None,
    };
    // Arm: the slot now serves the routed image model.
    (router.swap_target)(Some(&expected_route));
    assert_eq!(
        provider_target.read().unwrap().as_ref().unwrap().model.id,
        "image-model"
    );
    // A mid-run `/model` switch rewrites the live slot with the new
    // session target while the route is still armed.
    let switched_to = target(fixture_model("switched-model"));
    *provider_target.write().unwrap() = Some(switched_to);
    // Settle: the switch wins; the settle must not drag the slot back
    // to the pre-route session target.
    (router.swap_target)(None);
    assert_eq!(
        provider_target.read().unwrap().as_ref().unwrap().model.id,
        "switched-model"
    );
    // The next episode captures the live slot at ITS first arm, so its
    // baseline is the post-switch session model: the plain arm ->
    // serve -> settle contract restores that baseline (the
    // capture-at-arm, restore-at-settle pair).
    (router.swap_target)(Some(&expected_route));
    (router.swap_target)(None);
    assert_eq!(
        provider_target.read().unwrap().as_ref().unwrap().model.id,
        "switched-model"
    );
}

/// A missing provider target must surface as a stream error, not a panic.
#[tokio::test]
async fn route_stream_without_provider_target_errors_instead_of_panicking() {
    let slot: crate::print_runtime::ProviderTargetSlot =
        std::sync::Arc::new(std::sync::RwLock::new(None));
    let armed = std::sync::Arc::new(parking_lot::Mutex::new(None));
    let stream_fn = super::engine::route_authoritative_stream_fn(slot, armed);
    let result = stream_fn(
        uh_agent::types::Model::unknown(),
        uh_agent::stream::LlmContext::default(),
        uh_agent::stream::StreamRequestOptions::default(),
    )
    .await;
    let Err(error) = result else {
        panic!("a missing provider target must be a stream error");
    };
    assert!(error.to_string().contains("provider target"), "{error}");
}
