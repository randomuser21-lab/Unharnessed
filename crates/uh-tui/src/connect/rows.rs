use super::{
    asking, beside, caret, code, fit, glyphs, groups, spinner, width, width_of, with_caret, wrap,
    wrap_hard, Act, Connect, Draft, Form, Glyph, Ink, Line, Mode, Prompt, Provider, Providers,
    SignIn, Spot, ACCENT, COPIED, DANGER, INK, NAME_MAX, RAISED, SEARCH_FROM,
};

pub(crate) struct Row {
    pub line: Line,
    pub spots: Vec<(usize, usize, Spot)>,
}

impl Row {
    #[must_use]
    pub(crate) fn of(line: Line) -> Row {
        Row {
            line,
            spots: Vec::new(),
        }
    }

    #[must_use]
    pub(crate) fn blank() -> Row {
        Row::of(Line::blank())
    }

    #[must_use]
    pub(crate) fn on(mut self, from: usize, to: usize, spot: Spot) -> Row {
        self.spots.push((from, to, spot));
        self
    }
}

/// `text` in rows of at least 8 cells (the narrowest a column gets), set in by `x`.
pub(crate) fn words(text: &str, ink: Ink, x: usize, inner: usize) -> impl Iterator<Item = Row> {
    wrap(glyphs(text, ink, 0), inner.max(8))
        .into_iter()
        .map(move |row| Row::of(Line::at(x, row)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Look {
    /// What the form is for.
    Main,
    Danger,
    Quiet,
    /// A line of text, underlined.
    Link,
}

/// The screen's buttons as they are drawn: which is Enter's, which is
/// under the pointer.
pub(super) struct Buttons<'a> {
    pub(super) acts: Vec<Act>,
    pub(super) focus: usize,
    pub(super) over: Option<&'a Spot>,
}

impl Buttons<'_> {
    /// A button: its glyphs, a cell of its surface each side of its word.
    fn button(&self, act: Act, label: &str, look: Look, ready: bool) -> (Vec<Glyph>, Spot) {
        let focus = self
            .acts
            .get(self.focus.min(self.acts.len().saturating_sub(1)));
        let lit = ready && (focus == Some(&act) || self.over == Some(&Spot::Do(act)));
        (pill(label, look, lit, ready), Spot::Do(act))
    }
}

/// A button's glyphs, a cell of its surface each side of its word: `lit`
/// when it is Enter's or under the pointer, dim while it cannot be pressed.
fn pill(label: &str, look: Look, lit: bool, ready: bool) -> Vec<Glyph> {
    let ink = match look {
        Look::Main => Ink::of(ACCENT, 0.95).on(ACCENT, if lit { 0.26 } else { 0.13 }),
        Look::Danger => Ink::danger().on(DANGER, if lit { 0.24 } else { 0.12 }),
        Look::Quiet if lit => Ink::text().on(INK, 0.13),
        Look::Quiet => Ink::muted().on(INK, 0.06),
        Look::Link => {
            let mut ink = if lit { Ink::text() } else { Ink::muted() };
            ink.underline = true;
            ink
        }
    };
    let ink = if ready {
        ink
    } else {
        ink.alpha(ink.alpha * 0.4)
    };
    let label = if look == Look::Link {
        label.to_string()
    } else {
        format!(" {label} ")
    };
    glyphs(&label, ink, 0)
}

/// Buttons side by side from cell `x`, a cell of the page between them.
#[must_use]
pub(crate) fn side_by_side(buttons: Vec<(Vec<Glyph>, Spot)>, x: usize) -> Row {
    let mut row = Row::of(Line::at(x, Vec::new()));
    let mut at = x;
    for (button, spot) in buttons {
        if !row.line.glyphs.is_empty() {
            row.line.glyphs.extend(glyphs(" ", Ink::faint(), 0));
            at += 1;
        }
        let wide = width(&button);
        row.line.glyphs.extend(button);
        row.spots.push((at, at + wide, spot));
        at += wide;
    }
    row
}

/// A field, `inner` cells wide from cell `x`: a surface three rows high,
/// what is written on its middle row (what it asks for, while nothing is),
/// each character of a secret as a dot. The caret shows while what is
/// typed goes to it.
pub(crate) fn field(
    draft: &Draft,
    asks: &str,
    secret: bool,
    live: bool,
    x: usize,
    inner: usize,
) -> Vec<Row> {
    let surface = || Line::surface(RAISED, x, x + inner);
    let laid = draft.lay(inner.saturating_sub(4), 1, Ink::text());
    let mut row = laid.rows.into_iter().next().unwrap_or_default();
    if secret {
        // One bullet per cell, in a row of their own: the widths are few.
        let mut dots = Vec::with_capacity(row.len());
        for glyph in &row {
            for _ in 0..usize::from(glyph.width) {
                dots.push(Glyph {
                    ch: '•',
                    more: None,
                    width: 1,
                    ink: glyph.ink,
                    src: glyph.src,
                });
            }
        }
        row = dots;
    }
    let row = if draft.is_empty() {
        let mut ask = fit(glyphs(asks, Ink::faint(), 0), inner.saturating_sub(4));
        if live {
            match ask.first_mut() {
                Some(first) => first.ink = caret(RAISED),
                None => ask = glyphs(" ", caret(RAISED), 0),
            }
        }
        ask
    } else if live {
        with_caret(row, laid.caret.1, caret(RAISED))
    } else {
        row
    };
    vec![
        Row::of(surface()),
        Row::of(Line::at(x + 2, row).on(RAISED, x, x + inner)),
        Row::of(surface()),
    ]
}

/// How a row is connected, or why it is not.
fn status(provider: &Provider) -> Vec<Glyph> {
    let muted = |text: &str| glyphs(text, Ink::muted(), 0);
    if let Some(models) = &provider.local {
        return muted(&models.join(", "));
    }
    let note = provider.note.as_deref();
    if provider.connected {
        let how = match note {
            Some(note) => match note.strip_prefix("env: ") {
                Some(name) => format!(" with {name} from your environment"),
                None => format!(" via {note}"),
            },
            None => " with a saved API key".to_string(),
        };
        let mut out = glyphs("Connected", Ink::of(ACCENT, 0.9), 0);
        out.extend(muted(&how));
        return out;
    }
    match note {
        Some("OAuth configured") => muted("The OAuth sign-in is used instead"),
        Some("API key configured") => muted("The saved API key is used instead"),
        Some("expired") => muted("Sign-in expired"),
        Some(note) => muted(note),
        None => Vec::new(),
    }
}

/// What a row's form says before its buttons.
fn says(form: &Form, provider: &Provider, other: Option<&Provider>) -> Option<String> {
    let name = &provider.name;
    match form.mode {
        Mode::Key => {
            // What saving does to the key already in use.
            let outside = (provider.note.as_deref()).and_then(|note| note.strip_prefix("env: "));
            match (provider.connected, outside, other) {
                (true, Some(variable), _) => Some(format!(
                    "{variable} from your environment is in use. A key saved here is used instead."
                )),
                (true, None, _) if provider.removable => {
                    Some("A key is saved. A new one replaces it.".to_string())
                }
                (_, _, Some(other)) => {
                    Some(format!("Saving a key replaces the {} sign-in.", other.name))
                }
                _ => None,
            }
        }
        Mode::SignIn => Some(match other {
            _ if provider.connected => format!(
                "You are signed in to {name}. Sign in again to switch accounts or renew the sign-in."
            ),
            Some(other) if other.removable => {
                format!("Signing in replaces the saved {} API key.", other.name)
            }
            other => format!(
                "Once you are signed in, the sign-in is used instead of the {} API key.",
                other.map_or(name.as_str(), |other| other.name.as_str())
            ),
        }),
        Mode::Leave if provider.local.is_some() => Some(format!(
            "Remove {name} and its models from the model menu?"
        )),
        Mode::Leave => Some(format!("Remove the saved {name} API key?")),
    }
}

/// A row's form, under it: what it says, its field, why it failed, its buttons.
pub(super) fn form_rows(
    form: &Form,
    provider: &Provider,
    providers: &Providers,
    buttons: &Buttons,
    inner: usize,
) -> Vec<Row> {
    let x = 4;
    let inner = inner.saturating_sub(x + 2);
    let mut rows = vec![Row::blank()];
    if let Some(says) = says(form, provider, providers.other(&form.row)) {
        rows.extend(words(&says, Ink::muted(), x, inner));
        rows.push(Row::blank());
    }
    if form.mode == Mode::Key {
        let asks = format!("{} API key", provider.name);
        rows.extend(field(&form.field, &asks, true, true, x, inner));
        rows.push(Row::blank());
    }
    if let Some(error) = providers.error.as_ref().filter(|_| form.tried) {
        rows.extend(words(error, Ink::danger(), x, inner));
        rows.push(Row::blank());
    }
    let ready = !providers.busy;
    let local = provider.local.is_some();
    let made = (buttons.acts.iter())
        .map(|act| match act {
            Act::Save if providers.busy => buttons.button(*act, "Saving", Look::Main, false),
            Act::Save => {
                let written = !form.field.text().trim().is_empty();
                buttons.button(*act, "Save", Look::Main, written)
            }
            Act::SignIn if provider.connected => {
                buttons.button(*act, "Sign in again", Look::Main, true)
            }
            Act::SignIn => buttons.button(*act, "Sign in", Look::Main, true),
            Act::Remove if local => buttons.button(*act, "Remove", Look::Danger, ready),
            Act::Leave | Act::Remove => buttons.button(*act, "Disconnect", Look::Danger, ready),
            _ => buttons.button(*act, "Cancel", Look::Quiet, true),
        })
        .collect();
    rows.push(side_by_side(made, x));
    rows.push(Row::blank());
    rows
}

/// The list: what to do first while nothing is connected, the filter, the
/// groups. Answers its rows, and those of the chosen row among them.
pub(super) fn list_rows(
    providers: &Providers,
    connect: &Connect,
    buttons: &Buttons,
    inner: usize,
    now: f64,
) -> (Vec<Row>, Option<(usize, usize)>) {
    let Some(list) = &providers.list else {
        let mut wait = glyphs(&spinner(now).to_string(), Ink::accent(), 0);
        wait.extend(glyphs(" Reading the providers", Ink::muted(), 0));
        return (vec![Row::of(Line::of(wait))], None);
    };
    let mut rows = Vec::new();
    if providers.none_connected() {
        let title = glyphs("Connect a provider", Ink::text().bold(), 0);
        rows.push(Row::of(Line::of(title)));
        rows.push(Row::blank());
        let what = "Add an API key to connect a provider.";
        rows.extend(words(what, Ink::muted(), 0, inner));
        rows.push(Row::blank());
    }
    let query = connect.query.text();
    if list.len() >= SEARCH_FROM || !query.is_empty() {
        let live = connect.form.is_none();
        rows.extend(field(
            &connect.query,
            "Search providers",
            false,
            live,
            0,
            inner,
        ));
        rows.push(Row::blank());
    }
    let groups = groups(list, query);
    if groups.is_empty() {
        let none = format!("No provider matches “{}”.", query.trim());
        rows.extend(words(&none, Ink::muted(), 0, inner));
    }
    // What is said of the rows starts at the same cell, after the longest of their names.
    let said: Vec<(&Provider, Vec<Glyph>)> =
        (groups.iter().flat_map(|group| group.rows.iter().copied()))
            .map(|row| (row, status(row)))
            .collect();
    let names = (said.iter())
        .filter(|(_, said)| !said.is_empty())
        .map(|(row, _)| width_of(&row.name))
        .max()
        .unwrap_or(0)
        .min(NAME_MAX);
    let mut chosen = None;
    for group in &groups {
        rows.push(Row::of(Line::of(glyphs(group.label, Ink::faint(), 0))));
        rows.push(Row::blank());
        for provider in &group.rows {
            let from = rows.len();
            let open = (connect.form.as_ref()).filter(|form| form.row == provider.key);
            let is_chosen = connect.chosen.as_ref() == Some(&provider.key);
            let over = buttons.over == Some(&Spot::Row(provider.key.clone()));
            let said = (said.iter())
                .find(|(row, _)| row.key == provider.key)
                .map_or(&[][..], |(_, said)| said.as_slice());
            rows.push(provider_row(
                provider,
                buttons,
                names,
                inner,
                is_chosen || over,
                said,
            ));
            if let Some(warning) = &provider.warning {
                rows.push(Row::blank());
                rows.extend(words(warning, Ink::muted(), 4, inner.saturating_sub(6)));
                rows.push(Row::blank());
            }
            if let Some(form) = open {
                // It starts with a row of the page, which a warning before it left already.
                let spaced = provider.warning.is_some();
                let form = form_rows(form, provider, providers, buttons, inner);
                rows.extend(form.into_iter().skip(usize::from(spaced)));
            }
            if is_chosen {
                chosen = Some((from, rows.len()));
            }
        }
        // A form left open on the group's last row ends on its own row of the page.
        if rows.last().is_some_and(|row| !row.line.glyphs.is_empty()) {
            rows.push(Row::blank());
        }
    }
    (rows, chosen)
}

/// A provider's row: its name, what is said of it, and on the right what
/// removes its credential. Its ink is full when it is chosen or under the
/// pointer.
fn provider_row(
    provider: &Provider,
    buttons: &Buttons,
    names: usize,
    inner: usize,
    lit: bool,
    said: &[Glyph],
) -> Row {
    let key = &provider.key;
    let leave = if provider.removable || provider.local.is_some() {
        let word = if provider.local.is_some() {
            "Remove"
        } else {
            "Disconnect"
        };
        let over = buttons.over == Some(&Spot::Leave(key.clone()));
        glyphs(word, if over { Ink::text() } else { Ink::faint() }, 0)
    } else {
        Vec::new()
    };
    let room = inner.saturating_sub(
        4 + if leave.is_empty() {
            0
        } else {
            width(&leave) + 2
        },
    );
    let ink = if lit { Ink::text() } else { Ink::of(INK, 0.78) };
    let mut text = fit(glyphs(&provider.name, ink, 0), room.min(NAME_MAX));
    if !said.is_empty() {
        // At the cell the others start at, or nearer its name where it would not fit.
        let fits = room.saturating_sub(width(&text) + width(said));
        let gap = (names + 3).saturating_sub(width(&text)).min(fits).max(2);
        text.extend(glyphs(&" ".repeat(gap), Ink::faint(), 0));
        text.extend_from_slice(said);
        text = fit(text, room);
    }
    let body = 2 + width(&text);
    let mut line = Line::at(2, text);
    if lit {
        line = line.on(RAISED, 0, inner);
    }
    let mut row = Row::of(line);
    if leave.is_empty() {
        return row.on(0, inner, Spot::Row(key.clone()));
    }
    let at = inner.saturating_sub(2 + width(&leave));
    row.line.glyphs.extend(glyphs(
        &" ".repeat(at.saturating_sub(body)),
        Ink::faint(),
        0,
    ));
    row.line.glyphs.extend(leave);
    row.on(0, at.saturating_sub(1), Spot::Row(key.clone())).on(
        at.saturating_sub(1),
        inner,
        Spot::Leave(key.clone()),
    )
}

/// A sign-in's page: what to do on it (its code to enter, when it gives
/// one), what opens it and what copies its address or its code, then the
/// address in full: a terminal on another machine opens nothing here.
pub(super) fn page_rows(
    sign_in: &SignIn,
    url: &str,
    copied: bool,
    buttons: &Buttons,
    inner: usize,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let code = code(sign_in);
    if let Some(code) = code {
        rows.push(title("Enter this code on the sign-in page"));
        rows.push(Row::blank());
        let spaced: String = code.chars().flat_map(|ch| [ch, ' ']).collect();
        let spaced = glyphs(spaced.trim_end(), Ink::accent().bold(), 0);
        rows.push(Row::of(Line::of(spaced)));
    } else {
        rows.push(title("Sign in with your browser"));
        rows.push(Row::blank());
        let moves = "This screen moves on by itself once you are signed in.";
        rows.extend(words(moves, Ink::muted(), 0, inner));
    }
    rows.push(Row::blank());
    let (open, copy) = match (code.is_some(), copied) {
        (true, true) => ("Copy code and open the page", "Copied"),
        (true, false) => ("Copy code and open the page", "Copy code"),
        (false, true) => ("Open the sign-in page", "Copied"),
        (false, false) => ("Open the sign-in page", "Copy the address"),
    };
    rows.push(side_by_side(
        vec![
            buttons.button(Act::Open, open, Look::Main, true),
            buttons.button(Act::Copy, copy, Look::Quiet, true),
        ],
        0,
    ));
    rows.push(Row::blank());
    rows.extend(
        wrap_hard(glyphs(url, Ink::faint(), 0), inner)
            .into_iter()
            .map(|row| Row::of(Line::of(row))),
    );
    rows.push(Row::blank());
    rows
}
pub(super) fn prompt_rows(
    prompt: &Prompt,
    label: &str,
    secret: bool,
    connect: &Connect,
    buttons: &Buttons,
    inner: usize,
) -> Vec<Row> {
    let mut rows: Vec<Row> = words(label, Ink::muted(), 0, inner).collect();
    rows.push(Row::blank());
    rows.extend(field(&connect.answer, "", secret, true, 0, inner));
    rows.push(Row::blank());
    let ready = prompt.allow_empty || !connect.answer.text().trim().is_empty();
    let go = buttons.button(Act::Continue, "Continue", Look::Main, ready);
    rows.push(side_by_side(vec![go], 0));
    rows.push(Row::blank());
    rows
}

/// A title on the screen.
pub(super) fn title(text: &str) -> Row {
    Row::of(Line::of(glyphs(text, Ink::text().bold(), 0)))
}

/// The sign-in under way: its page to open, what it asks, how it goes,
/// its other way, what stops it; or why it failed. Answers its rows.
pub(super) fn sign_in_rows(
    sign_in: &SignIn,
    connect: &Connect,
    buttons: &Buttons,
    inner: usize,
    now: f64,
    wall: f64,
) -> Vec<Row> {
    let mut rows = Vec::new();
    if let Some(error) = &sign_in.error {
        rows.extend(words(error, Ink::danger(), 0, inner));
        rows.push(Row::blank());
        rows.push(side_by_side(
            vec![
                buttons.button(Act::Retry, "Try again", Look::Main, true),
                buttons.button(Act::Close, "Back", Look::Quiet, true),
            ],
            0,
        ));
        return rows;
    }
    if let Some(url) = &sign_in.url {
        let copied = (connect.copied).is_some_and(|copied| wall - copied < COPIED);
        rows.extend(page_rows(sign_in, url, copied, buttons, inner));
    }
    let asked = asking(sign_in, connect);
    let other = beside(sign_in);
    if let (Some(asked), false) = (asked, other) {
        rows.extend(prompt_rows(
            asked,
            &asked.message,
            asked.secret,
            connect,
            buttons,
            inner,
        ));
    }
    if asked.is_none() || other {
        let says = (sign_in.status.as_deref()).unwrap_or(if sign_in.url.is_some() {
            "Waiting for you to sign in"
        } else {
            "Starting sign-in"
        });
        let mut wait = glyphs(&spinner(now).to_string(), Ink::accent(), 0);
        wait.extend(glyphs(&format!(" {says}"), Ink::muted(), 0));
        rows.push(Row::of(Line::of(fit(wait, inner))));
        rows.push(Row::blank());
    }
    // The address the browser could not deliver.
    match (asked, other) {
        (Some(asked), true) => {
            let label = "Copy the address of the page your browser ended on (it may not load) and paste it here.";
            rows.extend(prompt_rows(
                asked,
                label,
                asked.secret,
                connect,
                buttons,
                inner,
            ));
        }
        (None, true) => {
            let label = "Signed in, but nothing happens?";
            let link = buttons.button(Act::Other, label, Look::Link, true);
            rows.push(side_by_side(vec![link], 0));
            rows.push(Row::blank());
        }
        _ => {}
    }
    let stop = buttons.button(Act::Stop, "Cancel", Look::Quiet, true);
    rows.push(side_by_side(vec![stop], 0));
    rows
}
