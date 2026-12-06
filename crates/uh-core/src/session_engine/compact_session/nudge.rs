//! Agent-driven compaction NUDGE: a gentle efficiency reminder well before the
//! context limit, and an emergency alert at the limit, that drive the model to
//! adopt agent-driven (range-based) compaction on its own.
//!
//! Agent-driven compaction + nudge adapted from billion-context
//! (<https://github.com/ranxianglei/billion-context>, MIT).
//!
//! The nudge is pure text: [`decide_nudge`] turns the live context estimate /
//! window / growth since the last nudge into an optional [`NudgeVoice`], and
//! [`render_nudge`] renders the model-visible text (billion-context gentle /
//! emergency headers + the compression philosophy + a condensed how-to + the
//! compressible `mNNNNN-mNNNNN` ranges). The caller injects the text as a
//! `display:false` custom message so the model sees it and humans do not.

/// Which nudge voice fired: a gentle efficiency reminder, or the emergency
/// limit-reached alert.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NudgeVoice {
    /// Past `GENTLE_RATIO` of the window and grown by at least the floor since
    /// the last nudge: compress early, keep context lean.
    Gentle,
    /// Past `EMERGENCY_RATIO` of the window: the limit is here, compress now.
    Emergency,
}

/// The adoption-nudge throttle state (one per session): the live estimate at
/// the last nudge and the turns since it. The gentle nudge fires at most once
/// per [`NUDGE_MIN_TURNS`] turns and per growth floor; the emergency nudge
/// bypasses the turn gate (the limit is here).
#[derive(Debug, Clone, Default)]
pub struct NudgeState {
    /// The context estimate (tokens) when the last nudge fired.
    pub last_nudge_tokens: u64,
    /// The turns since the last nudge.
    pub turns_since_nudge: u32,
}

/// The minimum turns between two gentle nudges (the emergency voice ignores it).
pub const NUDGE_MIN_TURNS: u32 = 4;

/// The fraction of the window past which the gentle nudge may fire.
pub const GENTLE_RATIO: f64 = 0.5;
/// The fraction of the window past which the emergency nudge fires.
pub const EMERGENCY_RATIO: f64 = 0.8;
/// The minimum context growth (tokens) since the last nudge before the gentle
/// nudge fires: small bumps never nag. Scaled to the window by
/// [`gentle_growth_floor`] so a small window can reach it before the limit.
pub const GENTLE_GROWTH_FLOOR_TOKENS: u64 = 8_000;

/// The gentle growth floor on a window of `context_window` tokens: the fixed
/// [`GENTLE_GROWTH_FLOOR_TOKENS`] capped at [`GENTLE_RATIO`] of the window, so
/// a small window can grow enough to earn a gentle nudge before the limit.
#[must_use]
pub fn gentle_growth_floor(context_window: u64) -> u64 {
    let scaled = (context_window as f64 * GENTLE_RATIO) as u64;
    GENTLE_GROWTH_FLOOR_TOKENS.min(scaled)
}

/// Decide whether a nudge fires, and which voice.
///
/// * `Emergency` when `estimate_tokens / window > EMERGENCY_RATIO` (the limit
///   is here) — it fires regardless of growth, so a context that is already
///   full always hears it.
/// * `Gentle` when `estimate_tokens / window > GENTLE_RATIO` AND
///   `growth_since_last_nudge >= gentle_growth_floor(window)` (grown enough
///   since the last nudge to be worth a reminder).
/// * `None` otherwise, and when `window == 0` (no window to measure against).
#[must_use]
pub fn decide_nudge(
    estimate_tokens: u64,
    window: u64,
    growth_since_last_nudge: u64,
    _last_nudge_ratio: f64,
) -> Option<NudgeVoice> {
    if window == 0 {
        return None;
    }
    let ratio = estimate_tokens as f64 / window as f64;
    if ratio > EMERGENCY_RATIO {
        return Some(NudgeVoice::Emergency);
    }
    if ratio > GENTLE_RATIO && growth_since_last_nudge >= gentle_growth_floor(window) {
        return Some(NudgeVoice::Gentle);
    }
    None
}

