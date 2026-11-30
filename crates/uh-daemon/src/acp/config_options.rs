//! ACP session-config pickers (the TS #2455 port): `session/new`
//! advertises standard `model` and `thought_level` select options, and
//! `session/set_config_option` applies a client selection — validated
//! against the discovered models and the current model's supported
//! levels — republishing `config_option_update` whenever the observed
//! options change. Model values are opaque serialized
//! `[provider, model-id]` pairs, exactly like the TS product (Zed
//! round-trips the value it was handed); effort choices follow the
//! selected model's supported levels. Each model value carries its
//! details in `_meta` (context window, input kinds, price), and models
//! with a priority tier add a `fast_mode` boolean option.
//!
//! Both transports serve the same computation: the in-process mode
//! reads the live agent state (plus the switchable provider target), the
//! daemon-attached transport rides the `get_connection_state` /
//! `get_available_models` / `set_model` / `set_thinking_level` wire
//! commands — the rust forms of the TS `AgentConnection` seams.

use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Value;
use uh_types::ai::Model;

use super::meta::{model_meta, UnharnessedModelMeta};
use super::producer::UpdateProducer;
use super::types::AcpSessionUpdate;

/// One selectable value (ACP `SessionConfigSelectOption`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionConfigSelectOption {
    pub value: String,
    pub name: String,
    /// The model details on a `model` value ([`super::meta::model_meta`]).
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<Value>,
}

/// An option's current value: a select's value id, or a boolean toggle's
/// state.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum ConfigValue {
    Select(String),
    Boolean(bool),
}

impl From<String> for ConfigValue {
    fn from(value: String) -> ConfigValue {
        ConfigValue::Select(value)
    }
}

impl PartialEq<str> for ConfigValue {
    fn eq(&self, other: &str) -> bool {
        matches!(self, ConfigValue::Select(value) if value == other)
    }
}

impl PartialEq<&str> for ConfigValue {
    fn eq(&self, other: &&str) -> bool {
        self == *other
    }
}

impl PartialEq<String> for ConfigValue {
    fn eq(&self, other: &String) -> bool {
        self == other.as_str()
    }
}

/// One session configuration option (ACP `SessionConfigOption`): a
/// `select` with its values, or a `boolean` toggle (no values).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionConfigOption {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub category: String,
    #[serde(rename = "currentValue")]
    pub current_value: ConfigValue,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<SessionConfigSelectOption>,
}

/// The current model as the pickers present it (the TS `state.model`):
/// identity plus the coarse `reasoning` flag (the no-registry-entry
/// ladder's only capability signal on the agent-model shape, which
/// carries no thinking-level map). The daemon-attached transport parses
/// the same shape off the `get_connection_state` wire.
#[derive(Debug, Clone, PartialEq)]
pub struct PickerModel {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub reasoning: bool,
    /// The registry model's details; the agent-state view has none.
    pub meta: Option<UnharnessedModelMeta>,
}

impl PickerModel {
    pub fn from_model(model: &Model) -> PickerModel {
        PickerModel {
            id: model.id.clone(),
            name: model.name.clone(),
            provider: model.provider.clone(),
            reasoning: model.reasoning,
            meta: Some(UnharnessedModelMeta {
                id: model.id.clone(),
                name: model.name.clone(),
                provider: model.provider.clone(),
                context_window: model.context_window,
                input: model.input.clone(),
                cost: model.cost,
            }),
        }
    }

    /// The agent-state model's view (the in-process refresh reads the live
    /// agent model, which an out-of-band failover switch can move without
    /// the picker's tracked slot).
    pub fn from_agent_model(model: &uh_agent::types::Model) -> PickerModel {
        PickerModel {
            id: model.id.clone(),
            name: model.name.clone(),
            provider: model.provider.clone(),
            reasoning: model.reasoning,
            meta: None,
        }
    }
}

/// The opaque model value the picker hands to clients: the serialized
/// `[provider, model-id]` pair (TS `modelValue`).
pub fn model_value(provider: &str, model_id: &str) -> String {
    serde_json::json!([provider, model_id]).to_string()
}

