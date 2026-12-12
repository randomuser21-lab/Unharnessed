//! The settings screen over ACP: the `_unharnessed/settings/*` methods the
//! terminal UI drives. `values` are the effective settings the agent uses
//! (global + project, the project winning the merge); writes go to the
//! global settings file (`<agent dir>/settings.json`) only, so the durable
//! split between the two files is unchanged.
//!
//! The view and the write are deliberately asymmetric: `values` is MERGED,
//! `set` writes the whole value it is given into the global file. A client
//! must never echo `values` back for a map-valued key. `mcpServers` is
//! read-only here: `get` shows its effective value, and `set` refuses it
//! (`-32602`) because a whole-map replace would copy project entries into
//! global; manage those servers with the CLI (`unharnessed mcp add` /
//! `unharnessed mcp remove`) or by editing `settings.json` directly.
//!
//! - `_unharnessed/settings/get` answers `{ values, defaults, restart,
//!   errors }`: each key's effective value (`null` when unset or unusable),
//!   the value the agent uses when it is unset (`null`: nothing), the keys
//!   whose change applies when the agent next starts, and any settings-file
//!   load errors (a corrupt file must not look like a fresh install). The
//!   other keys are read again each time they are used.
//! - `_unharnessed/settings/set` `{ key, value }` writes one key into the
//!   global file (never the project file), or removes it with `null` (its
//!   default applies again), and answers like `get`. An unknown key, a value
//!   of the wrong kind, or the read-only `mcpServers` key is refused with
//!   `-32602` and `data.details`; nothing is written then.
//!
//! Keys are the file's dotted paths (`compaction.enabled`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use uh_core::session_engine::{compaction, provider_failover, provider_park, provider_retry};
use uh_core::settings::{SettingsManager, SettingsScope};

use super::jsonrpc;
use super::producer::FrameSink;

pub(super) const GET: &str = "_unharnessed/settings/get";
pub(super) const SET: &str = "_unharnessed/settings/set";

/// What a key holds.
#[derive(Clone, Copy)]
enum Kind {
    Bool,
    /// A whole number in `0..=max`.
    Count {
        max: u64,
    },
    /// A `provider/model-id` reference.
    Model,
    /// The `modelInstructions` list: groups of models and their text.
    ModelInstructions,
    /// One of a fixed set of strings.
    Choice {
        values: &'static [&'static str],
    },
}

struct Key {
    name: &'static str,
    kind: Kind,
    /// Read when the agent starts (the engine keeps it), not on each use.
    restart: bool,
}

const HOUR_MS: u64 = 3_600_000;

