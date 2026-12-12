//! The Rust and Python MCP readers share one wire contract: the fixture in
//! `fixtures/mcp_contract.json` is decoded here and by
//! `unharnessed-runtime/test/test_mcp_contract.py`. A shape or policy that
//! drifts on one side fails one of the two.

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use uh_core::mcp::{AcpMcpServerConfig, McpConnectionView, McpServerConfig};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/mcp_contract.json")).expect("fixture is JSON")
}

/// How it can fail: a field the Rust reader drops, renames or defaults
/// differently on the way out than the Python reader expects.
fn assert_round_trip<T: DeserializeOwned + serde::Serialize>(name: &str, value: &Value) {
    let parsed: T = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("{name} does not deserialize: {error}"));
    let serialized = serde_json::to_value(&parsed).expect("serializable");
    assert_eq!(&serialized, value, "{name} does not round-trip");
}

#[test]
fn wire_shapes_round_trip() {
    let fixture = fixture();
    for (name, value) in fixture["mcp_server_configs"].as_object().expect("configs") {
        assert_round_trip::<McpServerConfig>(name, value);
    }
    assert_round_trip::<McpConnectionView>("connection_view", &fixture["connection_view"]);
    for row in fixture["list_connections"]["connections"]
        .as_array()
        .expect("connections")
    {
        assert_round_trip::<McpConnectionView>("list_connections", row);
    }
}

/// The ACP configs cross to the kernel decorated with the `credentialSource`
/// marker `mcp.config` inserts (`manager/host_requests.rs`): the round-trip
/// must reproduce exactly that decorated object, so a field renamed on either
/// side fails here.
#[test]
fn acp_configs_round_trip_under_the_host_request_decoration() {
    let fixture = fixture();
    for (name, value) in fixture["acp_mcp_server_configs"]
        .as_object()
        .expect("acp configs")
    {
        let parsed: AcpMcpServerConfig = serde_json::from_value(value.clone())
            .unwrap_or_else(|error| panic!("{name} does not deserialize: {error}"));
        let mut decorated = serde_json::to_value(&parsed).expect("serializable");
        decorated
            .as_object_mut()
            .expect("a server config is an object")
            .insert("credentialSource".to_string(), json!("acp"));
        assert_eq!(&decorated, value, "{name} does not round-trip");
    }
}

/// Every timeout bound in the fixture gets the verdict `validate` gives it:
/// the Python reader turns milliseconds into seconds without a range check,
/// so the range lives on this side.
#[test]
fn timeout_bounds_match_validate() {
    let fixture = fixture();
    for (verdict, values) in [
        ("valid", &fixture["timeout_ms"]["valid"]),
        ("invalid", &fixture["timeout_ms"]["invalid"]),
    ] {
        for value in values.as_array().expect("timeout list") {
            for field in ["startupTimeoutMs", "callTimeoutMs"] {
                let mut entry = json!({ "type": "http", "url": "https://mcp.example.com/mcp" });
                entry[field] = value.clone();
                let config: McpServerConfig =
                    serde_json::from_value(entry).expect("a timeout config");
                let result = config.validate("docs");
                assert_eq!(
                    result.is_ok(),
                    verdict == "valid",
                    "{field}={value}: {result:?}"
                );
            }
        }
    }
}

/// The cleartext rule mirrors the kernel's `_require_secure_url`: for a
/// plain-http URL, the Rust host must reach the same verdict as the Python
/// kernel (https is always accepted kernel-side; the Rust rule only
/// classifies cleartext destinations).
#[test]
fn plaintext_http_verdicts_match_the_kernel() {
    for case in fixture()["urls"].as_array().expect("urls") {
        let raw = case["url"].as_str().expect("url");
        let host = case["host"].as_str().expect("host");
        let kernel_ok = case["kernel_ok"].as_bool().expect("kernel_ok");
        let parsed = url::Url::parse(raw).expect("fixture URL parses");
        // The kernel checks the scheme first and the embedded credentials
        // before the host rule, so only a credential-free http URL compares
        // host-for-host.
        let credential_free = parsed.username().is_empty() && parsed.password().is_none();
        if parsed.scheme() == "http" && credential_free {
            assert_eq!(
                McpServerConfig::allows_plaintext_http(host),
                kernel_ok,
                "{raw}"
            );
        }
        assert_eq!(
            McpServerConfig::parse_http_url(raw).is_ok(),
            kernel_ok,
            "{raw}"
        );
    }
}
