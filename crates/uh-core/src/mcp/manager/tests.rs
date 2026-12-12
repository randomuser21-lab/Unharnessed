use std::collections::HashMap;

use serde_json::json;

use crate::kernel::shared::HostRequestHandlers;
use crate::mcp::config::{AcpMcpServerConfig, McpServerConfig};

use super::{McpManager, McpManagerOptions};

fn manager_with(user_servers: Option<HashMap<String, McpServerConfig>>) -> McpManager {
    McpManager::new(McpManagerOptions {
        get_user_servers: Box::new(move || user_servers.clone().unwrap_or_default()),
        // Kept for the manager's lifetime; the tests that write records use
        // their own directory.
        agent_dir: tempfile::tempdir().unwrap().keep(),
    })
}

fn stdio_config(command: &str) -> McpServerConfig {
    McpServerConfig::Stdio {
        command: command.to_string(),
        args: None,
        cwd: None,
        env: None,
        enabled: None,
        enabled_tools: None,
        disabled_tools: None,
        startup_timeout_ms: None,
        call_timeout_ms: None,
    }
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
    // A user-declared stdio server named like a formerly catalogued
    // service is simply enabled.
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
    let manager = manager_with(Some(override_servers));
    assert!(manager
        .get_enabled_persistent_generic_servers()
        .contains(&"linear".to_string()));
}

#[test]
fn generic_name_pattern() {
    let valid = |name: &str| McpServerConfig::is_valid_server_name(name, McpServerConfig::SERVER_NAME_MAX);
    assert!(valid("a"));
    assert!(valid("Tool_2-go"));
    assert!(!valid("")); // empty
    assert!(!valid("-leading"));
    assert!(!valid("has space"));
    assert!(!valid(&"x".repeat(65)));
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

/// How it can fail: the owner fence is checked before the servers lock, so
/// two admissions of different owners both pass it and the second
/// overwrites the first. Repeated rounds because the bad interleaving is a
/// race the barrier makes likely, not certain.
#[test]
fn concurrent_admissions_of_two_owners_admit_exactly_one() {
    for _ in 0..32 {
        let manager = std::sync::Arc::new(manager_with(None));
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = ["client-a", "client-b"]
            .into_iter()
            .map(|owner| {
                let manager = std::sync::Arc::clone(&manager);
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let servers = vec![AcpMcpServerConfig::Stdio {
                        name: format!("tool-{owner}"),
                        command: "run".to_string(),
                        args: vec![],
                        cwd: "/tmp".to_string(),
                        env: HashMap::new(),
                    }];
                    barrier.wait();
                    manager.replace_acp_servers(&servers, owner)
                })
            })
            .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(
            outcomes.iter().filter(|outcome| matches!(outcome, Ok(true))).count(),
            1,
            "{outcomes:?}"
        );
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_err()).count(),
            1,
            "{outcomes:?}"
        );
        // The admitted owner owns both the fence and the servers: the
        // refused one never overwrote them.
        let servers = manager.get_acp_servers();
        assert_eq!(servers.len(), 1, "{servers:?}");
        let winner = servers[0].name().trim_start_matches("tool-").to_string();
        assert!(manager.can_release_acp_servers(&winner));
        let loser = if winner == "client-a" { "client-b" } else { "client-a" };
        assert!(!manager.can_release_acp_servers(loser));
    }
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
        assert!(entry["connectionId"]
            .as_str()
            .is_some_and(|id| !id.is_empty()));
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
}

/// How it can fail: `mcp.config` serves the ACP session server for a name
/// the user also declared, while the connection views reserve that id for
/// the user server - the kernel would dispatch the session server's config
/// under the user's id.
#[tokio::test]
async fn config_host_handler_prefers_the_user_server_over_acp() {
    let mut user_servers = HashMap::new();
    user_servers.insert("session-tool".to_string(), stdio_config("user-run"));
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    manager
        .lock()
        .unwrap()
        .replace_acp_servers(
            &[AcpMcpServerConfig::Stdio {
                name: "session-tool".to_string(),
                command: "acp-run".to_string(),
                args: vec![],
                cwd: "/tmp".to_string(),
                env: HashMap::new(),
            }],
            "client-a",
        )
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
    assert_eq!(result["command"], "user-run", "the user server owns the id");
    assert!(result.get("credentialSource").is_none());
}

/// How it can fail: the views re-read settings instead of serving the
/// session's snapshot, so a mid-session edit changes what the running
/// session reports.
#[test]
fn views_serve_the_construction_snapshot() {
    let servers = std::sync::Arc::new(std::sync::Mutex::new(HashMap::from([(
        "first".to_string(),
        stdio_config("run"),
    )])));
    let source = std::sync::Arc::clone(&servers);
    let manager = McpManager::new(McpManagerOptions {
        get_user_servers: Box::new(move || source.lock().unwrap().clone()),
        agent_dir: tempfile::tempdir().unwrap().keep(),
    });
    // A settings edit after construction must not leak into the views.
    servers
        .lock()
        .unwrap()
        .insert("second".to_string(), stdio_config("run"));
    let ids: Vec<String> = manager
        .plugin_views()
        .into_iter()
        .map(|view| view.service_id)
        .collect();
    assert_eq!(ids, vec!["first".to_string()]);
}

/// How it can fail: `records_by_id` serves the store's open-time cache,
/// so a record written by another process after the manager started is
/// invisible until a restart.
#[test]
fn records_by_id_reloads_the_connections_file() {
    let dir = tempfile::tempdir().unwrap();
    let manager = McpManager::new(McpManagerOptions {
        get_user_servers: Box::new(HashMap::new),
        agent_dir: dir.path().to_path_buf(),
    });
    assert!(manager.records_by_id().is_empty());
    std::fs::write(
        dir.path().join("mcp-connections.json"),
        json!({
            "version": 1,
            "connections": {
                "fresh": {
                    "connectionId": "fresh",
                    "serviceId": "fresh",
                    "endpoint": "https://fresh.example/mcp",
                    "label": "Fresh",
                    "status": "connected",
                    "createdAt": 1,
                    "updatedAt": 2
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    assert!(manager.records_by_id().contains_key("fresh"));
}
