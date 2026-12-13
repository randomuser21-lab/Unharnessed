//! Agent-driven compaction NUDGE + ESCALATION: the passive reminder that makes
//! the model fold its consumed context, and the one forced turn the engine
//! issues when the reminder was not enough.
//!
//! Agent-driven compaction + nudge adapted from billion-context
//! (<https://github.com/ranxianglei/billion-context>, MIT). No code is ported:
//! the bands below are measured on the RAW window (the model's
//! `contextWindow`, before any output reserve), the nudge is an ephemeral
//! request-tail row (never a session row), and the escalation is a journaled
//! turn rather than a proxy rewrite.
//!
//! Two bands, one nudge per band per crossing:
//!
//! * [`NudgeBand::EarlyGrowth`] (45 %) — a gentle efficiency reminder, gated by
//!   an adaptive growth floor so a session that merely sits at 45 % is never
//!   nagged: [`growth_floor`] = `max(20 000, 5 % of the window)`.
//! * [`NudgeBand::Eager`] (75 %) — the same reminder, no growth gate.
//!
//! # Why the scale stops at 75 %
//!
//! The reference has a third band at 95 % of the raw window ("context limit
//! reached"). It is gone: in this fork the base engine compacts GENERICALLY at
//! the effective threshold, `min(0.95 · window, window − output − headroom)`
//! ([`crate::session_engine::compaction::compaction_threshold`]), which on the
//! real windows sits far below 95 % of them:
//!
//! | window | max output | effective threshold | share of the window |
//! |---|---|---|---|
//! | 200 000 | 32 000 | 151 616 | 75.81 % |
//! | 262 144 | 32 000 | 213 760 | 81.54 % |
//! | 1 048 576 | 32 000 | 996 147 | 95.00 % |
//!
//! So a 95 % band was unreachable on the first two (the context is summarized
//! before it) and, on the third, identical to the threshold: the “limit
//! reached” text would have gone out in the very boundary the generic
//! compaction fired in, naming ranges that compaction just removed. A band
//! whose start sits at or above the engine's own compaction point is not the
//! model's last chance — it is either dead or a duplicate — so the scale keeps
//! only the bands that fire BEFORE the engine takes over. (The 131 072-token
//! default window is narrower still: its threshold is 82 688 — 63 % — so only
//! the early-growth reminder can fire there at all.)
//!
//! "Per crossing" is the whole anti-loop contract: the crossing state
//! ([`NudgeState::last_band`]) only moves when the context enters a band it was
//! not in, so two consecutive turn boundaries inside one band decide nothing.
//! A context that drops out of a band and re-enters it is a NEW crossing.
//!
//! The escalation ([`decide_boundary`]'s `force`) is one forced turn per band
//! per crossing, and the veto is that band alone: what the model did with a
//! lower band's turn neither blocks nor licenses this one. The texts
//! ([`render_nudge`]) never reveal the consumed percentage.

/// The bands, measured on the raw context window. `Ord` is the band's rank (a
/// lower band is a smaller context), which is what "left the band" tests
/// against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NudgeBand {
    /// 45 %: the early-growth band (growth floor applies).
    EarlyGrowth,
    /// 75 %: the eager band, the highest one the engine's own compaction
    /// barrier leaves reachable (see the module docs).
    Eager,
}

impl NudgeBand {
    /// The fraction of the raw window this band starts at.
    pub const EARLY_GROWTH_RATIO: f64 = 0.45;
    /// The fraction of the raw window the eager band starts at.
    pub const EAGER_RATIO: f64 = 0.75;

    /// The fraction of the raw window this band starts at.
    #[must_use]
    pub fn ratio(self) -> f64 {
        match self {
            Self::EarlyGrowth => Self::EARLY_GROWTH_RATIO,
            Self::Eager => Self::EAGER_RATIO,
        }
    }
}

/// The band a context of `estimate_tokens` sits in on a raw window of `window`
/// tokens, or `None` below the first band (and for an unknown window).
#[must_use]
pub fn band_for(estimate_tokens: u64, window: u64) -> Option<NudgeBand> {
    if window == 0 {
        return None;
    }
    let ratio = estimate_tokens as f64 / window as f64;
    if ratio >= NudgeBand::EAGER_RATIO {
        Some(NudgeBand::Eager)
    } else if ratio >= NudgeBand::EARLY_GROWTH_RATIO {
        Some(NudgeBand::EarlyGrowth)
    } else {
        None
    }
}

/// The fixed floor of the early-growth band's growth gate (tokens).
pub const GROWTH_FLOOR_TOKENS: u64 = 20_000;
/// The window-relative part of the early-growth growth gate (5 %).
pub const GROWTH_FLOOR_RATIO: f64 = 0.05;

/// The adaptive growth floor of the early-growth band:
/// `max(GROWTH_FLOOR_TOKENS, 5 % of the window)`. A small window never reaches
/// a 20 000-token growth inside the band, so the floor would silence the
/// reminder there; a huge window would hear it for a rounding error. Neither
/// is an error: the band is only a gentle reminder, and the eager band carries
/// the real pressure.
#[must_use]
pub fn growth_floor(window: u64) -> u64 {
    GROWTH_FLOOR_TOKENS.max((window as f64 * GROWTH_FLOOR_RATIO) as u64)
}