const KEYS: &[Key] = &[
    // Whether compaction runs at all.
    Key {
        name: "compaction.enabled",
        kind: Kind::Bool,
        restart: true,
    },
    Key {
        name: "compaction.reserveTokens",
        kind: Kind::Count { max: 2_000_000 },
        restart: true,
    },
    Key {
        name: "compaction.keepRecentTokens",
        kind: Kind::Count { max: 2_000_000 },
        restart: true,
    },
    // Agent-driven dynamic compaction: `<acp>` history tags and the
    // `compress` / `decompress` / `search_context` / `acp_status` tools.
    Key {
        name: "compaction.agentDriven",
        kind: Kind::Bool,
        restart: true,
    },
    // The folding balance: `balanced` (default), `aggressive` or
    // `conservative`.
    Key {
        name: "compaction.preset",
        kind: Kind::Choice {
            values: &["balanced", "aggressive", "conservative"],
        },
        restart: true,
    },
    // Whether crossing the threshold may force a turn to fold ranges.
    Key {
        name: "compaction.forceTurn",
        kind: Kind::Bool,
        restart: true,
    },
    Key {
        name: "auxiliaryModel",
        kind: Kind::Model,
        restart: false,
    },
    Key {
        name: "retry.enabled",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "retry.maxRetries",
        kind: Kind::Count { max: 100 },
        restart: false,
    },
    Key {
        name: "retry.baseDelayMs",
        kind: Kind::Count { max: HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.provider.maxRetryDelayMs",
        kind: Kind::Count { max: 24 * HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.failover.enabled",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "retry.failover.maxRetries",
        kind: Kind::Count { max: 100 },
        restart: false,
    },
    Key {
        name: "retry.failover.baseDelayMs",
        kind: Kind::Count { max: HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.failover.maxDelayMs",
        kind: Kind::Count { max: HOUR_MS },
        restart: false,
    },
    Key {
        name: "retry.provider.waitForUsage.pauseUntilReset",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "retry.provider.waitForUsage.maxPauseMs",
        kind: Kind::Count {
            max: 7 * 24 * HOUR_MS,
        },
        restart: false,
    },
    Key {
        name: "retry.provider.waitForUsage.maxParks",
        kind: Kind::Count { max: 100 },
        restart: false,
    },
    Key {
        name: "imageModel",
        kind: Kind::Model,
        restart: false,
    },
    Key {
        name: "images.autoResize",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "images.blockImages",
        kind: Kind::Bool,
        restart: false,
    },
    Key {
        name: "modelInstructions",
        kind: Kind::ModelInstructions,
        restart: true,
    },
];

/// Serve a `_unharnessed/settings/*` request; `false` when `method` is
/// not one.
pub(super) async fn handle_request(
    id: &Value,
    method: &str,
    params: &Value,
    cwd: &Arc<PathBuf>,
    agent_dir: &Arc<PathBuf>,
    tx: &FrameSink,
) -> bool {
    let write = match method {
        GET => None,
        SET => match parse_set(params) {
            Ok(write) => Some(write),
            Err(details) => {
                let _ = tx.send(super::mcp::invalid_params(id, &details)).await;
                return true;
            }
        },
        _ => return false,
    };
    // File reads and writes run off the async loop.
    let task = tokio::task::spawn_blocking({
        let cwd = Arc::clone(cwd);
        let agent_dir = Arc::clone(agent_dir);
        move || {
            let mut settings = SettingsManager::create(cwd.as_path(), agent_dir.as_path());
            if let Some((key, value)) = write {
                if key == "imageModel" {
                    check_image_model(agent_dir.as_path(), value.as_ref())?;
                }
                let path: Vec<&str> = key.split('.').collect();
                settings
                    .set_global_value(&path, value.as_ref())
                    .map_err(|error| error.to_string())?;
            }
            Ok::<Value, String>(view(&settings))
        }
    });
    let answer = match task.await {
        Ok(Ok(view)) => jsonrpc::response(id, &view),
        // `invalid_params` is reserved for `parse_set`; a storage failure
        // (lock, I/O, corrupt file) is an internal error, not a bad request.
        Ok(Err(details)) => jsonrpc::error_response(id, jsonrpc::INTERNAL_ERROR, &details, None),
        Err(_) => {
            jsonrpc::error_response(id, jsonrpc::INTERNAL_ERROR, "settings task failed", None)
        }
    };
    let _ = tx.send(answer).await;
    true
}

/// The `set` params, checked: the key and the value to write (`None`
/// removes it).
fn parse_set(params: &Value) -> Result<(&'static str, Option<Value>), String> {
    let name = params
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| "key must be a string".to_string())?;
    // Read-only here: a whole-map replace would copy project entries into
    // the global file. The CLI owns this key.
    if name == "mcpServers" {
        return Err(
            "mcpServers is read-only here: use `unharnessed mcp add` / `unharnessed mcp remove`"
                .to_string(),
        );
    }
    let key = KEYS
        .iter()
        .find(|key| key.name == name)
        .ok_or_else(|| format!("unknown setting: {name}"))?;
    let value = match params.get("value") {
        None | Some(Value::Null) => return Ok((key.name, None)),
        Some(value) => value,
    };
    let checked = match key.kind {
        Kind::Bool => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| format!("{name} takes true or false"))?,
        Kind::Count { max } => match value.as_u64() {
            Some(count) if count <= max => json!(count),
            _ => return Err(format!("{name} takes a whole number from 0 to {max}")),
        },
        Kind::Model => match value.as_str().map(str::trim) {
            Some(model) if !model.is_empty() => json!(model),
            _ => return Err(format!("{name} takes a provider/model reference")),
        },
        Kind::ModelInstructions => check_model_instructions(value)?,
        Kind::Choice { values } => match value.as_str() {
            Some(choice) if values.contains(&choice) => json!(choice),
            _ => return Err(format!("{name} takes one of: {}", values.join(", "))),
        },
    };
    Ok((key.name, Some(checked)))
}

/// Each group needs a model and a text, or it would never reach a prompt.
/// `imageModel` names a model of `models.toml`, and one that reads images.
///
/// The shape of the value is checked with the other keys; this is the part a
/// shape cannot tell. Without it the row took any string, so a mistyped
/// provider or model id was stored and every prompt that carried an image was
/// left with no image model and nothing said about it.
///
/// A catalog that does not load cannot judge: the error is the load's, the
/// settings screen shows it above the rows, and the write goes through as it
/// always did — refusing would turn a broken `models.toml` into a settings
/// screen that cannot be used to say so.
fn check_image_model(agent_dir: &Path, value: Option<&Value>) -> Result<(), String> {
    let Some(reference) = value.and_then(Value::as_str) else {
        return Ok(());
    };
    let Some(pair) = uh_types::acp::config_options::ModelPair::from_reference(reference) else {
        return Err(format!(
            "imageModel takes a provider/model reference, not `{reference}`"
        ));
    };
    let registry = uh_core::models::ModelRegistry::create(
        uh_core::auth::AuthStorage::create(agent_dir),
        agent_dir.join("models.toml"),
    );
    if registry.get_error().is_some() {
        return Ok(());
    }
    let Some(model) = registry
        .get_all()
        .iter()
        .find(|model| model.provider == pair.provider && model.id == pair.model)
    else {
        return Err(format!("{reference} is not one of models.toml's models"));
    };
    if !model.input.contains(&uh_types::ai::ModelInput::Image) {
        return Err(format!("{reference} does not read images"));
    }
    Ok(())
}

/// The models are `provider/model-id` references, trimmed, each once.
fn check_model_instructions(value: &Value) -> Result<Value, String> {
    let groups = value
        .as_array()
        .ok_or_else(|| "modelInstructions takes a list of groups".to_string())?;
    let mut checked = Vec::with_capacity(groups.len());
    for (at, group) in groups.iter().enumerate() {
        let number = at + 1;
        let models = group
            .get("models")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("group {number}: models takes a list of models"))?;
        let mut references: Vec<&str> = Vec::with_capacity(models.len());
        for model in models {
            let reference = model
                .as_str()
                .map(str::trim)
                .filter(|reference| {
                    reference
                        .split_once('/')
                        .is_some_and(|(provider, id)| !provider.is_empty() && !id.is_empty())
                })
                .ok_or_else(|| {
                    format!("group {number}: {model} is not a provider/model reference")
                })?;
            if !references.contains(&reference) {
                references.push(reference);
            }
        }
        if references.is_empty() {
            return Err(format!("group {number} has no model"));
        }
        let text = group
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("group {number}: text takes a string"))?;
        if text.trim().is_empty() {
            return Err(format!("group {number} has no text"));
        }
        checked.push(json!({ "models": references, "text": text }));
    }
    Ok(Value::Array(checked))
}