/// The identity of one per-turn refresh's *inputs* (the TS `refreshConfig`
/// gate's key): an unchanged turn (the `AgentEnd` common case) keeps the
/// last published options without rebuilding, cloning or comparing the
/// ~1334-element set. Every field the rendered options observe is here —
/// the live model's `(provider, id)`, the thinking-level wire value, the
/// discovered catalog's identity, and the `fast_mode` tier — so a change
/// to any of them misses the memo and republishes.
///
/// The catalog identity is the discovered slice's generation (its buffer
/// address) and length: the same cheap identity [`ModelOptionsCache::discovered`]
/// already trusts to reuse the rendered head. The slice is only ever
/// replaced wholesale (a model switch, an auth change, a catalog refresh),
/// never mutated in place, so a matching generation/len means the same
/// rendered head — exactly the fingerprint's contract, without rebuilding
/// the ~97 KB fingerprint string on the critical path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RefreshKey {
    provider: String,
    id: String,
    thinking_level: String,
    models_gen: u64,
    models_len: usize,
    /// `None` when the model serves no `fast_mode` toggle, else its state.
    fast: Option<bool>,
}

impl RefreshKey {
    pub(crate) fn new(
        model: &PickerModel,
        thinking_level: &str,
        models: &[Model],
        fast: Option<&SessionConfigOption>,
    ) -> RefreshKey {
        RefreshKey {
            provider: model.provider.clone(),
            id: model.id.clone(),
            thinking_level: thinking_level.to_string(),
            models_gen: models.as_ptr() as usize as u64,
            models_len: models.len(),
            fast: fast.map(|option| matches!(option.current_value, ConfigValue::Boolean(true))),
        }
    }
}

/// The immutable discovered-model part of the `model` select (TS
/// `sessionConfigOptions`'s discovered `Map`): the rendered options in
/// discovery order, computed once per catalog and reused across the
/// per-turn refreshes. The current model is *not* part of it — it is
/// upserted live each refresh (an out-of-band failover switch, an
/// auth-revoked or undiscovered current model stays selectable), so the
/// cached head never goes stale on a model move.
///
/// The cache is keyed by a fingerprint over exactly the fields the
/// rendered options observe (model value, label name, and the `_meta`
/// payload: context window, input kinds, price). A catalog refresh, an
/// auth change that alters the available set, or a `models.json` edit
/// changes the fingerprint and rebuilds; an unchanged catalog (the
/// `AgentEnd` common case) reuses the head and only recomputes the small
/// current-model / thinking-level parts.
#[derive(Debug, Default)]
pub(crate) struct ModelOptionsCache {
    /// The discovered-model options' fingerprint (see
    /// [`discovered_fingerprint`]) and the generation it was built from.
    /// The `AgentEnd` common case hands back the same models slice, so the
    /// cheap generation/len compare answers without rebuilding the ~97 KB
    /// fingerprint string (the catalog is stable between refreshes); a
    /// different slice recomputes the fingerprint and rebuilds the head.
    fingerprint: Option<(u64, usize, String)>,
    /// The rendered head, shared: a refresh takes an `Arc` refcount bump
    /// and clones the ~1334 option elements once into the owned output Vec,
    /// instead of deep-copying them twice (`make_mut` then `to_vec`).
    options: Option<Arc<[SessionConfigSelectOption]>>,
    /// The last refresh's input key and the options it produced, shared:
    /// an unchanged turn returns the `Arc` (a refcount bump) and skips the
    /// rebuild, the deep clone and the published compare entirely.
    published: Option<(RefreshKey, Arc<[SessionConfigOption]>)>,
}

impl ModelOptionsCache {
    /// The discovered-model options, recomputed only when `models`
    /// changed since the last call (the generation/len fast path, then the
    /// fingerprint compare).
    fn discovered(&mut self, models: &[Model]) -> Arc<[SessionConfigSelectOption]> {
        let generation = models.as_ptr() as usize as u64;
        if let Some((seen_generation, seen_len, _)) = &self.fingerprint {
            if *seen_generation == generation && *seen_len == models.len() {
                if let Some(options) = &self.options {
                    return Arc::clone(options);
                }
            }
        }
        let fingerprint = discovered_fingerprint(models);
        let changed = self
            .fingerprint
            .as_ref()
            .is_none_or(|(_, _, seen)| *seen != fingerprint);
        if changed {
            self.options = Some(Arc::from(discovered_model_options(models)));
        }
        self.fingerprint = Some((generation, models.len(), fingerprint));
        Arc::clone(self.options.as_ref().expect("the head was just built"))
    }

