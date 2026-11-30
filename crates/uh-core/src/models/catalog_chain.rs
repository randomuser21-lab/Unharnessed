//! The process-shared live catalog chain: one [`ModelCatalog`] per models
//! dir, shared by every registry the process constructs (the worker's
//! create path, the model switcher, the RLM surface).
//!
//! TS parity: the TS daemon hosts its sessions in one process and each
//! session's `ModelRegistry` privately owns a catalog layer per session;
//! the Rust daemon runs one worker process per session, so the disk
//! caches are the cross-process state and one chain instance per process
//! serves every registry that process creates.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use uh_models::ModelCatalog;

/// The models cache dir for a `models.json` path: `<agent-dir>/models`
/// (the TS cache dir — both catalog caches live beside `models.json`).
fn models_dir(models_json_path: &Path) -> PathBuf {
    models_json_path
        .parent()
        .unwrap_or(models_json_path)
        .join("models")
}

fn shared() -> &'static Mutex<HashMap<Option<PathBuf>, Arc<ModelCatalog>>> {
    static SHARED: OnceLock<Mutex<HashMap<Option<PathBuf>, Arc<ModelCatalog>>>> = OnceLock::new();
    SHARED.get_or_init(Default::default)
}

/// The process-shared catalog for `models_json_path` (`None` = an
/// in-memory registry, no disk caches): one [`ModelCatalog`] per models
/// dir, so every registry in the process sees the same snapshots and a
/// refresh any of them triggers serves the rest.
///
/// # Panics
///
/// Panics if the shared catalog registry mutex is poisoned.
pub fn catalog_for(models_json_path: Option<&Path>) -> Arc<ModelCatalog> {
    let key = models_json_path.map(models_dir);
    let mut shared = shared().lock().unwrap();
    Arc::clone(
        shared
            .entry(key.clone())
            .or_insert_with(move || Arc::new(ModelCatalog::new(key))),
    )
}

/// Whether the auth stored under `agent_dir` (or the environment) signs in
/// to `OpenRouter`: only then does the catalog fetch `OpenRouter`'s live list.
#[must_use]
pub fn openrouter_signed_in(agent_dir: &Path) -> bool {
    crate::auth::AuthStorage::create(agent_dir).has_auth(uh_models::openrouter::OPENROUTER_PROVIDER)
}
