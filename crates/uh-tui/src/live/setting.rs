//! `/settings`: the screen over the agent's settings. It opens on what the
//! agent now has (`_unharnessed/settings/get`), the arrows choose a row,
//! Enter acts on the row's widget, Esc leaves — there is no shortcut of its
//! own, the command is the way in. Every write goes to
//! `_unharnessed/settings/set` and the agent's answer decides the row: it
//! validates (a count past its max, a word outside a choice, a value of
//! the wrong kind), so the screen writes no rule of its own and shows what
//! the agent refuses, the row keeping the value it had.

use super::{
    json, providers, settings,
    settings::screen::{Cursor, Row},
    Draft, KeyCode, KeyEvent, KeyModifiers, Models, Pick, Session, Ui, Value,
};

/// Which of the two pages over the agent's own lists a key is for.
#[derive(Clone, Copy)]
pub(super) enum Page {
    Setting,
    Skill,
}

impl Page {
    /// The page's cursor, while the page is open.
    fn cursor(self, ui: &mut Ui) -> Option<&mut Cursor> {
        match self {
            Page::Setting => ui.sheet.as_mut().map(|sheet| &mut sheet.cursor),
            Page::Skill => ui.skills.as_mut(),
        }
    }
}

impl Session {
    /// `/settings`: the agent's settings take the conversation's place, on
    /// what it has now.
    pub(super) fn settings(&mut self) {
        self.desk.ui.sheet = Some(settings::Sheet::default());
        (self.desk.ui.history, self.desk.ui.pick) = (None, None);
        if self.agent.is_some() {
            self.read_settings();
        } else {
            self.chat.settings.unread =
                Some("The agent is gone: its settings cannot be read or written.".to_string());
        }
    }

    /// The rows the screen shows, as the agent last answered.
    fn sheet_rows(&self) -> Vec<Row> {
        (self.chat.settings.view.as_ref()).map_or_else(Vec::new, settings::View::rows)
    }

