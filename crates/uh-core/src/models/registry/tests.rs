//! The model-registry unit battery: the in-memory catalog, the auth
//! filters, and the provider headers.
use super::*;
use crate::auth::manager::AuthStorage;
use crate::auth::types::AuthStorageData;

fn empty_auth() -> AuthStorage {
    AuthStorage::in_memory(&AuthStorageData::default())
}

fn model(id: &str, provider: &str) -> Model {
    serde_json::from_value(serde_json::json!({
        "id": id, "name": id, "api": "openai-completions", "provider": provider,
        "baseUrl": "https://example.com", "reasoning": false, "input": ["text"],
        "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0 },
        "contextWindow": 1000, "maxTokens": 100
    }))
    .unwrap()
}

#[test]
fn available_filters_by_configured_auth() {
    // Configured auth comes from models.toml only: the in-memory auth
    // snapshot carries no key, so the anthropic model below authorizes
    // through its provider `api_key` literal alone.
    let dir = tempfile::tempdir().unwrap();
    let models_path = dir.path().join("models.toml");
    std::fs::write(
        &models_path,
        r#"
        [providers.anthropic]
        base_url = "https://example.com"
        api_key = "sk-ant"
        api = "openai-completions"
        [[providers.anthropic.models]]
        id = "m"
        "#,
    )
    .unwrap();
    let registry = ModelRegistry::create(empty_auth(), &models_path);
    assert!(registry.get_error().is_none());
    // A models.toml api_key authorizes the provider.
    assert!(registry.has_configured_auth(&model("m", "anthropic")));
    // An unconfigured provider (no models.toml key) is auth-gated out.
    assert!(!registry.has_configured_auth(&model("m", "zz-no-provider")));
    // Available is a subset of all.
    let all = registry.get_all();
    let available = registry.get_available();
    assert!(available.iter().all(|available_model| {
        all.iter().any(|model| {
            model.id == available_model.id && model.provider == available_model.provider
        })
    }));
}

#[test]
fn snapshot_credentials_do_not_authorize_or_resolve() {
    // The deleted store's priority is gone: even an in-memory snapshot
    // carrying a credential neither authorizes the provider nor
    // supplies the request key. Only models.toml literals do.
    let data = AuthStorageData(
        serde_json::json!({
            "anthropic": { "type": "api_key", "key": "sk-snapshot" }
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    );
    let mut registry = ModelRegistry::in_memory(AuthStorage::in_memory(&data));
    assert!(!registry.has_configured_auth(&model("m", "anthropic")));
    let result = registry.get_api_key_and_headers(&model("m", "anthropic"), None);
    assert!(result.ok);
    assert_eq!(result.api_key, None);
}

#[test]
fn models_toml_custom_models_and_auth_header() {
    let dir = tempfile::tempdir().unwrap();
    let models_path = dir.path().join("models.toml");
    std::fs::write(
        &models_path,
        r#"
        [providers.custom]
        base_url = "https://custom.example"
        api_key = "custom-key"
        api = "openai-completions"
        auth_header = true
        [[providers.custom.models]]
        id = "my-model"
        "#,
    )
    .unwrap();
    let mut registry = ModelRegistry::create(empty_auth(), &models_path);
    assert!(registry.get_error().is_none());
    let custom = registry
        .get_all()
        .iter()
        .find(|m| m.provider == "custom" && m.id == "my-model")
        .expect("custom model merged")
        .clone();
    assert_eq!(custom.base_url, "https://custom.example");
    // models.toml api_key makes the provider available.
    assert!(registry.get_available().iter().any(|m| m.id == "my-model"));
    let auth_result = registry.get_api_key_and_headers(&custom, None);
    assert!(auth_result.ok);
    assert_eq!(auth_result.api_key.as_deref(), Some("custom-key"));
    assert_eq!(
        auth_result.headers.as_ref().unwrap().get("Authorization"),
        Some(&"Bearer custom-key".to_string())
    );
}

#[test]
fn header_precedence_model_over_provider() {
    let dir = tempfile::tempdir().unwrap();
    let models_path = dir.path().join("models.toml");
    std::fs::write(
        &models_path,
        r#"
        [providers.anthropic]
        base_url = "https://example.com"
        api_key = "sk-ant"
        api = "openai-completions"
        [[providers.anthropic.models]]
        id = "m"
        "#,
    )
    .unwrap();
    let mut registry = ModelRegistry::create(empty_auth(), &models_path);
    let mut m = model("m", "anthropic");
    m.headers = Some(BTreeMap::from([(
        "X-Model".to_string(),
        "model".to_string(),
    )]));
    let result = registry.get_api_key_and_headers(&m, None);
    assert_eq!(result.api_key.as_deref(), Some("sk-ant"));
    assert_eq!(
        result.headers.as_ref().unwrap().get("X-Model").unwrap(),
        "model"
    );
    // Request headers win over everything.
    let request = BTreeMap::from([("X-Model".to_string(), "request".to_string())]);
    let result = registry.get_api_key_and_headers(&m, Some(&request));
    assert_eq!(
        result.headers.as_ref().unwrap().get("X-Model").unwrap(),
        "request"
    );
}
