//! The agent's settings as it tells them over its `_unharnessed/settings/get`
//! and `_unharnessed/settings/set` methods
//! (`crates/uh-daemon/src/acp/settings.rs`): the effective settings (global
//! file with project overrides), their defaults, the keys whose change the
//! agent applies when it next starts, the load errors, and the writes the
//! screen makes. The screen itself is `settings/screen.rs`; the chat and the
//! renderer read these values too, for images.

use std::collections::HashMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

pub(crate) mod screen;

pub(crate) use screen::{draw, Sheet, Widget};

pub(crate) const GET: &str = "_unharnessed/settings/get";
/// Writes one key into the agent's global settings file: `{ key, value }`.
/// The agent validates it, so the screen writes no rule of its own.
pub(crate) const SET: &str = "_unharnessed/settings/set";

/// A settings file the agent could not read whole, with the scope it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LoadError {
    /// `global` or `project`.
    pub scope: String,
    pub message: String,
}

/// The effective settings (`settings/get`): keys are the file's dotted
/// paths, values what the agent uses after the project overrides.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct View {
    /// Each key's value in the file; `null` when unset.
    pub values: Map<String, Value>,
    /// What the agent uses for an unset key; `null`: nothing.
    pub defaults: Map<String, Value>,
    /// The keys whose change applies when the agent next starts, as the
    /// agent lists them — not a list the client keeps.
    pub restart: Vec<String>,
    /// The files that could not be read whole: a corrupt file must not look
    /// like a fresh install, so the screen says it instead of the defaults.
    pub errors: Vec<LoadError>,
}

/// What the client asked the agent, by request id.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Asked {
    /// The effective settings.
    Read,
    /// The write of that key.
    Wrote(String),
}

#[derive(Default)]
pub(crate) struct Settings {
    /// `None` until the agent has answered.
    pub view: Option<View>,
    /// Why the settings could not be read, until they are.
    pub unread: Option<String>,
    /// What the agent refused of a write, by key: it stands until that key
    /// is written again. The row keeps the value it had.
    pub refused: HashMap<String, String>,
    /// A write was answered: the settings are to be read again, the agent's
    /// answer being the truth rather than what the screen hoped.
    reread: bool,
    /// The requests we sent that are ours, until their answer comes.
    asked: HashMap<i64, Asked>,
}

/// A field of one of the agent's answers, read so that a value of another
/// type is absent rather than fatal: the agent writes these shapes, and one
/// it wrote otherwise costs the field — or the row — never the answer around
/// it. An answer the client cannot read whole would show as an agent that
/// said nothing at all.
///
/// This is the one reader the three answer screens share; it belongs beside
/// the other answer accessors in `json.rs`, which another lot holds.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Given<T>(pub(crate) Option<T>);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Given<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Given(serde_json::from_value(value).ok()))
    }
}

impl Given<String> {
    /// The text it carried, empty when the agent wrote none: a field it may
    /// leave out reads as the empty string it does not show.
    pub(crate) fn said(&self) -> &str {
        self.0.as_deref().unwrap_or_default()
    }
}

/// One of the agent's answers, or one row of one: an object, as it writes
/// them. A list written where an object belongs names none (serde would
/// otherwise fill the fields in order from it), and a field of another type
/// is absent rather than fatal, as [`Given`] reads it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Object<T>(pub(crate) Option<T>);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(Object(if value.is_object() {
            serde_json::from_value(value).ok()
        } else {
            None
        }))
    }
}

/// The answer to `settings/get` — and to `settings/set`, which answers alike
/// — as the agent writes it (`crates/uh-daemon/src/acp/settings.rs`).
#[derive(Debug, Default, Deserialize)]
struct Answer {
    /// Each key's value in the file; `null` when unset. The values stay
    /// raw: they are the user's own settings JSON, in every shape a key has.
    #[serde(default)]
    values: Given<Map<String, Value>>,
    /// What the agent uses for an unset key.
    #[serde(default)]
    defaults: Given<Map<String, Value>>,
    /// The keys whose change applies on the next start, as the agent lists
    /// them.
    #[serde(default)]
    restart: Given<Vec<Given<String>>>,
    #[serde(default)]
    errors: Given<Vec<Object<Failure>>>,
}

/// A settings file the agent could not read whole.
#[derive(Debug, Default, Deserialize)]
struct Failure {
    #[serde(default)]
    scope: Given<String>,
    #[serde(default)]
    message: Given<String>,
}

