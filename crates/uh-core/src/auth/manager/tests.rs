//! The `AuthStorage` unit battery: candidate memo + staleness machinery
//! and runtime/stored/environment/fallback precedence (the hermetic
//! `ScriptedEnv` seam against the ambient env). The former OAuth
//! refresh-flow tests were removed with the OAuth credential shape.

use super::*;

/// Fixed environment credential source: hermetic against the ambient
/// process env.
struct ScriptedEnv(HashMap<String, String>);

impl EnvCredentialSource for ScriptedEnv {
    fn key_names(&self, provider: &str) -> Option<Vec<String>> {
        let names = uh_ai::env_api_keys::get_api_key_env_vars(provider)?
            .into_iter()
            .filter(|name| self.0.get(*name).is_some_and(|value| !value.is_empty()))
            .map(str::to_string)
            .collect::<Vec<_>>();
        (!names.is_empty()).then_some(names)
    }

    fn api_key(&self, provider: &str) -> Option<String> {
        let first = self.key_names(provider)?.first()?.clone();
        self.0.get(&first).cloned().filter(|v| !v.is_empty())
    }

    fn ambient_identity_material(&self, provider: &str) -> String {
        format!("{provider}:scripted-ambient")
    }
}

fn storage_with(data: &serde_json::Value) -> AuthStorage {
    storage_with_env(data, ScriptedEnv(HashMap::new()))
}

fn storage_with_env(data: &serde_json::Value, env: ScriptedEnv) -> AuthStorage {
    let data = AuthStorageData(data.as_object().cloned().unwrap_or_default());
    AuthStorage::in_memory_with_env(&data, Arc::new(env))
}

#[test]
fn runtime_override_wins() {
    // Non-prime provider: runtime beats stored; ambient env of the test
    // process cannot interfere (stored outranks env for these).
    let mut auth = storage_with(&serde_json::json!({
        "openai": { "type": "api_key", "key": "stored-key" }
    }));
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("stored-key"));
    auth.set_runtime_api_key("openai", "runtime-key".to_string());
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("runtime-key"));
    auth.remove_runtime_api_key("openai");
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("stored-key"));
}

#[test]
fn stale_marking_skips_source_and_clears() {
    let mut auth = storage_with(&serde_json::json!({
        "custom": { "type": "api_key", "key": "sk-stale" }
    }));
    assert!(auth.mark_auth_stale("custom"));
    // The stored credential is now skipped.
    assert_eq!(auth.get_api_key("custom"), None);
    let status = auth.get_auth_status("custom");
    assert_eq!(status.source, Some(AuthSource::Stale));
    // Explicit clear re-enables it.
    auth.clear_auth_stale("custom");
    assert_eq!(auth.get_api_key("custom").as_deref(), Some("sk-stale"));
}

#[test]
fn candidate_memos_supersede_exactly_when_material_changes() {
    // The memo is keyed by the hashed material itself (TS #2479's
    // `authCandidateMemos`): a changed env value must re-resolve to the
    // new fingerprint, so a stale marking from the old value never gates
    // the new one, and the same value keeps serving the same
    // resolution.
    let mut auth = storage_with_env(
        &serde_json::json!({}),
        ScriptedEnv(HashMap::from([(
            "OPENAI_API_KEY".to_string(),
            "sk-one".to_string(),
        )])),
    );
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("sk-one"));
    assert!(auth.mark_auth_stale("openai"));
    assert_eq!(
        auth.get_api_key("openai"),
        None,
        "the marked value is gated"
    );
    // A changed value changes the memo key: the rebuilt candidate's
    // value fingerprint differs from the stale token's, so the new
    // value resolves.
    auth.env_credentials = Arc::new(ScriptedEnv(HashMap::from([(
        "OPENAI_API_KEY".to_string(),
        "sk-two".to_string(),
    )])));
    assert_eq!(
        auth.get_api_key("openai").as_deref(),
        Some("sk-two"),
        "the memo must not serve the superseded candidate"
    );
    // The marked material's candidate re-serves when its value returns.
    auth.env_credentials = Arc::new(ScriptedEnv(HashMap::from([(
        "OPENAI_API_KEY".to_string(),
        "sk-one".to_string(),
    )])));
    assert_eq!(auth.get_api_key("openai"), None);
    auth.clear_auth_stale("openai");
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("sk-one"));
    // The stored arm: replacing the credential changes the hashed
    // material, so a stale marking of the old key never gates the new
    // one.
    let mut auth = storage_with(&serde_json::json!({
        "openai": { "type": "api_key", "key": "sk-old" }
    }));
    assert!(auth.mark_auth_stale("openai"));
    auth.set(
        "openai",
        AuthCredential::ApiKey {
            key: "sk-new".into(),
        },
    );
    assert!(
        auth.has_auth("openai"),
        "the replaced credential is not the stale-marked material"
    );
}

#[test]
fn set_and_remove_credentials() {
    let mut auth = storage_with(&serde_json::json!({}));
    auth.set(
        "openai",
        AuthCredential::ApiKey {
            key: "sk-ant".into(),
        },
    );
    assert!(auth.has("openai"));
    assert!(auth.has_auth("openai"));
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("sk-ant"));
    auth.logout("openai");
    assert!(!auth.has("openai"));
    assert_eq!(auth.get_api_key("openai"), None);
}

#[test]
fn command_keys_resolve() {
    let mut auth = storage_with(&serde_json::json!({
        "openai": { "type": "api_key", "key": "!echo cmd-key" }
    }));
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("cmd-key"));
}

#[test]
fn fallback_resolver_last_resort() {
    let mut auth = storage_with(&serde_json::json!({}));
    auth.set_fallback_resolver(Arc::new(|provider| {
        (provider == "custom").then(|| "fb-key".to_string())
    }));
    assert_eq!(auth.get_api_key("custom").as_deref(), Some("fb-key"));
}
