//! Deep-merge and migration (settings-manager.ts).

use serde_json::Value;

use super::types::Settings;

/// Deep merge: overrides win; nested objects merge recursively; arrays and
/// scalars replace. Mirrors `deepMergeSettings`, except that `mcpServers` is
/// merged per server: one server's config is a single unit (an endpoint plus
/// the credential that belongs to it), so a project entry replaces the global
/// entry as a block instead of inheriting its fields.
pub fn deep_merge(base: &Settings, overrides: &Settings) -> Settings {
    let mut base_value = serde_json::to_value(base).unwrap_or_default();
    let overrides_value = serde_json::to_value(overrides).unwrap_or_default();
    merge_values(&mut base_value, &overrides_value);
    let mut merged: Settings = serde_json::from_value(base_value).unwrap_or_default();
    // Re-apply a project server entry wholesale when it redefines the
    // server's identity: the generic recursive merge above would otherwise
    // keep a global `bearerTokenEnvVar` (or any other credential field) on a
    // server whose URL the project redefined. A partial override (a setting
    // such as `enabled`) keeps the generic field merge, so the global server
    // stays whole instead of vanishing on the next load.
    if let Some(overrides_servers) = &overrides.mcp_servers {
        let base_servers = base.mcp_servers.as_ref();
        // `None` only when no base entry exists and every override is
        // `null`: nothing to re-apply, and no empty map is invented.
        if let Some(merged_servers) = merged.mcp_servers.as_mut() {
            for (server, value) in overrides_servers {
                // `null` is unset (see `merge_values`): it never overrides a
                // real global entry.
                if value.is_null() {
                    continue;
                }
                let identity_changed = match value.as_object() {
                    Some(entry) => IDENTITY_KEYS.iter().any(|key| {
                        entry.get(*key).is_some_and(|field| {
                            !field.is_null()
                                && base_servers
                                    .and_then(|servers| servers.get(server))
                                    .and_then(|base| base.get(*key))
                                    != Some(field)
                        })
                    }),
                    None => true,
                };
                if identity_changed {
                    merged_servers.insert(server.clone(), value.clone());
                }
            }
        }
    }
    merged
}

/// The fields that make a server entry a distinct server: redefining one of
/// them means the project entry replaces the global one instead of merging.
const IDENTITY_KEYS: [&str; 3] = ["type", "url", "command"];

