//! The write surface: the persisted setters and the global-scope save path.

use anyhow::Result;

use super::{insert_path, remove_path, without_nulls, SettingsManager};

use super::super::merge::{deep_merge, migrate};

use super::super::storage::SettingsScope;

use super::super::types::{QueueModeSetting, Settings, ThinkingLevelSetting};

impl SettingsManager {
    // -- persisted setters --------------------------------------------------

    /// `defaultModel` + `defaultProvider` setter (the model switch's
    /// combined write).
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_model_and_provider(&mut self, provider: &str, model: &str) -> Result<()> {
        self.global.default_provider = Some(provider.to_string());
        self.global.default_model = Some(model.to_string());
        self.save_global()
    }
    /// `steeringMode` setter.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_steering_mode(&mut self, mode: QueueModeSetting) -> Result<()> {
        self.global.steering_mode = Some(mode);
        self.save_global()
    }
    /// `followUpMode` setter.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_follow_up_mode(&mut self, mode: QueueModeSetting) -> Result<()> {
        self.global.follow_up_mode = Some(mode);
        self.save_global()
    }
    /// `defaultThinkingLevel` setter.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_thinking_level(&mut self, level: ThinkingLevelSetting) -> Result<()> {
        self.global.default_thinking_level = Some(level);
        self.save_global()
    }
    /// TS `setCompactionEnabled`: the auto-compaction toggle
    /// (`compaction.enabled` in the global settings file). The connection
    /// state's `autoCompactionEnabled` is this value in TS, so a daemon
    /// restart re-seeds the flag from the persisted setting.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_compaction_enabled(&mut self, enabled: bool) -> Result<()> {
        self.global
            .compaction
            .get_or_insert_with(Default::default)
            .enabled = Some(enabled);
        self.save_global()
    }
    /// Set one value at `path` (`["compaction", "enabled"]`) in the global
    /// settings file, or remove it with `None` (the key then reads its
    /// default; parents left empty go too). The rest of the file, unknown
    /// keys included, is kept as it is on disk, less its `null`s (unset
    /// keys). The settings screen's write.
    ///
    /// # Errors
    ///
    /// Returns an error when the global file failed to parse (it is never
    /// overwritten then), is no longer a JSON object, or cannot be written.
    pub fn set_global_value(
        &mut self,
        path: &[&str],
        value: Option<&serde_json::Value>,
    ) -> Result<()> {
        let (last, parents) = path
            .split_last()
            .ok_or_else(|| anyhow::anyhow!("empty settings path"))?;
        if let Some(message) = &self.global_load_error {
            anyhow::bail!("the settings file failed to parse: {message}");
        }
        let mut refused: Option<String> = None;
        self.storage
            .with_lock(SettingsScope::Global, &mut |current| {
                let mut document = match current.as_deref().map(serde_json::from_str) {
                    None => serde_json::Map::new(),
                    Some(Ok(serde_json::Value::Object(map))) => map,
                    Some(_) => {
                        refused = Some("the settings file is not a JSON object".to_string());
                        return None;
                    }
                };
                migrate(&mut document);
                match value {
                    Some(value) => insert_path(&mut document, parents, last, value),
                    None => remove_path(&mut document, parents, last),
                }
                // A `null` is an unset key: the file only holds what is set.
                serde_json::to_string_pretty(&without_nulls(serde_json::Value::Object(document)))
                    .ok()
            })?;
        if let Some(message) = refused {
            anyhow::bail!(message);
        }
        self.reload()
    }

    /// TS `setDefaultServiceTier`: the persisted default a fresh session
    /// starts from; the stored string is the same vocabulary
    /// `get_default_service_tier` parses.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_service_tier(&mut self, tier: uh_types::ai::ServiceTier) -> Result<()> {
        use uh_types::ai::ServiceTier;
        let name = match tier {
            ServiceTier::Auto => "auto",
            ServiceTier::Default => "default",
            ServiceTier::Flex => "flex",
            ServiceTier::Scale => "scale",
            ServiceTier::Priority => "priority",
        };
        self.global.default_service_tier = Some(name.to_string());
        self.save_global()
    }
    // -- persistence ---------------------------------------------------------

    /// Write the global scope back (project scope is host-written, not
    /// user-set in this port), then re-derive the effective settings.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file failed to parse (it
    /// is never overwritten then) or cannot be written.
    fn save_global(&mut self) -> Result<()> {
        // A scope whose file failed to parse is never written back: the
        // in-memory `global` is just a default, and rewriting the document
        // would destroy the user's file. Mirror `set_global_value` and
        // `persist_scope_field`.
        if let Some(message) = &self.global_load_error {
            anyhow::bail!("the settings file failed to parse: {message}");
        }
        // The manager's view: every field it owns, with `null` for the unset
        // ones, plus the unknown keys captured at load time. Only the owned
        // fields are overlaid below; the `extra` keys are deliberately not
        // written so that unknown on-disk keys stay verbatim.
        let managed = serde_json::to_value(&self.global)?;
        let managed_map = managed.as_object().cloned().unwrap_or_default();
        // The names of the fields this manager owns, derived from a default
        // `Settings` so the list stays in sync with the struct instead of
        // duplicating it. `extra` is empty there (and skipped by serde), so
        // only real field names appear.
        let owned_keys: Vec<String> = serde_json::to_value(Settings::default())
            .ok()
            .and_then(|value| value.as_object().cloned())
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default();

        self.storage
            .with_lock(SettingsScope::Global, &mut |current| {
                // Fold the current on-disk document in instead of rewriting
                // the file from the startup snapshot: a key another process
                // added since `from_storage` must survive. A missing, bad, or
                // non-object document is treated as empty, like
                // `persist_scope_field`.
                let mut document: serde_json::Map<String, serde_json::Value> = current
                    .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
                    .and_then(|value| match value {
                        serde_json::Value::Object(map) => Some(map),
                        _ => None,
                    })
                    .unwrap_or_default();
                migrate(&mut document);
                for key in &owned_keys {
                    match managed_map.get(key) {
                        // The manager's field wins as a whole (the
                        // `persist_scope_field` pattern): nested unknown keys
                        // inside an owned object are not carried over.
                        Some(value) if !value.is_null() => {
                            document.insert(key.clone(), value.clone());
                        }
                        // Unset in the manager: remove the on-disk key so a
                        // field the user just cleared is not resurrected.
                        _ => {
                            document.remove(key);
                        }
                    }
                }
                // Unset fields serialize as `null`; the file only holds what
                // is set (the TS `JSON.stringify` drops `undefined`).
                serde_json::to_string_pretty(&without_nulls(serde_json::Value::Object(document)))
                    .ok()
            })?;
        self.merged = deep_merge(&self.global, &self.project);
        Ok(())
    }
}
