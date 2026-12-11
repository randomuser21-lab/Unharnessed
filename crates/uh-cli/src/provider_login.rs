//! The composition root's provider auth flows behind the TUI's `/login`
//! and `/logout` (TS `ProviderAuthFlows`): the provider catalog rows with
//! their auth status and the API-key store. Subscription/OAuth logins,
//! the Prime Inference flows, the MCP OAuth device flow and the
//! web-search credential slot were removed: only OpenAI-compatible API
//! keys remain.

use std::path::{Path, PathBuf};

use crate::provider_auth::{
    AuthFlow, AuthStatusIndicator, AuthStatusStyle, AuthType, ProviderAuthCommands,
    ProviderAuthFuture, ProviderAuthOutcome, ProviderRow, ProviderRowsFuture,
};
use uh_core::auth::{AuthCredential, AuthSource, AuthStatus};
use uh_core::models::ModelRegistry;

/// TS `BUILT_IN_PROVIDER_DISPLAY_NAMES` (provider id -> display name):
/// a known display name marks an API-key login provider.
const BUILT_IN_PROVIDER_DISPLAY_NAMES: &[(&str, &str)] = &[
    ("cerebras", "Cerebras"),
    ("cloudflare-ai-gateway", "Cloudflare AI Gateway"),
    ("deepseek", "DeepSeek"),
    ("fireworks", "Fireworks"),
    ("groq", "Groq"),
    ("huggingface", "Hugging Face"),
    ("minimax", "MiniMax"),
    ("moonshot", "Moonshot AI"),
    ("opencode", "OpenCode Zen"),
    ("openai", "OpenAI"),
    ("openai-compatible", "OpenAI-Compatible"),
    ("ovh-proxy", "OVH Proxy"),
    ("together", "Together"),
    ("vercel-ai-gateway", "Vercel AI Gateway"),
    ("xai", "xAI (Grok)"),
    ("zai", "ZAI"),
];

/// The display name of a provider id (the TS map, else the id itself).
fn display_name(provider_id: &str) -> String {
    BUILT_IN_PROVIDER_DISPLAY_NAMES
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map_or_else(|| provider_id.to_string(), |(_, name)| name.to_string())
}

/// TS `isApiKeyLoginProvider`: the display-name map, or a provider the
/// built-in model provider set does not know (custom models.json entries).
fn is_api_key_login_provider(
    provider_id: &str,
    built_in_provider_ids: &std::collections::HashSet<String>,
) -> bool {
    if BUILT_IN_PROVIDER_DISPLAY_NAMES
        .iter()
        .any(|(id, _)| *id == provider_id)
    {
        return true;
    }
    !built_in_provider_ids.contains(provider_id)
}

/// The provider's status indicator (TS `formatStatusIndicator` +
/// `formatApiKeyStatusIndicator`): the stored credential's match, the env
/// key, or the unconfigured hidden meta.
fn status_indicator(
    credential: Option<&AuthCredential>,
    status: &AuthStatus,
    auth_type: AuthType,
) -> Option<AuthStatusIndicator> {
    // A stale credential shows its warning label.
    if status.source == Some(AuthSource::Stale) {
        return Some(AuthStatusIndicator {
            style: AuthStatusStyle::Warning,
            label: status
                .label
                .clone()
                .unwrap_or_else(|| "expired".to_string()),
        });
    }
    // A non-stored source: env keys and config mark api-key providers
    // configured; OAuth rows stay "unconfigured".
    if let Some(source) = status.source {
        if source != AuthSource::Stored {
            return match auth_type {
                AuthType::ApiKey => Some(AuthStatusIndicator {
                    style: AuthStatusStyle::Success,
                    label: api_key_source_label(source, status.label.as_deref()),
                }),
                AuthType::Oauth => Some(AuthStatusIndicator {
                    style: AuthStatusStyle::Muted,
                    label: "unconfigured".to_string(),
                }),
            };
        }
    }
    if credential.is_some() {
        // The only stored credential shape left is an API key.
        return Some(if auth_type == AuthType::ApiKey {
            AuthStatusIndicator {
                style: AuthStatusStyle::Success,
                label: "configured".to_string(),
            }
        } else {
            AuthStatusIndicator {
                style: AuthStatusStyle::Warning,
                label: "API key configured".to_string(),
            }
        });
    }
    if auth_type != AuthType::ApiKey {
        return Some(AuthStatusIndicator {
            style: AuthStatusStyle::Muted,
            label: "unconfigured".to_string(),
        });
    }
    // An unconfigured api-key row hides its meta (TS inline rule).
    None
}

