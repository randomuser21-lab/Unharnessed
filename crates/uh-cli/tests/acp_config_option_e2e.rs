// The Tier-C/D ruling (fleet-uniform, 2026-09-28): stack-resident futures
// by design on hot paths (boxing 130 fns is allocation-churn with zero
// correctness gain); the fn-length threshold is a style gate, not
// correctness (the harness fns are intentionally linear); 64-bit targets -
// the narrowing sits at OS/protocol boundaries where the values are
// bounded (pid syscalls, epoch/elapsed milliseconds, calendar math,
// guarded parses), and checked conversions would add panic paths where
// silent wrap was deliberate.
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! ACP picker e2e (the TS #2455 port): `session/new` advertises the
//! standard `model` and `thought_level` select options, and
//! `session/set_config_option` applies selections — the effort picker
//! follows the selected model's supported levels, invalid values are
//! `-32602` invalid params, and real selections publish the
//! `config_option_update` notification.
//!
//! The in-process mode runs the faux provider with a models.json fixture
//! model, so a switch is observable end to end.

use std::time::Duration;

use serde_json::{json, Value};

mod common;

use common::AcpChild;

const TIMEOUT: Duration = Duration::from_mins(1);

fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": { "name": "acp-e2e", "title": "ACP E2E", "version": "0.0.1" },
    })
}

/// The `config_option_update` notifications seen among a frame batch.
fn config_updates(notifications: &[Value]) -> Vec<Value> {
    notifications
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "config_option_update")
        .cloned()
        .collect()
}

fn select_params(session_id: &str, config_id: &str, value: &Value) -> Value {
    json!({ "sessionId": session_id, "configId": config_id, "value": value })
}

/// The models.json fixture: a second faux-provider model the pickers can
/// discover and switch to (the faux provider is registered under the
/// stable `faux` api, so requests against it stream through the scripted
/// provider).
fn faux_models_fixture() -> serde_json::Value {
    json!({
        "providers": {
            "faux": {
                "api": "faux",
                "base_url": "http://localhost:0",
                "api_key": "sk-faux",
                "models": [
                    {
                        "id": "faux-1",
                        "name": "Faux Model",
                        "api": "faux",
                        "base_url": "http://localhost:0",
                        "reasoning": true,
                        "context_window": 128_000,
                        "max_tokens": 4_096,
                    },
                    {
                        "id": "plain-model",
                        "name": "Plain Model",
                        "api": "faux",
                        "base_url": "http://localhost:0",
                        "context_window": 128_000,
                        "max_tokens": 4_096,
                    },
                    {
                        // #2858's `gpt-5.3-chat-latest` shape: the coarse
                        // `reasoning` flag is false, but the map addresses
                        // `xhigh` — the map is the capability signal.
                        "id": "map-model",
                        "name": "Map Model",
                        "api": "faux",
                        "base_url": "http://localhost:0",
                        "reasoning": false,
                        "thinking_level_map": { "off": null, "xhigh": "xhigh" },
                        "context_window": 128_000,
                        "max_tokens": 4_096,
                    }
                ],
            },
            // A provider whose models discovery admits (the `authHeader`
            // config counts as configured request auth) but whose
            // credential cannot resolve at request time (no api_key — wave 3
            // made api_key a literal, the env-var reference era is gone, so a
            // env var is a missing credential): a switch to it must refuse
            // before anything moves, not install an unauthenticated
            // target.
            "locked": {
                "api": "faux",
                "base_url": "http://localhost:0",
                "auth_header": true,
                "models": [
                    {
                        "id": "locked-model",
                        "name": "Locked Model",
                        "api": "faux",
                        "base_url": "http://localhost:0",
                        "context_window": 128_000,
                        "max_tokens": 4_096,
                    }
                ],
            }
        }
    })
}