    /// A key on one of the agent's two pages: Ctrl-Q ends the session, Esc
    /// leaves the page, the arrows walk its rows by `key_of`, Enter gives the
    /// row it is on to `act`, the page keys scroll. Answers whether the
    /// session goes on.
    pub(super) fn page_key<T>(
        &mut self,
        page: Page,
        key: KeyEvent,
        rows: &[T],
        key_of: impl Fn(&T) -> &str,
        act: fn(&mut Self, &str),
    ) -> bool {
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let page_of = self.desk.page();
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                let by = if key.code == KeyCode::Up { -1 } else { 1 };
                if let Some(cursor) = page.cursor(&mut self.desk.ui) {
                    cursor.step(by, rows, key_of);
                }
            }
            KeyCode::Enter => {
                let on = page
                    .cursor(&mut self.desk.ui)
                    .and_then(|c| c.on(rows, &key_of));
                if let Some(on) = on.map(|row| key_of(row).to_string()) {
                    act(self, &on);
                }
            }
            KeyCode::Esc => match page {
                Page::Setting => self.desk.ui.sheet = None,
                Page::Skill => self.desk.ui.skills = None,
            },
            KeyCode::PageUp => self.desk.scroll(-page_of),
            KeyCode::PageDown => self.desk.scroll(page_of),
            _ => {}
        }
        true
    }

    /// A key on the settings screen; answers whether the session goes on.
    /// The arrows walk the rows, Enter acts on the chosen one, Esc steps
    /// back; while a count is written the keys are that field's.
    pub(super) fn settings_key(&mut self, key: KeyEvent) -> bool {
        let typing = (self.desk.ui.sheet.as_ref())
            .and_then(|sheet| sheet.typing.as_ref())
            .map(|(name, draft)| (name.clone(), draft.text().to_string()));
        if let Some((name, written)) = typing {
            // Ctrl-Q ends the session, even from the field: it types no letter.
            if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
                return false;
            }
            // The field takes what is typed of a number; Enter writes it,
            // Esc leaves the row's value as it was.
            let ends = match key.code {
                KeyCode::Esc => Some(None),
                KeyCode::Enter => Some(Some(written)),
                _ => None,
            };
            if let Some(done) = ends {
                if let Some(sheet) = &mut self.desk.ui.sheet {
                    sheet.typing = None;
                }
                if let Some(digits) = done {
                    self.count(&name, &digits);
                }
                return true;
            }
            let ui = &mut self.desk.ui;
            if let Some((_, draft)) = (ui.sheet.as_mut()).and_then(|sheet| sheet.typing.as_mut()) {
                digits(draft, key);
            }
            return true;
        }
        let rows = self.sheet_rows();
        self.page_key(Page::Setting, key, &rows, |row| &row.name, Self::act)
    }

    /// Enter on a row, or a click on it: the row becomes the one the arrows
    /// are on, and its widget acts — a switch flips, a choice steps, a count
    /// takes to be typed, a model opens the models' menu. A key the screen
    /// does not write does nothing: a widget that cannot work is no widget.
    pub(super) fn act(&mut self, name: &str) {
        let Some(row) = (self.sheet_rows().into_iter()).find(|row| row.name == name) else {
            return;
        };
        if let Some(sheet) = &mut self.desk.ui.sheet {
            sheet.cursor.chosen = Some(row.name.clone());
        }
        let held = self.chat.settings.value(name).clone();
        match row.widget {
            None => {}
            Some(settings::Widget::Toggle) => {
                let on = held == Value::Bool(true);
                self.write(name, &json!(!on));
            }
            Some(settings::Widget::Choice(values)) => {
                // The word after the one in force, round the agent's list; the
                // agent is what refuses a value it does not have.
                let at = (values.iter())
                    .position(|value| Value::String((*value).to_string()) == held)
                    .map_or(0, |at| (at + 1) % values.len());
                self.write(name, &json!(values[at]));
            }
            Some(settings::Widget::Count) => {
                let digits = held.as_u64().map(|count| count.to_string());
                if let Some(sheet) = &mut self.desk.ui.sheet {
                    sheet.writing(name, digits.as_deref().unwrap_or_default());
                }
            }
            Some(settings::Widget::Model) => self.pick_model(name, held.as_str()),
        }
    }

    /// A model's row: the models' menu opens over the screen, on the model
    /// that key holds, and what it picks is written to it.
    fn pick_model(&mut self, key: &str, held: Option<&str>) {
        let none = |session: &mut Session, why: &str| {
            session
                .chat
                .settings
                .asked
                .refused
                .insert(key.to_string(), why.to_string());
        };
        if self.open().is_none() {
            return none(self, "The agent is gone: no model can be picked.");
        }
        if self.chat.models.is_empty() {
            return none(self, "The agent lists no model to pick from.");
        }
        let models = match held {
            Some(held) => Models::holding(&self.chat, held),
            None => Models::on(&self.chat),
        };
        self.desk.ui.pick = Some(Pick::Setting {
            key: key.to_string(),
            models,
        });
        // A `models.toml` edited by hand is seen here, as it is by the bar's menu.
        self.ask(providers::RELOAD, &json!({}));
    }

    /// A write the screen makes: the agent validates it, and its answer is
    /// what the row shows (`Settings::wrote`).
    pub(super) fn write(&mut self, key: &str, value: &Value) {
        // What was said of the row stands until it is written again.
        self.chat.settings.asked.refused.remove(key);
        self.ask(settings::SET, &json!({ "key": key, "value": value }));
    }

    /// The digits written for `key`: a whole number goes as one, and the
    /// agent's own limit is what refuses it. Nothing written is nothing to
    /// write, and the screen says so instead of writing an empty value.
    fn count(&mut self, key: &str, digits: &str) {
        if let Ok(number) = digits.trim().parse::<u64>() {
            return self.write(key, &json!(number));
        }
        let said = if digits.trim().is_empty() {
            "Write a whole number first: Esc leaves the value as it is."
        } else {
            "That is too large a number to write."
        };
        self.chat
            .settings
            .asked
            .refused
            .insert(key.to_string(), said.to_string());
    }
}

/// What a key writes into a count: its digits, and the keys that move in
/// what is written. Anything else is left alone — a count takes no sign, no
/// point and no letter.
fn digits(draft: &mut Draft, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char(digit) if digit.is_ascii_digit() && !ctrl => {
            draft.insert(digit.encode_utf8(&mut [0; 4]));
        }
        _ => {
            crate::desk::edit(draft, key, false);
        }
    }
}
