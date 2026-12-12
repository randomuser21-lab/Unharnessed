//! The agent's skills as it tells them over its `_unharnessed/skills/list`
//! and `_unharnessed/skills/set` methods
//! (`crates/uh-daemon/src/acp/skills.rs`): every skill it resolves, the
//! folders the global `skills` setting adds, what keeps a skill from
//! loading, whether the next start loads other skills than the running
//! agent has, and the toggles the screen makes. The screen itself is
//! `skills/screen.rs`.
//!
//! `enabled` is what the *next* start loads and `active` what the running
//! agent has: the two disagree until the agent is started again, and that
//! difference is what this screen must not flatten.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use crate::settings::{Given, Object};

pub(crate) mod screen;

pub(crate) use screen::{draw, Sheet};

/// Every skill the agent resolves, with its folders, problems and whether a
/// restart changes them.
pub(crate) const LIST: &str = "_unharnessed/skills/list";
/// Turns one skill on or off: `{ path, enabled }`. It answers like `list`,
/// so the answer is the new truth, not a hopeful local update.
pub(crate) const SET: &str = "_unharnessed/skills/set";

/// One skill, as the agent lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Skill {
    pub name: String,
    pub description: String,
    /// Its file: what `skills/set` names.
    pub path: String,
    /// Its folder, `~` for the home folder.
    pub location: String,
    /// `builtin`, `user`, `folder` or `project`.
    pub source: String,
    /// The agent loads it when it starts.
    pub enabled: bool,
    /// The running agent has it.
    pub active: bool,
}

/// What keeps a skill from loading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Problem {
    pub message: String,
    /// Its file or folder, when the agent named one.
    pub path: Option<String>,
}

/// An answer to `skills/list` — and to `skills/set`, which answers alike.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct View {
    pub skills: Vec<Skill>,
    /// The folders the global `skills` setting adds: read-only on this
    /// screen, folder management being out of its scope.
    pub folders: Vec<String>,
    pub problems: Vec<Problem>,
    /// The next start loads other skills than the running agent has.
    pub restart: bool,
}

/// What the client asked the agent, by request id.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Asked {
    /// The skills as the agent resolves them.
    Read,
    /// The toggle of the skill at that file.
    Wrote(String),
}

#[derive(Default)]
pub(crate) struct Skills {
    /// `None` until the agent has answered.
    pub view: Option<View>,
    /// Why the skills could not be read, until they are.
    pub unread: Option<String>,
    /// What the agent refused of a toggle, by the skill's file: it stands
    /// until that skill is toggled again. The row keeps the state the last
    /// answer gave it.
    pub refused: HashMap<String, String>,
    /// The requests we sent that are ours, until their answer comes.
    asked: HashMap<i64, Asked>,
}

/// The answer to `skills/list` — and to `skills/set`, which answers alike —
/// as the agent writes it (`crates/uh-daemon/src/acp/skills.rs`).
#[derive(Debug, Default, Deserialize)]
struct Answer {
    /// Every skill the agent resolves. Absent, or not a list, means the
    /// answer is no list of skills at all.
    #[serde(default)]
    skills: Given<Vec<Object<Entry>>>,
    /// The folders the global `skills` setting adds.
    #[serde(default)]
    folders: Given<Vec<Given<String>>>,
    /// What keeps a skill from loading.
    #[serde(default)]
    problems: Given<Vec<Object<Trouble>>>,
    /// The next start loads other skills than the running agent has.
    #[serde(default)]
    restart: Given<bool>,
}

/// One skill, as the agent lists it.
#[derive(Debug, Default, Deserialize)]
struct Entry {
    #[serde(default)]
    name: Given<String>,
    #[serde(default)]
    description: Given<String>,
    #[serde(default)]
    path: Given<String>,
    #[serde(default)]
    location: Given<String>,
    #[serde(default)]
    source: Given<String>,
    #[serde(default)]
    enabled: Given<bool>,
    #[serde(default)]
    active: Given<bool>,
}

/// One thing keeping a skill from loading, as the agent lists it.
#[derive(Debug, Default, Deserialize)]
struct Trouble {
    #[serde(default)]
    message: Given<String>,
    #[serde(default)]
    path: Given<String>,
}

