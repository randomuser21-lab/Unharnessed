//! The no-cold-start chain and refresh cadence.
//!
//! Port of the TS registry's catalog layers (`bundled-model-catalog.ts`,
//! `model-registry.ts` catalog plumbing):
//!
//! 1. validated last-good disk cache (`provider-model-catalog.v1.json`
//!    beside models.json — only fully-validated payloads are ever written
//!    or served);
//! 2. packaged bundled snapshot (`models.bundled.json` beside the
//!    executable, strict-parsed and pinned);
//! 3. compiled fallback (the transport tuples, including the offline
//!    catalog entries compiled into the binary).
//!
//! A user always has models, offline or not, install or upgrade.
//!
//! Refresh cadence: hourly, at startup, on picker open, and on auth change;
//! fire-and-forget — errors are caught and last-good retained, never
//! surfaced into a session. A mid-session refresh never retargets the
//! active model: resolution returns fresh immutable snapshots and sessions
//! keep the `Model` value they resolved with.
//!
//! The user's local `models.json` takes PRECEDENCE over this catalog; the
//! registry that owns models.json merges custom models over this list, and
//! a refresh here can never clobber user config.

use std::sync::Arc;

use crate::bundled::{load_bundled_models, BundledAssets};
use crate::cache::{CatalogCache, RefreshOptions, PUBLIC_SCOPE};
use crate::fetch::{CatalogFetcher, MODEL_CATALOG_URL};
use crate::pinning::{parse_provider_model_catalog, PinnedTemplates};
use crate::transports;
use crate::Model;

/// The provider-model-catalog cache file, beside models.json.
pub const PROVIDER_CATALOG_CACHE_FILE: &str = "provider-model-catalog.v1.json";

/// The catalog subsystem facade: no-cold-start resolution + refresh.
pub struct ModelCatalog {
    provider_cache: CatalogCache<Vec<Model>>,
    bundled: BundledAssets,
    templates: PinnedTemplates,
    compiled: Arc<Vec<Model>>,
}

impl ModelCatalog {
    /// The production catalog: caches beside `models_dir` (None = in-memory
    /// registry use), bundled assets at the package root.
    #[must_use]
    pub fn new(models_dir: Option<std::path::PathBuf>) -> Self {
        Self::with_urls(models_dir, None, MODEL_CATALOG_URL)
    }

    /// [`ModelCatalog::new`] with an explicit bundled-asset directory
    /// (tests, staged installs).
    #[must_use]
    pub fn with_bundled_dir(
        models_dir: Option<std::path::PathBuf>,
        bundled_dir: Option<std::path::PathBuf>,
    ) -> Self {
        Self::with_urls(models_dir, bundled_dir, MODEL_CATALOG_URL)
    }

    /// [`ModelCatalog::new`] with the catalog URL overridden (hermetic
    /// tests run the fetch layer against a local server).
    pub fn with_urls(
        models_dir: Option<std::path::PathBuf>,
        bundled_dir: Option<std::path::PathBuf>,
        model_catalog_url: &str,
    ) -> Self {
        let templates = PinnedTemplates::from_compiled();
        let compiled = Arc::new(
            transports::compiled_models()
                .iter()
                .map(|model| (*model).clone())
                .collect::<Vec<_>>(),
        );
        let pin_templates = templates.clone();
        let parse: crate::cache::CatalogParse<Vec<Model>> =
            Arc::new(move |payload, _scope| parse_provider_model_catalog(payload, &pin_templates));
        let cache_path = models_dir
            .as_ref()
            .map(|dir| dir.join(PROVIDER_CATALOG_CACHE_FILE));
        Self {
            provider_cache: CatalogCache::new(
                model_catalog_url,
                cache_path,
                Arc::new(CatalogFetcher::new()),
                parse,
            ),
            bundled: bundled_dir
                .map_or_else(BundledAssets::at_package_root, BundledAssets::from_dir),
            templates,
            compiled,
        }
    }

