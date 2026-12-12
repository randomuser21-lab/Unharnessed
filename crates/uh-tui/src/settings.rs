//! The agent's settings as it tells them over its `_unharnessed/settings/get`
//! method (`crates/uh-daemon/src/acp/settings.rs`): the effective settings
//! (global file with project overrides) and their defaults. The screen that
//! wrote them is gone: the chat and the renderer read them, for images.

use std::collections::HashSet;

use serde_json::{Map, Value};

pub(crate) const GET: &str = "_unharnessed/settings/get";

/// The effective settings (`settings/get`): keys are the file's dotted
/// paths, values what the agent uses after the project overrides.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct View {
    /// Each key's value in the file; `null` when unset.
    pub values: Map<String, Value>,
    /// What the agent uses for an unset key; `null`: nothing.
    pub defaults: Map<String, Value>,
}

#[derive(Default)]
pub(crate) struct Settings {
    /// `None` until the agent has answered.
    pub view: Option<View>,
    /// The settings reads sent, until their answers come.
    asked: HashSet<i64>,
}

fn view(result: &Value) -> Option<View> {
    let map = |key: &str| result.get(key).and_then(Value::as_object).cloned();
    Some(View {
        values: map("values")?,
        defaults: map("defaults")?,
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
    pub(crate) fn sent(&mut self, id: i64, method: &str, _params: &Value) -> bool {
        if method != GET {
            return false;
        }
        self.asked.insert(id);
        true
    }

    /// The answer to request `id`: `None` when it was not one of these,
    /// `Some(false)` when it was and could not be read.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) -> Option<bool> {
        if !self.asked.remove(&id) {
            return None;
        }
        let result = frame.get("result").unwrap_or(&Value::Null);
        match view(result) {
            Some(view) => {
                self.view = Some(view);
                Some(true)
            }
            None => Some(false),
        }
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

    // How the settings could be read wrong: a value the file leaves unset
    // read as nothing rather than as the agent's default, or an answer for a
    // request this client never sent.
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
        assert_eq!(settings.answered(2, &listed), None);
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
    }
}
