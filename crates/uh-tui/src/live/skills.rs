//! `/skills`: the agent's skills as a read-only panel over the
//! conversation's last rows, like the plan's. It opens on what the agent now
//! resolves (`_unharnessed/skills/list`), the arrows choose a row, Space
//! turns the chosen one on or off, Esc closes it.
//!
//! Every toggle goes to `_unharnessed/skills/set` and answers with the list
//! as it now is: the panel is redrawn from that answer, never from a flip
//! made here, so a row shows what the agent loads at its next start beside
//! what the running agent has (`enabled` beside `active`). A refusal is
//! kept for the skill's file and shown in the agent's own words, the row
//! keeping the state the last answer gave it.

use crate::skills::{self, Skill};

use super::{json, KeyCode, KeyEvent, KeyModifiers, Session};

impl Session {
    /// `/skills`: the panel opens on what the agent has now, or closes.
    pub(super) fn skills(&mut self) {
        let ui = &mut self.desk.ui;
        ui.skills = !ui.skills;
        if !ui.skills {
            return;
        }
        self.chat.skills.cursor.opened();
        if self.agent.is_some() {
            self.read_skills();
        } else {
            self.chat.skills.asked.forget_pending();
            self.chat.skills.unread = Some(
                "The agent is gone: its skills cannot be read, nor turned on or off.".to_string(),
            );
        }
        (self.desk.ui.pick, self.desk.ui.slash, self.desk.ui.menu) = (None, None, None);
    }

    /// The rows the panel shows, as the agent last answered.
    fn skill_rows(&self) -> Vec<Skill> {
        (self.chat.skills.view.as_ref()).map_or_else(Vec::new, |view| view.skills.clone())
    }

    /// A key while the panel is open: the arrows walk its rows, Space turns
    /// the chosen one on or off, Esc closes the panel. Any other key is not
    /// the panel's and goes on to the message box; answers whether it was
    /// taken.
    pub(super) fn skills_key(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        match key.code {
            KeyCode::Esc => self.desk.ui.skills = false,
            KeyCode::Up | KeyCode::Down => {
                let by = if key.code == KeyCode::Up { -1 } else { 1 };
                let rows = self.skill_rows();
                let on = (self.chat.skills.cursor.on(&rows, |row| &row.path))
                    .map(|row| row.path.clone());
                if by < 0
                    && on.is_some()
                    && rows.first().is_some_and(|first| Some(&first.path) == on.as_ref())
                {
                    // Already on the first skill: back to the top of the
                    // panel, where what keeps a skill from loading stands.
                    self.chat.skills.cursor.show(0);
                } else {
                    if by > 0 {
                        // The screen already lights a row before any arrow:
                        // establish it, so the first Down reaches the next.
                        if let Some(on) = on {
                            self.chat.skills.cursor.chosen = Some(on);
                        }
                    }
                    self.chat.skills.cursor.step(by, &rows, |row| &row.path);
                }
            }
            KeyCode::Char(' ') => {
                let rows = self.skill_rows();
                let chosen = (self.chat.skills.cursor.on(&rows, |row| &row.path))
                    .map(|row| row.path.clone());
                if let Some(path) = chosen {
                    self.act_skill(&path);
                }
            }
            _ => return false,
        }
        true
    }

    /// Space on the chosen row, or a click on it: the row becomes the one the
    /// arrows are on, and the skill is turned on or off — through the agent,
    /// which answers with the list as it now is.
    pub(super) fn act_skill(&mut self, path: &str) {
        // A view the agent has not confirmed since (a failed re-read, the
        // agent gone) is stale: it is shown as such, and not toggled on.
        if self.chat.skills.unread.is_some() {
            return;
        }
        let Some(row) = (self.skill_rows().into_iter()).find(|row| row.path == path) else {
            return;
        };
        self.chat.skills.cursor.chosen = Some(row.path.clone());
        self.toggle_skill(&row.path, !row.enabled);
    }

    /// A toggle the panel makes: it goes to the agent, whose answer is the
    /// list to show (`Skills::wrote`). What was refused of the skill is no
    /// longer said of it.
    fn toggle_skill(&mut self, path: &str, enabled: bool) {
        self.chat.skills.asked.refused.remove(path);
        self.ask(skills::SET, &json!({ "path": path, "enabled": enabled }));
    }
}
