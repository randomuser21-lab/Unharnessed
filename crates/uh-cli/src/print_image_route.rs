//! The headless image-model router: the per-batch routing decision over the
//! CLI's settings + model registry and the serving-target swap, plus the
//! per-process catalog memo (`ImageRouteCatalog`) the decision and the arm
//! share. Split out of `print_runtime` (the headless print engine).

/// The auth `decide()` accepted for one routed model, keyed by
/// (provider, id): a concurrent decide() for model B overwriting the
/// slot must never supply B's credentials to a swap for model A.
type AcceptedAuth = (String, String, uh_core::models::ResolvedRequestAuth);

fn accepted_auth_for(
    accepted: &Option<AcceptedAuth>,
    provider: &str,
    id: &str,
) -> Option<uh_core::models::ResolvedRequestAuth> {
    accepted
        .as_ref()
        .filter(|(p, i, _)| p == provider && i == id)
        .map(|(_, _, auth)| auth.clone())
}

/// The auth.json (and models.toml) stat identity the image-route catalog
/// memo keys on: a change to either file's size, mtime or inode supersedes
/// the cached set, so a credential write that rewrites auth.json (or a
/// models.toml edit) is picked up on the next batch. `None` when the file
/// is absent — an absent auth.json still caches (the env/credential view is
/// stable within a process), keyed on the `None` identity.
#[derive(Clone, PartialEq, Eq)]
struct AuthFileStamp {
    len: u64,
    mtime: Option<std::time::SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn auth_file_stamp(path: &std::path::Path) -> AuthFileStamp {
    match std::fs::metadata(path) {
        Ok(metadata) => AuthFileStamp {
            len: metadata.len(),
            mtime: metadata.modified().ok(),
            #[cfg(unix)]
            ino: {
                use std::os::unix::fs::MetadataExt;
                metadata.ino()
            },
        },
        Err(_) => AuthFileStamp {
            len: 0,
            mtime: None,
            #[cfg(unix)]
            ino: 0,
        },
    }
}

/// The per-process memo of the image route's catalog view: the available
/// models, the (provider, id) pairs whose request auth resolves, and each
/// such pair's resolved request auth. Keyed on the agent dir plus the
/// auth.json + models.toml stat identity, so `decide()` does not rebuild the
/// registry and call `get_api_key_and_headers()` for hundreds of models on
/// every image batch, and the arm (`swap_target`) reuses the same resolved
/// auth instead of rebuilding `AuthStorage` + `ModelRegistry` (a full
/// catalog clone) per image arm. The resolution is recomputed only when the
/// key changes; the cached values are cloned out under the lock so a
/// concurrent batch never holds it across the (blocking) rebuild.
struct ImageRouteCatalog {
    /// The agent dir this view was resolved for: two dirs whose auth.json
    /// and models.toml are both absent share the same (empty) stat identity,
    /// so the dir itself is part of the key.
    agent_dir: std::path::PathBuf,
    stamp: (AuthFileStamp, AuthFileStamp),
    available: Vec<uh_types::ai::Model>,
    resolvable_auth: std::collections::HashMap<String, std::collections::HashSet<String>>,
    resolved_auth: std::collections::HashMap<
        String,
        std::collections::HashMap<String, uh_core::models::ResolvedRequestAuth>,
    >,
}

static IMAGE_ROUTE_CATALOG: parking_lot::Mutex<Option<std::sync::Arc<ImageRouteCatalog>>> =
    parking_lot::Mutex::new(None);

/// The memo's freshness key for `agent_dir`: the dir plus the auth.json and
/// models.toml stat identity.
fn image_route_catalog_key(
    agent_dir: &std::path::Path,
) -> (std::path::PathBuf, (AuthFileStamp, AuthFileStamp)) {
    (
        agent_dir.to_path_buf(),
        (
            auth_file_stamp(&agent_dir.join("auth.json")),
            auth_file_stamp(&agent_dir.join("models.toml")),
        ),
    )
}

/// True when `catalog` was built for this exact key.
fn catalog_is_fresh(
    catalog: &ImageRouteCatalog,
    key: &(std::path::PathBuf, (AuthFileStamp, AuthFileStamp)),
) -> bool {
    catalog.agent_dir == key.0 && catalog.stamp == key.1
}

/// Runs `f` against the image-route catalog memo for `agent_dir`, rebuilding
/// it when the agent dir or the auth.json/models.toml stat identity changed.
///
/// The memo holds an `Arc`: the lock is taken only to read or publish the
/// pointer and is released before `f` runs. `f` therefore never runs under
/// the lock — an earlier shape called it there, so any re-entrant resolution
/// (f reaching this function again for another model) deadlocked, and every
/// call cloned the catalog's maps while holding it.
fn with_image_route_catalog<R>(
    agent_dir: &std::path::Path,
    f: impl FnOnce(&ImageRouteCatalog) -> R,
) -> R {
    let key = image_route_catalog_key(agent_dir);

    let cached = IMAGE_ROUTE_CATALOG
        .lock()
        .as_ref()
        .filter(|catalog| catalog_is_fresh(catalog, &key))
        .map(std::sync::Arc::clone);
    if let Some(catalog) = cached {
        return f(&catalog);
    }

    // Stale or missing: build OUTSIDE the lock (it reads auth and models).
    let built = std::sync::Arc::new(build_image_route_catalog(agent_dir, key.1.clone()));

    // Publish-if-still-stale, then use whichever catalog won. The guard is
    // dropped at the end of this block, before `f`.
    let catalog = {
        let mut guard = IMAGE_ROUTE_CATALOG.lock();
        match guard.as_ref() {
            Some(cached) if catalog_is_fresh(cached, &key) => std::sync::Arc::clone(cached),
            _ => {
                *guard = Some(std::sync::Arc::clone(&built));
                built
            }
        }
    };
    f(&catalog)
}

/// The full catalog resolution over `agent_dir` (the memo's slow path): the
/// available models, the (provider, id) pairs whose request auth resolves, and
/// each pair's resolved request auth, tagged with `stamp`.
///
/// `stamp` is the identity observed BEFORE the build, so a credential write
/// landing during the resolution leaves the memo looking stale and the next
/// call rebuilds over the refreshed file. A post-build stamp would make that
/// catalog look fresh forever while its auth maps predate the write, and a
/// model added mid-run would never resolve.
fn build_image_route_catalog(
    agent_dir: &std::path::Path,
    stamp: (AuthFileStamp, AuthFileStamp),
) -> ImageRouteCatalog {
    let models_toml = agent_dir.join("models.toml");
    let auth = uh_core::auth::AuthStorage::create(agent_dir);
    let mut registry = uh_core::models::ModelRegistry::create(auth, models_toml);
    let available: Vec<uh_types::ai::Model> =
        registry.get_available().into_iter().cloned().collect();
    let mut resolved_auth: std::collections::HashMap<
        String,
        std::collections::HashMap<String, uh_core::models::ResolvedRequestAuth>,
    > = std::collections::HashMap::with_capacity(available.len());
    let mut resolvable_auth: std::collections::HashMap<String, std::collections::HashSet<String>> =
        std::collections::HashMap::with_capacity(available.len());
    for model in &available {
        let resolved = registry.get_api_key_and_headers(model, model.headers.as_ref());
        if resolved.ok {
            resolvable_auth
                .entry(model.provider.clone())
                .or_default()
                .insert(model.id.clone());
        }
        resolved_auth
            .entry(model.provider.clone())
            .or_default()
            .insert(model.id.clone(), resolved);
    }
    ImageRouteCatalog {
        agent_dir: agent_dir.to_path_buf(),
        stamp,
        available,
        resolvable_auth,
        resolved_auth,
    }
}

/// The image route's available models and resolvable-auth set, memoized per
/// process against the agent dir + auth.json/models.toml stat identity (see
/// [`ImageRouteCatalog`]). The returned vectors are owned clones, so the
/// caller holds no lock while it decides.
fn image_route_catalog(
    agent_dir: &std::path::Path,
) -> (
    Vec<uh_types::ai::Model>,
    std::collections::HashMap<String, std::collections::HashSet<String>>,
) {
    with_image_route_catalog(agent_dir, |catalog| {
        (catalog.available.clone(), catalog.resolvable_auth.clone())
    })
}

/// Prebuild the image-route catalog memo for `agent_dir` so the first
/// `decide()` call hits the cache instead of doing catalog/auth resolution
/// on the caller's thread. Called from the engine-build `spawn_blocking`
/// seam (see `print_runtime::engine::build_headless_engine_with`).
pub(crate) fn prebuild_image_route_catalog(agent_dir: &std::path::Path) {
    let _ = image_route_catalog(agent_dir);
}

/// The resolved request auth for one `(provider, id)` from the same memo
/// [`image_route_catalog`] uses, so the arm reuses the resolution `decide()`
/// already performed instead of rebuilding `AuthStorage` + `ModelRegistry`
/// (a full catalog clone) per image arm. `None` only when the pair is absent
/// from the catalog (a route `decide()` accepted is always present).
fn image_route_resolved_auth(
    agent_dir: &std::path::Path,
    model: &uh_types::ai::Model,
) -> Option<uh_core::models::ResolvedRequestAuth> {
    with_image_route_catalog(agent_dir, |catalog| {
        catalog
            .resolved_auth
            .get(model.provider.as_str())
            .and_then(|by_id| by_id.get(model.id.as_str()))
            .cloned()
    })
}

/// The headless image-model router (TS `resolveImageModelOverride` over the
/// CLI's settings + registry, applied to the session's swappable stream
/// target): the routing decision for one dispatched batch — `Err` is the
/// actionable refusal that fails the turn — and the serving-target swap
/// (`None` restores the session target).
pub(crate) fn headless_image_model_router(
    provider_target: &std::sync::Arc<
        std::sync::RwLock<Option<uh_core::session_engine::provider_adapter::ProviderTarget>>,
    >,
    armed_target: std::sync::Arc<
        parking_lot::Mutex<Option<uh_core::session_engine::provider_adapter::ProviderTarget>>,
    >,
    settings: std::sync::Arc<uh_core::settings::SettingsManager>,
    agent_dir: std::path::PathBuf,
    session_model: uh_types::ai::Model,
) -> uh_core::session_engine::image_model_routing::ImageModelRouter {
    // The pre-route session target, captured at the FIRST arm (not at
    // build): a mid-run model switch rewrites the live slot, and the
    // capture-then-restore contract (arm -> serve the route -> settle ->
    // restore) must return the SWITCHED-TO target, never the build-time
    // snapshot. Cleared on every settle so the next arm re-captures
    // whatever the session serves by then.
    let armed_from: std::sync::Arc<
        parking_lot::Mutex<Option<uh_core::session_engine::provider_adapter::ProviderTarget>>,
    > = std::sync::Arc::new(parking_lot::Mutex::new(None));
    // `armed_target` (the caller's slot, shared with the stream seam) holds
    // the routed target the arm wrote, so the settle can tell a slot that
    // still holds the route from one a mid-run `/model` switch rewrote.
    let armed_to = armed_target;
    let decide_agent_dir = agent_dir.clone();
    // The auth `decide()` validated for the route it accepted. The arm installs
    // this, so the two can never disagree: re-reading the memo at arm time left
    // a window where an auth.json write between the decision and the arm made
    // the pair unresolvable, and the arm then installed the route with empty
    // credentials.
    let accepted_auth: std::sync::Arc<parking_lot::Mutex<Option<AcceptedAuth>>> =
        std::sync::Arc::new(parking_lot::Mutex::new(None));
    let decide_auth = std::sync::Arc::clone(&accepted_auth);
    let decide_provider_target = std::sync::Arc::clone(provider_target);
    let decide_armed_from = std::sync::Arc::clone(&armed_from);
    let decide = std::sync::Arc::new(
        move |carries_images: bool,
              thinking_level: uh_types::ai::ModelThinkingLevel|
              -> Result<Option<uh_core::models::ResolvedImageModel>, String> {
            if !carries_images {
                return Ok(None);
            }
            // The routing decision runs at commit and needs the SESSION
            // model. During an armed episode the live slot holds the
            // ROUTED target (a consecutive image batch re-decides before
            // the previous episode settles), so the capture is the
            // session model; un-armed, the live slot is the session
            // target (a mid-run model switch rewrote it). The build-time
            // pair is the fallback only when both are somehow empty.
            let armed_capture = decide_armed_from.lock().as_ref().map(
                |target: &uh_core::session_engine::provider_adapter::ProviderTarget| {
                    target.model.clone()
                },
            );
            let session_model = armed_capture
                .or_else(|| {
                    crate::print_runtime::read_provider_target(&decide_provider_target)
                        .as_ref()
                        .map(|target| target.model.clone())
                })
                .unwrap_or_else(|| session_model.clone());
            let image_model_reference = settings.get_image_model();
            let block_images = settings.get_block_images();
            // The available-model set and each model's resolved-auth
            // identity, memoized per process and keyed on the auth.json
            // (and models.toml) stat identity: a batch re-decides against
            // the cached (provider, id) set instead of re-probing
            // `get_api_key_and_headers` for hundreds of catalog models on
            // every image batch. Route acceptance uses the same
            // resolved-auth result the arm path installs: a provider can
            // be signed in (the status probe) while its key resolution
            // still fails, and a route accepted on the status probe alone
            // would arm an unauthenticated target — the image turn's
            // content would reach the provider without credentials
            // instead of the actionable unresolvable-reference refusal
            // (TS resolves the auth at request time and fails the turn
            // before any request leaves; the port refuses the reference
            // up front).
            // The memo hit costs two `stat`s (the auth.json/models.toml
            // identity) and a clone per batch; the expensive resolution it
            // skips ran once, inside the engine build's `spawn_blocking` — see
            // `prebuild_image_route_catalog`. A rebuild here means a credential
            // or models file changed mid-run, where doing the work inline on
            // this thread is the point: it is one batch, not every batch.
            let (available, resolvable_auth) = image_route_catalog(&decide_agent_dir);
            let decision = uh_core::models::resolve_image_model_override(
                &uh_core::models::ImageModelRoutingInputs {
                    session_model: &session_model,
                    thinking_level,
                    service_tier: None,
                    image_model_reference: image_model_reference.as_deref(),
                    available_models: &available,
                    // Keyed (provider, id): one provider's authenticated
                    // row must not vouch for another provider's same-id
                    // model (the catalog allows shared ids across
                    // providers).
                    has_configured_auth: &|model| {
                        resolvable_auth
                            .get(model.provider.as_str())
                            .is_some_and(|ids| ids.contains(model.id.as_str()))
                    },
                    block_images,
                },
            );
            // Keep the auth for the route this call accepted (and drop a stale
            // one when it accepted none).
            let accepted = decision
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .and_then(|resolved| {
                    image_route_resolved_auth(&decide_agent_dir, &resolved.model).map(|auth| {
                        (
                            resolved.model.provider.as_str().to_string(),
                            resolved.model.id.clone(),
                            auth,
                        )
                    })
                });
            *decide_auth.lock() = accepted;
            decision
        },
    );
    let swap_target = {
        let provider_target = std::sync::Arc::clone(provider_target);
        let accepted_auth = std::sync::Arc::clone(&accepted_auth);
        let arm_agent_dir = agent_dir;
        let armed_to = std::sync::Arc::clone(&armed_to);
        std::sync::Arc::new(move |route: Option<&uh_core::models::ResolvedImageModel>| {
            if let Some(resolved) = route {
                // The auth `decide()` validated, or — when the arm is driven on
                // its own — a fresh resolution of the same memo. Either way a
                // missing answer means the route cannot be served, and a turn
                // without credentials must not leave the process.
                // Only the auth accepted for THIS (provider, id) may be
                // installed; a mismatched/stale entry means a concurrent
                // decide() replaced it, so resolve fresh for this model.
                let accepted = accepted_auth_for(
                    &accepted_auth.lock().clone(),
                    resolved.model.provider.as_str(),
                    &resolved.model.id,
                );
                let Some(resolved_auth) =
                    accepted.or_else(|| image_route_resolved_auth(&arm_agent_dir, &resolved.model))
                else {
                    return;
                };
                // The first swap of the episode captures the session target it
                // replaces (the later arms re-write the slot, so only the arm
                // preceding them holds it). The guard is dropped before the slot
                // is read: no lock is held across another lock.
                let unarmed = armed_from.lock().is_none();
                let captured =
                    unarmed.then(|| crate::print_runtime::read_provider_target(&provider_target));
                if let Some(session_target) = captured {
                    let mut armed_from = armed_from.lock();
                    if armed_from.is_none() {
                        *armed_from = session_target;
                    }
                }
                let target = uh_core::session_engine::provider_adapter::ProviderTarget {
                    api_key: resolved_auth.api_key,
                    headers: resolved_auth.headers,
                    model: resolved.model.clone(),
                    service_tier: resolved.service_tier,
                };
                // The arm records the routed target it writes so the
                // settle's still-routed guard can tell a slot the route
                // still holds from one a mid-run `/model` switch rewrote
                // (without this write the guard always passes).
                *armed_to.lock() = Some(target.clone());
                crate::print_runtime::write_provider_target(&provider_target, Some(target));
            } else {
                *accepted_auth.lock() = None;
                // Restore the captured session target ONLY when the slot
                // still holds the routed target the arm wrote: a mid-run
                // `/model` switch rewrote the slot with the new session
                // target, and the settle must not drag requests back to
                // the pre-route model.
                let captured = armed_from.lock().take();
                let routed = armed_to.lock().take();
                let current = crate::print_runtime::read_provider_target(&provider_target);
                // The full serving target, credentials included: an ACP
                // model switch may keep the same model id while rotating
                // its api key or headers, and the guard must treat that
                // slot as switched, not as the route's own.
                let still_routed = match (&current, &routed) {
                    (Some(current), Some(routed)) => {
                        current.model.id == routed.model.id
                            && current.service_tier == routed.service_tier
                            && current.api_key == routed.api_key
                            && current.headers == routed.headers
                    }
                    _ => true,
                };
                if still_routed {
                    if let Some(target) = captured.or(current) {
                        crate::print_runtime::write_provider_target(&provider_target, Some(target));
                    }
                }
            }
        })
    };
    uh_core::session_engine::image_model_routing::ImageModelRouter {
        decide,
        swap_target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(key: &str) -> uh_core::models::ResolvedRequestAuth {
        uh_core::models::ResolvedRequestAuth {
            ok: true,
            api_key: Some(key.to_string()),
            headers: None,
            error: None,
        }
    }

    #[test]
    fn accepted_auth_only_matches_its_own_provider_and_id() {
        let slot = Some(("prov-b".to_string(), "model-a".to_string(), auth("b-key")));
        // Same id, different provider: not a match (shared ids across providers).
        assert!(accepted_auth_for(&slot, "prov-a", "model-a").is_none());
        // Same provider, different id: not a match.
        assert!(accepted_auth_for(&slot, "prov-b", "model-z").is_none());
        // Exact (provider, id): the accepted auth.
        assert_eq!(
            accepted_auth_for(&slot, "prov-b", "model-a").map(|a| a.api_key),
            Some(Some("b-key".to_string()))
        );
        assert!(accepted_auth_for(&None, "prov-b", "model-a").is_none());
    }
}
