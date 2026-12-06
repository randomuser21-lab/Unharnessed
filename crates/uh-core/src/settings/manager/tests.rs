use std::sync::Arc;

use crate::settings::storage::{InMemorySettingsStorage, SettingsScope, SettingsStorage};
use crate::settings::types::{QueueModeSetting, Settings};
use crate::settings::SettingsManager;

#[test]
fn in_memory_loads_merges_and_saves() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    manager
        .set_default_model_and_provider("openai", "gpt-4")
        .unwrap();
    assert_eq!(manager.get_default_provider(), Some("openai"));
    assert_eq!(manager.get_default_model(), Some("gpt-4"));
    manager.reload().unwrap();
    assert_eq!(manager.get_default_model(), Some("gpt-4"));
}

/// The steering default is "all" (every queued steer co-delivers as
/// ONE turn at the next tool-call boundary) with "one-at-a-time"
/// selectable; the follow-up default stays "one-at-a-time".
#[test]
fn steering_mode_defaults_to_all_follow_ups_stay_one_at_a_time() {
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
    assert_eq!(manager.get_follow_up_mode(), QueueModeSetting::OneAtATime);
    manager
        .set_steering_mode(QueueModeSetting::OneAtATime)
        .unwrap();
    assert_eq!(
        manager.get_steering_mode(),
        QueueModeSetting::OneAtATime,
        "the explicit one-at-a-time setting still selects one-per-turn"
    );
}

#[test]
fn migrations_apply_on_load() {
    let storage: Arc<dyn SettingsStorage> = Arc::new(InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{ "queueMode": "all" }"#.into())
        })
        .unwrap();
    let manager = SettingsManager::from_storage(storage);
    assert_eq!(manager.get_steering_mode(), QueueModeSetting::All);
}

#[test]
fn wrong_typed_fields_never_fail_load() {
    let storage: Arc<dyn SettingsStorage> = Arc::new(InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| {
            Some(r#"{ "defaultProvider": 42, "auxiliaryModel": "openai/gpt-5.4" }"#.into())
        })
        .unwrap();
    let manager = SettingsManager::from_storage(storage);
    assert_eq!(manager.get_default_provider(), None);
    assert_eq!(manager.get_auxiliary_model(), Some("openai/gpt-5.4"));
}

#[test]
fn compaction_toggle_defaults_on_and_persists() {
    // TS getCompactionEnabled: absent -> true (auto-compaction is on
    // until the user opts out); setCompactionEnabled writes the global
    // scope, so the value survives a reload (a restarted session
    // re-seeds its flag from it).
    let mut manager = SettingsManager::in_memory(&Settings::default());
    assert!(manager.get_compaction_enabled());
    manager.set_compaction_enabled(false).unwrap();
    assert!(!manager.get_compaction_enabled());
    manager.reload().unwrap();
    assert!(!manager.get_compaction_enabled());
}

/// TS `getImageModel`: the `imageModel` reference reads trimmed, and
/// malformed values (empty/whitespace) behave as unset.
#[test]
fn image_model_reads_trimmed_or_unset() {
    let manager = SettingsManager::in_memory(&Settings {
        image_model: Some("  battery/mock-vision  ".to_string()),
        ..Settings::default()
    });
    assert_eq!(
        manager.get_image_model().as_deref(),
        Some("battery/mock-vision")
    );
    let manager = SettingsManager::in_memory(&Settings {
        image_model: Some("   ".to_string()),
        ..Settings::default()
    });
    assert_eq!(manager.get_image_model(), None);
    let manager = SettingsManager::in_memory(&Settings::default());
    assert_eq!(manager.get_image_model(), None);
}

/// Every persisted setter goes through `save_global`, including the
/// model switch and thinking-level writes from an admitted session. A
/// file that failed to parse must survive them byte for byte.
#[test]
fn a_global_save_never_overwrites_an_unparseable_file() {
    let corrupt = "{ this is not json";
    let storage: Arc<dyn SettingsStorage> = Arc::new(InMemorySettingsStorage::default());
    storage
        .with_lock(SettingsScope::Global, &mut |_| Some(corrupt.to_string()))
        .unwrap();
    let mut manager = SettingsManager::from_storage(Arc::clone(&storage));
    let error = manager
        .set_default_model_and_provider("openai", "gpt-4")
        .unwrap_err();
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
