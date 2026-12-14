//! Context compaction: pure decision logic. Port of core/compaction/compaction.ts
//! (token estimation, cut points, summarization prompts). The LLM summarizer
//! call and file-op details land with the provider integration slice.

/// Default compaction settings (TS `DEFAULT_COMPACTION_SETTINGS`).
pub const DEFAULT_RESERVE_TOKENS: u64 = 16_384;
pub const DEFAULT_KEEP_RECENT_TOKENS: u64 = 20_000;

/// The percentage of the context window past which a threshold compaction
/// always fires (guards estimate drift on large windows).
pub const COMPACT_THRESHOLD_RATIO: f64 = 0.95;

/// The fraction of the context window past which an early compaction may
/// fire, once the context has grown enough since the last compaction (see
/// [`COMPACT_GROWTH_FLOOR_TOKENS`]). Fires before the 0.95 backstop so a
/// long tool-heavy turn compacts while there is still headroom.
pub const COMPACT_TRIGGER_RATIO: f64 = 0.45;

/// The minimum context growth (tokens) since the last compaction before the
/// [`COMPACT_TRIGGER_RATIO`] early trigger fires: small bumps under the
/// 0.95 backstop never compact. The fixed floor is far too large for small
/// windows (50k is >=45% of a 128k window), so the early arm scales it to
/// the window via [`compact_growth_floor`].
pub const COMPACT_GROWTH_FLOOR_TOKENS: u64 = 50_000;

/// The growth floor the early arm uses on a window of `context_window`
/// tokens: the fixed [`COMPACT_GROWTH_FLOOR_TOKENS`] capped at
/// [`COMPACT_TRIGGER_RATIO`] of the window. Without the cap the fixed 50k
/// floor is unreachable on small windows — the early trigger fires past
/// 45% of the window, so a 50k floor on a <=128k window leaves no room to
/// grow that far before the 0.95 backstop.
#[must_use]
pub fn compact_growth_floor(context_window: u64) -> u64 {
    let scaled = (context_window as f64 * COMPACT_TRIGGER_RATIO) as u64;
    COMPACT_GROWTH_FLOOR_TOKENS.min(scaled)
}

/// The smallest headroom kept under the combined input+output ceiling (the
/// chars/4 estimate error); `reserve_tokens` raises it when larger.
pub const COMBINED_LIMIT_HEADROOM_FLOOR: u64 = 4_096;

/// The window assumed when a model declares none (`context_window == 0`):
/// a conservative default so an unknown window compacts instead of
/// disabling the trigger. 128k matches the smallest common modern window.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 131_072;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompactionSettings {
    pub enabled: bool,
    /// Headroom under the combined input+output ceiling (a floor of
    /// [`COMBINED_LIMIT_HEADROOM_FLOOR`]): combined-limit providers reject
    /// `input + requested output > contextWindow`, so the trigger fires
    /// before the requested output budget no longer fits.
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

impl Default for CompactionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
        }
    }
}

/// What a session has used: its context against the model's window and
/// the automatic compaction's threshold, and what the conversation cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionUsage {
    /// [`measured_context_tokens`] over the live context.
    pub tokens: Option<u64>,
    pub context_window: u64,
    /// [`compaction_threshold`]; `None` when automatic compaction is off.
    pub compact_at: Option<u64>,
    /// Dollars, over the active branch.
    pub cost: f64,
    /// Prompt tokens each reply could reuse from the request before it,
    /// and those it did (`SessionManager::branch_usage_totals`).
    pub cache_reusable: u64,
    pub cache_reused: u64,
    /// Dollars the cache reads saved, at each reply's own prices.
    pub cache_saved: f64,
    /// Mean time-to-first-token over the session's completed requests
    /// (`None` until one completes with a first token).
    pub avg_ttft_ms: Option<f64>,
    /// Mean output throughput over the session, in tokens per second
    /// (`None` until a completed request produced output).
    pub avg_tokens_per_sec: Option<f64>,
}

/// The folding budgets a `compaction.preset` stands for, as **defaults**: the
/// preset only picks where the balance sits between the summary budget
/// (`reserveTokens`) and the served tail (`keepRecentTokens`).
///
/// `conservative` keeps more (a larger reserve and a larger resident tail),
/// `aggressive` folds earlier and keeps less, `balanced` is the engine's
/// historical default. An explicitly set knob always wins over the preset (a
/// preset is a default, never an override — see [`resolve_settings`]).
#[must_use]
pub fn preset_budgets(preset: crate::settings::CompactionPreset) -> (u64, u64) {
    match preset {
        crate::settings::CompactionPreset::Balanced => {
            (DEFAULT_RESERVE_TOKENS, DEFAULT_KEEP_RECENT_TOKENS)
        }
        // Half the default reserve and tail: fold earlier, keep less resident.
        crate::settings::CompactionPreset::Aggressive => (8_192, 10_000),
        // 1.5x the reserve and 1.6x the tail: fold later, keep more resident.
        crate::settings::CompactionPreset::Conservative => (24_576, 32_768),
    }
}

/// The engine's resolved compaction settings: `compaction.preset` supplies the
/// two budgets, and each knob the user set explicitly wins over it (left to
/// right, independently — setting the tail must not discard the preset's
/// reserve).
/// The largest reserve / kept-tail budget a persisted setting may name:
/// above any single model's window today, below the range where budget
/// arithmetic (0.8x reserve + request estimate) can overflow. An unclamped
/// persisted `u64::MAX` reserve turned every summarizer budget into a
/// provider-rejected absurdity and the threshold headroom into a saturating
/// subtraction to zero.
pub const MAX_BUDGET_TOKENS: u64 = 1_048_576;

#[must_use]
pub fn resolve_settings(raw: &crate::settings::CompactionSettings) -> CompactionSettings {
    let (preset_reserve, preset_keep_recent) = preset_budgets(raw.preset.unwrap_or_default());
    CompactionSettings {
        enabled: raw.enabled.unwrap_or(true),
        reserve_tokens: raw
            .reserve_tokens
            .unwrap_or(preset_reserve)
            .min(MAX_BUDGET_TOKENS),
        keep_recent_tokens: raw
            .keep_recent_tokens
            .unwrap_or(preset_keep_recent)
            .min(MAX_BUDGET_TOKENS),
    }
}

// The concern children of this pure-decision module: the token estimate,
// the threshold arithmetic, the message-anchored due check, the cut-point
// search and the summarizer prompt templates. The facade re-exports every
// item the compaction callers reach through `compaction::` (the same
// paths as before the split).
mod cut_points;
mod estimate;
mod summarization;
mod thresholds;
mod tokens;

pub use cut_points::{cut_point_at_or_before, find_cut_point, CutPointResult};
pub use estimate::{
    estimate_context_tokens, estimate_tokens_with_fold_savings, measured_context_tokens,
    measured_context_tokens_with_fold_savings, post_compaction_tokens, threshold_compaction_due,
    threshold_compaction_due_with_fold_savings, ContextTokensEstimate,
};
pub use summarization::{build_summarization_prompt, TURN_PREFIX_SUMMARIZATION_PROMPT};
pub use thresholds::{compaction_threshold, output_reserve, should_compact};
pub(crate) use tokens::TokenCount;
pub use tokens::{calculate_context_tokens, estimate_tokens, get_last_assistant_usage};

#[cfg(test)]
mod tests;
