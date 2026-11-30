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
//! The model additions (`crate::additions`: models released since the
//! catalog repo's last update), when fetched, extend whichever layer served.
//!
//! The live `OpenRouter` list (`crate::openrouter`), when one was fetched,
//! overlays the `OpenRouter` entries of whichever layer served. That overlay
//! is auth-scoped: a refresh invalidates the last-good snapshot, and only the
//! signed-in `refresh_openrouter` path re-arms it, so a logout can never keep
//! showing the previous account's list.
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

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::additions::{merge_model_additions, ModelAdditions, MODEL_ADDITIONS_URL};
use crate::bundled::{load_bundled_models, BundledAssets};
use crate::cache::{CatalogCache, RefreshOptions, PUBLIC_SCOPE};
use crate::fetch::{CatalogFetcher, MODEL_CATALOG_URL};
use crate::openrouter::{merge_openrouter_models, OpenRouterCatalog, OPENROUTER_BASE_URL};
use crate::pinning::{parse_provider_model_catalog, PinnedTemplates};
use crate::transports;
use crate::Model;

/// The provider-model-catalog cache file, beside models.json.
pub const PROVIDER_CATALOG_CACHE_FILE: &str = "provider-model-catalog.v1.json";

/// What started a refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshTrigger {
    /// Process startup (background, non-blocking, forced).
    Startup,
    /// The hourly timer (interval-gated).
    Hourly,
    /// The model/plugin picker opened (interval-gated).
    PickerOpen,
    /// Auth changed (forced — the account's view may be different).
    AuthChange,
}

impl RefreshTrigger {
    /// Forced triggers skip the hourly gating window (startup and auth
    /// change; the hourly and picker-open triggers stay gated).
    #[must_use]
    pub fn forced(self) -> bool {
        matches!(self, RefreshTrigger::Startup | RefreshTrigger::AuthChange)
    }
}

/// The catalog subsystem facade: no-cold-start resolution + refresh.
pub struct ModelCatalog {
    provider_cache: CatalogCache<Vec<Model>>,
    /// The live `OpenRouter` list; `None` keeps the catalog's entries (the
    /// hermetic [`ModelCatalog::with_urls`] seam never reaches `OpenRouter`).
    openrouter: Option<OpenRouterCatalog>,
    /// Whether the last-good `OpenRouter` snapshot may be overlaid at all.
    /// A fresh process serves its disk snapshot (no cold start), but any
    /// refresh invalidates it; only the caller-gated
    /// [`ModelCatalog::refresh_openrouter`] re-arms it.
    openrouter_enabled: AtomicBool,
    /// The model additions; `None` leaves the catalog as fetched (the
    /// hermetic [`ModelCatalog::with_urls`] seam never fetches them).
    additions: Option<ModelAdditions>,
    models_dir: Option<PathBuf>,
    bundled: BundledAssets,
    templates: PinnedTemplates,
    compiled: Arc<Vec<Model>>,
    /// Guards [`ModelCatalog::spawn_hourly_refresh`]: one loop per instance.
    hourly_loop: OnceLock<()>,
}

impl ModelCatalog {
    /// The production catalog: caches beside `models_dir` (None = in-memory
    /// registry use), bundled assets at the package root.
    #[must_use]
    pub fn new(models_dir: Option<std::path::PathBuf>) -> Self {
        Self::with_urls(models_dir, None, MODEL_CATALOG_URL)
            .with_openrouter_url(OPENROUTER_BASE_URL)
            .with_additions_url(MODEL_ADDITIONS_URL)
    }

    /// [`ModelCatalog::new`] with an explicit bundled-asset directory
    /// (tests, staged installs).
    #[must_use]
    pub fn with_bundled_dir(
        models_dir: Option<std::path::PathBuf>,
        bundled_dir: Option<std::path::PathBuf>,
    ) -> Self {
        Self::with_urls(models_dir, bundled_dir, MODEL_CATALOG_URL)
            .with_openrouter_url(OPENROUTER_BASE_URL)
            .with_additions_url(MODEL_ADDITIONS_URL)
    }

