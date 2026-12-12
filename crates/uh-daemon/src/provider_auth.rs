//! The provider catalog the ACP `_unharnessed/providers/*` methods list:
//! every provider the user's model configuration knows, whether a usable
//! credential is configured for it, and its display name. There is no
//! credential-management surface anymore: the API key lives in the model
//! configuration (`models.toml` today), never in a credential store
//! written from a screen.

use std::path::PathBuf;

/// TS `BUILT_IN_PROVIDER_DISPLAY_NAMES` (provider id -> display name).
const BUILT_IN_PROVIDER_DISPLAY_NAMES: &[(&str, &str)] = &[
    ("openai", "OpenAI"),
    ("openai-compatible", "OpenAI-Compatible"),
];

/// The display name of a provider id (the TS map, else the id itself).
fn display_name(provider_id: &str) -> String {
    BUILT_IN_PROVIDER_DISPLAY_NAMES
        .iter()
        .find(|(id, _)| *id == provider_id)
        .map_or_else(|| provider_id.to_string(), |(_, name)| name.to_string())
}

/// One provider row of the catalog: its id, its display name, and whether
/// a usable credential is configured for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    pub id: String,
    pub name: String,
    pub connected: bool,
}

/// The provider catalog against one agent dir: the model registry's
/// providers with their configured status. Built by the composition root
/// and handed to the ACP mode through `AcpOptions`.
#[derive(Debug, Clone)]
pub struct ProviderCatalog {
    agent_dir: PathBuf,
}

impl ProviderCatalog {
    pub fn new(agent_dir: impl Into<PathBuf>) -> Self {
        ProviderCatalog {
            agent_dir: agent_dir.into(),
        }
    }

    /// The provider rows: configured first, then by name. The registry
    /// build locks the auth store, so it stays off the async workers.
    pub async fn rows(&self) -> Vec<ProviderRow> {
        let agent_dir = self.agent_dir.clone();
        match tokio::task::spawn_blocking(move || rows_blocking(&agent_dir)).await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::error!(
                    target: "harness.daemon",
                    event = "provider_catalog",
                    error = %error,
                    "provider rows task failed"
                );
                Vec::new()
            }
        }
    }
}

fn rows_blocking(agent_dir: &std::path::Path) -> Vec<ProviderRow> {
    let registry = uh_core::models::ModelRegistry::create(
        uh_core::auth::AuthStorage::create(agent_dir),
        agent_dir.join("models.toml"),
    );
    if let Some(error) = registry.get_error() {
        tracing::warn!(
            target: "harness.daemon",
            event = "provider_catalog",
            error = %error,
            "models.toml load error"
        );
    }
    let mut providers: Vec<String> = registry
        .get_all()
        .iter()
        .map(|model| model.provider.clone())
        .collect();
    providers.sort();
    providers.dedup();
    let auth = uh_core::auth::AuthStorage::create(agent_dir);
    let mut rows: Vec<ProviderRow> = providers
        .into_iter()
        .map(|provider_id| ProviderRow {
            name: display_name(&provider_id),
            connected: auth.get_auth_status(&provider_id).configured,
            id: provider_id,
        })
        .collect();
    // Connected first, then by name.
    rows.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.name.cmp(&b.name))
    });
    rows
}