    /// The options the last refresh published, when `key` matches the
    /// inputs that produced them (the no-change early-out): the `Arc` is
    /// cloned (a refcount bump), so an unchanged turn returns without
    /// rebuilding, deep-cloning or comparing the option set.
    pub(crate) fn memoized(&self, key: &RefreshKey) -> Option<Arc<[SessionConfigOption]>> {
        self.published
            .as_ref()
            .filter(|(seen, _)| seen == key)
            .map(|(_, options)| Arc::clone(options))
    }

    /// Record the options a refresh produced for `key`, so the next
    /// unchanged turn short-circuits on [`Self::memoized`].
    pub(crate) fn record(&mut self, key: RefreshKey, options: Arc<[SessionConfigOption]>) {
        self.published = Some((key, options));
    }
}

/// The discovered models' rendered-option fingerprint: every field the
/// rendered options read, in discovery order, with unit separators that
/// cannot appear in a model field. A change here is exactly a change to
/// the rendered head (or its order), so the compare is both necessary
/// and sufficient.
fn discovered_fingerprint(models: &[Model]) -> String {
    let mut fingerprint = String::with_capacity(models.len() * 48);
    for model in models {
        fingerprint.push_str(&model.provider);
        fingerprint.push('\u{1f}');
        fingerprint.push_str(&model.id);
        fingerprint.push('\u{1f}');
        fingerprint.push_str(&model.name);
        fingerprint.push('\u{1f}');
        fingerprint.push_str(&model.context_window.to_string());
        fingerprint.push('\u{1f}');
        for input in &model.input {
            let _ = write!(fingerprint, "{input:?},");
        }
        fingerprint.push('\u{1f}');
        fingerprint.push_str(&model.cost.input.0.to_string());
        fingerprint.push('\u{1e}');
    }
    fingerprint
}

/// The discovered models rendered as `model` select options in discovery
/// order (TS `sessionConfigOptions`'s discovered `Map` iteration): the
/// per-model value, label, and `_meta`. The upsert collapses a duplicate
/// `(provider, id)` to its first slot, exactly like the TS `Map`.
fn discovered_model_options(models: &[Model]) -> Vec<SessionConfigSelectOption> {
    let mut available: Vec<(String, PickerModel)> = Vec::new();
    let upsert = |available: &mut Vec<(String, PickerModel)>, value: String, entry: PickerModel| {
        match available.iter_mut().find(|(key, _)| *key == value) {
            Some(slot) => slot.1 = entry,
            None => available.push((value, entry)),
        }
    };
    for candidate in models {
        upsert(
            &mut available,
            model_value(&candidate.provider, &candidate.id),
            PickerModel::from_model(candidate),
        );
    }
    available
        .iter()
        .map(|(value, model)| SessionConfigSelectOption {
            value: value.clone(),
            name: format!("{} ({})", model.name, model.provider),
            meta: model.meta.as_ref().map(model_meta),
        })
        .collect()
}