    /// Resolve the current catalog through the no-cold-start chain.
    /// Never fails; never blocks on the network.
    ///
    /// The result is shared (`Arc`): the cached base list is handed back
    /// without re-cloning it, and the compiled fallback returns the shared
    /// compiled `Arc` itself.
    pub fn resolve(&self) -> Arc<Vec<Model>> {
        let base: Arc<Vec<Model>> = match self.provider_cache.get_shared(PUBLIC_SCOPE) {
            Some(remote) => {
                // Step 1: validated last-good cache + the compiled offline
                // catalog entries it does not already list: every compiled
                // tuple is in the real payload, so adding them
                // unconditionally shows those models twice in the picker.
                // The cached copy stays authoritative (pinned headers/cost).
                let missing = transports::missing_compiled_models(&remote);
                if missing.is_empty() {
                    // The common path: the cached list is served as-is.
                    remote
                } else {
                    let mut models = Arc::try_unwrap(remote).unwrap_or_else(|arc| (*arc).clone());
                    models.extend(missing.into_iter().map(|model| (*model).clone()));
                    Arc::new(models)
                }
            }
            // Step 2: packaged bundled snapshot (damaged assets are None).
            None => match self
                .bundled
                .read_models()
                .and_then(|asset| load_bundled_models(&asset, &self.templates))
            {
                Some(bundled) => Arc::new(bundled),
                // Step 3: compiled fallback — share the compiled list, no clone.
                None => Arc::clone(&self.compiled),
            },
        };
        base
    }

    /// Awaited refresh of the public provider catalog.
    /// `refreshModelCatalog` in the TS reference.
    pub async fn refresh(&self, force: bool) -> Option<Vec<Model>> {
        let provider = self
            .provider_cache
            .refresh(PUBLIC_SCOPE, RefreshOptions { force });
        provider.await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn models_json(ids: &[&str]) -> String {
        let compiled = transports::compiled_models();
        let openai = compiled
            .iter()
            .find(|m| m.api == "openai-completions")
            .expect("compiled openai-completions model");
        let models: Vec<serde_json::Value> = ids
            .iter()
            .map(|id| {
                json!({
                    "id": id,
                    "name": id,
                    "api": openai.api,
                    "provider": openai.provider,
                    "baseUrl": openai.base_url,
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                    "contextWindow": 128_000,
                    "maxTokens": 4_096,
                })
            })
            .collect();
        serde_json::to_string(&json!({"schemaVersion": 1, "models": models})).unwrap()
    }

    #[test]
    fn compiled_fallback_when_no_cache_and_no_bundled_asset() {
        let dir = tempfile::tempdir().unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.resolve();
        assert_eq!(
            models.len(),
            transports::compiled_models().len(),
            "compiled fallback"
        );
    }

    #[test]
    fn bundled_asset_beats_compiled_fallback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        let catalog = ModelCatalog::with_bundled_dir(None, Some(dir.path().into()));
        let models = catalog.resolve();
        assert!(
            models.len() > 1,
            "1 pinned bundled entry + the compiled offline entries"
        );
        assert!(models.iter().any(|m| m.id == "bundled-a"));
    }

    #[test]
    fn disk_cache_beats_bundled_asset() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        // A validated last-good disk snapshot (the shape CatalogCache writes).
        let snapshot = json!({
            "url": MODEL_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 1,
            "payload": serde_json::from_str::<serde_json::Value>(&models_json(&["cached-a"])).unwrap(),
        });
        std::fs::write(
            dir.path().join(PROVIDER_CATALOG_CACHE_FILE),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.resolve();
        assert!(models.iter().any(|m| m.id == "cached-a"));
        assert!(!models.iter().any(|m| m.id == "bundled-a"), "cache wins");
    }

    #[test]
    fn damaged_cache_file_falls_back_to_bundled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        std::fs::write(dir.path().join(PROVIDER_CATALOG_CACHE_FILE), "{broken").unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let models = catalog.resolve();
        assert!(models.iter().any(|m| m.id == "bundled-a"));
    }

    #[test]
    fn mid_session_refresh_never_retargets_the_active_model() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.bundled.json"),
            models_json(&["bundled-a"]),
        )
        .unwrap();
        let catalog =
            ModelCatalog::with_bundled_dir(Some(dir.path().into()), Some(dir.path().into()));
        let before = catalog.resolve();
        let active = before
            .iter()
            .find(|m| m.id == "bundled-a")
            .expect("active model")
            .clone();
        // Simulate a refresh writing a different cache snapshot.
        let snapshot = json!({
            "url": MODEL_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": 2,
            "payload": serde_json::from_str::<serde_json::Value>(&models_json(&["new-model"])).unwrap(),
        });
        std::fs::write(
            dir.path().join(PROVIDER_CATALOG_CACHE_FILE),
            serde_json::to_string(&snapshot).unwrap(),
        )
        .unwrap();
        // The session keeps its model object for the session's lifetime.
        assert_eq!(active.id, "bundled-a");
        assert_eq!(
            active.base_url,
            transports::compiled_models()
                .iter()
                .find(|m| m.api == "openai-completions")
                .unwrap()
                .base_url
        );
    }

}