/// TS `formatApiKeyStatusIndicator`.
fn api_key_source_label(source: AuthSource, label: Option<&str>) -> String {
    match source {
        AuthSource::Environment => {
            format!("env: {}", label.unwrap_or("API key"))
        }
        AuthSource::Runtime => "runtime API key".to_string(),
        AuthSource::Fallback => "custom API key".to_string(),
        AuthSource::Stored | AuthSource::Stale => "unconfigured".to_string(),
    }
}

/// The provider auth surface against one daemon's shared directories.
#[derive(Clone)]
pub struct ProviderAuth {
    cwd: PathBuf,
    agent_dir: PathBuf,
}

impl ProviderAuth {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        ProviderAuth {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
        }
    }

    fn auth_storage(&self) -> uh_core::auth::AuthStorage {
        uh_core::auth::AuthStorage::create(&self.agent_dir)
    }

    /// The stored credential + auth status of one provider id.
    fn credential_status(&self, provider_id: &str) -> (Option<AuthCredential>, AuthStatus) {
        let auth = self.auth_storage();
        let credential = auth.get_all().credential(provider_id);
        let status = auth.get_auth_status(provider_id);
        (credential, status)
    }
}

impl ProviderAuthCommands for ProviderAuth {
    /// TS `getLoginProviderOptions`: the API-key model providers,
    /// configured first then by name. (The former service rows — MCP
    /// OAuth integrations and the web-search credential — were removed:
    /// MCP OAuth removed, no web-search credential slot remains.)
    fn login_options(&self) -> ProviderRowsFuture {
        let provider = self.clone();
        Box::pin(async move {
            // The row build locks the auth store and the MCP manager
            // (blocking mutexes); keep them off the async workers.
            match tokio::task::spawn_blocking(move || provider.login_rows_blocking()).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::error!(
                        target: "harness.cli",
                        event = "provider_login",
                        error = %error,
                        "login options task failed"
                    );
                    Vec::new()
                }
            }
        })
    }

    /// TS `getLogoutProviderOptions`: one row per stored credential,
    /// sorted by name.
    fn logout_options(&self) -> ProviderRowsFuture {
        let provider = self.clone();
        Box::pin(async move {
            // The stored-credential list locks the auth store; keep it
            // off the async workers.
            match tokio::task::spawn_blocking(move || provider.logout_rows_blocking()).await {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::error!(
                        target: "harness.cli",
                        event = "provider_login",
                        error = %error,
                        "logout options task failed"
                    );
                    Vec::new()
                }
            }
        })
    }

    /// TS `loginProvider`: the API-key store for prompted keys.
    /// Panel-driven logins route through [`ProviderAuth::login_on_panel`]
    /// (none remain: MCP OAuth was removed).
    fn login(&self, provider: &ProviderRow, api_key: Option<&str>) -> ProviderAuthFuture {
        let provider_row = provider.clone();
        let agent_dir = self.agent_dir.clone();
        let api_key = api_key.map(str::to_string);
        Box::pin(async move {
            // The auth-store writes and the MCP manager locks stay off
            // the async workers.
            match tokio::task::spawn_blocking(move || login_blocking(&provider_row, &agent_dir, api_key)).await {
                Ok(outcome) => outcome,
                Err(error) => ProviderAuthOutcome::Error(format!("login task failed: {error}")),
            }
        })
    }

    /// TS `loginProvider` for panel-driven flows. No panel flow remains
    /// (MCP OAuth removed): every row answers the silent cancel in
    /// `login_blocking_on_panel`; API-key rows use `login`.
    fn login_on_panel(
        &self,
        provider: &ProviderRow,
        panel: crate::auth_panel::AuthPanelHandle,
    ) -> ProviderAuthFuture {
        let provider_row = provider.clone();
        let cwd = self.cwd.clone();
        let agent_dir = self.agent_dir.clone();
        Box::pin(async move {
            // The auth-store writes, the MCP manager locks, and the
            // panel round-trips stay off the async workers (a prompt's
            // answer arrives from the TUI loop's thread).
            match tokio::task::spawn_blocking(move || {
                login_blocking_on_panel(&provider_row, cwd, agent_dir, panel)
            }).await {
                Ok(outcome) => outcome,
                Err(error) => ProviderAuthOutcome::Error(format!("login task failed: {error}")),
            }
        })
    }

    /// TS `runLogout`'s removal: the message matches the credential's
    /// type; a missing credential is a no-op notice.
    fn logout(&self, provider: &ProviderRow) -> ProviderAuthFuture {
        let provider_row = provider.clone();
        let agent_dir = self.agent_dir.clone();
        Box::pin(async move {
            match tokio::task::spawn_blocking(move || logout_blocking(&provider_row, &agent_dir)).await {
                Ok(outcome) => outcome,
                Err(error) => ProviderAuthOutcome::Error(format!("logout task failed: {error}")),
            }
        })
    }
}