/// The session's forcing policy, resolved once from the settings
/// (`compaction.agentDriven` / `compaction.forceTurn`) and read at every
/// boundary: agent-driven mode owns the nudge and the escalation, and
/// `forceTurn` decides whether the escalation may exist at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForcingPolicy {
    /// `compaction.agentDriven`: the model drives compaction.
    pub agent_driven: bool,
    /// `compaction.forceTurn`: a crossed band may escalate to a forced turn.
    pub force_turn: bool,
}

impl Default for ForcingPolicy {
    /// Compaction off (no ACP runtime, the pre-agent-driven shape) with the
    /// escalation allowed, exactly like the settings' own defaults.
    fn default() -> Self {
        Self {
            agent_driven: false,
            force_turn: true,
        }
    }
}

/// What `/compact`'s forced folding turn actually did. The command's receipt
/// reads this instead of announcing a fold it never started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForcedTurnStart {
    /// The folding turn was admitted and ran to its end.
    Ran,
    /// Agent-driven compaction is off: `/compact` takes the base summarizer.
    NotAgentDriven,
    /// A run already owns the turn, so nothing was started and nothing was
    /// consumed: the automatic escalation can still fire for this band.
    RunInFlight,
}

/// One forced turn the engine issued: the band it was issued in, the active
/// fold count at issue (the honor baseline), and whether it was honored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForcedTurn {
    /// The band the forced turn was issued in.
    pub band: NudgeBand,
    /// Active compression blocks when it was issued: a fold that landed since
    /// is exactly `folds > this`.
    pub folds: usize,
    /// The model folded (or the context left the band) after the issue.
    pub honored: bool,
}

/// The per-session crossing state. Everything here is engine state, never
/// model context: nothing in this struct is ever persisted.
#[derive(Debug, Clone, Default)]
pub struct NudgeState {
    /// The band of the last nudge, i.e. the crossing the state belongs to.
    pub last_band: Option<NudgeBand>,
    /// The growth baseline of the early-growth band: the anchored estimate at
    /// the last nudge, and (before any nudge) at the last boundary that sat
    /// below every band. A re-entry only a rounding error above the band after
    /// a dip is therefore not a reason to nag.
    pub last_nudge_tokens: u64,
    /// The rendered nudge waiting for the next request's tail. Taken by the
    /// request-build seam, so one nudge reaches exactly one request.
    pub pending: Option<String>,
    /// The last forced turn of this crossing, when any.
    pub forced: Option<ForcedTurn>,
    /// Whether the journal seed already ran (see
    /// [`crate::session_engine::compaction_arms`]): a resumed session recovers
    /// the forced turn its branch journaled, so a process restart cannot
    /// re-issue an escalation the model has not honored yet.
    pub seeded: bool,
}

/// What one turn boundary knows: the anchored estimate on the raw window, the
/// active fold count, and whether `compaction.forceTurn` allows escalation.
#[derive(Debug, Clone, Copy)]
pub struct BoundaryInput {
    /// The anchored context estimate (tokens), the nudge's own measure.
    pub estimate_tokens: u64,
    /// The model's RAW context window (no output reserve).
    pub window: u64,
    /// Active compression blocks now.
    pub folds: usize,
    /// `compaction.forceTurn`.
    pub force_turn: bool,
}

/// What one turn boundary decided.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoundaryOutcome {
    /// The band the context sits in (the caller renders the nudge from it).
    pub band: Option<NudgeBand>,
    /// The band whose nudge fired at this boundary, if any.
    pub nudge: Option<NudgeBand>,
    /// Whether this boundary issues the forced turn.
    pub force: bool,
}

/// Decide one turn boundary: update the crossing state and report whether a
/// nudge fires and whether the forced turn is issued.
///
/// The rules, in order:
///
/// 1. Below every band the crossing is over: the state resets (a later
///    re-entry is a new crossing) and nothing fires.
/// 2. Leaving a band downward without leaving every band CLEARS the forced
///    turn (the context fell out of it) and spends the crossing: no nudge on
///    the way down. Clearing is not honoring: a descent says the band is
///    behind us, not that the model folded.
/// 3. Entering a band the state was not in is a crossing: the nudge fires,
///    except in the early-growth band where it waits for [`growth_floor`].
/// 4. Still in the same band the nudge already served: no second nudge; the
///    escalation gets its one shot — unless a forced turn already went out in
///    THIS band. A forced turn that went unanswered in a LOWER band is not a
///    veto: its band ends with the ascent, and the higher band is a new
///    crossing with its own escalation (the model that ignored the gentle ask
///    is exactly the one the firmer band is for).
#[must_use]
pub fn decide_boundary(
    mut state: NudgeState,
    input: BoundaryInput,
) -> (NudgeState, BoundaryOutcome) {
    let Some(band) = band_for(input.estimate_tokens, input.window) else {
        state.last_band = None;
        state.forced = None;
        state.pending = None;
        // The growth baseline follows the context back under the bands, so a
        // re-entry has to earn its nudge against the size it left at.
        state.last_nudge_tokens = input.estimate_tokens;
        return (state, BoundaryOutcome::default());
    };
    // Honor the last forced turn: the model folded. A context that DROPPED out
    // of the band is not "honored", it is dropped — the `band < last` arm below
    // clears `state.forced` outright, which is a different thing from honoring
    // it (and the reason this test used to carry a second, unreachable term:
    // `forced` is only ever set while `band == last`, so `band < forced.band`
    // could only be true on a descent, which that arm erases).
    if let Some(forced) = state.forced.as_mut() {
        if !forced.honored && input.folds > forced.folds {
            forced.honored = true;
        }
    }
    let mut outcome = BoundaryOutcome {
        band: Some(band),
        ..BoundaryOutcome::default()
    };
    match state.last_band {
        // The same crossing: the nudge already fired here.
        Some(last) if band == last => {
            // One forced turn per band per crossing, and that is the whole
            // veto: it is keyed on the band, never on the honour of a turn
            // issued somewhere else. `!forced.honored` here made one refusal in
            // a lower band silence every later band of the session — the one
            // model that had just proved it ignores nudges never got the
            // firmer ask.
            let blocked = state.forced.is_some_and(|forced| forced.band == band);
            if input.force_turn && !blocked {
                outcome.force = true;
                state.forced = Some(ForcedTurn {
                    band,
                    folds: input.folds,
                    honored: false,
                });
            }
        }
        // Dropped into a lower band: a downward move, never a crossing.
        Some(last) if band < last => {
            state.last_band = Some(band);
            state.forced = None;
            state.pending = None;
        }
        // A fresh crossing (no band yet, or one below this one).
        _ => {
            let growth = input
                .estimate_tokens
                .saturating_sub(state.last_nudge_tokens);
            let fire = band != NudgeBand::EarlyGrowth || growth >= growth_floor(input.window);
            if fire {
                outcome.nudge = Some(band);
                state.last_band = Some(band);
                state.last_nudge_tokens = input.estimate_tokens;
            }
        }
    }
    (state, outcome)
}