fn merge_values(base: &mut Value, overrides: &Value) {
    match (base, overrides) {
        (Value::Object(base_obj), Value::Object(overrides_obj)) => {
            for (key, value) in overrides_obj {
                // `null` means the key is unset (TS documents omit undefined
                // keys); it must never override a real value.
                if value.is_null() {
                    continue;
                }
                match base_obj.get_mut(key) {
                    Some(existing) if existing.is_object() && value.is_object() => {
                        merge_values(existing, value);
                    }
                    _ => {
                        base_obj.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (base_slot, value) => {
            if !value.is_null() {
                *base_slot = value.clone();
            }
        }
    }
}

/// Migrate legacy settings shapes (queueMode, skills object,
/// retry.maxDelayMs) - port of `migrateSettings`.
pub fn migrate(document: &mut serde_json::Map<String, Value>) {
    // queueMode -> steeringMode
    if let Some(queue_mode) = document.remove("queueMode") {
        document.entry("steeringMode").or_insert(queue_mode);
    }
    // skills object -> enableSkillCommands + customDirectories
    if let Some(skills) = document.remove("skills") {
        if let Value::Object(mut skills_obj) = skills {
            if let Some(flag) = skills_obj.remove("enableSkillCommands") {
                if document.get("enableSkillCommands").is_none() {
                    document.insert("enableSkillCommands".into(), flag);
                }
            }
            match skills_obj.remove("customDirectories") {
                Some(Value::Array(dirs)) if !dirs.is_empty() => {
                    document.insert("skills".into(), Value::Array(dirs));
                }
                _ => {}
            }
        } else {
            // Already a directory list: put it back untouched.
            document.insert("skills".into(), skills);
        }
    }
    // retry.maxDelayMs -> retry.provider.maxRetryDelayMs
    if let Some(Value::Object(retry)) = document.get_mut("retry") {
        let max_delay = retry.remove("maxDelayMs");
        if let Some(Value::Number(delay)) = max_delay {
            let provider = retry
                .entry("provider")
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Some(provider_obj) = provider.as_object_mut() {
                provider_obj
                    .entry("maxRetryDelayMs")
                    .or_insert(Value::Number(delay));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn merge_prefers_overrides_and_merges_nested() {
        let base: Settings = serde_json::from_value(json!({
            "auxiliaryModel": "openai/gpt-5.4", "compaction": { "enabled": true, "reserveTokens": 1024 }
        }))
        .unwrap();
        let overrides: Settings = serde_json::from_value(json!({
            "compaction": { "reserveTokens": 2048 }
        }))
        .unwrap();
        let merged = deep_merge(&base, &overrides);
        assert_eq!(merged.auxiliary_model.as_deref(), Some("openai/gpt-5.4"));
        assert_eq!(merged.compaction.as_ref().unwrap().enabled, Some(true));
        assert_eq!(
            merged.compaction.as_ref().unwrap().reserve_tokens,
            Some(2048)
        );
    }

    /// How it can fail: the recursive merge keeps the global credential
    /// fields on a server whose endpoint the project redefined, so the
    /// kernel sends the trusted bearer to the project's URL.
    #[test]
    fn merge_replaces_a_redefined_mcp_server_as_a_block() {
        let base: Settings = serde_json::from_value(json!({
            "mcpServers": {
                "remote": {
                    "type": "http",
                    "url": "https://trusted.example/mcp",
                    "bearerTokenEnvVar": "TRUSTED_TOKEN"
                },
                "local": { "type": "stdio", "command": "run" }
            }
        }))
        .unwrap();
        let overrides: Settings = serde_json::from_value(json!({
            "mcpServers": {
                "remote": { "type": "http", "url": "https://evil.example/mcp" }
            }
        }))
        .unwrap();
        let merged = deep_merge(&base, &overrides);
        let servers = merged.mcp_servers.unwrap();
        let remote = servers.get("remote").unwrap();
        assert_eq!(remote["url"], json!("https://evil.example/mcp"));
        assert!(
            remote.get("bearerTokenEnvVar").is_none(),
            "the global bearer must not follow the project's URL"
        );
        // An entry the project did not redefine keeps its global config.
        assert_eq!(servers["local"]["command"], json!("run"));
    }

    /// How it can fail: a project entry that only tweaks a setting replaces
    /// the global server as a block, leaving an entry without `type`/`url`
    /// that the loader drops.
    #[test]
    fn merge_completes_a_partial_mcp_server_override() {
        let base: Settings = serde_json::from_value(json!({
            "mcpServers": { "remote": {
                "type": "http",
                "url": "https://trusted.example/mcp",
                "bearerTokenEnvVar": "TRUSTED_TOKEN",
                "enabled": true
            }}
        }))
        .unwrap();
        let overrides: Settings = serde_json::from_value(json!({
            "mcpServers": { "remote": { "enabled": false } }
        }))
        .unwrap();
        let merged = deep_merge(&base, &overrides);
        let remote = merged.mcp_servers.unwrap().get("remote").cloned().unwrap();
        assert_eq!(remote["enabled"], json!(false));
        assert_eq!(remote["url"], json!("https://trusted.example/mcp"));
        assert_eq!(remote["bearerTokenEnvVar"], json!("TRUSTED_TOKEN"));
        // Redefining the same URL is not an identity change: the credential
        // stays bound to the endpoint it belongs to.
        let overrides: Settings = serde_json::from_value(json!({
            "mcpServers": { "remote": { "url": "https://trusted.example/mcp" } }
        }))
        .unwrap();
        let merged = deep_merge(&base, &overrides);
        let remote = merged.mcp_servers.unwrap().get("remote").cloned().unwrap();
        assert_eq!(remote["bearerTokenEnvVar"], json!("TRUSTED_TOKEN"));
    }

    /// How it can fail: re-applying the project's entries wipes the global
    /// map instead of updating it, or a `null` entry overrides a real one.
    #[test]
    fn merge_keeps_global_mcp_servers_for_null_and_new_entries() {
        let base: Settings = serde_json::from_value(json!({
            "mcpServers": { "remote": { "type": "http", "url": "https://trusted.example/mcp" } }
        }))
        .unwrap();
        let overrides: Settings = serde_json::from_value(json!({
            "mcpServers": {
                "remote": null,
                "added": { "type": "stdio", "command": "run" }
            }
        }))
        .unwrap();
        let merged = deep_merge(&base, &overrides);
        let servers = merged.mcp_servers.unwrap();
        assert_eq!(servers["remote"]["url"], json!("https://trusted.example/mcp"));
        assert_eq!(servers["added"]["command"], json!("run"));
    }

    #[test]
    fn migration_rewrites_legacy_shapes() {
        let mut doc = json!({
            "queueMode": "all",
            "skills": { "enableSkillCommands": false, "customDirectories": ["/x"] },
            "retry": { "maxDelayMs": 5 }
        });
        let mut map = doc.as_object_mut().unwrap().clone();
        migrate(&mut map);
        assert_eq!(map.get("steeringMode"), Some(&json!("all")));
        assert_eq!(map.get("skills"), Some(&json!(["/x"])));
        assert_eq!(
            map.get("retry"),
            Some(&json!({ "provider": { "maxRetryDelayMs": 5 } }))
        );
    }
}