/// The answer to `get` and `set`: the effective values the agent uses, not
/// just the global ones the screen writes.
fn view(settings: &SettingsManager) -> Value {
    // The merged scope the agent reads (a project file wins the merge): a
    // picker that showed the global value would lie about what is in force
    // and report a write the agent keeps ignoring.
    let effective = serde_json::to_value(settings.settings()).unwrap_or_default();
    let mut values = Map::new();
    for key in KEYS {
        let value = key
            .name
            .split('.')
            .try_fold(&effective, |value, part| value.get(part))
            .cloned()
            .unwrap_or(Value::Null);
        values.insert(key.name.to_string(), value);
    }
    // Read-only here, but still shown: the CLI owns writes to it.
    values.insert(
        "mcpServers".to_string(),
        effective.get("mcpServers").cloned().unwrap_or(Value::Null),
    );
    let mut restart: Vec<&str> = KEYS
        .iter()
        .filter(|key| key.restart)
        .map(|key| key.name)
        .collect();
    // Read-only through `set`, but the CLI changes it: the new server map
    // applies when the agent next starts.
    restart.push("mcpServers");
    // A scope that failed to parse left its typed settings at the defaults;
    // without this the page cannot be told from a fresh install. The load
    // detail is already in `errors()`, so pass it through verbatim.
    let errors: Vec<Value> = settings
        .errors()
        .iter()
        .map(|error| {
            let scope = match error.scope {
                SettingsScope::Global => "global",
                SettingsScope::Project => "project",
            };
            json!({ "scope": scope, "message": &error.message })
        })
        .collect();
    json!({ "values": values, "defaults": defaults(), "restart": restart, "errors": errors })
}