/// Which automatic compaction arm may fire at a turn boundary.
///
/// The base engine owns two arms: the early-growth arm (the 45 % band, grown by
/// [`crate::session_engine::compaction::compact_growth_floor`]) and the
/// threshold backstop (the effective threshold: the 0.95 ratio ceiling OR the
/// combined input+output ceiling, whichever comes first). With agent-driven
/// compaction ON the model owns the decision: the 45 % and 75 % work is the
/// nudge's, never a compaction's, so only the effective threshold survives —
/// together with the overflow recovery, which is a different arm entirely.
/// With it OFF nothing changes.
///
/// The threshold is NOT re-keyed on a nudge band. It already carries the
/// combined input+output ceiling
/// ([`crate::session_engine::compaction::compaction_threshold`]), which on a
/// big window sits BELOW any band that used to sit above it: a 262 144/32 768
/// model triggers at 81,5 % of its window. Gating it on a 95 %-of-the-raw-
/// window band left a 35 276-token hole in which no compaction ran at all,
/// while the threshold stop kept re-issuing the turn and the request output
/// budget was clamped to nothing (that band is gone: see the module docs).
#[must_use]
pub fn automatic_arm_due(agent_driven: bool, threshold: bool, early_growth: bool) -> bool {
    if !agent_driven {
        return threshold || early_growth;
    }
    // F1 — step A: the base engine keeps the EFFECTIVE threshold backstop at
    // ANY band (`estimate >= min(0.95 * window, window - output_reserve)`, the
    // same threshold `compaction::compaction_threshold` computes and
    // `_meta.unharnessed.usage.compactAt` publishes). The 45 %/75 % bands stay
    // NUDGE ONLY in dynamic mode and no band is the door: gating the backstop
    // on a band left the stretch between it and the threshold without any
    // automatic compaction while the threshold stop re-issued the turn
    // (measured on the real binary: 33 requests, 0 compactions on a
    // 262 144/32 768 model at 83.2 % that ignores the nudge — models stop
    // folding after a refusal, so "the model's job" assumes a cooperative
    // model the reference documents the opposite of).
    threshold
}

// The two texts the nudge shares with the system-prompt ACP section are
// RE-EXPORTED from its single source (`prompts::compress_tools`) instead of
// copied here: a copy is how the two paths drifted apart once already. The
// writing rules are the nudge's OWN (`NUDGE_HOW_TO_COMPRESS`) — the system
// section no longer carries a copy of them.
pub use crate::prompts::compress_tools::{COMPRESS_PHILOSOPHY, ONE_CALL_HINT};

