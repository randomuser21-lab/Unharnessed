//! `SettingsManager`: loads global + project settings, merges them, tracks
//! modified fields, and writes back only what this session changed.

use std::sync::Arc;

use super::load::from_value_lenient;
use super::merge::migrate;
use super::storage::{SettingsScope, SettingsStorage};
use super::types::Settings;

// The inherent impl is split across cohesive child modules at the same tree
// position (settings::manager::{constructors,getters,setters}); the pub methods
// stay on the facade-resident type and external callers resolve through it.
mod constructors;
mod getters;
mod setters;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone)]
pub struct SettingsError {
    pub scope: SettingsScope,
    pub message: String,
}

pub struct SettingsManager {
    storage: Arc<dyn SettingsStorage>,
    global: Settings,
    project: Settings,
    merged: Settings,
    runtime_overrides: Settings,
    errors: Vec<SettingsError>,
    /// Load failures per scope; a scope whose file failed to parse is never
    /// written back (the TS `save` guard against clobbering bad settings).
    global_load_error: Option<String>,
    project_load_error: Option<String>,
}

/// The value with every `null` object member removed, at any depth.
#[must_use]
pub fn without_nulls(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| (key, without_nulls(value)))
                .collect(),
        ),
        other => other,
    }
}

/// Set `parents.last` in the document; a parent that is missing or not an
/// object becomes an empty object first.
pub(super) fn insert_path(
    document: &mut serde_json::Map<String, serde_json::Value>,
    parents: &[&str],
    last: &str,
    value: &serde_json::Value,
) {
    match parents.split_first() {
        None => {
            document.insert(last.to_string(), value.clone());
        }
        Some((first, rest)) => {
            let entry = document
                .entry((*first).to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if !entry.is_object() {
                *entry = serde_json::Value::Object(serde_json::Map::new());
            }
            if let serde_json::Value::Object(child) = entry {
                insert_path(child, rest, last, value);
            }
        }
    }
}

/// Remove `parents.last` from the document, then each parent the removal
/// left empty.
pub(super) fn remove_path(
    document: &mut serde_json::Map<String, serde_json::Value>,
    parents: &[&str],
    last: &str,
) {
    match parents.split_first() {
        None => {
            document.remove(last);
        }
        Some((first, rest)) => {
            let Some(serde_json::Value::Object(child)) = document.get_mut(*first) else {
                return;
            };
            remove_path(child, rest, last);
            if child.is_empty() {
                document.remove(*first);
            }
        }
    }
}

/// One loaded scope: the leniently-parsed settings and the load error
/// (`Some` when the scope's document exists but could not be read or
/// parsed).
pub(super) fn load_scope(
    storage: &dyn SettingsStorage,
    scope: SettingsScope,
    errors: &mut Vec<SettingsError>,
) -> (Settings, Option<String>) {
    // The pure-read arm: a locked protocol read on any cache miss, the
    // process-cached copy on a hit (see `SettingsStorage::read`).
    let content = match storage.read(scope) {
        Ok(content) => content,
        Err(error) => {
            let message = error.to_string();
            errors.push(SettingsError {
                scope,
                message: message.clone(),
            });
            return (Settings::default(), Some(message));
        }
    };
    let Some(content) = content else {
        return (Settings::default(), None);
    };
    let value: serde_json::Value = match serde_json::from_str(&content) {
        Ok(value) => value,
        Err(error) => {
            let message = error.to_string();
            errors.push(SettingsError {
                scope,
                message: message.clone(),
            });
            return (Settings::default(), Some(message));
        }
    };
    // Migrate the raw document, then load leniently. A present document that
    // is not an object is a load error, not a silent default: its fields are
    // unreachable, and the caller must know before overwriting it.
    let serde_json::Value::Object(mut map) = value else {
        let message = "the settings file must contain a JSON object".to_string();
        errors.push(SettingsError {
            scope,
            message: message.clone(),
        });
        return (Settings::default(), Some(message));
    };
    migrate(&mut map);
    (from_value_lenient(&serde_json::Value::Object(map)), None)
}

/// The load log's path rendering: an absent path logs empty, never `None`.
pub(super) fn path_label(path: Option<&std::path::Path>) -> String {
    path.map_or_else(String::new, |path| path.display().to_string())
}

/// Number of top-level keys in a settings document (the load log's size cue).
pub(super) fn merged_key_count(settings: &Settings) -> usize {
    serde_json::to_value(settings)
        .map_or(0, |value| value.as_object().map_or(0, serde_json::Map::len))
}