/// The answer's `result`, once read: the agent's answer is a `Value` at the
/// frame it arrived in, and nothing else here is.
fn view(result: &Value) -> Option<View> {
    let answer = Object::<Answer>::deserialize(result).ok()?.0?;
    let listed = |rows: Given<Vec<Given<String>>>| -> Vec<String> {
        (rows.0.unwrap_or_default())
            .into_iter()
            .filter_map(|entry| entry.0)
            .collect()
    };
    let errors = (answer.errors.0.unwrap_or_default())
        .into_iter()
        .filter_map(|error| {
            let error = error.0?;
            Some(LoadError {
                scope: error.scope.0?,
                message: crate::text::clean(error.message.0.as_deref()?),
            })
        })
        .collect();
    Some(View {
        values: answer.values.0?,
        defaults: answer.defaults.0?,
        restart: listed(answer.restart),
        errors,
    })
}

impl Settings {
    /// What the screen shows for `key`: the file's value, else what the
    /// agent uses without one.
    #[must_use]
    pub(crate) fn value(&self, key: &str) -> &Value {
        let Some(view) = &self.view else {
            return &Value::Null;
        };
        (view.values.get(key).filter(|value| !value.is_null()))
            .or_else(|| view.defaults.get(key))
            .unwrap_or(&Value::Null)
    }

    /// `key` is `true`, in the file or by default.
    #[must_use]
    pub(crate) fn on(&self, key: &str) -> bool {
        self.value(key) == &Value::Bool(true)
    }

    /// A request the client sent; answers whether it was one of these.
    pub(crate) fn sent(&mut self, id: i64, method: &str, params: &Value) -> bool {
        let asked = match method {
            GET => Asked::Read,
            // A write the screen made names its key: the answer is kept for
            // that row alone. The params are the ones this client built
            // (`live/setting.rs`), so they are the user's own JSON.
            SET => Asked::Wrote(
                params
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => return false,
        };
        self.asked.insert(id, asked);
        true
    }

    /// The answer to request `id`: `None` when it was not one of these,
    /// `Some(false)` when it was and could not be read.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) -> Option<bool> {
        if self.asked.get(&id) != Some(&Asked::Read) {
            return None;
        }
        self.asked.remove(&id);
        // The envelope itself (`result`, `error`) stays a `Value`: it belongs
        // to the frames' owner. What `result` carries is read by `view`; the
        // `error` member's shape is the contract's `JsonRpcError`, of which
        // only its presence is read here (its words are `json::why`'s).
        let result = frame.get("result").unwrap_or(&Value::Null);
        let read = view(result);
        self.unread = read
            .is_none()
            .then(|| "The agent's settings could not be read.".to_string());
        Some(read.map(|view| self.view = Some(view)).is_some())
    }

    /// The answer to a write: `None` when the request was not one of ours,
    /// else whether the agent refused it (and why, in `refused`).
    ///
    /// The answer carries the settings as they are now: it is taken as they
    /// are, and the screen reads them again — a value the screen hoped for is
    /// never written into what it shows.
    pub(crate) fn wrote(&mut self, id: i64, frame: &Value) -> Option<bool> {
        let Some(Asked::Wrote(key)) = self.asked.get(&id).cloned() else {
            return None;
        };
        self.asked.remove(&id);
        // The envelope, as in `answered`: a refusal is the `error` member.
        if frame.get("error").is_none() {
            if let Some(view) = frame.get("result").and_then(view) {
                self.view = Some(view);
                self.unread = None;
            }
            self.reread = true;
            self.refused.remove(&key);
            return Some(false);
        }
        self.refused
            .insert(key, crate::json::why(frame, "the agent did not say why"));
        Some(true)
    }