/// Build the session's configuration options (TS `sessionConfigOptions`):
/// a `model` select over the discovered models (the current model always
/// selectable), plus a `thought_level` select when the model has
/// selectable levels (#2858's map-driven capability — see the gate below).
/// No model resolves to no options, exactly like the TS builder.
///
/// The discovered-model head is reused from `cache` across refreshes (only
/// recomputed when the catalog changed); the current model is upserted into
/// the single owned copy of it built for the output, so a failover switch, a
/// revoked or undiscovered current model, and a thinking-level resize are
/// all observed without a full rebuild or a second deep copy.
pub fn session_config_options(
    model: Option<PickerModel>,
    thinking_level: &str,
    available_levels: &[String],
    models: &[Model],
    cache: &mut ModelOptionsCache,
) -> Vec<SessionConfigOption> {
    let Some(model) = model else {
        return Vec::new();
    };
    // The discovered head (cached), then the current model upserted live:
    // the current model is always present (an auth-revoked or undiscovered
    // current model stays selectable), and an entry without details (the
    // agent-state view) keeps the discovered entry's.
    let head = cache.discovered(models);
    let value = model_value(&model.provider, &model.id);
    let name = format!("{} ({})", model.name, model.provider);
    let meta = model.meta.as_ref().map(model_meta);
    // Build the owned option list directly from the shared head: one clone
    // of its elements, with the current model upserted in place. No
    // `Arc::make_mut` deep copy of the head and no second `to_vec()` for the
    // published option — `available` is moved into the output below. The
    // discovered slot keeps its `_meta` when the live view has none (the
    // agent-state view), and its name follows the live model.
    let mut available: Vec<SessionConfigSelectOption> = head.iter().cloned().collect();
    if let Some(slot) = available.iter_mut().find(|option| option.value == value) {
        if slot.meta.is_none() {
            slot.meta = meta;
        }
        slot.name = name;
    } else {
        available.push(SessionConfigSelectOption {
            value: value.clone(),
            name,
            meta,
        });
    }
    let mut options = vec![SessionConfigOption {
        id: "model".to_string(),
        name: "Model".to_string(),
        kind: "select",
        category: "model".to_string(),
        current_value: value.into(),
        options: available,
    }];
    // #2858's map-driven capability: the levels list is the capability on
    // both transports (the in-process side computes
    // `get_supported_thinking_levels`, the daemon side carries the
    // worker's #2858-computed `availableThinkingLevels`), so a model with
    // an addressable thinking-level map shows its effort picker even when
    // the coarse `reasoning` flag is false. A list without a non-`off`
    // entry (the `["off"]`-only or empty shape) is no selectable surface.
    if available_levels.iter().any(|level| level != "off") {
        options.push(SessionConfigOption {
            id: "thought_level".to_string(),
            name: "Reasoning effort".to_string(),
            kind: "select",
            category: "thought_level".to_string(),
            current_value: thinking_level.to_string().into(),
            options: available_levels
                .iter()
                .map(|level| SessionConfigSelectOption {
                    value: level.clone(),
                    name: level.clone(),
                    meta: None,
                })
                .collect(),
        });
    }
    options
}

/// The `fast_mode` toggle (TS `/fast`): the priority service tier, for the
/// models that have one ([`uh_types::ai::supports_fast_mode`]).
pub fn fast_mode_option(enabled: bool) -> SessionConfigOption {
    SessionConfigOption {
        id: FAST_MODE.to_string(),
        name: "Fast mode".to_string(),
        kind: "boolean",
        category: "model_config".to_string(),
        current_value: ConfigValue::Boolean(enabled),
        options: Vec::new(),
    }
}

/// The fast mode option's id.
pub const FAST_MODE: &str = "fast_mode";

/// Serialize the options for a response payload (`configOptions`).
pub fn config_options_value(options: &[SessionConfigOption]) -> Value {
    serde_json::json!({ "configOptions": options })
}

/// Publish the options as a `config_option_update` when they actually
/// changed (TS `refreshConfig`'s JSON-compare gate), stamping the new
/// set as the published state either way. Connection-scoped: the update
/// rides origin turn 0, exactly like the TS publish call.
pub async fn publish_config_options(
    producer: &Arc<UpdateProducer>,
    published: &tokio::sync::Mutex<Vec<SessionConfigOption>>,
    options: &[SessionConfigOption],
) {
    let changed = {
        let mut published = published.lock().await;
        if published.as_slice() == options {
            false
        } else {
            // Reuse the published allocation: clone the borrowed options in
            // place instead of reallocating a fresh Vec.
            published.clear();
            published.extend_from_slice(options);
            true
        }
    };
    if !changed {
        return;
    }
    let update = AcpSessionUpdate::ConfigOptionUpdate {
        config_options: options.to_vec(),
    };
    let _ = producer
        .publish(&update, 0, super::meta::UnharnessedEventPhase::Event, None)
        .await;
}

/// The in-process transport's model discovery: the registry the CLI
/// composition resolved against (auth storage + `models.json`, with the
/// private-authorization cache adopted), reading the auth-configured
/// available models (the TS `refreshAvailableModels` seam).
pub(crate) fn acp_model_registry(agent_dir: &Path) -> uh_core::models::ModelRegistry {
    let auth = uh_core::auth::AuthStorage::create(agent_dir);
    uh_core::models::ModelRegistry::create(auth, agent_dir.join("models.json"))
}

/// The in-process transport's discovery result (TS
/// `getAvailableModels`): `Err` carries the discovery failure the
/// caller reports as "unavailable, try again later".
pub(crate) fn discover_available_models(agent_dir: &Path) -> anyhow::Result<Vec<Model>> {
    let registry = acp_model_registry(agent_dir);
    // A malformed models.json must surface as a discovery failure (the
    // handler's "try again later"), never as an empty catalog the picker
    // then answers with "Unavailable model".
    if let Some(error) = registry.get_error() {
        anyhow::bail!("{error}");
    }
    Ok(registry.get_available().into_iter().cloned().collect())
}

