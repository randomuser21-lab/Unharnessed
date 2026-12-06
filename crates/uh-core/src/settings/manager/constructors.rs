//! Construction and loading: from a storage backend, file-backed, and in-memory.

use std::sync::Arc;

use super::{load_scope, merged_key_count, path_label, SettingsError, SettingsManager};

use super::super::merge::deep_merge;

use super::super::storage::{SettingsScope, SettingsStorage};

use super::super::types::Settings;

impl SettingsManager {
    /// Load global + project settings from a storage backend.
    pub fn from_storage(storage: Arc<dyn SettingsStorage>) -> Self {
        let mut errors = Vec::new();
        let (global, global_load_error) =
            load_scope(storage.as_ref(), SettingsScope::Global, &mut errors);
        let (project, project_load_error) =
            load_scope(storage.as_ref(), SettingsScope::Project, &mut errors);
        let merged = deep_merge(&global, &project);
        tracing::info!(
            event = "settings_loaded",
            source = storage.source(),
            global = path_label(storage.path(SettingsScope::Global)),
            project = path_label(storage.path(SettingsScope::Project)),
            keys = merged_key_count(&merged),
            errors = errors.len(),
        );
        Self {
            storage,
            global,
            project,
            merged,
            runtime_overrides: Settings::default(),
            errors,
            global_load_error,
            project_load_error,
        }
    }
    /// File-backed manager (agentDir + cwd/.unharnessed).
    pub fn create(
        cwd: impl AsRef<std::path::Path>,
        agent_dir: impl AsRef<std::path::Path>,
    ) -> Self {
        let cwd = std::path::PathBuf::from(cwd.as_ref());
        let agent_dir = std::path::PathBuf::from(agent_dir.as_ref());
        let storage: Arc<dyn SettingsStorage> = Arc::new(
            super::super::storage::FileSettingsStorage::new(cwd, agent_dir),
        );
        Self::from_storage(storage)
    }

    /// In-memory manager (tests, embedded hosts).
    #[must_use]
    pub fn in_memory(initial: &Settings) -> Self {
        let storage: Arc<dyn SettingsStorage> =
            Arc::new(super::super::storage::InMemorySettingsStorage::default());
        let content = serde_json::to_string_pretty(&initial).unwrap_or_default();
        let write = storage.with_lock(SettingsScope::Global, &mut |_| Some(content.clone()));
        let mut manager = Self::from_storage(storage);
        if let Err(error) = write {
            manager.errors.push(SettingsError {
                scope: SettingsScope::Global,
                message: error.to_string(),
            });
        }
        manager
    }
}
