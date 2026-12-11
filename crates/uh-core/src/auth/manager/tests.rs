//! The `AuthStorage` unit battery: candidate memo + staleness machinery
//! and runtime/stored/fallback precedence. Environment-key tests were
//! removed with the env credential source; the former OAuth
//! refresh-flow tests were removed with the OAuth credential shape.

use super::*;

fn storage_with(data: &serde_json::Value) -> AuthStorage {
    let data = AuthStorageData(data.as_object().cloned().unwrap_or_default());
    AuthStorage::in_memory(&data)
}

#[test]
fn runtime_override_wins() {
    // Runtime beats stored.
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
    // `authCandidateMemos`): a changed stored value must re-resolve to
    // the new fingerprint, so a stale marking from the old value never
    // gates the new one, and the same value keeps serving the same
    // resolution. (The env-driven arm of this test was removed with
    // the env credential source.)
    let mut auth = storage_with(&serde_json::json!({
        "openai": { "type": "api_key", "key": "sk-one" }
    }));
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
    auth.set(
        "openai",
        AuthCredential::ApiKey {
            key: "sk-two".into(),
        },
    );
    assert_eq!(
        auth.get_api_key("openai").as_deref(),
        Some("sk-two"),
        "the memo must not serve the superseded candidate"
    );
    assert!(auth.has_auth("openai"));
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
fn bang_prefixed_keys_are_literals_now() {
    // `!command` execution was deleted with the config-value resolver:
    // a bang-prefixed stored key comes back byte-for-byte, never run.
    let mut auth = storage_with(&serde_json::json!({
        "openai": { "type": "api_key", "key": "!echo cmd-key" }
    }));
    assert_eq!(auth.get_api_key("openai").as_deref(), Some("!echo cmd-key"));
}

#[test]
fn fallback_resolver_last_resort() {
    let mut auth = storage_with(&serde_json::json!({}));
    auth.set_fallback_resolver(Arc::new(|provider| {
        (provider == "custom").then(|| "fb-key".to_string())
    }));
    assert_eq!(auth.get_api_key("custom").as_deref(), Some("fb-key"));
}
