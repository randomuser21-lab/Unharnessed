//! The agent's settings as it tells them over its `_unharnessed/settings/get`
//! method (`crates/uh-daemon/src/acp/settings.rs`): the effective settings
//! (global file with project overrides), their defaults, the keys whose
//! change the agent applies when it next starts, and the load errors. The
//! TUI reads them and never writes one: the chat and the renderer read
//! `images.autoResize` and `images.blockImages` to know how to take an
//! image.

use std::cell::Cell;
use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::json::{Given, Object};

pub(crate) const GET: &str = "_unharnessed/settings/get";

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
    /// like a fresh install, so its error is kept rather than the defaults.
    pub errors: Vec<LoadError>,
}

/// What a request we sent was.
enum Sent {
    /// A read of the whole view.
    Read,
    /// The write of that key.
    Wrote(String),
}

/// The requests a screen sent and has not heard back of, and what the agent
/// refused of its writes: `/skills` writes through this too.
#[derive(Default)]
pub(crate) struct Asked {
    /// What the agent refused of a write, by the key it named: it stands
    /// until that key is written again.
    pub refused: HashMap<String, String>,
    /// The requests we sent that are ours, until their answer comes.
    ids: HashMap<i64, Sent>,
}

impl Asked {
    /// A request the client sent; answers whether it was one of ours: a read
    /// (`read`), or a write (`write`) naming its key in the `key` member of
    /// the params this client built.
    pub(crate) fn sent(
        &mut self,
        id: i64,
        method: &str,
        (read, write, key): (&str, &str, &str),
        params: &Value,
    ) -> bool {
        let sent = if method == read {
            Sent::Read
        } else if method == write {
            let key = (params.get(key).and_then(Value::as_str)).unwrap_or_default();
            Sent::Wrote(key.to_string())
        } else {
            return false;
        };
        self.ids.insert(id, sent);
        true
    }

    /// The answer to a read: `None` when the request was not one of ours,
    /// else whether it could be read at all — what `read` made of the frame's
    /// `result` in `view` when it could. The envelope stays a `Value`: it
    /// belongs to the frames' owner, and only its `error` member's presence
    /// is read here.
    pub(crate) fn answered<T>(
        &mut self,
        id: i64,
        frame: &Value,
        read: fn(&Value) -> Option<T>,
        view: &mut Option<T>,
    ) -> Option<bool> {
        if !matches!(self.ids.get(&id), Some(Sent::Read)) {
            return None;
        }
        self.ids.remove(&id);
        let read = read(frame.get("result").unwrap_or(&Value::Null));
        let parsed = read.is_some();
        if let Some(read) = read {
            *view = Some(read);
        }
        Some(parsed)
    }

    /// The answer to a write: `None` when the request was not one of ours,
    /// else whether the agent refused it — its words kept in `refused` for
    /// the key, dropped when taken — and what `read` made of its view.
    pub(crate) fn wrote<T>(
        &mut self,
        id: i64,
        frame: &Value,
        read: fn(&Value) -> Option<T>,
    ) -> Option<(bool, Option<T>)> {
        let Sent::Wrote(key) = self.ids.get(&id)? else {
            return None;
        };
        let key = key.clone();
        self.ids.remove(&id);
        if frame.get("error").is_some() {
            self.refused
                .insert(key, crate::json::why(frame, "the agent did not say why"));
            return Some((true, None));
        }
        self.refused.remove(&key);
        Some((false, frame.get("result").and_then(read)))
    }
}

#[derive(Default)]
pub(crate) struct Settings {
    /// `None` until the agent has answered.
    pub view: Option<View>,
    /// Why the settings could not be read, until they are.
    pub unread: Option<String>,
    /// The requests we sent, and the writes the agent refused.
    pub asked: Asked,
}

/// The answer to `settings/get` as the agent writes it
/// (`crates/uh-daemon/src/acp/settings.rs`).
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
    /// What the agent holds for `key`: the file's value, else what the agent
    /// uses without one.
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
        // A read, and no write: the screen is gone, and the TUI writes nothing.
        self.asked.sent(id, method, (GET, "", "key"), params)
    }

    /// The answer to request `id`: `None` when it was not one of these,
    /// `Some(false)` when it was and could not be read.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) -> Option<bool> {
        let read = self.asked.answered(id, frame, view, &mut self.view)?;
        self.unread = (!read).then(|| "The agent's settings could not be read.".to_string());
        Some(read)
    }
}

/// The row a page's arrows are on, by its key, and where the page is in its
/// rows: the skills' and the saved conversations' screens walk the same
/// cursor.
#[derive(Clone, Default)]
pub(crate) struct Cursor {
    /// The row the arrows are on, by its key: an answer to the agent keeps
    /// the place.
    pub chosen: Option<String>,
    /// The first row in view, and whether the chosen row is to be brought into it.
    top: Cell<usize>,
    reveal: Cell<bool>,
}

impl Cursor {
    /// The row Enter acts on: the one the arrows chose, while it shows; else
    /// the first.
    #[must_use]
    pub(crate) fn on<'a, T>(&self, rows: &'a [T], key: impl Fn(&T) -> &str) -> Option<&'a T> {
        let at = (rows
            .iter()
            .position(|row| Some(key(row)) == self.chosen.as_deref()))
        .unwrap_or(0);
        rows.get(at)
    }

    /// The arrows: the chosen row moves `by` rows through `rows`.
    pub(crate) fn step<T>(&mut self, by: isize, rows: &[T], key: impl Fn(&T) -> &str) {
        let last = rows.len().saturating_sub(1);
        let at = match rows
            .iter()
            .position(|row| Some(key(row)) == self.chosen.as_deref())
        {
            Some(at) => at.saturating_add_signed(by).min(last),
            None => 0,
        };
        self.chosen = rows.get(at).map(|row| key(row).to_string());
        self.reveal.set(true);
    }

    /// The screen's first row in view moves to `to`.
    pub(crate) fn show(&mut self, to: usize) {
        self.top.set(to);
    }

    /// The chosen row is to be brought into view, with what it opened on.
    pub(crate) fn reveal(&mut self) {
        self.reveal.set(true);
    }

    /// Where the page is in its rows, as `connect::page` takes it.
    pub(crate) fn place(&self) -> (&Cell<usize>, &Cell<bool>) {
        (&self.top, &self.reveal)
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
    // error travels with the answer so the file's break is known.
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
