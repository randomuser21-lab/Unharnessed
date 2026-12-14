//! The dark theme's colours: a
//! neutral grey page, surfaces a step lighter or deeper, near-white ink at a
//! few strengths, and the cyan as the live colour.

use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Rgb(pub u8, pub u8, pub u8);

/// `--uh-bg`: the page.
pub(crate) const BG: Rgb = Rgb(0x1a, 0x1a, 0x1b);
/// `--uh-raised`: what floats on the page (the message box, the kernel's panel).
pub(crate) const RAISED: Rgb = Rgb(0x22, 0x22, 0x23);
/// `--uh-raised-2`: the user's message.
pub(crate) const RAISED_2: Rgb = Rgb(0x2a, 0x2a, 0x2c);
/// `--uh-text`.
pub(crate) const INK: Rgb = Rgb(236, 236, 238);
/// `--uh-accent`: the live state, the logo.
pub(crate) const ACCENT: Rgb = Rgb(134, 222, 252);
/// `--uh-danger`.
pub(crate) const DANGER: Rgb = Rgb(255, 163, 163);
pub(crate) const WHITE: Rgb = Rgb(255, 255, 255);
/// Python's own blue, for the mark beside the cells it runs.
pub(crate) const PYTHON_BLUE: Rgb = Rgb(75, 139, 190);
const BLACK: Rgb = Rgb(0, 0, 0);

/// `--uh-muted` and `--uh-faint`: the ink's strength over what it sits on.
pub(crate) const MUTED: f32 = 0.56;
pub(crate) const FAINT: f32 = 0.34;

impl Rgb {
    /// `over` laid on this colour at `alpha`.
    #[must_use]
    pub(crate) fn mix(self, over: Rgb, alpha: f32) -> Rgb {
        let alpha = alpha.clamp(0.0, 1.0);
        let channel = |under: u8, over: u8| {
            (f32::from(under) + (f32::from(over) - f32::from(under)) * alpha).round() as u8
        };
        Rgb(
            channel(self.0, over.0),
            channel(self.1, over.1),
            channel(self.2, over.2),
        )
    }
}

/// `--uh-code`: a code block's face.
#[must_use]
pub(crate) fn code() -> Rgb {
    BG.mix(INK, 0.0225)
}

/// `--uh-code-head`: its band on top.
#[must_use]
pub(crate) fn code_head() -> Rgb {
    BG.mix(INK, 0.07)
}

/// `--uh-sunk`: what a cell printed, a tone deeper than the page.
#[must_use]
pub(crate) fn sunk() -> Rgb {
    BG.mix(BLACK, 0.22)
}

/// How many colours the terminal shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Depth {
    /// 24 bits: the colours as they are.
    True,
    /// The 256-colour palette: the nearest of its cube and its greys.
    Indexed,
    /// The sixteen ANSI colours: for terminals whose `TERM` holds no more
    /// (a `dumb` or `vt100` line, the Linux console), so no 256-colour or
    /// RGB sequence is sent where it would read as waste or wrong colours.
    Basic,
}

impl Depth {
    /// What the terminal says of itself (`COLORTERM`, then `TERM`).
    #[must_use]
    pub(crate) fn detect() -> Depth {
        let colorterm = std::env::var("COLORTERM").ok();
        let term = std::env::var("TERM").ok();
        detect_from(colorterm.as_deref(), term.as_deref())
    }

    #[must_use]
    pub(crate) fn color(self, rgb: Rgb) -> Color {
        match self {
            Depth::True => Color::Rgb(rgb.0, rgb.1, rgb.2),
            Depth::Indexed => Color::Indexed(indexed(rgb)),
            Depth::Basic => ANSI16[usize::from(ansi(rgb))],
        }
    }
}

