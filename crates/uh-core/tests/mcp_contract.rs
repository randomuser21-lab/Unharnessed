//! The Rust and Python MCP readers share one wire contract: the fixture in
//! `fixtures/mcp_contract.json` is decoded here and by
//! `unharnessed-runtime/test/test_mcp_contract.py`. A shape or policy that
//! drifts on one side fails one of the two.

use serde::de::DeserializeOwned;
use serde_json::Value;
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
    for (name, value) in fixture["acp_mcp_server_configs"]
        .as_object()
        .expect("acp configs")
    {
        assert_round_trip::<AcpMcpServerConfig>(name, value);
    }
    assert_round_trip::<McpConnectionView>("connection_view", &fixture["connection_view"]);
}

/// The cleartext rule mirrors the kernel's `_require_secure_url`: for a
/// plain-http URL, the Rust host must reach the same verdict as the Python
/// kernel (https is always accepted kernel-side; the Rust rule only
/// classifies cleartext destinations).
#[test]
fn plaintext_http_verdicts_match_the_kernel() {
    for case in fixture()["urls"].as_array().expect("urls") {
        let raw = case["url"].as_str().expect("url");
        let kernel_ok = case["kernel_ok"].as_bool().expect("kernel_ok");
        let parsed = url::Url::parse(raw).expect("fixture URL parses");
        if parsed.scheme() == "http" {
            assert_eq!(
                McpServerConfig::allows_plaintext_http(parsed.host_str().unwrap_or_default()),
                kernel_ok,
                "{raw}"
            );
        }
    }
}