/// A text field, made safe for the screen; nothing when the agent wrote
/// something that is not a string.
fn said(given: &Given<String>) -> Option<String> {
    given
        .0
        .as_deref()
        .map(|text| crate::text::one_line(&crate::text::clean(text)))
}

/// The answer as the screen reads it: `None` when it is not a list of
/// skills at all.
fn view(result: &Value) -> Option<View> {
    let answer = Object::<Answer>::deserialize(result).ok()?.0?;
    let skills = (answer.skills.0?)
        .into_iter()
        .filter_map(|entry| {
            let skill = entry.0?;
            Some(Skill {
                name: said(&skill.name).filter(|name| !name.is_empty())?,
                description: said(&skill.description).unwrap_or_default(),
                path: said(&skill.path).filter(|path| !path.is_empty())?,
                location: said(&skill.location).unwrap_or_default(),
                source: said(&skill.source).unwrap_or_default(),
                enabled: skill.enabled.0?,
                active: skill.active.0?,
            })
        })
        .collect();
    let problems = (answer.problems.0.unwrap_or_default())
        .into_iter()
        .filter_map(|problem| {
            let trouble = problem.0?;
            Some(Problem {
                message: said(&trouble.message)?,
                path: said(&trouble.path).filter(|path| !path.is_empty()),
            })
        })
        .collect();
    let folders = (answer.folders.0.unwrap_or_default())
        .into_iter()
        .filter_map(|folder| said(&folder))
        .filter(|folder| !folder.is_empty())
        .collect();
    Some(View {
        skills,
        folders,
        problems,
        restart: answer.restart.0 == Some(true),
    })
}

impl Skills {
    /// A request the client sent; answers whether it was one of these.
    pub(crate) fn sent(&mut self, id: i64, method: &str, params: &Value) -> bool {
        let asked = match method {
            LIST => Asked::Read,
            // A toggle names the skill's file: the refusal is kept for it.
            // The params are the ones this client built (`live/skills.rs`), so
            // they are the user's own JSON.
            SET => Asked::Wrote(
                params
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => return false,
        };
        self.asked.insert(id, asked);
        true
    }

    /// The answer to a read: `None` when it was not ours, else whether it
    /// could be read at all.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) -> Option<bool> {
        if self.asked.get(&id) != Some(&Asked::Read) {
            return None;
        }
        self.asked.remove(&id);
        // The envelope itself (`result`, `error`) stays a `Value`: it belongs
        // to the frames' owner. What `result` carries is read by `view`; the
        // `error` member's shape is the contract's `JsonRpcError`, of which
        // only its presence is read here (its words are `json::why`'s).
        let read = view(frame.get("result").unwrap_or(&Value::Null));
        self.unread = read
            .is_none()
            .then(|| "The agent's skills could not be read.".to_string());
        if let Some(view) = read {
            self.view = Some(view);
        }
        Some(self.unread.is_none())
    }