impl ProviderAuth {
    /// The login row build (blocking: the auth store and MCP manager
    /// locks must stay off the async workers). `/login` is providers
    /// only: the former service rows (MCP OAuth integrations, the
    /// web-search credential) were removed with those credential kinds.
    fn login_rows_blocking(self) -> Vec<ProviderRow> {
        let provider = self;
        let mut rows: Vec<ProviderRow> = Vec::new();

        // The API-key model providers (TS `isApiKeyLoginProvider` over
        // the registry's provider set).
        let registry = ModelRegistry::create(
            provider.auth_storage(),
            provider.agent_dir.join("models.json"),
        );
        // Surface any models.json load error the way `list_models` does:
        // a malformed file yields a warning but does not crash the UI.
        if let Some(error) = registry.get_error() {
            tracing::error!(
                target: "harness.cli",
                event = "provider_login",
                error = %error,
                "models.json load error"
            );
            eprintln!("Warning: errors loading models.json:
{error}");
        }
        // No built-in providers remain: every provider comes from the
        // user's models.json (registry.get_all), so the login rows list
        // only custom providers.
        let built_in_provider_ids: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut providers: Vec<String> = registry
            .get_all()
            .iter()
            .map(|model| model.provider.clone())
            .collect();
        providers.sort();
        providers.dedup();
        for provider_id in providers {
            if !is_api_key_login_provider(&provider_id, &built_in_provider_ids) {
                continue;
            }
            let (credential, status) = provider.credential_status(&provider_id);
            rows.push(ProviderRow {
                status: status_indicator(credential.as_ref(), &status, AuthType::ApiKey),
                id: provider_id.clone(),
                name: display_name(&provider_id),
                auth_type: AuthType::ApiKey,
                flow: AuthFlow::ApiKeyPrompt,
                configured: status.configured,
                available: true,
            });
        }

        // Configured first, then by name.
        rows.sort_by(|a, b| {
            let configured = |row: &ProviderRow| {
                matches!(
                    row.status.as_ref().map(|status| status.style),
                    Some(AuthStatusStyle::Success)
                )
            };
            configured(b).cmp(&configured(a)).then(a.name.cmp(&b.name))
        });
        rows
    }

    /// The logout row build (blocking: the auth store lock stays off the
    /// async workers).
    fn logout_rows_blocking(self) -> Vec<ProviderRow> {
        let auth = self.auth_storage();
        let mut rows: Vec<ProviderRow> = Vec::new();
        for provider_id in auth.list() {
            let Some(credential) = auth.get_all().credential(&provider_id) else {
                continue;
            };
            let _ = credential;
            let auth_type = AuthType::ApiKey;
            let name = display_name(&provider_id);
            rows.push(ProviderRow {
                id: provider_id,
                name,
                auth_type,
                status: Some(AuthStatusIndicator {
                    style: AuthStatusStyle::Success,
                    label: "configured".to_string(),
                }),
                flow: AuthFlow::TerminalFlow,
                // The stored-credential rows exist because the credential
                // is there (TS `getProviderAuthStatus(id).configured`);
                // credential removal always runs (an unavailable row's
                // login never existed; its logout still removes the
                // stored credential).
                configured: true,
                available: true,
            });
        }
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }
}

/// The login flow body (blocking: the auth store stays off the async
/// workers). This body serves the prompted-key store; a non-API-key row
/// reaching it answers the silent cancel.
fn login_blocking(
    provider_row: &ProviderRow,
    agent_dir: &Path,
    api_key: Option<String>,
) -> ProviderAuthOutcome {
    tracing::info!(
        target: "harness.cli",
        event = "provider_login",
        provider = provider_row.id,
    );
    if provider_row.auth_type == AuthType::Oauth {
        // No OAuth rows are produced anymore (the credential shape was
        // removed); one reaching this body answers the silent cancel
        // instead of an after-selection error wall.
        return ProviderAuthOutcome::Cancelled;
    }
    let Some(api_key) = api_key.filter(|key| !key.is_empty()) else {
        tracing::error!(
            target: "harness.cli",
            event = "auth_error",
            provider = provider_row.id,
            error = "API key cannot be empty",
        );
        return ProviderAuthOutcome::Error(format!(
            "Failed to save API key for {}: API key cannot be empty.",
            provider_row.name
        ));
    };
    let mut auth = uh_core::auth::AuthStorage::create(agent_dir);
    auth.set(&provider_row.id, AuthCredential::ApiKey { key: api_key });
    if let Some(error) = auth.drain_errors().pop() {
        tracing::error!(
            target: "harness.cli",
            event = "auth_error",
            provider = provider_row.id,
            error = %error,
        );
        return ProviderAuthOutcome::Error(format!("could not save the API key: {error}"));
    }
    tracing::info!(
        target: "harness.cli",
        event = "provider_login",
        provider = provider_row.id,
        outcome = "saved",
    );
    ProviderAuthOutcome::Status(format!(
        "Saved API key for {}. Credentials saved to {}",
        provider_row.name,
        agent_dir.join("auth.json").display()
    ))
}

/// The panel-login body: no panel-driven flow remains (MCP OAuth was
/// removed with `mcp_login`), so every row answering here is the silent
/// cancel. Kept as the `login_on_panel` trait arm's body.
fn login_blocking_on_panel(
    _provider_row: &ProviderRow,
    _cwd: PathBuf,
    _agent_dir: PathBuf,
    _panel: crate::auth_panel::AuthPanelHandle,
) -> ProviderAuthOutcome {
    ProviderAuthOutcome::Cancelled
}

/// The logout body (blocking: the auth store lock stays off the async
/// workers).
fn logout_blocking(provider_row: &ProviderRow, agent_dir: &Path) -> ProviderAuthOutcome {
    let mut auth = uh_core::auth::AuthStorage::create(agent_dir);
    if auth.get_all().get(&provider_row.id).is_none() {
        return ProviderAuthOutcome::Status(format!("{} is not configured.", provider_row.name));
    }
    auth.logout(&provider_row.id);
    if let Some(error) = auth.drain_errors().pop() {
        return ProviderAuthOutcome::Error(format!("Logout failed: {error}"));
    }
    match provider_row.auth_type {
        AuthType::Oauth => ProviderAuthOutcome::Status(format!(
            "Logged out of {}",
            provider_row.name
        )),
        AuthType::ApiKey => ProviderAuthOutcome::Status(format!(
            "Removed stored API key for {}. Environment variables and models.json config are unchanged.",
            provider_row.name
        )),
    }
}

#[cfg(test)]
mod tests;
