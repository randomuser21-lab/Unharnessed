//! `/skills`: the screen over the agent's skills. It opens on what the agent
//! now resolves (`_unharnessed/skills/list`), the arrows choose a row, Enter
//! turns it on or off, Esc leaves — there is no shortcut of its own, the
//! command is the way in, as for `/settings`.
//!
//! Every toggle goes to `_unharnessed/skills/set` and answers with the list
//! as it now is: the screen is redrawn from that answer, never from a flip
//! made here, so a row shows what the agent loads at its next start beside
//! what the running agent has (`enabled` beside `active`). A refusal is
//! kept for the skill's file and shown in the agent's own words, the row
//! keeping the state the last answer gave it.

use crate::skills::{self, Skill};

use super::{json, setting::Page, KeyEvent, Session};

impl Session {
    /// `/skills`: the agent's skills take the conversation's place, on what
    /// it has now.
    pub(super) fn skills(&mut self) {
        self.desk.ui.skills = Some(skills::Sheet::default());
        (self.desk.ui.history, self.desk.ui.pick, self.desk.ui.sheet) = (None, None, None);
        if self.agent.is_some() {
            self.read_skills();
        } else {
            self.chat.skills.unread = Some(
                "The agent is gone: its skills cannot be read, nor turned on or off.".to_string(),
            );
        }
    }

    /// The rows the screen shows, as the agent last answered.
    fn skill_rows(&self) -> Vec<Skill> {
        (self.chat.skills.view.as_ref()).map_or_else(Vec::new, |view| view.skills.clone())
    }

    /// A key on the skills screen; answers whether the session goes on. The
    /// arrows walk the rows, Enter turns the chosen one on or off, Esc steps
    /// back.
    pub(super) fn skills_key(&mut self, key: KeyEvent) -> bool {
        let rows = self.skill_rows();
        self.page_key(Page::Skill, key, &rows, |row| &row.path, Self::act_skill)
    }

    /// Enter on a row, or a click on it: the row becomes the one the arrows
    /// are on, and the skill is turned on or off — through the agent, which
    /// answers with the list as it now is.
    pub(super) fn act_skill(&mut self, path: &str) {
        let Some(row) = (self.skill_rows().into_iter()).find(|row| row.path == path) else {
            return;
        };
        if let Some(cursor) = &mut self.desk.ui.skills {
            cursor.chosen = Some(row.path.clone());
        }
        self.toggle_skill(&row.path, !row.enabled);
    }

    /// A toggle the screen makes: it goes to the agent, whose answer is the
    /// list to show (`Skills::wrote`). What was refused of the skill is no
    /// longer said of it.
    fn toggle_skill(&mut self, path: &str, enabled: bool) {
        self.chat.skills.asked.refused.remove(path);
        self.ask(skills::SET, &json!({ "path": path, "enabled": enabled }));
    }
}
