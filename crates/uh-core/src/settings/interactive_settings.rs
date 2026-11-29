//! The settings-screen accessors (TS settings-manager getters and setters
//! behind the `/settings` rows). Every getter reads the merged effective
//! settings with the TS defaults — the value the agent actually uses, the
//! same value the ACP screen reports. Every setter writes one key into the
//! global scope (the durable split: project settings are host-written and
//! win the merge), through the same guarded path as the screen. That keeps
//! the read and write surfaces in step and never overwrites a global file
//! that failed to parse.

use anyhow::Result;
use serde_json::json;

use super::manager::SettingsManager;

impl SettingsManager {
    /// `images.autoResize` (TS default true).
    #[must_use]
    pub fn get_image_auto_resize(&self) -> bool {
        self.settings()
            .images
            .as_ref()
            .and_then(|images| images.auto_resize)
            .unwrap_or(true)
    }

    /// `images.autoResize` setter: write the key into the global document.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file failed to parse or
    /// cannot be written.
    pub fn set_image_auto_resize(&mut self, enabled: bool) -> Result<()> {
        self.set_global_value(&["images", "autoResize"], Some(&json!(enabled)))
    }

    /// `images.blockImages` (TS default false).
    #[must_use]
    pub fn get_block_images(&self) -> bool {
        self.settings()
            .images
            .as_ref()
            .and_then(|images| images.block_images)
            .unwrap_or(false)
    }

    /// `images.blockImages` setter: write the key into the global document.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file failed to parse or
    /// cannot be written.
    pub fn set_block_images(&mut self, blocked: bool) -> Result<()> {
        self.set_global_value(&["images", "blockImages"], Some(&json!(blocked)))
    }

    /// `enableSkillCommands` (TS default true).
    #[must_use]
    pub fn get_enable_skill_commands(&self) -> bool {
        self.settings().enable_skill_commands.unwrap_or(true)
    }

    /// `enableSkillCommands` setter: write the key into the global document.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file failed to parse or
    /// cannot be written.
    pub fn set_enable_skill_commands(&mut self, enabled: bool) -> Result<()> {
        self.set_global_value(&["enableSkillCommands"], Some(&json!(enabled)))
    }

    /// `enableBuiltinSkills` (TS default true).
    #[must_use]
    pub fn get_enable_builtin_skills(&self) -> bool {
        self.settings().enable_builtin_skills.unwrap_or(true)
    }

    /// `enableBuiltinSkills` setter: write the key into the global document.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file failed to parse or
    /// cannot be written.
    pub fn set_enable_builtin_skills(&mut self, enabled: bool) -> Result<()> {
        self.set_global_value(&["enableBuiltinSkills"], Some(&json!(enabled)))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::settings::{InMemorySettingsStorage, SettingsScope, SettingsStorage};

    use super::*;

    fn storage_with(global: &str, project: Option<&str>) -> Arc<dyn SettingsStorage> {
        let storage: Arc<dyn SettingsStorage> = Arc::new(InMemorySettingsStorage::default());
        storage
            .with_lock(SettingsScope::Global, &mut |_| Some(global.to_string()))
            .unwrap();
        if let Some(project) = project {
            storage
                .with_lock(SettingsScope::Project, &mut |_| Some(project.to_string()))
                .unwrap();
        }
        storage
    }

    /// A setter must not clobber a global file that failed to parse. It
    /// fails with the same detail the ACP screen's write reports and leaves
    /// the corrupt bytes on disk for the user to fix.
    #[test]
    fn a_setter_refuses_to_write_an_unparseable_global_file() {
        let corrupt = "{ this is not json";
        let storage = storage_with(corrupt, None);
        let mut manager = SettingsManager::from_storage(Arc::clone(&storage));
        let error = manager.set_block_images(false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the settings file failed to parse"),
            "{error}"
        );
        assert_eq!(
            storage.read(SettingsScope::Global).unwrap().as_deref(),
            Some(corrupt)
        );
    }

    /// The setter's own getter sees the edit, and a fresh manager over the
    /// same storage sees it too: the write is both visible and durable in
    /// the global file.
    #[test]
    fn a_settled_edit_is_visible_and_durable() {
        let storage = storage_with("{}", None);
        let mut manager = SettingsManager::from_storage(Arc::clone(&storage));
        assert!(manager.get_image_auto_resize());
        manager.set_image_auto_resize(false).unwrap();
        assert!(!manager.get_image_auto_resize());
        let reloaded = SettingsManager::from_storage(storage);
        assert!(!reloaded.get_image_auto_resize());
    }

    /// A project override still wins after a global set: the getter reports
    /// the value the agent uses, not an edit the agent keeps ignoring.
    #[test]
    fn a_project_override_stays_effective_after_a_global_set() {
        let storage = storage_with(
            r#"{ "images": { "blockImages": false } }"#,
            Some(r#"{ "images": { "blockImages": true } }"#),
        );
        let mut manager = SettingsManager::from_storage(Arc::clone(&storage));
        assert!(manager.get_block_images());
        manager.set_block_images(false).unwrap();
        assert!(
            manager.get_block_images(),
            "the project file still wins the merge"
        );
        let document: serde_json::Value =
            serde_json::from_str(&storage.read(SettingsScope::Global).unwrap().unwrap()).unwrap();
        assert_eq!(document["images"]["blockImages"], json!(false));
    }
}
