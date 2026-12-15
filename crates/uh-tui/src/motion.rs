//! What moves: every animation is a function of the clock, so a frame at a
//! given time is always the same frame.

/// The soft curve (`--uh-soft`): fast, then settling.
#[must_use]
fn soft(p: f64) -> f64 {
    1.0 - (1.0 - p.clamp(0.0, 1.0)).powi(4)
}

/// How far a move of `span` seconds started at `from` has come, eased.
#[must_use]
pub(crate) fn progress(now: f64, from: f64, span: f64) -> f64 {
    // A span of nothing (or less) is a move already come or still to
    // come, never 0/0: no NaN into an alpha.
    if span <= 0.0 {
        return if now >= from { 1.0 } else { 0.0 };
    }
    soft((now - from) / span)
}

/// How long something new takes to come in (`uh-fade-in`).
pub(crate) const FADE_IN: f64 = 0.32;
/// How long a fold takes to close or open.
pub(crate) const FOLD: f64 = 0.36;

/// The spinner beside what runs.
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

#[must_use]
pub(crate) fn spinner(now: f64) -> char {
    SPINNER[((now.max(0.0) / 0.08) as usize) % SPINNER.len()]
}

/// A slow breath between 0 and 1 (`uh-breathe`).
#[must_use]
pub(crate) fn breathe(now: f64) -> f32 {
    (0.5 - 0.5 * (now * std::f64::consts::TAU / 2.2).cos()) as f32
}

/// How long the slider takes to settle after it moves.
pub(crate) const LANDS: f64 = 1.6;
/// How long a streamed word takes to come in once the front reaches it.
pub(crate) const WAVE_FADE: f64 = 0.26;
/// The reasoning's words are grey: from the page to them is half the way to
/// the ink, too little for the front to show. So they come in as the
/// answer's do, as bright, then cool to their grey over this long.
pub(crate) const THOUGHT_COOL: f64 = 0.7;
/// How far apart the text's updates come, until the stream says otherwise; the most a pause counts for.
const WAVE_GAP: f64 = 0.06;
const WAVE_GAP_MAX: f64 = 0.25;
/// How long after a word arrives the front has crossed it, at the most; the least it takes over an update.
const WAVE_MAX_LAG: f64 = 0.15;
const WAVE_MIN_SPAN: f64 = 0.03;

/// The front that brings a streaming text in:
/// each update's characters are spread, in order, over the time until the
/// next update is expected, and fade in from the page behind the front. The
/// effect follows the stream, never the reverse.
#[derive(Clone, Debug, Default)]
pub(crate) struct Wave {
    /// Each update: where its text ends (bytes), and when the front enters and leaves it.
    updates: Vec<(u32, f64, f64)>,
    /// When the last update came, and how far apart they come (smoothed).
    last: Option<f64>,
    gap: f64,
}

impl Wave {
    /// The text grew to `end` bytes at `now`.
    pub(crate) fn arrive(&mut self, now: f64, end: u32) {
        if let Some(last) = self.last {
            let since = (now - last).clamp(0.016, WAVE_GAP_MAX);
            self.gap = self.gap * 0.6 + since * 0.4;
        } else {
            self.gap = WAVE_GAP;
        }
        self.last = Some(now);
        let front = self.updates.last().map_or(now, |update| update.2);
        let from = now.max(front);
        let to = (now + self.gap)
            .max(from + WAVE_MIN_SPAN)
            .min(now + WAVE_MAX_LAG);
        // Behind: this update's characters go faster, from sooner.
        let start = from.min(to - WAVE_MIN_SPAN);
        self.updates.push((end, start, to));
    }

    /// Drop updates the front has fully left behind. Nothing reads a character's
    /// timing any more, so this only keeps the history bounded; the last update
    /// stays, carrying `last`.
    pub(crate) fn prune(&mut self, now: f64, fade: f64) {
        // `to` grows with every update, so the front of this partition is the
        // first update whose fade has not finished.
        let live = self.updates.partition_point(|&(_, _, to)| to + fade < now);
        let keep_from = live
            .saturating_sub(1)
            .min(self.updates.len().saturating_sub(1));
        if keep_from > 0 {
            self.updates.drain(..keep_from);
        }
    }

    /// When the text last grew.
    #[must_use]
    pub(crate) fn last(&self) -> Option<f64> {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::progress;

    #[test]
    fn a_move_of_no_span_is_done_at_its_start_and_not_before() {
        assert_eq!(progress(2.0, 3.0, 0.0), 0.0);
        assert_eq!(progress(3.0, 3.0, 0.0), 1.0);
        assert_eq!(progress(4.0, 3.0, 0.0), 1.0);
        assert_eq!(progress(3.0, 3.0, -1.0), 1.0);
        assert!(progress(3.0, 3.0, 0.0).is_finite());
        // An ordinary span is unchanged.
        assert_eq!(progress(3.0, 3.0, 2.0), 0.0);
        assert_eq!(progress(5.0, 3.0, 2.0), 1.0);
    }
}