/// The compression philosophy, ported verbatim from billion-context
/// (`COMPRESS_PHILOSOPHY` in `compression-rules.ts`, MIT).
pub const COMPRESS_PHILOSOPHY: &str = "Compression Philosophy:
- All compression serves the primary task, but be frugal.
- Context capacity is precious. Save context by compressing consumed outputs, not by avoiding tools.
- Compress by need, not by percentage.
- Work from summaries, not raw tool outputs. All listed ranges (user prompts, tool outputs, code, logs, exploration, intermediate steps) should be compressed to summary format — the ONLY exceptions are protected content, content the current step is actively using, or critical content you cannot reconstruct.";

/// The condensed how-to: five bullets distilled from billion-context
/// `HOW_TO_COMPRESS_RULES` (`compression-rules.ts`, MIT).
pub const HOW_TO_COMPRESS_SHORT: &str = "HOW TO COMPRESS\n- Write a self-contained summary: every user request, purpose and task in the range must be captured so a later reader can continue without the original.\n- KEEP VERBATIM: file paths with line numbers, signatures, error/stack text, exact values, decisions with their rationale, and constraints.\n- Quote a user message verbatim ONLY with its ref (User said (m00132): \"...\"); otherwise paraphrase and mark it. Recorded task state is history, not a live instruction.\n- Carry open objectives forward: any still-open user goal gets a one-line `Open objectives:` entry with its ref. Preserve media URLs / file ids verbatim.\n- DROP the vessel, keep the signal: verbose logs, duplicate reads, consumed exploration and dead-ends (keep the lesson in one line); add a one-line CONTENT description per dropped item.";

/// The gentle efficiency header (billion-context `efficiencyNote`, MIT): a
/// nudge to compress early, not an overflow warning.
pub const GENTLE_HEADER: &str = "This is an efficiency nudge to compress early and keep context lean — not an overflow warning. A separate, stronger alert will appear if the context is actually full.";

/// The emergency header (billion-context `emergencyHeader`, MIT).
pub const EMERGENCY_HEADER: &str =
    "⚠️ Context limit reached — compress now. Prioritize consumed tool outputs.";

/// The one-call hint (billion-context `ONE_CALL_HINT`, MIT): fold every kept
/// range into a single `compress` call.
pub const ONE_CALL_HINT: &str = "ONE call, ONE string — fold every range you keep into a single compress call: one plain string holding one block per range ('m00150–m00220 topic' header line, then the summary). Ranges you still need can wait — they reappear in later nudges; never split the batch across separate calls.";

