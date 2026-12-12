//! `/settings`: the screen over the agent's settings. It opens on what the
//! agent now has (`_unharnessed/settings/get`), the arrows choose a row,
//! Enter acts on the row's widget, Esc leaves — there is no shortcut of its
//! own, the command is the way in. Every write goes to
//! `_unharnessed/settings/set` and the agent's answer decides the row: it
//! validates (a count past its max, a word outside a choice, a value of
//! the wrong kind), so the screen writes no rule of its own and shows what
//! the agent refuses, the row keeping the value it had.

use super::{settings, settings::screen::Row, KeyCode, KeyEvent, KeyModifiers, Session};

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

    /// A key on the settings screen; answers whether the session goes on.
    /// The arrows walk the rows, Enter acts on the chosen one, Esc steps back.
    pub(super) fn settings_key(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Char('q') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let page = self.desk.page();
        match key.code {
            KeyCode::Esc => self.desk.ui.sheet = None,
            KeyCode::Up => {
                let rows = self.sheet_rows();
                if let Some(sheet) = &mut self.desk.ui.sheet {
                    sheet.step(-1, &rows);
                }
            }
            KeyCode::Down => {
                let rows = self.sheet_rows();
                if let Some(sheet) = &mut self.desk.ui.sheet {
                    sheet.step(1, &rows);
                }
            }
            KeyCode::PageUp => self.desk.scroll(-page),
            KeyCode::PageDown => self.desk.scroll(page),
            KeyCode::Enter => {
                let rows = self.sheet_rows();
                let on = (self.desk.ui.sheet.as_ref())
                    .and_then(|sheet| sheet.on(&rows))
                    .map(|row| row.name.clone());
                if let Some(name) = on {
                    self.act(&name);
                }
            }
            _ => {}
        }
        true
    }

    /// Enter on a row, or a click on it: the row becomes the one the arrows
    /// are on. A key the screen does not write does nothing: a widget that
    /// cannot work is no widget.
    pub(super) fn act(&mut self, name: &str) {
        let Some(row) = (self.sheet_rows().into_iter()).find(|row| row.name == name) else {
            return;
        };
        if let Some(sheet) = &mut self.desk.ui.sheet {
            sheet.chosen = Some(row.name);
        }
    }
}
