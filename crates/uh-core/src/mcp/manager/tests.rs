use std::collections::HashMap;

use serde_json::json;

use crate::kernel::shared::HostRequestHandlers;
use crate::mcp::config::{AcpMcpServerConfig, McpServerConfig};

use super::McpManager;

fn manager_with(user_servers: Option<HashMap<String, McpServerConfig>>) -> McpManager {
    McpManager::new(user_servers.unwrap_or_default())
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
        cwd: Some("/tmp".to_string()),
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
                        cwd: Some("/tmp".to_string()),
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
        cwd: Some("/tmp".to_string()),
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
                cwd: Some("/tmp".to_string()),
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
                cwd: Some("/tmp".to_string()),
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
    let mut servers = HashMap::from([("first".to_string(), stdio_config("run"))]);
    let manager = McpManager::new(servers.clone());
    // A settings edit after construction must not leak into the views.
    servers.insert("second".to_string(), stdio_config("run"));
    let ids: Vec<String> = manager
        .connection_views(&[])
        .into_iter()
        .map(|view| view.connection_id)
        .collect();
    assert_eq!(ids, vec!["first".to_string()]);
}

/// How it can fail: the auth gate reads one branch of the config shape and
/// defaults the rest open - a disabled or OAuth-gated server becomes
/// dispatchable, or a missing bearer token counts as present.
#[test]
fn is_authed_gates_on_enablement_oauth_and_bearer() {
    let env_var = "UH_TEST_MCP_AUTH_BEARER";
    std::env::remove_var(env_var);
    let http =
        |oauth: Option<bool>, bearer: Option<&str>, enabled: Option<bool>| McpServerConfig::Http {
            url: "https://example.test/mcp".to_string(),
            headers: None,
            bearer_token_env_var: bearer.map(str::to_string),
            oauth,
            enabled,
            enabled_tools: None,
            disabled_tools: None,
            startup_timeout_ms: None,
            call_timeout_ms: None,
        };
    let mut disabled_stdio = stdio_config("run");
    if let McpServerConfig::Stdio { enabled, .. } = &mut disabled_stdio {
        *enabled = Some(false);
    }
    let cases = [
        ("stdio", stdio_config("run"), true),
        ("disabled stdio", disabled_stdio, false),
        ("http without auth", http(None, None, None), true),
        ("http with oauth", http(Some(true), None, None), false),
        (
            "http with absent bearer",
            http(None, Some(env_var), None),
            false,
        ),
        // The fixed kernel contract: an empty env var is absent.
        ("http with empty bearer", http(None, Some(""), None), true),
        ("disabled http", http(None, None, Some(false)), false),
    ];
    for (name, config, expected) in cases {
        assert_eq!(McpManager::is_authed(&config), expected, "{name}");
    }
    std::env::set_var(env_var, "token");
    assert!(
        McpManager::is_authed(&http(None, Some(env_var), None)),
        "a present bearer authorizes"
    );
    std::env::remove_var(env_var);
}

/// How it can fail: `mcp.config` renames or drops a field of the kernel wire
/// contract - the HTTP bearer env var (camelCase) or the ACP credential
/// marker.
#[tokio::test]
async fn config_host_handler_serves_http_contracts() {
    let mut user_servers = HashMap::new();
    user_servers.insert(
        "user-http".to_string(),
        http_config(
            "https://example.test/mcp",
            None,
            Some("UH_TEST_MCP_CONFIG_BEARER"),
        ),
    );
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    manager
        .lock()
        .unwrap()
        .replace_acp_servers(
            &[AcpMcpServerConfig::Http {
                name: "acp-http".to_string(),
                url: "https://acp.example/mcp".to_string(),
                headers: HashMap::new(),
            }],
            "client-a",
        )
        .unwrap();
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "user-http" }),
        cell_source_code: None,
    })
    .await
    .unwrap();
    assert_eq!(result["type"], "http");
    assert_eq!(result["bearerTokenEnvVar"], "UH_TEST_MCP_CONFIG_BEARER");
    assert!(result.get("credentialSource").is_none());
    let result = config(crate::kernel::shared::HostRequestPayload {
        data: json!({ "server": "acp-http" }),
        cell_source_code: None,
    })
    .await
    .unwrap();
    assert_eq!(result["type"], "http");
    assert_eq!(result["url"], "https://acp.example/mcp");
    assert_eq!(result["credentialSource"], "acp");
}

/// How it can fail: one consumer (gating, the inventory views, `mcp.config`)
/// sees a server another consumer dropped, because validation is not applied
/// at the single admission point.
#[tokio::test]
async fn invalid_servers_are_dropped_at_the_single_admission() {
    let mut user_servers = HashMap::new();
    user_servers.insert("bad-url".to_string(), http_config("", None, None));
    let mut zero_timeout = http_config("https://ok.example/mcp", None, None);
    if let McpServerConfig::Http {
        startup_timeout_ms, ..
    } = &mut zero_timeout
    {
        *startup_timeout_ms = Some(0);
    }
    user_servers.insert("bad-timeout".to_string(), zero_timeout);
    user_servers.insert("good".to_string(), stdio_config("run"));
    let manager = std::sync::Arc::new(std::sync::Mutex::new(manager_with(Some(user_servers))));
    assert_eq!(
        manager
            .lock()
            .unwrap()
            .get_enabled_persistent_generic_servers(),
        vec!["good".to_string()]
    );
    let ids: Vec<String> = manager
        .lock()
        .unwrap()
        .connection_views(&[])
        .into_iter()
        .map(|view| view.connection_id)
        .collect();
    assert_eq!(ids, vec!["good".to_string()]);
    let mut handlers = HostRequestHandlers::default();
    McpManager::register_host_handlers(&manager, &mut handlers);
    let config = handlers.get("mcp.config").unwrap().clone();
    for server in ["bad-url", "bad-timeout"] {
        let result = config(crate::kernel::shared::HostRequestPayload {
            data: json!({ "server": server }),
            cell_source_code: None,
        })
        .await
        .unwrap();
        assert!(
            result.as_object().unwrap().is_empty(),
            "{server} was not admitted"
        );
    }
}