/// What the agent uses for an unset key.
fn defaults() -> Value {
    let retry = provider_retry::DEFAULT_PROVIDER_RETRY_POLICY;
    let failover = provider_failover::DEFAULT_PROVIDER_FAILOVER_POLICY;
    let park = provider_park::DEFAULT_PROVIDER_PARK_POLICY;
    json!({
        "compaction.enabled": true,
        "compaction.reserveTokens": compaction::DEFAULT_RESERVE_TOKENS,
        "compaction.keepRecentTokens": compaction::DEFAULT_KEEP_RECENT_TOKENS,
        "compaction.agentDriven": false,
        "compaction.preset": "balanced",
        "compaction.forceTurn": true,
        "auxiliaryModel": null,
        "retry.enabled": retry.enabled,
        "retry.maxRetries": retry.max_retries,
        "retry.baseDelayMs": retry.base_delay_ms,
        "retry.provider.maxRetryDelayMs": retry.max_retry_delay_ms,
        "retry.failover.enabled": failover.enabled,
        "retry.failover.maxRetries": failover.max_retries,
        "retry.failover.baseDelayMs": failover.base_delay_ms,
        "retry.failover.maxDelayMs": failover.max_delay_ms,
        "retry.provider.waitForUsage.pauseUntilReset": park.pause_until_reset,
        "retry.provider.waitForUsage.maxPauseMs": park.max_pause_ms,
        "retry.provider.waitForUsage.maxParks": park.max_parks,
        "imageModel": null,
        "images.autoResize": true,
        "images.blockImages": false,
        "modelInstructions": [],
        "mcpServers": {},
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use uh_core::settings::{InMemorySettingsStorage, SettingsScope, SettingsStorage};

    use super::*;

    /// Nothing in `models.toml` and the catalog the image model row takes.
    fn agent_dir_with(models: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("models.toml"), models).unwrap();
        dir
    }

    const MODELS: &str = r#"
[providers.faux]
base_url = "http://127.0.0.1:1/v1"
api = "openai-completions"
api_key = "k"

[[providers.faux.models]]
id = "faux-1"
input = ["text"]

[[providers.faux.models]]
id = "faux-vision"
input = ["text", "image"]
"#;

    // How the `imageModel` row can be wrong, and must be refused: a model id
    // with no provider, a provider the catalog does not hold, a model id it
    // does not hold, and a model that is there but reads no images. A catalog
    // that does not load cannot judge, and the write goes through.
    #[test]
    fn the_image_model_row_names_a_model_that_reads_images() {
        let dir = agent_dir_with(MODELS);
        let check = |value: &str| check_image_model(dir.path(), Some(&json!(value)));

        assert!(
            check("faux/faux-vision").is_ok(),
            "a model that reads images"
        );
        assert_eq!(
            check("faux-1"),
            Err("imageModel takes a provider/model reference, not `faux-1`".to_string())
        );
        assert_eq!(
            check("other/faux-vision"),
            Err("other/faux-vision is not one of models.toml's models".to_string())
        );
        assert_eq!(
            check("faux/typo"),
            Err("faux/typo is not one of models.toml's models".to_string())
        );
        assert_eq!(
            check("faux/faux-1"),
            Err("faux/faux-1 does not read images".to_string())
        );
        assert!(
            check_image_model(dir.path(), Some(&Value::Null)).is_ok(),
            "cleared"
        );

        let broken = agent_dir_with("this is not toml [");
        assert!(
            check_image_model(broken.path(), Some(&json!("faux/faux-vision"))).is_ok(),
            "a catalog that does not load cannot judge"
        );
    }

    fn storage_with(global: &str, project: Option<&str>) -> Arc<dyn SettingsStorage> {
        let storage: Arc<dyn SettingsStorage> = Arc::new(InMemorySettingsStorage::default());
        storage
            .with_lock(SettingsScope::Global, &mut |_| Some(global.to_string()))
            .unwrap();
        if let Some(project) = project {
            storage
                .with_lock(SettingsScope::Project, &mut |_| Some(project.to_string()))
                .unwrap();
        }
        storage
    }

    /// The picker must show the value the agent uses: a project file wins
    /// the merge and hides the global value, so reading the global scope
    /// here would show a state the agent does not have.
    #[test]
    fn view_shows_effective_values_not_global_ones() {
        let storage = storage_with(
            r#"{ "compaction": { "enabled": true }, "images": { "blockImages": false } }"#,
            Some(r#"{ "compaction": { "enabled": false }, "images": { "blockImages": true } }"#),
        );
        let answer = view(&SettingsManager::from_storage(storage));
        assert_eq!(answer["values"]["compaction.enabled"], json!(false));
        assert_eq!(answer["values"]["images.blockImages"], json!(true));
        // Unset keys still read `null`, the same wire shape as before.
        assert!(answer["values"]["retry.maxRetries"].is_null());
    }

    /// A corrupt global file is not a fresh install: the answer carries the
    /// load detail so the client can say the file is broken instead of
    /// showing defaults and only failing on the first edit.
    #[test]
    fn view_reports_a_corrupt_global_file() {
        let storage = storage_with("{ this is not json", None);
        let answer = view(&SettingsManager::from_storage(storage));
        let errors = answer["errors"].as_array().expect("errors array");
        assert!(
            errors.iter().any(|error| {
                error["scope"] == "global"
                    && error["message"]
                        .as_str()
                        .is_some_and(|message| !message.is_empty())
            }),
            "{answer}"
        );
    }

    /// `mcpServers` stays visible in `get` but `set` refuses it: a whole-map
    /// write would copy project entries into the global file.
    #[test]
    fn set_refuses_mcp_servers_which_get_still_shows() {
        let error = parse_set(&json!({
            "key": "mcpServers",
            "value": { "x": { "type": "stdio", "command": "run" } },
        }))
        .unwrap_err();
        assert!(error.contains("unharnessed mcp add"), "{error}");
        let storage = storage_with(r#"{ "mcpServers": {} }"#, None);
        let answer = view(&SettingsManager::from_storage(storage));
        assert_eq!(answer["values"]["mcpServers"], json!({}));
    }
}
