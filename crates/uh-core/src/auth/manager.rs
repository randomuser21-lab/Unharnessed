//! `AuthStorage`: credential resolution with runtime overrides, environment
//! keys, stored credentials, fallback resolvers, and stale-marking. Port of
//! the `AuthStorage` class.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use super::resolve_config_value::{resolve_config_value, resolve_config_value_uncached};
use super::storage::{parse_storage_data, AuthStorageBackend};
use super::types::{AuthCredential, AuthSource, AuthSourceToken, AuthStorageData, ProviderId};

// The inline unit battery lives in the child module at the same tree
// position (auth::manager::tests); its use-super glob keeps resolving
// through the facade bindings and re-exports (the manager stage-1
// precedent, #3039).
#[cfg(test)]
mod tests;

// The API-key lookup arm (get_api_key_with_source_token, get_api_key)
// lives in the child module at the same tree position
// (auth::manager::lookup) as its own impl AuthStorage block - inherent
// impls split freely; the pub methods stay on the facade-resident type
// (external callers resolve through the type); the child's bare calls
// into the facade's candidate/staleness machinery resolve through the
// use-super glob (the descendant visibility rule). The former OAuth
// refresh arm was removed with the OAuth credential shape.
mod lookup;

mod candidates;
mod constructors;
mod queries;

pub(super) fn fingerprint(source: AuthSource, material: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(format!("{source:?}"));
    hasher.update([0]);
    hasher.update(material.as_bytes());
    format!("{source:?}:{}", hex(&hasher.finalize()))
}

pub(super) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut output, b| {
        let _ = write!(output, "{b:02x}");
        output
    })
}

/// Stale markings are process-shared per auth document: production surfaces
/// rebuild their registry (and `AuthStorage`) on each lookup, so an instance-
/// local marking would never reach the next resolution. The fingerprinted
/// token keeps the marking tied to one credential value — a rotated token is
/// a different candidate and resolves without an explicit clear.
type SharedStaleSources =
    std::sync::Mutex<HashMap<(Option<PathBuf>, ProviderId), Vec<AuthSourceToken>>>;

pub(super) fn shared_stale_sources() -> &'static SharedStaleSources {
    static SHARED: std::sync::OnceLock<SharedStaleSources> = std::sync::OnceLock::new();
    SHARED.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub(super) fn shared_stale(provider: &ProviderId, namespace: &std::path::Path) -> Vec<AuthSourceToken> {
    shared_stale_sources()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(Some(namespace.to_path_buf()), provider.clone()))
        .cloned()
        .unwrap_or_default()
}

/// One candidate credential source.
#[derive(Clone)]
struct AuthSourceCandidate {
    source: AuthSource,
    configured: bool,
    label: Option<String>,
    identity_fingerprint: String,
    value_fingerprint: Option<String>,
    /// Deferred value material (commands that must run at read time).
    resolve_value_fingerprint: Option<ValueFingerprintResolver>,
}

impl AuthSourceCandidate {
    fn resolved_value_fingerprint(&self) -> Option<String> {
        self.value_fingerprint
            .clone()
            .or_else(|| self.resolve_value_fingerprint.as_ref().and_then(|f| f()))
    }
}

/// The result of an API-key lookup.
#[derive(Debug, Default, Clone)]
pub struct AuthApiKeyResult {
    pub api_key: Option<String>,
    pub source_token: Option<AuthSourceToken>,
    pub credential_type: Option<&'static str>,
}

// (The former OAuthIntegration seam was removed with the OAuth
// credential shape: API keys need no refresh integration.)

/// Environment credential source: the seam through which auth resolution
/// reads ambient credentials (provider API-key variables and
/// multi-variable ambient identity material such as AWS profiles). The production implementation reads the real process
/// environment via the shared env-var table in `uh-ai`; tests inject a fixed
/// mapping so resolution order is deterministic and hermetic against
/// ambient variables and parallel-test env mutation.
pub(crate) trait EnvCredentialSource: Send + Sync {
    /// Env var names (priority order) currently set to non-empty values that
    /// would supply the provider's API key, if any.
    fn key_names(&self, provider: &str) -> Option<Vec<String>>;
    /// The provider's API key from the environment, if any.
    fn api_key(&self, provider: &str) -> Option<String>;
    /// Identity material for ambient multi-variable credential sources
    /// (AWS profiles, container credentials, Google ADC projects).
    fn ambient_identity_material(&self, provider: &str) -> String;
}

