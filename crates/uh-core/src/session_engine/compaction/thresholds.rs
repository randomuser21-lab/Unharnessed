//! The effective compaction threshold and the trigger checks (TS
//! `shouldCompact` plus the Rust combined input+output ceiling).

use super::{
    CompactionSettings, COMBINED_LIMIT_HEADROOM_FLOOR, COMPACT_THRESHOLD_RATIO,
    DEFAULT_CONTEXT_WINDOW,
};

/// The effective compaction threshold: the earlier of two ceilings.
///
/// 1. PERCENTAGE — `context_window * COMPACT_THRESHOLD_RATIO`: estimate
///    drift on large windows must not ride the last 5% of the window.
/// 2. COMBINED-LIMIT — `context_window - max_output_tokens - headroom`:
///    combined-limit providers reject `input + requested output >
///    contextWindow` (the live 400: 1,017,457 input + 32,000 requested
///    output on a 1,048,576 window), so the trigger fires while the next
///    request's output budget still fits. `headroom` is
///    `max(reserve_tokens, COMBINED_LIMIT_HEADROOM_FLOOR)`, covering the
///    chars/4 estimate error.
///
/// The TS `shouldCompact` checks only `contextWindow - reserveTokens`
/// (compaction.ts:223); reserving the output budget is a deliberate
/// Rust-side fix — without it a request can overflow while the trigger
/// says "not due". A window of 0 (unknown) falls back to
/// [`DEFAULT_CONTEXT_WINDOW`], and a combined ceiling that saturates to 0
/// (window <= `max_output` + headroom) falls back to the percentage ceiling:
/// returning 0 there disabled the trigger, but compaction is the only thing
/// that frees room, so it must stay able to fire.
#[must_use]
pub fn compaction_threshold(
    context_window: u64,
    max_output_tokens: u64,
    settings: &CompactionSettings,
) -> u64 {
    // An unknown window (0) falls back to a sane default rather than
    // disabling compaction: the trigger still has a ceiling to fire on.
    let window = if context_window == 0 {
        DEFAULT_CONTEXT_WINDOW
    } else {
        context_window
    };
    let percentage = (window as f64 * COMPACT_THRESHOLD_RATIO) as u64;
    let headroom = settings.reserve_tokens.max(COMBINED_LIMIT_HEADROOM_FLOOR);
    let combined = window
        .saturating_sub(max_output_tokens)
        .saturating_sub(headroom);
    // A non-positive combined ceiling means the window cannot fit the
    // requested output plus headroom at all (window <= max_output +
    // headroom). Returning 0 there disabled the trigger entirely: the
    // percentage ceiling is the conservative fallback (compaction is the
    // only thing that frees room, so it must stay able to fire).
    if combined == 0 {
        percentage
    } else {
        percentage.min(combined)
    }
}

/// Whether compaction should trigger.
#[must_use]
pub fn should_compact(
    context_tokens: u64,
    context_window: u64,
    max_output_tokens: u64,
    settings: &CompactionSettings,
) -> bool {
    if !settings.enabled {
        return false;
    }
    // `compaction_threshold` substitutes a sane default window for 0, so an
    // unknown window still compacts (a disabled trigger can never recover).
    let threshold = compaction_threshold(context_window, max_output_tokens, settings);
    threshold > 0 && context_tokens > threshold
}

/// The output room the threshold keeps free for the session's next model
/// call ([`uh_ai::compaction_output_reserve`]): the model's max output capped
/// at 32,000, plus the thinking budget budget-folding providers
/// (Anthropic/Bedrock models without adaptive thinking) add on top of it for
/// the session's reasoning level, capped at the model's declared max output;
/// 0 when the model declares no max output. Requests ask for more while the
/// context leaves room, clamped to that room.
#[must_use]
pub fn output_reserve(
    model: &uh_types::ai::Model,
    thinking: uh_types::ai::ModelThinkingLevel,
) -> u64 {
    uh_ai::compaction_output_reserve(model, thinking)
}
