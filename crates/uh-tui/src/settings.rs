//! The agent's settings as it tells them over its `_unharnessed/settings/get`
//! and `_unharnessed/mcp/list` methods
//! (`crates/uh-daemon/src/acp/{settings,mcp_servers}.rs`): the effective
//! settings (global file with project overrides) and their defaults, and the
//! MCP servers. The screen that wrote them is gone: the chat and the renderer
//! read them, for images and for the servers a sign-in changed.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::json::text;
use crate::text::clean;

pub(crate) const GET: &str = "_unharnessed/settings/get";
pub(crate) const MCP_LIST: &str = "_unharnessed/mcp/list";

/// The effective settings (`settings/get`): keys are the file's dotted
/// paths, values what the agent uses after the project overrides.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct View {
    /// Each key's value in the file; `null` when unset.
    pub values: Map<String, Value>,
    /// What the agent uses for an unset key; `null`: nothing.
    pub defaults: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Server {
    pub id: String,
    pub label: String,
}

/// What a request was for, until its answer comes.
enum Asked {
    /// The settings read.
    View,
    /// The servers listed.
    Servers,
}

#[derive(Default)]
pub(crate) struct Settings {
    /// `None` until the agent has answered.
    pub view: Option<View>,
    pub servers: Option<Vec<Server>>,
    /// The servers are to be listed again: a sign-in changed one.
    stale: bool,
    asked: HashMap<i64, Asked>,
}

fn view(result: &Value) -> Option<View> {
    let map = |key: &str| result.get(key).and_then(Value::as_object).cloned();
    Some(View {
        values: map("values")?,
        defaults: map("defaults")?,
    })
}

fn servers(result: &Value) -> Option<Vec<Server>> {
    let rows = result.get("servers")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| {
                let id = row.get("id")?.as_str()?.to_string();
                Some(Server {
                    label: text(row, "label").unwrap_or_else(|| clean(&id)),
                    id,
                })
            })
            .collect(),
    )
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

    /// The server of that id.
    #[must_use]
    pub(crate) fn server(&self, id: &str) -> Option<&Server> {
        self.servers.iter().flatten().find(|server| server.id == id)
    }

    /// A sign-in to an MCP server went through: its list shows it, a restart applies it.
    pub(crate) fn signed_in(&mut self) {
        self.stale = true;
    }

    /// The servers are to be listed again: asked once.
    pub(crate) fn stale(&mut self) -> bool {
        std::mem::take(&mut self.stale)
    }

    /// A request the client sent; answers whether it was one of these.
    pub(crate) fn sent(&mut self, id: i64, method: &str, _params: &Value) -> bool {
        let asked = match method {
            GET => Asked::View,
            MCP_LIST => Asked::Servers,
            _ => return false,
        };
        self.asked.insert(id, asked);
        true
    }

    /// The answer to request `id`: `None` when it was not one of these,
    /// `Some(false)` when it was and could not be read.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) -> Option<bool> {
        let asked = self.asked.remove(&id)?;
        let result = frame.get("result").unwrap_or(&Value::Null);
        let read = match asked {
            Asked::View => view(result).map(|view| self.view = Some(view)),
            Asked::Servers => servers(result).map(|servers| self.servers = Some(servers)),
        };
        Some(read.is_some())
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

    // How the settings and the servers could be read wrong: a value the file
    // leaves unset read as nothing rather than as the agent's default; a row
    // without its id kept; a service's other names lost to the search; a
    // sign-in that asks for the servers to be listed again, once.
    #[test]
    fn the_settings_and_the_servers_are_read_as_listed() {
        let mut settings = Settings::default();
        let unset =
            json!({ "compaction.enabled": null, "retry.maxRetries": null, "mcpServers": null });
        assert!(settings.sent(1, GET, &json!({})));
        assert_eq!(settings.answered(1, &told(&unset)), Some(true));
        assert!(settings.on("compaction.enabled"));
        assert_eq!(settings.value("retry.maxRetries"), &json!(3));
        assert_eq!(settings.value("mcpServers"), &json!({}));

        settings.sent(2, MCP_LIST, &json!({}));
        let listed = json!({ "id": 2, "result": { "servers": [
            { "id": "docs", "label": "docs", "source": "user", "status": "not_connected", "signIn": true, "signedIn": false },
            { "id": "linear", "label": "Linear", "source": "catalog", "status": "connected", "signIn": true, "signedIn": true,
              "category": "Project management", "aliases": ["issues"], "token": "Linear API key" },
            { "label": "No id" },
        ] } });
        settings.answered(2, &listed);
        let servers = settings.servers.clone().unwrap_or_default();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].label, "docs");
        assert_eq!(servers[1].label, "Linear");
        assert_eq!(
            settings
                .server("linear")
                .map(|server| server.label.as_str()),
            Some("Linear")
        );

        settings.signed_in();
        assert!(settings.stale() && !settings.stale());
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
    }
}
