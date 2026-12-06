//! Whole-branch accounting older than the retained suffix.

use serde::{Deserialize, Serialize};

/// Whole-branch accounting older than the retained suffix.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct WindowStats {
    pub total_messages: u64,
    pub user_messages: u64,
    pub assistant_messages: u64,
    pub tool_results: u64,
    pub tool_calls: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(with = "super::window_cache::float_bits")]
    pub cost: f64,
}

/// One older-path assistant row's spend-relevant usage: the walk records
/// raw rows, and an attribution targeting the row replaces it with the
/// cumulative aggregate before the totals sum (TS
/// `applyChildUsageAttributions` over the discarded prefix).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct OlderPathUsage {
    pub(super) input: u64,
    pub(super) output: u64,
    pub(super) cache_read: u64,
    pub(super) cache_write: u64,
    pub(super) cost: f64,
}

impl OlderPathUsage {
    pub(super) fn from_usage(usage: &serde_json::Value) -> Self {
        let field = |name: &str| {
            usage
                .get(name)
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default()
        };
        Self {
            input: field("input"),
            output: field("output"),
            cache_read: field("cacheRead"),
            cache_write: field("cacheWrite"),
            cost: usage
                .get("cost")
                .and_then(|cost| cost.get("total"))
                .and_then(serde_json::Value::as_f64)
                .unwrap_or_default(),
        }
    }
}

impl OlderPathUsage {
    /// Build from a typed [`uh_types::ai::Usage`] (the single-parse walk's
    /// assistant rows): the same fields the raw-`Value` path reads, without
    /// re-serializing the row to JSON.
    pub(super) fn from_usage_struct(usage: &uh_types::ai::Usage) -> Self {
        Self {
            input: usage.input,
            output: usage.output,
            cache_read: usage.cache_read,
            cache_write: usage.cache_write,
            cost: usage.cost.total.0,
        }
    }
}