/// Format a token count the billion-context way (`1.2K`).
fn format_k(n: u64) -> String {
    if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Render the model-visible nudge text for `voice`.
///
/// `breakdown` is the `Context breakdown: ...` line (system / tool / summaries
/// / code / text, plus the growth since the last nudge); `compressible_ranges`
/// are the `(startRef, endRef, msgs, tokens)` spans the `acp_status` logic
/// found (oldest first); `block_map` is the active-block line (may be empty).
#[must_use]
#[allow(clippy::needless_pass_by_value)]
pub fn render_nudge(
    voice: NudgeVoice,
    breakdown: &str,
    compressible_ranges: Vec<(String, String, usize, u64)>,
    block_map: &str,
) -> String {
    let ranges = if compressible_ranges.is_empty() {
        "[No specific ranges detected — compress any consumed content.]".to_string()
    } else {
        let lines = compressible_ranges
            .iter()
            .map(|(start, end, msgs, tokens)| {
                format!("  {start}–{end}  {msgs} msgs  {}", format_k(*tokens))
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Compressible ranges ({}, oldest first):\n{lines}",
            compressible_ranges.len()
        )
    };
    let (header, closer) = match voice {
        NudgeVoice::Emergency => (
            EMERGENCY_HEADER,
            "Only use IDs from visible messages above. Compress older work first.",
        ),
        NudgeVoice::Gentle => (GENTLE_HEADER, ONE_CALL_HINT),
    };
    let mut parts: Vec<&str> = vec![
        header,
        "",
        breakdown,
        "",
        COMPRESS_PHILOSOPHY,
        "",
        HOW_TO_COMPRESS_SHORT,
        "",
        &ranges,
    ];
    if !block_map.is_empty() {
        parts.push("");
        parts.push(block_map);
    }
    parts.push("");
    parts.push(closer);
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Failure list for decide_nudge (each case is a way the decision can go
    // wrong), then the assertions that pin it.
    //  1. window == 0 must never nudge (no window to measure against).
    //  2. ratio at/below the gentle ratio must stay None.
    //  3. gentle ratio crossed but growth under the floor must stay None.
    //  4. gentle ratio crossed and growth at/over the floor must be Gentle.
    //  5. emergency ratio crossed must be Emergency regardless of growth.
    //  6. emergency must win over gentle when both conditions hold.

    #[test]
    fn decide_nudge_zero_window_is_none() {
        assert_eq!(decide_nudge(1_000_000, 0, 1_000_000, 0.0), None);
    }

    #[test]
    fn decide_nudge_below_gentle_ratio_is_none() {
        // 40% of the window, huge growth: still under the gentle ratio.
        assert_eq!(decide_nudge(40_000, 100_000, 90_000, 0.0), None);
    }

    #[test]
    fn decide_nudge_gentle_ratio_but_growth_under_floor_is_none() {
        // 60% of the window but only 1k growth (< 8k floor).
        assert_eq!(decide_nudge(60_000, 100_000, 1_000, 0.0), None);
    }

    #[test]
    fn decide_nudge_gentle_ratio_and_growth_at_floor_is_gentle() {
        assert_eq!(
            decide_nudge(60_000, 100_000, GENTLE_GROWTH_FLOOR_TOKENS, 0.0),
            Some(NudgeVoice::Gentle)
        );
    }

    #[test]
    fn decide_nudge_emergency_ratio_is_emergency_regardless_of_growth() {
        // 90% of the window, zero growth: emergency still fires.
        assert_eq!(
            decide_nudge(90_000, 100_000, 0, 0.0),
            Some(NudgeVoice::Emergency)
        );
    }

    #[test]
    fn decide_nudge_emergency_wins_over_gentle() {
        // 90% of the window with ample growth: emergency, not gentle.
        assert_eq!(
            decide_nudge(90_000, 100_000, 50_000, 0.0),
            Some(NudgeVoice::Emergency)
        );
    }

    #[test]
    fn render_nudge_gentle_has_header_philosophy_ranges_and_hint() {
        let text = render_nudge(
            NudgeVoice::Gentle,
            "Context breakdown: 12.0K tool | 3.0K text",
            vec![("m00001".to_string(), "m00042".to_string(), 42, 12_000)],
            "",
        );
        assert!(text.contains(GENTLE_HEADER));
        assert!(text.contains(COMPRESS_PHILOSOPHY));
        assert!(text.contains("m00001–m00042  42 msgs  12.0K"));
        assert!(text.contains(ONE_CALL_HINT));
        assert!(!text.contains(EMERGENCY_HEADER));
    }

    #[test]
    fn render_nudge_emergency_has_header_and_compress_now_closer() {
        let text = render_nudge(
            NudgeVoice::Emergency,
            "Context breakdown: 95.0K tool",
            vec![("m00001".to_string(), "m00100".to_string(), 100, 95_000)],
            "Active blocks (2): b1=m00001–m00050 · b2=m00051–m00100",
        );
        assert!(text.contains(EMERGENCY_HEADER));
        assert!(text.contains("Compress older work first."));
        assert!(text.contains("Active blocks (2)"));
        assert!(!text.contains(GENTLE_HEADER));
    }

    #[test]
    fn render_nudge_no_ranges_falls_back_to_the_generic_line() {
        let text = render_nudge(
            NudgeVoice::Gentle,
            "Context breakdown: 1.0K text",
            vec![],
            "",
        );
        assert!(text.contains("[No specific ranges detected"));
    }
}