/// The in-process transport: the pickers are advertised at `session/new`,
/// applied through `session/set_config_option` (a real model switch —
/// the engine and the provider target follow), invalid values are invalid
/// params, and changes publish `config_option_update`.
#[test]
fn acp_in_process_config_option_advertises_and_applies() {
    let script = json!({
        "reasoning": true,
        "responses": ["one answer", "the switched model still streams"],
    });
    let mut client = AcpChild::spawn_with_models(
        &["--mode", "acp", "--no-session"],
        &script,
        Some(faux_models_fixture()),
        // The locked provider's credential reference resolves to nothing:
        // a set-but-empty env var is a missing credential.
        &[("PROBE_LOCKED_KEY".to_string(), String::new())],
    );
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let result = &new_response["result"];
    let session_id = result["sessionId"].as_str().unwrap().to_string();

    // Both pickers advertised: the model select (current model always
    // selectable, the discovered fixture model listed) and the effort
    // select on the reasoning model's supported levels.
    let options = &result["configOptions"];
    assert_eq!(
        options.as_array().map(Vec::len),
        Some(2),
        "two options: {options}"
    );
    let model_option = &options[0];
    assert_eq!(model_option["id"], "model");
    assert_eq!(model_option["type"], "select");
    assert_eq!(model_option["category"], "model");
    assert_eq!(model_option["currentValue"], r#"["faux","faux-1"]"#);
    let values: Vec<Value> = model_option["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["value"].clone())
        .collect();
    assert!(
        values.contains(&json!(r#"["faux","plain-model"]"#)),
        "{values:?}"
    );
    let effort = &options[1];
    assert_eq!(effort["id"], "thought_level");
    assert_eq!(effort["category"], "thought_level");
    assert_eq!(effort["currentValue"], "medium");
    let levels: Vec<String> = effort["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["value"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(levels, vec!["off", "minimal", "low", "medium", "high"]);

    // A valid effort selection applies and publishes the change.
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "thought_level", &json!("high")),
    );
    let (response, notifications) = client.wait_response(select, TIMEOUT);
    assert_eq!(
        response["result"]["configOptions"][1]["currentValue"], "high",
        "the effort picker follows the selection: {response}"
    );
    let updates = config_updates(&notifications);
    assert!(
        updates
            .iter()
            .any(|update| update["params"]["update"]["configOptions"][1]["currentValue"] == "high"),
        "the change publishes config_option_update: {notifications:?}"
    );

    // Invalid selections are invalid params with the TS reasons.
    for (config_id, value, reason) in [
        ("model", json!("missing"), "Unavailable model: missing"),
        (
            "thought_level",
            json!("sideways"),
            "Unsupported reasoning effort: sideways",
        ),
        (
            "unknown",
            json!("high"),
            "Invalid configuration option: unknown",
        ),
    ] {
        let select = client.request(
            "session/set_config_option",
            &select_params(&session_id, config_id, &value),
        );
        let (response, _) = client.wait_response(select, TIMEOUT);
        assert_eq!(response["error"]["code"], -32602, "{config_id}: {response}");
        assert_eq!(response["error"]["data"]["reason"], reason);
    }
    // An unknown session is invalid params, never an internal error.
    let select = client.request(
        "session/set_config_option",
        &select_params("missing-session", "thought_level", &json!("high")),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(
        response["error"]["data"]["reason"],
        "Unknown ACP session: missing-session"
    );

    // A real model switch: the plain model drops the effort picker (its
    // supported levels are `off` only) and the effort selection now
    // refuses.
    let plain = r#"["faux","plain-model"]"#;
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(plain)),
    );
    let (response, notifications) = client.wait_response(select, TIMEOUT);
    let options = &response["result"]["configOptions"];
    assert_eq!(options.as_array().map(Vec::len), Some(1), "{options}");
    assert_eq!(options[0]["currentValue"], plain, "{response}");
    let updates = config_updates(&notifications);
    assert!(
        updates
            .iter()
            .any(|update| update["params"]["update"]["configOptions"][0]["currentValue"] == plain),
        "the switch publishes config_option_update: {notifications:?}"
    );
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "thought_level", &json!("high")),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(
        response["error"]["data"]["reason"],
        "Unsupported reasoning effort: high"
    );

    // The switched session still turns: the provider target followed the
    // switch, so the next prompt streams on the selected model.
    let prompt = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "hello" }] }),
    );
    let (prompt_response, _) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");

    // Switching back restores the effort picker at the persisted default
    // (the level saved while the reasoning model was active).
    let reasoner = r#"["faux","faux-1"]"#;
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(reasoner)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    let options = &response["result"]["configOptions"];
    assert_eq!(options.as_array().map(Vec::len), Some(2), "{options}");
    assert_eq!(options[0]["currentValue"], reasoner);
    assert_eq!(options[1]["currentValue"], "high", "{options}");

    // The current model re-selected: refresh only, no discovery needed.
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(reasoner)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(
        response["result"]["configOptions"][0]["currentValue"],
        reasoner
    );

    // #2858's map-driven capability: the map model (`reasoning: false`
    // with an addressable `xhigh`) serves its effort picker and accepts
    // the mapped level — the coarse flag must not veto what the map
    // addresses.
    let map = r#"["faux","map-model"]"#;
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(map)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    let options = &response["result"]["configOptions"];
    assert_eq!(options.as_array().map(Vec::len), Some(2), "{options}");
    assert_eq!(options[0]["currentValue"], map);
    assert_eq!(
        options[1]["currentValue"], "high",
        "the level clamped: {options}"
    );
    let levels: Vec<String> = options[1]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| option["value"].as_str().unwrap().to_string())
        .collect();
    // The TOML fixture drops the JSON "off": null exclusion (TOML has no
    // null): a level absent from the thinking_level_map is supported by
    // default (only xhigh/max need an explicit mapping), so the picker
    // offers the full ladder including "off".
    assert_eq!(
        levels,
        vec!["off", "minimal", "low", "medium", "high", "xhigh"]
    );
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "thought_level", &json!("xhigh")),
    );
    let (response, notifications) = client.wait_response(select, TIMEOUT);
    assert_eq!(
        response["result"]["configOptions"][1]["currentValue"], "xhigh",
        "the mapped level applies: {response}"
    );
    let updates = config_updates(&notifications);
    assert!(
        updates.iter().any(
            |update| update["params"]["update"]["configOptions"][1]["currentValue"] == "xhigh"
        ),
        "the mapped level publishes config_option_update: {notifications:?}"
    );

    // An uncredentialed model discovery admits (the locked provider's
    // auth cannot resolve): the switch refuses BEFORE anything moves —
    // the next turn keeps running on the model it still reports.
    let locked = r#"["locked","locked-model"]"#;
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(locked)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(response["error"]["code"], -32603, "{response}");
    assert!(
        response["error"]["data"]["details"]
            .as_str()
            .unwrap_or_default()
            .contains("No API key found"),
        "the refusal names the missing credentials: {response}"
    );
    // Nothing moved: the map model is still the live selection (the
    // no-op re-selection refreshes and reports it).
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(map)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(
        response["result"]["configOptions"][0]["currentValue"], map,
        "the uncredentialed switch mutated nothing: {response}"
    );

    let close = client.request("session/close", &json!({ "sessionId": session_id }));
    let (close_response, _) = client.wait_response(close, TIMEOUT);
    assert_eq!(close_response["result"], json!({}));
}