/// Process-environment credential source (production).
struct ProcessEnvCredentials;

/// No-op environment credential source: no ambient variable can supply a
/// provider key. The hermetic seam behind
/// [`AuthStorage::in_memory_without_env`].
struct NoEnvCredentials;

impl EnvCredentialSource for NoEnvCredentials {
    fn key_names(&self, _provider: &str) -> Option<Vec<String>> {
        None
    }

    fn api_key(&self, _provider: &str) -> Option<String> {
        None
    }

    fn ambient_identity_material(&self, provider: &str) -> String {
        provider.to_string()
    }
}

impl EnvCredentialSource for ProcessEnvCredentials {
    fn key_names(&self, provider: &str) -> Option<Vec<String>> {
        uh_ai::env_api_keys::find_env_keys(provider)
    }

    fn api_key(&self, provider: &str) -> Option<String> {
        uh_ai::env_api_keys::get_env_api_key(provider)
    }

    fn ambient_identity_material(&self, provider: &str) -> String {
        let env = |name: &str| std::env::var(name).unwrap_or_default();
        match provider {
            "amazon-bedrock" => {
                if !env("AWS_PROFILE").is_empty() {
                    return format!("amazon-bedrock:profile:{}", env("AWS_PROFILE"));
                }
                if !env("AWS_ACCESS_KEY_ID").is_empty() {
                    return format!(
                        "amazon-bedrock:access-key:{}:{}:{}",
                        env("AWS_ACCESS_KEY_ID"),
                        env("AWS_SECRET_ACCESS_KEY"),
                        env("AWS_SESSION_TOKEN")
                    );
                }
                if !env("AWS_BEARER_TOKEN_BEDROCK").is_empty() {
                    return format!("amazon-bedrock:bearer:{}", env("AWS_BEARER_TOKEN_BEDROCK"));
                }
                for (name, prefix) in [
                    ("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI", "ecs-relative"),
                    ("AWS_CONTAINER_CREDENTIALS_FULL_URI", "ecs-full"),
                    ("AWS_WEB_IDENTITY_TOKEN_FILE", "web-identity"),
                ] {
                    if !env(name).is_empty() {
                        return format!("amazon-bedrock:{prefix}:{}", env(name));
                    }
                }
                provider.to_string()
            }
            "google-vertex" => format!(
                "google-vertex:{}:{}:{}",
                if env("GOOGLE_CLOUD_PROJECT").is_empty() {
                    env("GCLOUD_PROJECT")
                } else {
                    env("GOOGLE_CLOUD_PROJECT")
                },
                env("GOOGLE_CLOUD_LOCATION"),
                if env("GOOGLE_APPLICATION_CREDENTIALS").is_empty() {
                    "application-default".to_string()
                } else {
                    env("GOOGLE_APPLICATION_CREDENTIALS")
                }
            ),
            other => other.to_string(),
        }
    }
}

/// Fallback key resolver (custom provider configs).
pub type FallbackResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Deferred value-fingerprint resolver (command keys).
type ValueFingerprintResolver = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct AuthStorage {
    storage: Arc<dyn AuthStorageBackend>,
    env_credentials: Arc<dyn EnvCredentialSource>,
    data: AuthStorageData,
    runtime_overrides: HashMap<ProviderId, String>,
    /// The auth document this storage serves, when one exists. Key for the
    /// process-shared stale markings; `None` for in-memory/test storages.
    stale_namespace: Option<PathBuf>,
    stale_auth_sources: HashMap<ProviderId, Vec<AuthSourceToken>>,
    fallback_resolver: Option<FallbackResolver>,
    load_error: Option<String>,
    errors: Vec<String>,
    /// Memoized auth-source candidates (TS #2479's `authCandidateMemos`),
    /// keyed by `source:provider`, superseded exactly when the candidate's
    /// hashed material changes. Reuse skips only the SHA-256 work: the
    /// material itself (env reads, stored-value resolution, the fallback
    /// resolver) is recomputed on every call, and stale checks run against
    /// the memoized candidate — candidates are immutable.
    candidate_memos: std::sync::Mutex<HashMap<String, (String, AuthSourceCandidate)>>,  // key is "source:provider"
}
