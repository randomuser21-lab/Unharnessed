//! The write surface: the persisted setters and the global-scope save path.

use anyhow::Result;

use super::{insert_path, remove_path, without_nulls, SettingsManager};

use super::super::merge::migrate;

use super::super::storage::SettingsScope;

use super::super::types::{QueueModeSetting, ThinkingLevelSetting};

impl SettingsManager {
    // -- persisted setters --------------------------------------------------

    /// `defaultModel` + `defaultProvider` setter (the model switch's
    /// combined write).
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_model_and_provider(&mut self, provider: &str, model: &str) -> Result<()> {
        let provider = serde_json::Value::from(provider);
        let model = serde_json::Value::from(model);
        self.write_global(&[
            (&["defaultProvider"], Some(&provider)),
            (&["defaultModel"], Some(&model)),
        ])
    }
    /// `steeringMode` setter.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_steering_mode(&mut self, mode: QueueModeSetting) -> Result<()> {
        let value = serde_json::to_value(mode)?;
        self.write_global(&[(&["steeringMode"], Some(&value))])
    }
    /// `followUpMode` setter.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_follow_up_mode(&mut self, mode: QueueModeSetting) -> Result<()> {
        let value = serde_json::to_value(mode)?;
        self.write_global(&[(&["followUpMode"], Some(&value))])
    }
    /// `defaultThinkingLevel` setter.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file cannot be written.
    pub fn set_default_thinking_level(&mut self, level: ThinkingLevelSetting) -> Result<()> {
        let value = serde_json::to_value(level)?;
        self.write_global(&[(&["defaultThinkingLevel"], Some(&value))])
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
        self.write_global(&[(
            &["compaction", "enabled"],
            Some(&serde_json::json!(enabled)),
        )])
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
        if path.is_empty() {
            anyhow::bail!("empty settings path");
        }
        self.write_global(&[(path, value)])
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
        self.write_global(&[(&["defaultServiceTier"], Some(&serde_json::json!(name)))])
    }
    // -- persistence ---------------------------------------------------------

    /// Apply `changes` (top-level path -> value, `None` removes) to the global
    /// document under the lock, then reload the manager. Only the named paths
    /// are touched: a key another process changed meanwhile (a concurrent
    /// write from the CLI) is kept as it is on disk, never re-applied from
    /// this instance's startup snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error when the global settings file failed to parse (it is
    /// never overwritten then), is not a JSON object, or cannot be written.
    fn write_global(&mut self, changes: &[(&[&str], Option<&serde_json::Value>)]) -> Result<()> {
        // A scope whose file failed to parse is never written back: the
        // in-memory `global` is just a default, and rewriting the document
        // would destroy the user's file.
        if let Some(message) = &self.global_load_error {
            anyhow::bail!("the settings file failed to parse: {message}");
        }
        let mut refused: Option<String> = None;
        self.storage
            .with_lock(SettingsScope::Global, &mut |current| {
                // A missing document is an empty one; anything else that is
                // not a JSON object is refused, never silently replaced.
                let mut document = match current.as_deref().map(serde_json::from_str) {
                    None => serde_json::Map::new(),
                    Some(Ok(serde_json::Value::Object(map))) => map,
                    Some(Ok(_)) => {
                        refused = Some("the settings file is not a JSON object".to_string());
                        return None;
                    }
                    Some(Err(error)) => {
                        refused = Some(format!("the settings file failed to parse: {error}"));
                        return None;
                    }
                };
                migrate(&mut document);
                for (path, value) in changes {
                    let Some((last, parents)) = path.split_last() else {
                        refused = Some("empty settings path".to_string());
                        return None;
                    };
                    match value {
                        Some(value) => insert_path(&mut document, parents, last, value),
                        None => remove_path(&mut document, parents, last),
                    }
                }
                // A `null` is an unset key: the file only holds what is set.
                // A serialization failure must refuse (via `refused`, checked
                // by the caller before reload), never degrade to a silent
                // no-write that then reports success after reload.
                match serde_json::to_string_pretty(&without_nulls(serde_json::Value::Object(
                    document,
                ))) {
                    Ok(content) => Some(content),
                    Err(error) => {
                        refused = Some(format!("the settings failed to serialize: {error}"));
                        None
                    }
                }
            })?;
        if let Some(message) = refused {
            anyhow::bail!(message);
        }
        self.reload()
    }
}
