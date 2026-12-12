//! Settings subsystem: typed settings documents, global/project storage,
//! legacy migrations, and the manager.

pub(crate) mod accessors;
pub(crate) mod load;
pub(crate) mod manager;
pub(crate) mod merge;
pub(crate) mod storage;
pub(crate) mod types;

pub use manager::{without_nulls, SettingsError, SettingsManager};
pub use storage::{
    FileSettingsStorage, InMemorySettingsStorage, SettingsScope, SettingsStorage, CONFIG_DIR_NAME,
};
pub use types::{
    CompactionPreset, CompactionSettings, CostSettings, ModelInstructions, QueueModeSetting,
    Settings, ThinkingLevelSetting,
};
