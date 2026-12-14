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

use std::collections::HashMap;

use serde_json::Value;
use uh_types::acp::types::ProviderEntry;

use crate::text::clean;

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
    /// Why the last list or reload could not be read, until one can: the
    /// caller's warning reads it, as the settings' own unreadable read is
    /// warned of — a failure no longer passes for an empty list.
    pub unread: Option<String>,
    /// Requests sent and not answered, by the generation that sent them.
    asked: HashMap<i64, u64>,
    /// How many lists have been asked for: the next one's generation.
    generation: u64,
    /// The newest generation whose rows stand.
    applied: u64,
}

fn rows(result: &Value) -> Option<Vec<Provider>> {
    // The answer's own key is the method's envelope, which the contract does
    // not model; the rows are its, read one at a time so a row it cannot read
    // is left out rather than costing the list.
    let rows = result.get("providers")?.as_array()?;
    Some(
        rows.iter()
            .filter_map(|row| serde_json::from_value::<ProviderEntry>(row.clone()).ok())
            .map(|row| Provider {
                key: Key { id: row.id },
                // A name is shown: internal tags stripped as on every
                // other shown surface, controls cleaned.
                name: clean(&crate::acp::prose(&row.name)),
                connected: row.connected,
            })
            .collect(),
    )
}

impl Providers {
    /// A request the client sent: both methods answer the same rows.
    pub(crate) fn sent(&mut self, id: i64, method: &str) {
        if matches!(method, LIST | RELOAD) {
            self.generation += 1;
            let generation = self.generation;
            self.asked.insert(id, generation);
        }
    }

    /// The answer to request `id`, if it was one of these and its rows
    /// could be read and are the freshest asked for; answers whether the
    /// list changed, so that what is said of a provider in the menu and on
    /// the bar is said again with the rows the agent has now. An answer
    /// that could not be read (an error, no rows, or rows none of which
    /// could be read) leaves the list standing and records why in
    /// `unread`; an answer overtaken by a fresher one asked since is
    /// dropped, however it read.
    pub(crate) fn answered(&mut self, id: i64, frame: &Value) -> bool {
        let Some(generation) = self.asked.remove(&id) else {
            return false;
        };
        if generation < self.applied {
            return false;
        }
        let result = frame.get("result").unwrap_or(&Value::Null);
        let listed = rows(result);
        let unreadable = match (&listed, result.get("providers").and_then(Value::as_array)) {
            (Some(list), Some(raw)) => list.is_empty() && !raw.is_empty(),
            _ => listed.is_none(),
        };
        if unreadable {
            self.unread = Some(crate::json::why(
                frame,
                "The agent's providers could not be read.",
            ));
            return false;
        }
        self.list = listed;
        self.unread = None;
        self.applied = generation;
        true
    }

    /// The agent's process ended: a list asked of it is forgotten.
    pub(crate) fn stopped(&mut self) {
        self.asked.clear();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn answer(id: i64, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    }

    fn one_row() -> Value {
        answer(
            1,
            json!({ "providers": [{ "id": "a", "name": "A", "connected": true }] }),
        )
    }

    // How a providers answer could mislead: an error counts as read and
    // the list stays `None` in silence; a reply with no readable row
    // stands as an empty provider list; a stale list answer landing
    // after a reload overwrites the fresher rows.
    #[test]
    fn an_unreadable_answer_is_said_and_a_stale_one_dropped() {
        let mut providers = Providers::default();
        providers.sent(1, LIST);
        let refused = json!({ "jsonrpc": "2.0", "id": 1,
            "error": { "code": -32601, "message": "no such method" } });
        assert!(!providers.answered(1, &refused));
        assert!(providers.list.is_none());
        assert_eq!(providers.unread.as_deref(), Some("no such method"));

        providers.sent(2, LIST);
        let garbled = answer(2, json!({ "providers": [{ "id": 3 }] }));
        assert!(!providers.answered(2, &garbled));
        assert!(providers.list.is_none());

        providers.sent(3, LIST);
        assert!(providers.answered(3, &one_row()));
        providers.sent(4, RELOAD);
        let fresh = answer(
            4,
            json!({ "providers": [{ "id": "b", "name": "B", "connected": false }] }),
        );
        assert!(providers.answered(4, &fresh));
        // A slower answer to the older ask (id 3 was answered, so ask the
        // pair in the other order): reload first, original list second.
        let mut providers = Providers::default();
        providers.sent(1, LIST);
        providers.sent(2, RELOAD);
        assert!(providers.answered(2, &fresh));
        let stale = answer(
            1,
            json!({ "providers": [{ "id": "a", "name": "A", "connected": true }] }),
        );
        assert!(!providers.answered(1, &stale));
        assert_eq!(providers.list.as_ref().map(|rows| rows.len()), Some(1));
        assert_eq!(
            providers
                .list
                .as_ref()
                .and_then(|rows| rows.first())
                .map(|row| row.key.id.as_str()),
            Some("b")
        );
    }

    #[test]
    fn an_answer_that_was_not_asked_for_is_not_ours() {
        let mut providers = Providers::default();
        assert!(!providers.answered(9, &one_row()));
        assert!(providers.list.is_none());
    }
}