    /// [`ModelCatalog::new`] with the catalog URL overridden (hermetic
    /// tests run the fetch layer against a local server). The live
    /// `OpenRouter` layer and the model additions stay off: see
    /// [`ModelCatalog::with_openrouter_url`] and
    /// [`ModelCatalog::with_additions_url`].
    pub fn with_urls(
        models_dir: Option<std::path::PathBuf>,
        bundled_dir: Option<std::path::PathBuf>,
        model_catalog_url: &str,
    ) -> Self {
        let templates = PinnedTemplates::from_compiled();
        let compiled = Arc::new(transports::compiled_models().to_vec());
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
            openrouter: None,
            openrouter_enabled: AtomicBool::new(true),
            additions: None,
            models_dir,
            bundled: bundled_dir
                .map_or_else(BundledAssets::at_package_root, BundledAssets::from_dir),
            templates,
            compiled,
            hourly_loop: OnceLock::new(),
        }
    }

    /// Turn on the live `OpenRouter` list, fetched from `{base_url}/models`
    /// and cached beside the models dir.
    #[must_use]
    pub fn with_openrouter_url(mut self, base_url: &str) -> Self {
        self.openrouter = Some(OpenRouterCatalog::new(
            self.models_dir.clone(),
            base_url,
            self.templates.clone(),
        ));
        self
    }

    /// Turn on the model additions, fetched from `url` and cached beside the
    /// models dir.
    #[must_use]
    pub fn with_additions_url(mut self, url: &str) -> Self {
        self.additions = Some(ModelAdditions::new(
            self.models_dir.clone(),
            url,
            self.templates.clone(),
        ));
        self
    }

    /// Whether the last-good live `OpenRouter` list may be overlaid on the
    /// resolved catalog ([`ModelCatalog::resolve`]). `true` on a fresh
    /// process (the validated disk snapshot is served without a cold start),
    /// cleared on every refresh, and re-armed by
    /// [`ModelCatalog::refresh_openrouter`], which callers run only while
    /// signed in to `OpenRouter`.
    #[must_use]
    pub fn openrouter_overlay_enabled(&self) -> bool {
        self.openrouter_enabled.load(Ordering::SeqCst)
    }

    /// Invalidate (or explicitly re-arm) the live `OpenRouter` overlay.
    /// Callers observing an auth change can invalidate immediately; the
    /// signed-in fetch path re-arms it on its own. Failing closed here is
    /// intentional: a stale overlay is worse than losing live-only ids.
    pub fn set_openrouter_enabled(&self, enabled: bool) {
        self.openrouter_enabled.store(enabled, Ordering::SeqCst);
    }

    /// Resolve the current catalog through the no-cold-start chain.
    /// Never fails; never blocks on the network.
    ///
    /// The result is shared (`Arc`): the common path (no additions, no
    /// live `OpenRouter` overlay) hands back the cached base list without
    /// re-cloning it — the compiled fallback returns the shared compiled
    /// `Arc` itself. A merge only materialises a fresh `Vec` when an
    /// overlay actually applies, reusing the base allocation when it is
    /// uniquely held.
    pub fn resolve(&self) -> Arc<Vec<Model>> {
        let base: Arc<Vec<Model>> = match self.provider_cache.get(PUBLIC_SCOPE) {
            Some(remote) => {
                // Step 1: validated last-good cache + the compiled offline
                // catalog entries (borrowed from the cached slice).
                let mut models = remote;
                models.extend(transports::offline_catalog_entries_slice().iter().cloned());
                Arc::new(models)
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
        let base = match self.additions.as_ref().and_then(ModelAdditions::get) {
            Some(additions) => Arc::new(merge_model_additions(
                Arc::try_unwrap(base).unwrap_or_else(|arc| (*arc).clone()),
                &additions,
            )),
            None => base,
        };
        if !self.openrouter_overlay_enabled() {
            return base;
        }
        match self.openrouter.as_ref().and_then(OpenRouterCatalog::get) {
            Some(openrouter) => Arc::new(merge_openrouter_models(
                Arc::try_unwrap(base).unwrap_or_else(|arc| (*arc).clone()),
                &openrouter,
            )),
            None => base,
        }
    }

    /// Awaited refresh of the live `OpenRouter` list (`force` for the forced
    /// triggers). Callers run it only for users signed in to `OpenRouter`:
    /// nobody else's client contacts openrouter.ai. That same gate is what
    /// re-arms the overlay invalidated by [`Self::refresh`], so a signed-out
    /// refresh can never serve the old snapshot.
    pub async fn refresh_openrouter(&self, force: bool) {
        if let Some(openrouter) = &self.openrouter {
            let refreshed = openrouter.refresh(force).await;
            // Re-arm only once the signed-in refresh settles; a cancelled
            // refresh leaves the overlay invalidated (fail closed). A failed
            // fetch keeps its last-good snapshot, which is correct here
            // because the caller has already confirmed the user is signed in.
            self.set_openrouter_enabled(true);
            tracing::debug!(
                event = "model_catalog_refresh",
                refreshed = refreshed.map(|models| models.len()),
                "openrouter list refresh settled"
            );
        }
    }

    /// Fire-and-forget refresh for `trigger`; errors are caught and last-good
    /// retained, never surfaced into a session.
    pub fn trigger_refresh(self: &Arc<Self>, trigger: RefreshTrigger) {
        self.spawn_refresh(trigger, trigger.forced());
    }

    fn spawn_refresh(self: &Arc<Self>, trigger: RefreshTrigger, force: bool) {
        let catalog = Arc::clone(self);
        // Fire-and-forget: the spawned task must never keep the runtime
        // alive on its own and must never propagate errors.
        tokio::spawn(async move {
            let refreshed = catalog.refresh(force).await;
            tracing::debug!(
                event = "model_catalog_refresh",
                trigger = ?trigger,
                refreshed = refreshed.map(|models| models.len()),
                "catalog refresh settled"
            );
        });
    }

    /// The hourly background refresh loop. One loop per catalog instance:
    /// the process-shared catalog (uh-core's `catalog_chain`) serves the
    /// whole process, so the first caller arms it and later calls are
    /// no-ops. Errors never surface; the task does not keep the runtime
    /// alive.
    pub fn spawn_hourly_refresh(self: &Arc<Self>) {
        if self.hourly_loop.set(()).is_err() {
            return;
        }
        let catalog = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                crate::CATALOG_REFRESH_INTERVAL_MS,
            ));
            loop {
                interval.tick().await;
                catalog.spawn_refresh(RefreshTrigger::Hourly, false);
            }
        });
    }

    /// Awaited refresh of the public provider catalog and its additions.
    /// `refreshModelCatalog` in the TS reference.
    ///
    /// This is also the auth re-observation point: the last-good `OpenRouter`
    /// overlay is invalidated here because it may belong to the previous
    /// auth state. Only [`ModelCatalog::refresh_openrouter`], which callers
    /// run while signed in to `OpenRouter`, re-arms it. After a logout the
    /// caller skips that refresh, so `resolve` serves base models only.
    pub async fn refresh(&self, force: bool) -> Option<Vec<Model>> {
        self.set_openrouter_enabled(false);
        let provider = self.provider_cache.refresh(
            PUBLIC_SCOPE,
            RefreshOptions {
                force,
                headers: Vec::new(),
                is_current: None,
            },
        );
        // The additions ride every catalog refresh, on the same gating.
        let additions = async {
            if let Some(additions) = &self.additions {
                let refreshed = additions.refresh(force).await;
                tracing::debug!(
                    event = "model_catalog_refresh",
                    refreshed = refreshed.map(|models| models.len()),
                    "model additions refresh settled"
                );
            }
        };
        tokio::join!(provider, additions).0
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

    #[test]
    fn triggers_force_per_trigger_kind() {
        assert!(RefreshTrigger::Startup.forced());
        assert!(RefreshTrigger::AuthChange.forced());
        assert!(!RefreshTrigger::Hourly.forced());
        assert!(!RefreshTrigger::PickerOpen.forced());
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            .try_into()
            .unwrap_or_default()
    }

    /// A raw public `/models` payload that survives the strict `OpenRouter`
    /// mapping (tool-capable, finite prices, with token limits).
    fn openrouter_payload() -> serde_json::Value {
        json!({"data": [{
            "id": "live-openrouter-model",
            "name": "Live OpenRouter Model",
            "supported_parameters": ["tools", "max_tokens"],
            "pricing": {
                "prompt": "0.000001",
                "completion": "0.000002",
                "input_cache_read": "0",
                "input_cache_write": "0",
            },
            "context_length": 128_000,
            "top_provider": {"max_completion_tokens": 4_096},
        }]})
    }

    const OPENROUTER_TEST_URL: &str = "http://openrouter.test/api/v1";

    /// A catalog with a validated last-good provider snapshot inside the
    /// hourly gate (so `refresh(false)` stays hermetic) and a last-good
    /// `OpenRouter` snapshot from a signed-in session.
    fn catalog_with_live_openrouter(dir: &std::path::Path) -> ModelCatalog {
        let models_dir = dir.join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let provider = json!({
            "url": MODEL_CATALOG_URL,
            "scope": PUBLIC_SCOPE,
            "fetchedAt": now_ms(),
            "payload": serde_json::from_str::<serde_json::Value>(&models_json(&["base-a"])).unwrap(),
        });
        std::fs::write(
            models_dir.join(PROVIDER_CATALOG_CACHE_FILE),
            serde_json::to_string(&provider).unwrap(),
        )
        .unwrap();
        let openrouter = json!({
            "url": format!("{OPENROUTER_TEST_URL}/models"),
            "scope": PUBLIC_SCOPE,
            "fetchedAt": now_ms(),
            "payload": openrouter_payload(),
        });
        std::fs::write(
            models_dir.join("openrouter-models-cache.json"),
            serde_json::to_string(&openrouter).unwrap(),
        )
        .unwrap();
        ModelCatalog::with_urls(Some(models_dir), Some(dir.to_path_buf()), MODEL_CATALOG_URL)
            .with_openrouter_url(OPENROUTER_TEST_URL)
    }

    /// A fresh process serves its validated `OpenRouter` disk snapshot (no
    /// cold start), but the awaited refresh — the daemon's and the CLI's
    /// auth-change path — invalidates it. A logout skips the signed-in
    /// `refresh_openrouter`, so resolution falls back to base models only,
    /// even though the old snapshot is still on disk.
    #[tokio::test]
    async fn logout_drops_the_live_openrouter_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = catalog_with_live_openrouter(dir.path());
        assert!(
            catalog
                .resolve()
                .iter()
                .any(|model| model.id == "live-openrouter-model"),
            "the last-good snapshot is served before the auth re-observation"
        );

        // Logout: the caller re-reads auth, sees no OpenRouter credential,
        // and therefore skips `refresh_openrouter` after this refresh.
        catalog.refresh(false).await;
        let after = catalog.resolve();
        assert!(
            !after
                .iter()
                .any(|model| model.id == "live-openrouter-model"),
            "the signed-out account's overlay is gone"
        );
        assert!(after.iter().any(|model| model.id == "base-a"));

        // The signed-in path re-arms the overlay: the catalog never guesses
        // auth itself, it only applies the explicit re-arm.
        catalog.set_openrouter_enabled(true);
        assert!(catalog
            .resolve()
            .iter()
            .any(|model| model.id == "live-openrouter-model"));
    }
}