    /// The answer to a toggle: `None` when the request was not ours, else
    /// whether the agent refused it (and why, in `refused`).
    ///
    /// A taken toggle answers with the skills as they now are: that answer
    /// is what the screen shows, so nothing is flipped locally and read back.
    pub(crate) fn wrote(&mut self, id: i64, frame: &Value) -> Option<bool> {
        let Some(Asked::Wrote(path)) = self.asked.get(&id).cloned() else {
            return None;
        };
        self.asked.remove(&id);
        // The envelope, as in `answered`: a refusal is the `error` member.
        if frame.get("error").is_none() {
            if let Some(view) = frame.get("result").and_then(view) {
                self.view = Some(view);
                self.unread = None;
            }
            self.refused.remove(&path);
            return Some(false);
        }
        self.refused
            .insert(path, crate::json::why(frame, "the agent did not say why"));
        Some(true)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// An answer to request `id`, carrying `result`.
    fn answered_as(id: i64, result: &Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn skill(name: &str, enabled: bool, active: bool) -> Value {
        json!({
            "name": name,
            "description": format!("About {name}."),
            "path": format!("/skills/{name}/SKILL.md"),
            "location": "/skills",
            "source": "user",
            "enabled": enabled,
            "active": active,
        })
    }

    // How the answer could be read wrong, listed before the code: a skill
    // with no file (nothing to toggle) kept as a row; `enabled` and `active`
    // taken one for the other, which would hide that the two disagree; a
    // description with an escape sequence or a line break reaching the
    // screen; a problem whose path is missing read as an empty path; the
    // folders and the restart flag dropped.
    #[test]
    fn the_skills_are_read_as_listed() {
        let read = view(&json!({
            "skills": [
                skill("tidy", true, true),
                skill("old", false, true),
                { "name": "broken", "description": "x", "path": "", "enabled": true, "active": true },
                { "name": "unreadable", "description": "x", "path": "/p/a.md" },
            ],
            "folders": ["~/.agents/skills", "", 7],
            "problems": [
                { "message": "failed to parse\nthe front matter", "path": "/p/b/SKILL.md" },
                { "message": "two skills are named tool" },
                { "path": "/p/c" },
            ],
            "restart": true,
        }))
        .expect("a list of skills");

        let names: Vec<&str> = read
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect();
        assert_eq!(names, ["tidy", "old"], "a skill with no file is no row");
        assert_eq!(
            (read.skills[1].enabled, read.skills[1].active),
            (false, true)
        );
        assert_eq!(read.skills[0].source, "user");
        assert_eq!(read.folders, ["~/.agents/skills"]);
        assert!(read.restart);
        assert_eq!(
            read.problems,
            [
                Problem {
                    message: "failed to parse the front matter".to_string(),
                    path: Some("/p/b/SKILL.md".to_string()),
                },
                Problem {
                    message: "two skills are named tool".to_string(),
                    path: None,
                },
            ],
            "a problem with no message is no problem"
        );
    }

    // An answer to a request we did not send is not ours, and an answer
    // that is no list of skills is read as a failure rather than as none.
    #[test]
    fn an_answer_that_is_not_a_list_is_no_answer() {
        let mut skills = Skills::default();
        assert!(skills.sent(1, LIST, &json!({})));
        assert_eq!(
            skills.answered(2, &answered_as(2, &json!({ "skills": [] }))),
            None
        );
        assert_eq!(
            skills.answered(1, &answered_as(1, &json!({ "skills": "none" }))),
            Some(false)
        );
        assert!(skills.unread.is_some());
        assert!(skills.view.is_none());
    }

    // A toggle: refused, the row keeps the state the last answer gave it and
    // the agent's own words are kept for it; taken, the answer — the new
    // list — is what the screen shows, with no local flip in between.
    #[test]
    fn a_toggle_shows_the_agents_answer_and_keeps_a_refusal() {
        let mut skills = Skills::default();
        assert!(skills.sent(1, LIST, &json!({})));
        let first = answered_as(1, &json!({ "skills": [skill("tidy", true, true)] }));
        assert_eq!(skills.answered(1, &first), Some(true));
        assert!(skills.view.as_ref().unwrap().skills[0].enabled);

        // The agent refuses: nothing changed, and it said why.
        assert!(skills.sent(
            2,
            SET,
            &json!({ "path": "/skills/tidy/SKILL.md", "enabled": false })
        ));
        let refused = json!({ "jsonrpc": "2.0", "id": 2, "error": {
            "code": -32602,
            "message": "invalid params",
            "data": { "details": "another entry of the skills setting turns it off" },
        } });
        assert_eq!(skills.wrote(2, &refused), Some(true));
        assert_eq!(
            skills
                .refused
                .get("/skills/tidy/SKILL.md")
                .map(String::as_str),
            Some("another entry of the skills setting turns it off")
        );
        assert!(
            skills.view.as_ref().unwrap().skills[0].enabled,
            "no local flip"
        );

        // Taken: the answer is the new truth — off, and still active.
        assert!(skills.sent(
            3,
            SET,
            &json!({ "path": "/skills/tidy/SKILL.md", "enabled": false })
        ));
        let took = answered_as(
            3,
            &json!({
                "skills": [skill("tidy", false, true)],
                "restart": true,
            }),
        );
        assert_eq!(skills.wrote(3, &took), Some(false));
        assert!(!skills.refused.contains_key("/skills/tidy/SKILL.md"));
        let view = skills.view.as_ref().unwrap();
        assert_eq!(
            (view.skills[0].enabled, view.skills[0].active),
            (false, true)
        );
        assert!(view.restart);
        // A read's answer is not a toggle's.
        assert!(skills.sent(4, LIST, &json!({})));
        assert_eq!(skills.wrote(4, &took), None);
    }
}