/// The in-process transport's cached discovery (the TS
/// `refreshAvailableModels` memo): a fresh [`ModelRegistry`] per
/// discovery rebuilds the whole catalog (auth storage + `models.json` +
/// the private-authorization cache), which is pure overhead when nothing
/// the registry reads changed. The available list is cached against the
/// auth document's identity (device/inode/mtime/length — a login, logout
/// or key edit rewrites it) and the `models.json` identity; only a change
/// re-runs discovery. `refresh_after_auth_change` passes `force` so a
/// catalog refresh (the hourly/startup `ModelCatalog` reload) is always
/// observed even when the auth document is untouched.
pub(crate) struct ModelCatalogCache {
    auth: Option<FileIdentity>,
    models_json: Option<FileIdentity>,
    available: Vec<Model>,
}

/// A file's stat identity (Unix device/inode/mtime/length): a login,
/// logout or key edit rewrites `auth.json` (a new inode via the atomic
/// rename, or a new mtime), so a matching identity means the cached
/// discovery is still current. `None` when the file is absent or the
/// platform has no stat identity (the cache then always rediscovers).
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    len: u64,
}

fn file_identity(path: &Path) -> Option<FileIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            len: metadata.len(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

impl ModelCatalogCache {
    /// An empty cache: the first discovery populates it.
    pub(crate) fn new() -> Self {
        Self {
            auth: None,
            models_json: None,
            available: Vec::new(),
        }
    }

    /// The available models, rediscovering only when the auth document or
    /// `models.json` changed (or when `force`, the post-catalog-refresh
    /// path). A discovery failure keeps the last list, exactly like the
    /// previous "a failed discovery keeps the last list" behaviour.
    pub(crate) fn discover(&mut self, agent_dir: &Path, force: bool) -> anyhow::Result<&[Model]> {
        let auth = file_identity(&agent_dir.join("auth.json"));
        let models_json = file_identity(&agent_dir.join("models.json"));
        if !force && self.auth == auth && self.models_json == models_json {
            return Ok(&self.available);
        }
        let discovered = discover_available_models(agent_dir)?;
        self.auth = auth;
        self.models_json = models_json;
        self.available = discovered;
        Ok(&self.available)
    }
}

/// The switchable provider target the in-process session's stream reads
/// per call: the type the composition passes in so a picker model switch
/// swaps the live target (TS `setModel`'s stream re-registration).
pub type ProviderTargetSlot =
    Arc<std::sync::RwLock<Option<uh_core::session_engine::provider_adapter::ProviderTarget>>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str, name: &str, reasoning: bool) -> Model {
        Model {
            id: id.to_string(),
            name: name.to_string(),
            api: "faux".to_string(),
            provider: provider.to_string(),
            base_url: "http://localhost:0".to_string(),
            reasoning,
            thinking_level_map: None,
            input: vec![uh_types::ai::ModelInput::Text],
            cost: uh_types::ai::ModelCost {
                input: uh_types::JsNumber::from(0.0),
                output: uh_types::JsNumber::from(0.0),
                cache_read: uh_types::JsNumber::from(0.0),
                cache_write: uh_types::JsNumber::from(0.0),
            },
            context_window: 128_000,
            max_tokens: 4_096,
            featured: None,
            headers: None,
            compat: None,
        }
    }

    fn levels(names: &[&str]) -> Vec<String> {
        names.iter().map(std::string::ToString::to_string).collect()
    }

    #[test]
    fn model_value_is_the_serialized_pair() {
        // JSON.stringify shape, byte-identical: `["provider","model"]`.
        assert_eq!(model_value("faux", "faux-1"), r#"["faux","faux-1"]"#);
    }

    #[test]
    fn no_model_yields_no_options() {
        assert!(session_config_options(
            None,
            "medium",
            &levels(&["off"]),
            &[],
            &mut ModelOptionsCache::default()
        )
        .is_empty());
    }

    /// #2858's map-driven capability: the effort picker follows the
    /// model's addressable levels, not the coarse `reasoning` flag — a
    /// `reasoning: false` model whose map addresses levels serves the
    /// picker, and a list without a non-`off` entry (the `["off"]`-only
    /// or empty shape) hides it.
    #[test]
    fn the_effort_picker_follows_the_map_driven_capability() {
        let flagged_false =
            PickerModel::from_model(&model("faux", "map-model", "Map Model", false));
        let mapped = levels(&["minimal", "low", "medium", "high", "xhigh"]);
        let options = session_config_options(
            Some(flagged_false.clone()),
            "high",
            &mapped,
            &[],
            &mut ModelOptionsCache::default(),
        );
        assert_eq!(
            options.len(),
            2,
            "the addressable map serves the picker: {options:?}"
        );
        assert_eq!(options[1].id, "thought_level");
        assert_eq!(options[1].options.len(), 5, "{options:?}");
        // A model with no selectable surface (`off` only) hides the
        // picker even when the list is non-empty.
        let off_only = session_config_options(
            Some(flagged_false.clone()),
            "off",
            &levels(&["off"]),
            &[],
            &mut ModelOptionsCache::default(),
        );
        assert_eq!(off_only.len(), 1, "no surface, no picker: {off_only:?}");
        // An empty levels list hides it too.
        let none = session_config_options(
            Some(flagged_false),
            "off",
            &[],
            &[],
            &mut ModelOptionsCache::default(),
        );
        assert_eq!(none.len(), 1, "no levels, no picker: {none:?}");
    }

    #[test]
    fn model_option_lists_discovered_and_current_models() {
        let current = PickerModel::from_model(&model("faux", "faux-1", "Faux Model", true));
        let models = vec![
            model("faux", "plain", "Plain", false),
            model("other", "m2", "M Two", false),
        ];
        let options = session_config_options(
            Some(current),
            "medium",
            &levels(&["off", "medium", "high"]),
            &models,
            &mut ModelOptionsCache::default(),
        );
        assert_eq!(options.len(), 2);
        let model_option = &options[0];
        assert_eq!(model_option.id, "model");
        assert_eq!(model_option.kind, "select");
        assert_eq!(model_option.category, "model");
        assert_eq!(model_option.current_value, model_value("faux", "faux-1"));
        // Discovery order, the current model appended when undiscovered.
        let values: Vec<&str> = model_option
            .options
            .iter()
            .map(|option| option.value.as_str())
            .collect();
        assert_eq!(
            values,
            vec![
                model_value("faux", "plain").as_str(),
                model_value("other", "m2").as_str(),
                model_value("faux", "faux-1").as_str(),
            ]
        );
        assert_eq!(model_option.options[0].name, "Plain (faux)");
        // The effort option follows the current model's levels.
        let effort = &options[1];
        assert_eq!(effort.id, "thought_level");
        assert_eq!(effort.name, "Reasoning effort");
        assert_eq!(effort.category, "thought_level");
        assert_eq!(effort.current_value, "medium");
        assert_eq!(
            effort
                .options
                .iter()
                .map(|o| o.value.as_str())
                .collect::<Vec<_>>(),
            vec!["off", "medium", "high"]
        );
    }

    #[test]
    fn duplicate_values_collapse_and_the_current_model_wins_its_slot() {
        let current = PickerModel::from_model(&model("faux", "shared", "Live Name", false));
        // A discovered model with the same (provider, id): the current
        // model replaces the discovered entry in place (TS `Map.set`).
        let models = vec![model("faux", "shared", "Discovered Name", false)];
        let options = session_config_options(
            Some(current),
            "off",
            &levels(&["off"]),
            &models,
            &mut ModelOptionsCache::default(),
        );
        assert_eq!(options[0].options.len(), 1);
        assert_eq!(options[0].options[0].name, "Live Name (faux)");
        // Non-reasoning current model: no effort option.
        assert_eq!(options.len(), 1);
    }

    #[test]
    fn response_value_carries_config_options() {
        let current = PickerModel::from_model(&model("faux", "faux-1", "Faux Model", false));
        let options = session_config_options(
            Some(current),
            "off",
            &[],
            &[],
            &mut ModelOptionsCache::default(),
        );
        let value = config_options_value(&options);
        assert_eq!(value["configOptions"][0]["id"], "model");
        assert_eq!(
            value["configOptions"][0]["currentValue"],
            r#"["faux","faux-1"]"#
        );
    }
}
