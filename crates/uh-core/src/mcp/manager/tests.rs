use std::collections::HashMap;

use serde_json::json;

use crate::auth::manager::AuthStorage;
use crate::kernel::shared::HostRequestHandlers;
use crate::mcp::config::{AcpMcpServerConfig, McpServerConfig};

use super::{McpManager, McpManagerOptions, is_generic_server_name};

fn test_auth_storage() -> AuthStorage {
    AuthStorage::in_memory(
        &crate::auth::types::AuthStorageData::default(),
        std::sync::Arc::new(crate::auth::manager::NoOAuth),
    )
}

fn manager_with(user_servers: Option<HashMap<String, McpServerConfig>>) -> McpManager {
    McpManager::new(McpManagerOptions {
        auth_storage: test_auth_storage(),
        get_user_servers: Box::new(move || user_servers.clone()),
        begin_login: None,
        agent_dir: None,
        get_catalog_sources: None,
        remote_source: None,
        probe_override: None,
    })
}

/// A manager whose remote catalog holds Linear and Notion (fixture).
fn catalog_manager_with(user_servers: Option<HashMap<String, McpServerConfig>>) -> McpManager {
    McpManager::new(McpManagerOptions {
        auth_storage: test_auth_storage(),
        get_user_servers: Box::new(move || user_servers.clone()),
        begin_login: None,
        agent_dir: None,
        get_catalog_sources: None,
        remote_source: Some(Box::new(|| {
            Some(crate::mcp::catalog_schema::fixture_catalog(&[
                "linear", "notion",
            ]))
        })),
        probe_override: None,
    })
}

fn http_config(url: &str, oauth: Option<bool>, env_var: Option<&str>) -> McpServerConfig {
    McpServerConfig::Http {
        url: url.to_string(),
        headers: None,
        bearer_token_env_var: env_var.map(std::string::ToString::to_string),
        oauth,
        enabled: None,
        enabled_tools: None,
        disabled_tools: None,
        startup_timeout_ms: None,
        call_timeout_ms: None,
    }
}

#[test]
fn stdio_and_env_token_servers_are_enabled() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "toolchain".to_string(),
        McpServerConfig::Stdio {
            command: "npx".to_string(),
            args: Some(vec!["-y".to_string(), "server".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    user_servers.insert(
        "search".to_string(),
        http_config("https://search.example/mcp", None, Some("SEARCH_TOKEN")),
    );
    let manager = manager_with(Some(user_servers));
    let generic = manager.get_enabled_persistent_generic_servers();
    assert!(generic.contains(&"toolchain".to_string()));
    // The env-var server stays disabled until SEARCH_TOKEN is set in the
    // environment (bearer-token auth requires the token at hand).
    assert!(!generic.contains(&"search".to_string()));
    // A user server sharing a catalog service's id owns it.
    let mut override_servers = HashMap::new();
    override_servers.insert(
        "linear".to_string(),
        McpServerConfig::Stdio {
            command: "linear-mcp".to_string(),
            args: None,
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    let manager = catalog_manager_with(Some(override_servers));
    assert!(
        manager
            .get_enabled_persistent_generic_servers()
            .contains(&"linear".to_string())
    );
}

#[test]
fn generic_name_pattern() {
    assert!(is_generic_server_name("a"));
    assert!(is_generic_server_name("Tool_2-go"));
    assert!(!is_generic_server_name("")); // empty
    assert!(!is_generic_server_name("-leading"));
    assert!(!is_generic_server_name("has space"));
    assert!(!is_generic_server_name(&"x".repeat(65)));
}

#[test]
fn acp_server_ownership() {
    let manager = manager_with(None);
    assert!(manager.can_release_acp_servers("client-a"));
    let servers = vec![AcpMcpServerConfig::Stdio {
        name: "session-tool".to_string(),
        command: "run".to_string(),
        args: vec![],
        cwd: "/tmp".to_string(),
        env: HashMap::new(),
    }];
    assert!(manager.replace_acp_servers(&servers, "client-a").unwrap());
    // Same owner, identical servers -> no change reported.
    assert!(!manager.replace_acp_servers(&servers, "client-a").unwrap());
    // Another client cannot take ownership.
    assert!(manager.replace_acp_servers(&servers, "client-b").is_err());
    assert!(!manager.can_release_acp_servers("client-b"));
    assert!(manager.can_release_acp_servers("client-a"));
    // Duplicates are rejected.
    let duplicate = vec![servers[0].clone(), servers[0].clone()];
    assert!(manager.replace_acp_servers(&duplicate, "client-a").is_err());
    // Clearing requires the owner.
    assert!(manager.replace_acp_servers(&[], "client-a").unwrap());
    assert_eq!(manager.get_acp_servers().len(), 0);
    // Owner id is required.
    assert!(manager.replace_acp_servers(&servers, "").is_err());
}

#[tokio::test]
async fn config_host_handler_returns_user_stdio_server_config() {
    // The product path for a settings-declared stdio server: gating
    // enables it for the generic kernel API and `mcp.config` hands the
    // kernel the exact command/args the user declared.
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "fixture-echo".to_string(),
        McpServerConfig::Stdio {
            command: "python3".to_string(),
            args: Some(vec!["fixtures/mcp_echo_server.py".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: Some(vec!["echo".to_string()]),
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    assert_eq!(
        manager
            .lock()
            .unwrap()
            .get_enabled_persistent_generic_servers(),
        vec!["fixture-echo".to_string()]
    );
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "fixture-echo" }),
        cell_source_code: None,
    })
    .await
    .unwrap();
    assert_eq!(result["type"], "stdio");
    assert_eq!(result["command"], "python3");
    assert_eq!(result["args"], json!(["fixtures/mcp_echo_server.py"]));
    assert_eq!(result["enabledTools"], json!(["echo"]));
}

#[tokio::test]
async fn config_host_handler_resolves_user_and_acp_servers() {
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(None)));
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    // Unknown server -> empty object.
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "nope" }),
        cell_source_code: None,
    })
    .await
    .unwrap();
    assert!(result.as_object().unwrap().is_empty());
    // ACP server -> config with credentialSource.
    let servers = vec![AcpMcpServerConfig::Stdio {
        name: "session-tool".to_string(),
        command: "run".to_string(),
        args: vec![],
        cwd: "/tmp".to_string(),
        env: HashMap::new(),
    }];

    manager
        .lock()
        .unwrap()
        .replace_acp_servers(&servers, "client-a")
        .unwrap();
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "session-tool" }),
        cell_source_code: None,
    })
    .await
    .unwrap();
    assert_eq!(result["type"], "stdio");
    assert_eq!(result["credentialSource"], "acp");
    // Missing server argument errors.
    let error = config(crate::kernel::shared::HostRequestPayload {
        data: json!({}),
        cell_source_code: None,
    })
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "mcp.config requires a server");
    // begin_login is not registered when no login is wired.
    assert!(handlers.get("mcp.begin_login").is_none());
}