    /// Whether a write was answered since this was last asked: the settings
    /// are to be read again then.
    pub(crate) fn takes_reread(&mut self) -> bool {
        std::mem::take(&mut self.reread)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn told(values: &Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": 1, "result": {
            "values": values,
            "defaults": { "compaction.enabled": true, "retry.maxRetries": 3, "mcpServers": {} },
        } })
    }

    // How the settings could be read wrong: a value the file leaves unset read
    // as nothing rather than as the agent's default; an answer to a request we
    // did not send read as ours.
    #[test]
    fn the_settings_are_read_as_listed() {
        let mut settings = Settings::default();
        let unset =
            json!({ "compaction.enabled": null, "retry.maxRetries": null, "mcpServers": null });
        assert!(settings.sent(1, GET, &json!({})));
        assert_eq!(settings.answered(1, &told(&unset)), Some(true));
        assert!(settings.on("compaction.enabled"));
        assert_eq!(settings.value("retry.maxRetries"), &json!(3));
        assert_eq!(settings.value("mcpServers"), &json!({}));

        let listed = json!({ "id": 2, "result": { "servers": [] } });
        assert_eq!(settings.answered(9, &listed), None);
    }

    // A corrupt settings file must not read as a fresh install: the load
    // error travels with the answer so the page can say the file is broken.
    #[test]
    fn a_load_error_is_kept_with_the_view() {
        let answer = json!({ "jsonrpc": "2.0", "id": 1, "result": {
            "values": {}, "defaults": {},
            "errors": [{ "scope": "global", "message": "key must be a string at line 1 column 3" }],
        } });
        let mut settings = Settings::default();
        assert!(settings.sent(1, GET, &json!({})));
        assert_eq!(settings.answered(1, &answer), Some(true));
        let view = settings.view.expect("the view is still read");
        assert!(
            view.values.is_empty(),
            "no value is invented for a broken file"
        );
        assert_eq!(
            view.errors,
            [LoadError {
                scope: "global".to_string(),
                message: "key must be a string at line 1 column 3".to_string(),
            }]
        );
    }

    // How the answer to a write could be taken wrong: a refusal read as a
    // write (the row would show a value the agent never took), the refusal
    // kept after the key was written again, the settings not read again
    // after a write, or a read's answer taken for a write's.
    #[test]
    fn a_write_shows_what_the_agent_refused_until_it_is_written_again() {
        let mut settings = Settings::default();
        assert!(settings.sent(1, GET, &json!({})));
        assert_eq!(settings.answered(1, &told(&json!({}))), Some(true));
        assert!(!settings.sent(2, "session/list", &json!({})));
        // The agent refuses: the row keeps its old value and says why.
        assert!(settings.sent(
            2,
            SET,
            &json!({ "key": "compaction.preset", "value": "wild" })
        ));
        let refused = json!({ "jsonrpc": "2.0", "id": 2, "error": {
            "code": -32602,
            "message": "invalid params",
            "data": { "details": "compaction.preset takes one of: balanced, aggressive, conservative" },
        } });
        assert_eq!(settings.wrote(2, &refused), Some(true));
        assert_eq!(
            settings
                .refused
                .get("compaction.preset")
                .map(String::as_str),
            Some("compaction.preset takes one of: balanced, aggressive, conservative")
        );
        assert!(!settings.takes_reread(), "a refusal changes nothing");
        assert_eq!(settings.value("compaction.preset"), &Value::Null);
        // The read's answer is not a write's, and the write's is not a read's.
        assert!(settings.sent(9, GET, &json!({})));
        assert_eq!(
            settings.wrote(9, &json!({ "result": { "values": {}, "defaults": {} } })),
            None,
            "a read's answer is not a write's"
        );
        assert_eq!(settings.answered(9, &told(&json!({}))), Some(true));
        // Written again and taken: the refusal goes and the settings are read again.
        assert!(settings.sent(
            3,
            SET,
            &json!({ "key": "compaction.preset", "value": "balanced" })
        ));
        let took = json!({ "jsonrpc": "2.0", "id": 3, "result": {
            "values": { "compaction.preset": "balanced" },
            "defaults": { "compaction.preset": "balanced" },
            "restart": ["compaction.preset"],
        } });
        assert_eq!(settings.wrote(3, &took), Some(false));
        assert!(!settings.refused.contains_key("compaction.preset"));
        assert!(settings.takes_reread());
        assert!(!settings.takes_reread(), "the read is asked for once");
        assert_eq!(settings.value("compaction.preset"), &json!("balanced"));
        assert_eq!(
            settings.view.as_ref().unwrap().restart,
            ["compaction.preset"]
        );
    }

    // The keys the agent says apply on its next start are read from its
    // answer: a list the client kept would drift from the agent's.
    #[test]
    fn the_restart_keys_are_the_agents_own() {
        let answer = json!({ "jsonrpc": "2.0", "id": 1, "result": {
            "values": {}, "defaults": {},
            "restart": ["compaction.enabled", "mcpServers", 7],
        } });
        let mut settings = Settings::default();
        assert!(settings.sent(1, GET, &json!({})));
        assert_eq!(settings.answered(1, &answer), Some(true));
        assert_eq!(
            settings.view.unwrap().restart,
            ["compaction.enabled", "mcpServers"]
        );
    }
}