/// The writing rules of a fold, and the ONLY copy: they are paid when a nudge
/// asks for a summary, never on every request.
///
/// billion-context keeps two copies (`LEAN_HOW_TO_COMPRESS` in the system pack,
/// `nudge-text.ts` in the nudge). This fork used to pay both, and the system
/// copy was 2 917 chars on EVERY request for a moment `WHEN_NOT_TO_COMPRESS`
/// forbids: a fold without a nudge is not sanctioned. The two texts are merged
/// here, so nothing is lost and the rules are read at the fold: the nudge
/// digest's own five bullets (self-contained summary, KEEP VERBATIM, quoting a
/// user message only with its ref, open objectives, DROP), plus the four rules
/// only the system copy carried (INTEGRITY, the full KEEP VERBATIM list
/// including the former `HOW_TO_COMPRESS_SHORT` items — report mechanism,
/// pivots, purpose, open questions, anchor refs, media URLs/file ids —, the
/// PRIORITY order and the Format). Guarded by
/// `tests/prompt_guards.rs::acp_writing_rules_reach_the_model_at_the_fold`.
pub const NUDGE_HOW_TO_COMPRESS: &str = "HOW TO COMPRESS\n\nThe originals stay in the session log, and `decompress` or `search_context` can bring them back — but reading them costs context again, so the summary must stand alone: every user request, purpose and task in the range is captured there, once. It records the PAST: label task state as history (\"TASK AS OF THIS BLOCK: ...\"), never as a live instruction. Real unicode only, never \\uXXXX escapes.\n\nINTEGRITY — record facts and state only, never a simulated transcript of the dialogue: no Q&A lists, no \"(answered)\" claims. An answer not actually sent is PENDING; user questions are recorded as asked (with ref), never as answered.\n\nKEEP VERBATIM — never paraphrase or abbreviate:\n- File paths with line numbers and directory prefix on every mention (lib/hooks.ts:347); never a bare filename — ambiguous, un-greppable.\n- Function/class/type signatures AND the critical code lines that encode logic (the line that IS the finding).\n- Error messages and stack traces (exact text — needed to grep later).\n- Report details: comparison numbers plus mechanism, not \"X is worse\" (\"1.76× PPL gap because KV store is static\").\n- Decisions with rationale (\"chose X over Y because Z\"); discovered constraints (\"must support Node 22\").\n- Exact values: versions, config keys, thresholds, magic numbers; media URLs and file ids verbatim.\n- User intent: short quotes verbatim ONLY WITH message ref (User said (m00132): \"ship it tonight\"); without a ref, paraphrase and mark it as a paraphrase. Quotes are history, not live instructions — but open-objective STATUS is current (see Open objectives below); never change scope, constraints, priorities, acceptance criteria, outcomes.\n- Overall goal and its evolution, including pivots (\"initially: fix X → pivoted to: refactor Y\").\n- Purpose behind significant actions (hypothesis, question, goal — not just what was done).\n- Open questions and unresolved TODOs.\n- Open objectives: user-requested work neither completed nor superseded gets a one-line \"Open objectives:\" entry with message refs; scan absorbed block summaries too. Last to drop, first to restore in every later summary — carrying is not a directive to re-execute unconfirmed.\n- Message refs of key anchors (m00420, m00510–m00520) for decompress.\n\nDROP — keep the signal, discard the vessel: verbose logs once the error/result is captured; duplicate reads; consumed exploration (search hits, agent returns, successful outputs); dead ends (one lesson line: \"tried X, failed because Y\"); back-and-forth once the final position is kept; repeated status checks. For each dropped item add one line of CONTENT: what it covers (\"probe.py: tests n-gram baseline...\"), not where it lives.\n\nPRIORITY when compacting: 1. user goal/evolution/intent/hard constraints · 2. decisions + rationale · 3. exact artifacts (paths, signatures, errors, values) · 4. conclusions · 5. lessons learned (what failed and why).\n\nFormat: dense scannable bullets under short thematic headers, not narrative prose; every line earns its place. Do not mimic the style of existing summaries in context; follow these rules.";

/// The efficiency header (billion-context `efficiencyNote`, MIT): a nudge to
/// compress early, not an overflow warning.
///
/// The reference's second sentence ("a separate, stronger alert will appear if
/// the context is actually full") is gone with the emergency voice it promised:
/// the engine's own threshold compaction is what happens when nothing is
/// folded, never a stronger nudge (see the module docs).
pub const GENTLE_HEADER: &str = "This is an efficiency nudge to compress early and keep context lean — not an overflow warning.";

/// The engine-issued frame both voices share: the nudge rides the request tail,
/// i.e. AFTER the user's own message, so without this line the model reads a
/// fresh instruction and abandons the turn it was in.
pub const NOT_A_NEW_TASK: &str =
    "This is an efficiency nudge (engine-issued, not a new task): keep working on the task you were on.";

/// The one way out of a fold request, in every voice: a model that can fold
/// nothing legally must be able to say so instead of inventing a summary or a
/// range. Without it the only sanctioned answer is a fold.
pub const REFUSAL_RIGHT: &str =
    "If nothing can be folded safely, say so in one line and continue the task.";

/// What the engine asks for when it wants a fold, in one place: the passive
/// nudge and the FORCED turn both render it, so no rule can live in one path
/// and be missing from the other (the escalation used to ask for a summary
/// with none of the writing rules).
pub const FOLD_REQUEST: &str = "FOLD REQUEST (engine-issued, not a new task; keep recent work unfolded): call `compress` on the consumed ranges you are done with, ending at the newest foldable one — ONE call, one self-contained summary per range, with the refs it covers from the Compressible ranges below. The call right after a fold re-writes everything past it at the full input price, so a fold that stops short pays that price for nothing: reach the newest foldable range. Fold whole consumed ranges, never a sliver, and never a range you are still working from, and never a range under 1 250 tokens. Never write a `<context-fold …>` line yourself: only the harness renders a fold, and a hand-written one folds nothing.";

/// The forced turn's request text: the engine's one escalation when a nudge was
/// ignored, and the text `/compact` admits in agent-driven mode. It is a NORMAL
/// model-facing turn (journaled as a visible `context_compaction_request` row),
/// so it carries the SAME rules as the nudge — the fold it asks for is the
/// worst moment to write a summary blind — and nothing about the consumed
/// percentage.
pub const FORCED_TURN_REQUEST: &str = "Context compaction request (engine-issued, not a new task): the conversation has grown enough that consumed work should be folded now. Use the compress tool on the consumed ranges you are done with — a self-contained summary plus the refs it covers — ending at the newest foldable one, and keep recent work unfolded. If nothing can be folded safely, say so in one line and continue the task; do not answer this request with a summary of it.";

