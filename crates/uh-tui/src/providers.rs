//! The providers as the agent tells them over its
//! `_unharnessed/providers/list` method
//! (`crates/uh-daemon/src/acp/providers.rs`): the rows of its list —
//! id, name, and whether a credential is configured. There is no key
//! management over ACP anymore: the API key lives in the user's
//! `models.json`, and this list only names the providers the model
//! pickers show.
//!
//! `_unharnessed/providers/reload` answers the same `{ providers }`, after
//! re-reading the catalog from the agent dir: the models' menu asks it as it
//! opens, so a `models.toml` edited by hand (or by another agent on the same
//! folder) is seen without leaving the conversation.

use std::collections::HashSet;

use serde_json::Value;

use crate::json::{flag, text};

pub(crate) const LIST: &str = "_unharnessed/providers/list";
/// Re-reads the catalog first, and answers the same rows.
pub(crate) const RELOAD: &str = "_unharnessed/providers/reload";

/// Which row of the list, by provider id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub id: String,
}

/// One row of the agent's list.
#[derive(Clone, Debug)]
pub(crate) struct Provider {
    pub key: Key,
    pub name: String,
    pub connected: bool,
}

#[derive(Default)]
pub(crate) struct Providers {
    /// The rows; `None` until the agent listed them.
    pub list: Option<Vec<Provider>>,
    asked: HashSet<i64>,
}

fn rows(result: &Value) -> Option<Vec<Provider>> {
    let rows = result.get("providers")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| {
                Some(Provider {
                    key: Key {
                        id: row.get("id")?.as_str()?.to_string(),
                    },
                    name: text(row, "name")?,
                    connected: flag(row, "connected"),
                })
            })
            .collect(),
    )
}

impl Providers {
    /// A request the client sent: both methods answer the same rows.
    pub(crate) fn sent(&mut self, id: i64, method: &str) {
        if matches!(method, LIST | RELOAD) {
            self.asked.insert(id);
        }
    }

    /// The answer to request `id`, if it was one of these.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) {
        if !self.asked.remove(&id) {
            return;
        }
        let result = frame.get("result").unwrap_or(&Value::Null);
        if let Some(list) = rows(result) {
            self.list = Some(list);
        }
    }

    /// The agent's process ended: a list asked of it is forgotten.
    pub(crate) fn stopped(&mut self) {
        self.asked.clear();
    }
}