#[tokio::test]
async fn list_connections_host_handler_serves_the_inventory() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "fixture-echo".to_string(),
        McpServerConfig::Stdio {
            command: "python3".to_string(),
            args: Some(vec!["fixtures/mcp_echo_server.py".to_string()]),
            cwd: None,
            env: None,
            enabled: None,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        },
    );
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    // A session ACP server surfaces as its own connected row.
    manager
        .lock()
        .unwrap()
        .replace_acp_servers(
            &[AcpMcpServerConfig::Stdio {
                name: "session-tool".to_string(),
                command: "run".to_string(),
                args: vec![],
                cwd: "/tmp".to_string(),
                env: HashMap::new(),
            }],
            "client-a",
        )
        .unwrap();
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let list_connections = handlers.get("mcp.list_connections").expect("wired").clone();
    let result = list_connections(crate::kernel::shared::HostRequestPayload {
        data: json!({}),
        cell_source_code: None,
    })
    .await
    .unwrap();
    let connections = result["connections"].as_array().expect("connections");
    // Every row carries the dispatch id, a status, and a transport; rows
    // sort by connectionId.
    let mut ids = Vec::new();
    for entry in connections {
        assert!(
            entry["connectionId"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        assert!(entry["status"].as_str().is_some());
        assert!(entry["transport"].as_str().is_some());
        ids.push(entry["connectionId"].as_str().unwrap().to_string());
    }
    let mut sorted_ids = ids.clone();
    sorted_ids.sort();
    assert_eq!(ids, sorted_ids, "connection rows sort by connectionId");
    // The user stdio server and the ACP server both have rows.
    assert!(ids.contains(&"fixture-echo".to_string()));
    assert!(ids.contains(&"session-tool".to_string()));
    let acp_row = connections
        .iter()
        .find(|entry| entry["connectionId"] == json!("session-tool"))
        .expect("the acp row");
    assert_eq!(acp_row["status"], json!("connected"));
    assert_eq!(acp_row["transport"], json!("stdio"));
    assert_eq!(acp_row["source"], json!("acp"));
    // No setup_required status ever leaks into the inventory rows.
    for entry in connections {
        assert_ne!(entry["status"], json!("setup_required"));
    }
}