/// The in-process transport's failed settings persist: the switch's live
/// state is applied COHERENTLY (TS `setModel` rejects after the model
/// assignment and the durable row, with the switched session applied),
/// never split — `current_model()` and the agent agree on the switched
/// model even when the settings write fails, so the effort gate answers
/// for the model the turns run on. The settings write fails because the
/// global settings file is a directory (the lock step cannot read it).
#[test]
fn acp_in_process_failed_settings_persist_keeps_the_session_coherent() {
    let script = json!({
        "reasoning": true,
        "responses": ["one answer", "still streaming on the switched model"],
    });
    let mut client = AcpChild::spawn_with_models(
        &["--mode", "acp", "--no-session"],
        &script,
        Some(faux_models_fixture()),
        &[],
    );
    // The global settings file as a directory: every settings write
    // fails at its read step, deterministically.
    std::fs::create_dir_all(client.home().path().join("agent").join("settings.json")).unwrap();
    let init = client.request("initialize", &initialize_params());
    let _ = client.wait_response(init, TIMEOUT);
    let new = client.request("session/new", &json!({ "mcpServers": [] }));
    let (new_response, _) = client.wait_response(new, TIMEOUT);
    let result = &new_response["result"];
    let session_id = result["sessionId"].as_str().unwrap().to_string();
    assert_eq!(
        result["configOptions"].as_array().map(Vec::len),
        Some(2),
        "the admission is unaffected: {result}"
    );

    // The switch fails at the settings persist (the live switch and the
    // durable row already ran): the RPC reports the failure...
    let plain = r#"["faux","plain-model"]"#;
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(plain)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(response["error"]["code"], -32603, "{response}");
    assert!(
        response["error"]["data"]["details"]
            .as_str()
            .unwrap_or_default()
            .contains("model switch failed"),
        "the refusal names the switch: {response}"
    );

    // ...but the session is NOT split: the effort gate answers for the
    // model the turns run on (the switched plain model), so `high` is
    // unsupported — a stale pre-switch slot would have accepted it.
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "thought_level", &json!("high")),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(response["error"]["code"], -32602, "{response}");
    assert_eq!(
        response["error"]["data"]["reason"],
        "Unsupported reasoning effort: high"
    );

    // The live session runs the switched model (TS's reject-with-state-
    // applied): the no-op re-selection refreshes and reports it...
    let select = client.request(
        "session/set_config_option",
        &select_params(&session_id, "model", &json!(plain)),
    );
    let (response, _) = client.wait_response(select, TIMEOUT);
    assert_eq!(
        response["result"]["configOptions"][0]["currentValue"], plain,
        "the switched model is live and reported: {response}"
    );
    assert_eq!(
        response["result"]["configOptions"].as_array().map(Vec::len),
        Some(1),
        "the plain model serves no effort picker: {response}"
    );

    // ...and the next turn still streams on it.
    let prompt = client.request(
        "session/prompt",
        &json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": "hello" }] }),
    );
    let (prompt_response, _) = client.wait_response(prompt, TIMEOUT);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");

    let close = client.request("session/close", &json!({ "sessionId": session_id }));
    let (close_response, _) = client.wait_response(close, TIMEOUT);
    assert_eq!(close_response["result"], json!({}));
}