/// The colour depth `COLORTERM` and `TERM` together say, each as the
/// terminal gave it. `COLORTERM`'s truecolour words are read without case
/// (a terminal that says `TrueColor` is one that has it), and a `TERM` that
/// names direct colour or a truecolour terminal counts where `COLORTERM`
/// is absent. A `TERM` with no more than eight colours of its own — `dumb`,
/// `vt100`, the Linux console — wins over a stray `COLORTERM`: it is what
/// the terminal will actually interpret.
fn detect_from(colorterm: Option<&str>, term: Option<&str>) -> Depth {
    let colorterm = colorterm.unwrap_or_default().trim().to_ascii_lowercase();
    let term = term.unwrap_or_default().trim().to_ascii_lowercase();
    let basic = term == "dumb"
        || term == "mono"
        || term == "vt100"
        || term.starts_with("vt100-")
        || term == "ansi"
        || term == "linux"
        || term.starts_with("linux-")
        || term.ends_with("8color");
    if basic {
        return Depth::Basic;
    }
    let truecolour = colorterm == "truecolor"
        || colorterm == "24bit"
        || term.contains("truecolor")
        || term.contains("24bit")
        || term.contains("direct")
        || ["kitty", "wezterm", "alacritty", "ghostty", "contour"]
            .iter()
            .any(|name| term.contains(name));
    if truecolour {
        Depth::True
    } else {
        Depth::Indexed
    }
}

/// The sixteen ANSI colours, as `ratatui` names them.
const ANSI16: [Color; 16] = [
    Color::Black,
    Color::Red,
    Color::Green,
    Color::Yellow,
    Color::Blue,
    Color::Magenta,
    Color::Cyan,
    Color::Gray,
    Color::DarkGray,
    Color::LightRed,
    Color::LightGreen,
    Color::LightYellow,
    Color::LightBlue,
    Color::LightMagenta,
    Color::LightCyan,
    Color::White,
];

/// The sixteen-colour palette's RGB values, the usual xterm ones a terminal
/// that has no better says of its colours.
const ANSI16_RGB: [Rgb; 16] = [
    Rgb(0, 0, 0),
    Rgb(205, 0, 0),
    Rgb(0, 205, 0),
    Rgb(205, 205, 0),
    Rgb(0, 0, 238),
    Rgb(205, 0, 205),
    Rgb(0, 205, 205),
    Rgb(229, 229, 229),
    Rgb(127, 127, 127),
    Rgb(255, 85, 85),
    Rgb(85, 255, 85),
    Rgb(255, 255, 85),
    Rgb(85, 85, 255),
    Rgb(255, 85, 255),
    Rgb(85, 255, 255),
    Rgb(255, 255, 255),
];

/// The ANSI colour nearest to `rgb`.
fn ansi(rgb: Rgb) -> u8 {
    let far = |of: Rgb| {
        let d = |a: u8, b: u8| (i32::from(a) - i32::from(b)).pow(2);
        d(of.0, rgb.0) + d(of.1, rgb.1) + d(of.2, rgb.2)
    };
    (0..16u8)
        .min_by_key(|&at| far(ANSI16_RGB[usize::from(at)]))
        .unwrap_or(0)
}

/// The 6 levels of the palette's colour cube.
const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];

/// The palette entry nearest to `rgb`, memoized: a frame asks for the same
/// few colours once per cell, twice over.
fn indexed(rgb: Rgb) -> u8 {
    use std::cell::RefCell;
    use std::collections::HashMap;
    thread_local! {
        static CACHE: RefCell<HashMap<Rgb, u8>> = RefCell::new(HashMap::new());
    }
    if let Some(at) = CACHE.with(|cache| cache.borrow().get(&rgb).copied()) {
        return at;
    }
    let at = nearest(rgb);
    CACHE.with(|cache| cache.borrow_mut().insert(rgb, at));
    at
}