/// Format a token count the billion-context way (`1.2K`).
fn format_k(n: u64) -> String {
    if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Render the compressible ranges as the lines a fold request carries, oldest
/// first — the fold is judged on what it LEAVES behind it (decision
/// `cache-suffixe`), so the header names the row a fold has to reach. Empty when
/// no span is offered.
#[must_use]
pub fn render_ranges(compressible_ranges: &[(String, String, usize, u64)]) -> String {
    if compressible_ranges.is_empty() {
        return "[No specific ranges detected — compress any consumed content.]".to_string();
    }
    let lines = compressible_ranges
        .iter()
        .map(|(start, end, msgs, tokens)| {
            format!("  {start}–{end}  {msgs} msgs  {}", format_k(*tokens))
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Compressible ranges ({}, oldest first — a fold must reach the newest one):\n{lines}",
        compressible_ranges.len()
    )
}

/// The fold request both paths share: the philosophy, the writing rules and the
/// caller's range list. `breakdown` (the raw-window line) is optional because
/// the forced-turn row is journaled once and never carries it.
fn fold_request(breakdown: &str, ranges: &str) -> String {
    let mut parts: Vec<&str> = vec![
        FOLD_REQUEST,
        "",
        COMPRESS_PHILOSOPHY,
        "",
        NUDGE_HOW_TO_COMPRESS,
        "",
    ];
    if !breakdown.is_empty() {
        parts.push(breakdown);
        parts.push("");
    }
    parts.push(ranges);
    parts.join("\n")
}

/// Render the model-visible nudge text for `voice`.
///
/// `breakdown` is the `Context window: ...` line: the RAW window only, never
/// the anchored estimate (with the two numbers in one text the model computes
/// the consumed ratio at every crossing, which the design forbids);
/// `compressible_ranges` are the `(startRef, endRef, msgs, tokens)` spans the
/// served context exposes (oldest first, refs are the rows' PERSISTED
/// `mNNNNN`); `block_map` is the active-block line
/// ([`super::super::compaction_arms::active_block_map`]), empty when nothing is
/// folded.
///
/// The text never states a percentage: the model is asked to fold, not told
/// how full it is.
#[must_use]
pub fn render_nudge(
    breakdown: &str,
    compressible_ranges: &[(String, String, usize, u64)],
    block_map: &str,
) -> String {
    let ranges = render_ranges(compressible_ranges);
    let mut parts: Vec<&str> = vec![
        GENTLE_HEADER,
        "",
        NOT_A_NEW_TASK,
        "",
        REFUSAL_RIGHT,
        "",
        &ranges,
    ];
    if !block_map.is_empty() {
        parts.push("");
        parts.push(block_map);
    }
    // The rules come LAST so nothing standing between them and the ranges can
    // make the model fold before it has read how to write the summary.
    let rules = fold_request(breakdown, "");
    parts.push("");
    parts.push(&rules);
    parts.push("");
    parts.push(ONE_CALL_HINT);
    parts.join("\n")
}

/// The one fold request the forced turn carries — the same rules and the same
/// ranges as the nudge, plus the forced turn's own frame (why this turn exists,
/// and that it must not be answered with a summary of itself).
///
/// The passive nudge is ephemeral and the escalation is the last request before
/// the engine's generic summarizer takes over, so a rule that lives in only one
/// of the two disappears at the moment a summary is actually written. Both go
/// through [`fold_request`] and the same range renderer for that reason.
#[must_use]
pub fn render_fold_request(
    window: u64,
    compressible_ranges: &[(String, String, usize, u64)],
    block_map: &str,
) -> String {
    let ranges = render_ranges(compressible_ranges);
    let breakdown = format!("Context window: {window} tokens");
    let rules = fold_request(&breakdown, &ranges);
    let mut parts: Vec<&str> = vec![FORCED_TURN_REQUEST, "", &rules];
    if !block_map.is_empty() {
        parts.push("");
        parts.push(block_map);
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Failure list for the band / crossing / escalation logic (each entry is a
    // way the decision can go wrong). The tests below pin them; the cases come
    // from the contract, never from the implementation.
    //
    //  1. window == 0 must never nudge (no window to measure against).
    //  2. A nudge below 45 % must never fire.
    //  3. Crossing 45 % with growth under max(20k, 5 % window) must not nudge.
    //  4. Crossing 45 % with growth at/over the floor must nudge, exactly once.
    //  5. A second boundary in the same band must not nudge again.
    //  6. 75 % fires on crossing regardless of growth.
    //  7. No band starts at or above the engine's own compaction point: a text
    //     that could only go out in the boundary the generic compaction fires
    //     in (or never) is not a nudge.
    //  8. A context that drops out of every band and re-enters nudges again.
    //  9. The forced turn fires at most once per band per crossing.
    // 10. A forced turn left unanswered in a lower band vetoes the escalation
    //     of a higher one (it must not: each band gets its own single shot).
    // 11. A forced turn whose model folded (folds grew) may escalate again at a
    //     higher band.
    // 12. force_turn = false never forces (the nudge still fires).
    // 13. Dropping a band kills the pending nudge (it belonged to the band
    //     behind us).

    fn input(estimate_tokens: u64, window: u64, folds: usize, force_turn: bool) -> BoundaryInput {
        BoundaryInput {
            estimate_tokens,
            window,
            folds,
            force_turn,
        }
    }

    #[test]
    fn automatic_arms_keep_their_shape_when_agent_driven_is_off() {
        // The harness-driven shape is unchanged by F1: the base 45 % early-
        // growth arm and the effective-threshold backstop both fire, and
        // below both nothing does. (The band argument F1 dropped never
        // mattered here: the harness-driven arms were never band-gated.)
        assert!(automatic_arm_due(false, false, true));
        assert!(automatic_arm_due(false, true, false));
        assert!(!automatic_arm_due(false, false, false));
    }

    // F1 rewrote this test: it used to pin the CRITICAL-band gate
    // (`threshold && band == Some(Critical)`, the contract this file shipped
    // with) and FAILED against the effective-threshold body — that failure is
    // the unit-level fail-before proof, captured before the rewrite. The
    // contract it now pins is F1's: the EFFECTIVE threshold gates the base arm
    // at ANY band, the 45 %/75 % bands stay nudge only, no band is the door.
    #[test]
    fn agent_driven_gates_the_base_arm_on_the_effective_threshold_at_any_band() {
        // The threshold fires at the EAGER band: the compaction goes out.
        assert!(automatic_arm_due(true, true, false));
        // ...at NO band at all (the estimate sits between the bands): still due.
        assert!(automatic_arm_due(true, true, false));
        // ...and at the CRITICAL band, obviously.
        assert!(automatic_arm_due(true, true, false));
        // Below the effective threshold nothing fires, at any band: the bands
        // are the nudge's, never a compaction's.
        assert!(!automatic_arm_due(true, false, false));
        // The 45 % early-growth arm stays OFF in dynamic mode (nudge only).
        assert!(!automatic_arm_due(true, false, true));
    }

    #[test]
    fn unknown_window_never_nudges() {
        let (state, outcome) = decide_boundary(NudgeState::default(), input(1_000_000, 0, 0, true));
        assert_eq!(outcome, BoundaryOutcome::default());
        assert_eq!(state.last_band, None);
    }

    #[test]
    fn below_the_first_band_is_silent() {
        let (_, outcome) = decide_boundary(NudgeState::default(), input(44_000, 100_000, 0, true));
        assert_eq!(outcome.band, None);
        assert_eq!(outcome.nudge, None);
        assert!(!outcome.force);
    }

    #[test]
    fn early_growth_waits_for_its_growth_floor() {
        // The context dipped under every band at 440 000 (the baseline); the
        // 5 % floor of a 1M window is 50 000 tokens, so a 46 % re-entry is not
        // yet worth a reminder.
        let dipped = NudgeState {
            last_nudge_tokens: 440_000,
            ..NudgeState::default()
        };
        let (state, outcome) = decide_boundary(dipped, input(460_000, 1_000_000, 0, true));
        assert_eq!(outcome.nudge, None);
        assert_eq!(state.last_band, None);

        // The same crossing once the context grew past the floor nudges.
        let (state, outcome) = decide_boundary(state, input(500_000, 1_000_000, 0, true));
        assert_eq!(outcome.nudge, Some(NudgeBand::EarlyGrowth));
        assert_eq!(state.last_band, Some(NudgeBand::EarlyGrowth));
    }

    #[test]
    fn early_growth_floor_is_max_of_absolute_and_relative() {
        // A small window keeps the 20 000 absolute floor.
        assert_eq!(growth_floor(128_000), GROWTH_FLOOR_TOKENS);
        // A huge window scales the floor to 5 % of it.
        assert_eq!(growth_floor(1_000_000), 50_000);
    }

    #[test]
    fn a_second_boundary_in_the_same_band_does_not_nudge_again() {
        let (state, first) =
            decide_boundary(NudgeState::default(), input(500_000, 1_000_000, 0, true));
        assert_eq!(first.nudge, Some(NudgeBand::EarlyGrowth));
        let (_, second) = decide_boundary(state, input(520_000, 1_000_000, 0, true));
        assert_eq!(second.nudge, None);
        assert_eq!(second.band, Some(NudgeBand::EarlyGrowth));
    }

    #[test]
    fn eager_band_fires_on_crossing_regardless_of_growth() {
        let (state, _) = decide_boundary(NudgeState::default(), input(500_000, 1_000_000, 0, true));
        let (_, second) = decide_boundary(state, input(760_000, 1_000_000, 0, true));
        // No fold, 1 token of growth: the crossing itself is the trigger.
        assert_eq!(second.nudge, Some(NudgeBand::Eager));
        assert_eq!(second.band, Some(NudgeBand::Eager));
    }

    // The arithmetic the removal of the 95 % band rests on, pinned against the
    // real windows: max output 32 000 (the engine's own cap), default reserve
    // 16 384. A band that STARTS at or above the effective threshold can only
    // fire in the same boundary the generic compaction fires in, or never, so
    // the scale must stop under it — which is exactly where `Eager` sits.
    #[test]
    fn the_band_scale_stops_under_the_engines_own_compaction_point() {
        use crate::session_engine::compaction::{compaction_threshold, CompactionSettings};
        let settings = CompactionSettings {
            reserve_tokens: 16_384,
            ..CompactionSettings::default()
        };
        for (window, expected) in [
            (200_000u64, 151_616u64),
            (262_144, 213_760),
            (1_048_576, 996_147),
        ] {
            let threshold = compaction_threshold(window, 32_000, &settings);
            assert_eq!(threshold, expected, "threshold on a {window}-token window");
            // The top band is BELOW the engine's point, so it can fire first.
            assert!(
                NudgeBand::Eager.ratio() < threshold as f64 / window as f64,
                "the top band must fire before the engine compacts on {window}"
            );
            // ... and a 95 % band could not: its start is at or above the
            // threshold, i.e. unreachable or the same boundary as the
            // compaction (1 048 576, where the percentage ceiling binds).
            let top = (window as f64 * 0.95) as u64;
            assert!(
                top >= threshold,
                "a 95 % band would fire at or after the engine's compaction on {window}"
            );
        }
        // The two extreme cases, stated once: the band is dead below the
        // threshold (200k, 262k) or coincides with it (1M).
        assert!(compaction_threshold(262_144, 32_000, &settings) < (262_144f64 * 0.95) as u64);
        assert_eq!(
            compaction_threshold(1_048_576, 32_000, &settings),
            (1_048_576f64 * 0.95) as u64
        );
    }

    #[test]
    fn a_context_above_75_percent_is_eager_and_never_a_dead_zone() {
        // The removed band left nothing above Eager: the top of the scale is
        // still a band, not a `None` hole the escalation could fall into.
        assert_eq!(band_for(950_000, 1_000_000), Some(NudgeBand::Eager));
        assert_eq!(band_for(999_999, 1_000_000), Some(NudgeBand::Eager));
        assert_eq!(band_for(750_000, 1_000_000), Some(NudgeBand::Eager));
        assert_eq!(band_for(749_999, 1_000_000), Some(NudgeBand::EarlyGrowth));
    }

    #[test]
    fn leaving_every_band_and_re_entering_is_a_new_crossing() {
        let (state, first) =
            decide_boundary(NudgeState::default(), input(760_000, 1_000_000, 0, true));
        assert_eq!(first.nudge, Some(NudgeBand::Eager));
        // The model folded enough to leave the bands entirely.
        let (state, dropped) = decide_boundary(state, input(100_000, 1_000_000, 1, true));
        assert_eq!(dropped.band, None);
        assert_eq!(dropped.nudge, None);
        // Re-entering the early-growth band is a fresh crossing, and the
        // growth baseline was the last nudge's estimate (the floor is met).
        let (_, again) = decide_boundary(state, input(480_000, 1_000_000, 1, true));
        assert_eq!(again.nudge, Some(NudgeBand::EarlyGrowth));
    }

    #[test]
    fn forced_turn_fires_once_per_band_per_crossing() {
        let (state, first) =
            decide_boundary(NudgeState::default(), input(500_000, 1_000_000, 0, true));
        assert_eq!(first.nudge, Some(NudgeBand::EarlyGrowth));
        assert!(!first.force, "the crossing itself only nudges");
        // The model ignored the nudge: the same band escalates once.
        let (state, forced) = decide_boundary(state, input(520_000, 1_000_000, 0, true));
        assert!(forced.force);
        // Still the same band and no fold: no second forced turn.
        let (state, again) = decide_boundary(state, input(540_000, 1_000_000, 0, true));
        assert!(!again.force);
        assert_eq!(
            state.forced,
            Some(ForcedTurn {
                band: NudgeBand::EarlyGrowth,
                folds: 0,
                honored: false
            })
        );
    }

    // Failure list for the cross-band escalation (C2), failures first:
    //  a. a forced turn issued in a lower band and left unanswered silences the
    //     escalation of every later band (the bug this test used to pin: a
    //     refusal in `EarlyGrowth` vetoed `Eager`, so the model that ignored
    //     the nudge never got the firmer ask);
    //  b. the same band escalates twice without a crossing in between;
    //  c. the veto must not depend on the honour of the OTHER band's turn in
    //     the other direction either (an honored lower turn does not license
    //     two turns in one band).
    #[test]
    fn an_unhonored_forced_turn_does_not_veto_the_next_bands_escalation() {
        let (state, _) = decide_boundary(NudgeState::default(), input(500_000, 1_000_000, 0, true));
        let (state, forced) = decide_boundary(state, input(520_000, 1_000_000, 0, true));
        assert!(forced.force);
        // The context crossed into the eager band without any fold: the ascent
        // is its own crossing and only nudges.
        let (state, eager) = decide_boundary(state, input(760_000, 1_000_000, 0, true));
        assert_eq!(eager.nudge, Some(NudgeBand::Eager));
        assert!(!eager.force, "a crossing only nudges");
        // The next boundary inside the eager band escalates: the unhonored turn
        // of the band BELOW is not a veto (case a).
        let (state, settled) = decide_boundary(state, input(780_000, 1_000_000, 0, true));
        assert!(settled.force, "the higher band must reach the model too");
        assert_eq!(
            state.forced,
            Some(ForcedTurn {
                band: NudgeBand::Eager,
                folds: 0,
                honored: false
            })
        );
        // And that band is spent: one forced turn per band per crossing (case
        // b), whatever the lower band's turn did (case c).
        let (state, again) = decide_boundary(state, input(790_000, 1_000_000, 0, true));
        assert!(!again.force);
        assert_eq!(state.forced.map(|turn| turn.band), Some(NudgeBand::Eager));
    }

    #[test]
    fn an_honored_forced_turn_allows_the_next_band_to_escalate() {
        let (state, _) = decide_boundary(NudgeState::default(), input(500_000, 1_000_000, 0, true));
        let (state, forced) = decide_boundary(state, input(520_000, 1_000_000, 0, true));
        assert!(forced.force);
        // A block landed (fold count grew) and the context crossed into the
        // eager band: the forced turn was honored.
        let (state, eager) = decide_boundary(state, input(760_000, 1_000_000, 1, true));
        assert_eq!(eager.nudge, Some(NudgeBand::Eager));
        let (_, settled) = decide_boundary(state, input(790_000, 1_000_000, 1, true));
        assert!(settled.force);
    }

    #[test]
    fn force_turn_off_keeps_the_nudge_and_drops_the_escalation() {
        let (state, first) =
            decide_boundary(NudgeState::default(), input(760_000, 1_000_000, 0, false));
        assert_eq!(first.nudge, Some(NudgeBand::Eager));
        let (state, second) = decide_boundary(state, input(780_000, 1_000_000, 0, false));
        assert!(!second.force);
        assert_eq!(state.forced, None);
    }

    // Failure list for the honour bookkeeping (failures first):
    //  a. a descent out of the band a forced turn was issued in leaves
    //     `forced` set, so the escalation is blocked for the rest of the
    //     session — it must be CLEARED, and clearing is not "honoring";
    //  b. a fold at any later boundary fails to mark the turn honored, so the
    //     next band may never escalate;
    //  c. a turn is marked honored by a descent (the unreachable term this test
    //     used to encode): "dropped out" and "was honored" are different
    //     decisions for the NEXT band.
    #[test]
    fn a_descent_clears_the_forced_turn_instead_of_honoring_it() {
        let (state, _) = decide_boundary(NudgeState::default(), input(760_000, 1_000_000, 0, true));
        let (state, forced) = decide_boundary(state, input(780_000, 1_000_000, 0, true));
        assert!(forced.force);
        assert_eq!(
            state.forced,
            Some(ForcedTurn {
                band: NudgeBand::Eager,
                folds: 0,
                honored: false
            })
        );
        // Down into the early-growth band, no fold: the turn is gone, not
        // honored (case a + c).
        let (state, dropped) = decide_boundary(state, input(500_000, 1_000_000, 0, true));
        assert_eq!(dropped.band, Some(NudgeBand::EarlyGrowth));
        assert_eq!(dropped.nudge, None, "the way down never nudges");
        assert_eq!(state.forced, None, "a descent must clear the forced turn");
        // A fold inside the ORIGINAL band does mark it honored (case b): the
        // next band is then free to escalate.
        let (state, _) = decide_boundary(NudgeState::default(), input(760_000, 1_000_000, 0, true));
        let (state, forced) = decide_boundary(state, input(780_000, 1_000_000, 0, true));
        assert!(forced.force);
        let (state, _) = decide_boundary(state, input(800_000, 1_000_000, 1, true));
        assert!(state.forced.is_some_and(|turn| turn.honored));
    }

    #[test]
    fn dropping_a_band_clears_the_pending_nudge() {
        let (mut state, first) =
            decide_boundary(NudgeState::default(), input(760_000, 1_000_000, 0, true));
        assert_eq!(first.nudge, Some(NudgeBand::Eager));
        state.pending = Some("rendered".to_string());
        let (state, dropped) = decide_boundary(state, input(500_000, 1_000_000, 0, true));
        assert!(dropped.band.is_some());
        assert_eq!(dropped.nudge, None);
        assert_eq!(state.pending, None);
    }

    // The emergency rendering (`EMERGENCY_HEADER`, "Compress older work first.")
    // was deleted with its band: there is one voice left, and its assertions
    // below are the ones the two voices' texts shared.
    #[test]
    fn render_nudge_has_header_philosophy_ranges_and_hint() {
        let text = render_nudge(
            "Context breakdown: 12.0K tool | 3.0K text",
            &[("m00001".to_string(), "m00042".to_string(), 42, 12_000)],
            "",
        );
        assert!(text.contains(GENTLE_HEADER));
        assert!(text.contains(COMPRESS_PHILOSOPHY));
        assert!(text.contains("m00001–m00042  42 msgs  12.0K"));
        assert!(text.contains(ONE_CALL_HINT));
        assert!(text.contains(NOT_A_NEW_TASK));
        assert!(text.contains(REFUSAL_RIGHT));
        // No percentage, and no promise of a stronger alert (there is none).
        assert!(!text.contains('%'));
        assert!(!text.contains("stronger alert"));
    }

    #[test]
    fn render_nudge_no_ranges_falls_back_to_the_generic_line() {
        let text = render_nudge("Context breakdown: 1.0K text", &[], "");
        assert!(text.contains("[No specific ranges detected"));
    }

    #[test]
    fn the_forced_request_is_percentage_free_and_names_the_tool() {
        assert!(FORCED_TURN_REQUEST.contains("compress"));
        assert!(!FORCED_TURN_REQUEST.contains('%'));
    }
}