/// The palette entry nearest to `rgb`: of the cube (16..=231) or the grey ramp (232..=255).
fn nearest(rgb: Rgb) -> u8 {
    let level = |value: u8| {
        (0..6u8)
            .min_by_key(|&at| (i32::from(CUBE[usize::from(at)]) - i32::from(value)).abs())
            .unwrap_or(0)
    };
    let (r, g, b) = (level(rgb.0), level(rgb.1), level(rgb.2));
    let cube = Rgb(
        CUBE[usize::from(r)],
        CUBE[usize::from(g)],
        CUBE[usize::from(b)],
    );
    let mean = (u16::from(rgb.0) + u16::from(rgb.1) + u16::from(rgb.2)) / 3;
    let step = ((mean.saturating_sub(8) + 5) / 10).min(23) as u8;
    let grey = 8 + 10 * step;
    let far = |of: Rgb| {
        let d = |a: u8, b: u8| (i32::from(a) - i32::from(b)).pow(2);
        d(of.0, rgb.0) + d(of.1, rgb.1) + d(of.2, rgb.2)
    };
    if far(Rgb(grey, grey, grey)) < far(cube) {
        232 + step
    } else {
        16 + 36 * r + 6 * g + b
    }
}

#[cfg(test)]
mod tests {
    use super::{ansi, detect_from, Depth, Rgb};
    use ratatui::style::Color;

    // What a terminal says of itself, the ways it says it found in the
    // field: the truecolour word in another case, a direct-colour TERM
    // with no COLORTERM at all, and the poor terminals that must not be
    // sent 256-colour or RGB sequences.
    #[test]
    fn depth_follows_what_the_terminal_says() {
        let cases = [
            ((Some("truecolor"), Some("xterm-256color")), Depth::True),
            ((Some("TrueColor"), Some("xterm-256color")), Depth::True),
            ((Some("TRUECOLOR"), None), Depth::True),
            ((Some("24bit"), None), Depth::True),
            ((Some("24BIT"), Some("screen")), Depth::True),
            ((None, Some("xterm-truecolor")), Depth::True),
            ((None, Some("xterm-24bit")), Depth::True),
            ((None, Some("xterm-direct")), Depth::True),
            ((None, Some("xterm-kitty")), Depth::True),
            ((None, Some("wezterm")), Depth::True),
            ((None, Some("alacritty")), Depth::True),
            ((None, Some("xterm-ghostty")), Depth::True),
            ((Some(""), Some("tmux-256color")), Depth::Indexed),
            ((None, Some("xterm-256color")), Depth::Indexed),
            ((None, Some("screen-256color")), Depth::Indexed),
            ((Some("yes"), Some("xterm-256color")), Depth::Indexed),
            ((None, None), Depth::Indexed),
            ((None, Some("dumb")), Depth::Basic),
            ((Some("truecolor"), Some("dumb")), Depth::Basic),
            ((None, Some("vt100")), Depth::Basic),
            ((None, Some("vt100-am")), Depth::Basic),
            ((None, Some("linux")), Depth::Basic),
            ((None, Some("ansi")), Depth::Basic),
        ];
        for ((colorterm, term), want) in cases {
            assert_eq!(
                detect_from(colorterm, term),
                want,
                "COLORTERM={colorterm:?} TERM={term:?}"
            );
        }
    }

    #[test]
    fn a_basic_colour_is_the_nearest_ansi_one() {
        assert_eq!(Depth::Basic.color(Rgb(0, 0, 0)), Color::Black);
        assert_eq!(Depth::Basic.color(Rgb(229, 229, 229)), Color::Gray);
        assert_eq!(Depth::Basic.color(Rgb(255, 255, 255)), Color::White);
        assert_eq!(ansi(Rgb(0, 0, 238)), 4);
        // The page's own background reads as black on a poor terminal, and
        // its accent as a light cyan.
        assert_eq!(Depth::Basic.color(super::BG), Color::Black);
        assert_eq!(Depth::Basic.color(super::ACCENT), Color::LightCyan);
    }
}
