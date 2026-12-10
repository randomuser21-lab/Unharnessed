//! The composition root's MCP auth flows behind the TUI's
//! `/mcp login <name>` and `/mcp logout <name>`: resolve the server through
//! the settings + builtin catalog, run the uh-core OAuth login against
//! the inline auth panel (the authorization URL block and the paste
//! fallbacks reach the ACP client, which opens the page),
//! and persist the endpoint-bound credential in the shared auth store.
//! The TS interactive client runs the same
//! flow in its own process (auth-flows.ts `runMcpLogin`) and reloads the
//! session; this build surfaces the activation state instead (the skill
//! gating resolves at session build).
use std::path::PathBuf;
use std::pin::Pin;

use anyhow::{anyhow, Context, Result};

use crate::auth_panel::{PastePromptTone, PasteStyle};
use crate::client_auth::{AuthFuture, ClientAuthCommands};
use uh_core::auth::AuthStorage;
use uh_core::mcp::{McpLoginUi, McpManager, OAuthHttp, ReqwestOAuthHttp};

/// The CLI's live MCP manager: the shared auth store, settings-declared
/// user servers (`mcpServers`), and local service-catalog sources
/// (`mcpCatalogSources`) all re-read per resolve. No interactive login:
/// hosts with a login UI call `set_begin_login` before the session
/// registers host handlers; headless surfaces keep the host request absent.
pub(crate) fn cli_mcp_manager(cwd: &std::path::Path, agent_dir: &std::path::Path) -> McpManager {
    McpManager::from_settings(cwd, agent_dir)
}

/// `/mcp login` / `/mcp logout` against one daemon's shared directories.
#[derive(Clone)]
pub struct TerminalMcpAuth {
    cwd: PathBuf,
    agent_dir: PathBuf,
}

impl TerminalMcpAuth {
    pub fn new(cwd: impl Into<PathBuf>, agent_dir: impl Into<PathBuf>) -> Self {
        TerminalMcpAuth {
            cwd: cwd.into(),
            agent_dir: agent_dir.into(),
        }
    }

    /// The manager that resolves integrations the same way the session
    /// engine's gating does (settings `mcpServers` + the builtin catalog):
    /// the crate's one live-manager construction.
    fn manager(&self) -> McpManager {
        cli_mcp_manager(&self.cwd, &self.agent_dir)
    }

    /// Run one login against an injectable UI/transport (the product uses
    /// the inline auth panel and the reqwest transport; tests script the
    /// flow).
    async fn login_with(
        &self,
        server: &str,
        ui: &dyn McpLoginUi,
        http: &dyn OAuthHttp,
    ) -> Result<String> {
        let started = std::time::Instant::now();
        tracing::info!(
            target: "harness.cli",
            event = "mcp_login",
            service = server,
        );
        // Unknown and non-OAuth servers fail with the TS wording
        // (`runMcpLogin`'s provider lookup).
        let outcome = self.login_with_inner(server, ui, http).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match &outcome {
            Ok(_) => tracing::info!(
                target: "harness.cli",
                event = "mcp_login",
                service = server,
                duration_ms,
                outcome = "connected",
            ),
            Err(error) => tracing::error!(
                target: "harness.cli",
                event = "auth_error",
                service = server,
                duration_ms,
                error = %error,
            ),
        }
        outcome
    }

    async fn login_with_inner(
        &self,
        server: &str,
        ui: &dyn McpLoginUi,
        http: &dyn OAuthHttp,
    ) -> Result<String> {
        // The context resolution reads settings and the auth store
        // (blocking I/O under locks); like `provider_login`, it runs on
        // the blocking pool and only the transport awaits stay async.
        let this = self.clone();
        let server_owned = server.to_string();
        let context = tokio::task::spawn_blocking(move || {
            this.manager().login_context(&server_owned)
        })
        .await
        .expect("the MCP login context task ran")?;
        context.run(ui, http).await?;
        // TS: `Connected <name>.` after the post-login reload; the skill
        // gating here resolves when the next session builds.
        Ok(format!(
            "Connected {server}. Its skill activates in new sessions (/new)."
        ))
    }

    /// The login against the inline auth panel (TS `LoginDialogComponent`'s
    /// surface): progress lines, the authorization URL block, and the
    /// paste fallbacks render in the TUI; nothing touches the terminal.
    async fn login_inner(
        &self,
        server: &str,
        panel: crate::auth_panel::AuthPanelHandle,
    ) -> Result<String> {
        let ui = PanelMcpLoginUi { panel };
        self.login_with(server, &ui, &ReqwestOAuthHttp::new()).await
    }

    /// The inline paste panel's flow (TS `McpTokenPastePanelComponent`):
    /// prompt for the ONE credential a pasteable service collects (the
    /// masked field never renders the secret), store it bound to the
    /// endpoint, verify.
    async fn paste_inner(
        &self,
        server: &str,
        panel: crate::auth_panel::AuthPanelHandle,
    ) -> Result<String> {
        // The sync prologue (manager resolution over settings/auth) and
        // the install-inputs read are blocking I/O: both run on the
        // blocking pool, as in `provider_login`; only the panel prompt
        // and the transport verify stay async.
        let this = self.clone();
        let server_owned = server.to_string();
        let (manager, prompt_message) = tokio::task::spawn_blocking(move || {
            let manager = this.manager();
            let service = manager
                .service_descriptor(&server_owned)
                .ok_or_else(|| anyhow!("{server_owned} is not a resolved MCP service."))?;
            let pasted = uh_core::mcp::mcp_paste_credential(service).ok_or_else(|| {
                anyhow!("{server_owned} does not collect a single credential; it is not pasteable.")
            })?;
            let prompt = uh_core::mcp::mcp_credential_field_prompt_label(service, &pasted.field);
            Ok::<_, anyhow::Error>((manager, format!("Paste the {prompt} for {server_owned}:")))
        })
        .await
        .expect("the MCP paste prologue task ran")?;
        let token = panel
            .paste_prompt(
                &prompt_message,
                PastePromptTone::Text,
                PasteStyle::Masked,
            )
            .await
            .filter(|line| !line.is_empty())
            .ok_or_else(|| anyhow!("Paste cancelled"))?;
        let server_owned = server.to_string();
        let inputs = tokio::task::spawn_blocking(move || {
            manager
                .paste_install_inputs(&server_owned)
                .map_err(|message| anyhow!("{message}"))
        })
        .await
        .expect("the MCP paste inputs task ran")?;
        let outcome = uh_core::mcp::install_static_token(inputs, &token)
            .await
            .map_err(|message| anyhow!("{message}"))?;
        if outcome.verified {
            Ok(format!("Connected {server}."))
        } else {
            Ok(format!(
                "Saved the token for {server}; verification pending{}.",
                outcome
                    .error
                    .map(|error| format!(" ({error})"))
                    .unwrap_or_default()
            ))
        }
    }

    fn logout_inner(&self, server: &str) -> Result<String> {
        let provider = format!("mcp:{server}");
        let mut auth = AuthStorage::create(&self.agent_dir);
        // TS: `isAuthed` reads the store; a missing credential is a no-op
        // notice, not an error.
        if auth.get_all().get(&provider).is_none() {
            return Ok(format!("{server} is not connected."));
        }
        auth.logout(&provider);
        if let Some(error) = auth.drain_errors().pop() {
            return Err(anyhow!(error)).context("could not remove the stored credential");
        }
        Ok(format!(
            "Disconnected {server}. Its skill deactivates in new sessions (/new)."
        ))
    }
}

impl ClientAuthCommands for TerminalMcpAuth {
    fn login(&self, server: &str, panel: crate::auth_panel::AuthPanelHandle) -> AuthFuture {
        let (auth, server) = (self.clone(), server.to_string());
        Box::pin(async move { auth.login_inner(&server, panel).await })
    }

    fn paste_token(&self, server: &str, panel: crate::auth_panel::AuthPanelHandle) -> AuthFuture {
        let (auth, server) = (self.clone(), server.to_string());
        Box::pin(async move { auth.paste_inner(&server, panel).await })
    }

    fn logout(&self, server: &str) -> AuthFuture {
        let (auth, server) = (self.clone(), server.to_string());
        Box::pin(async move {
            // The auth-store removal is blocking I/O; keep it off the
            // async workers, mirroring `provider_login::logout`.
            tokio::task::spawn_blocking(move || auth.logout_inner(&server))
                .await
                .expect("the MCP logout task ran")
        })
    }
}

/// The login's inline-panel surface (TS the OAuth login dialog renders in
/// the TUI): progress lines, the authorization URL block, and the paste
/// fallbacks drive the auth panel through the request channel; the flow
/// never touches the terminal.
struct PanelMcpLoginUi {
    panel: crate::auth_panel::AuthPanelHandle,
}

impl McpLoginUi for PanelMcpLoginUi {
    fn on_progress(&self, message: &str) {
        // TS `showLoginDialog`'s `onProgress` arm is unguarded chatter —
        // a direct `dialog.showProgress` line: renders on every surface.
        self.panel.progress_line(message);
    }

    /// The page opens when the client asks (`login_open`), like the
    /// provider sign-ins: a client on another machine opens it itself.
    fn on_auth(&self, url: &str, instructions: &str) {
        self.panel.auth_url(url, Some(instructions));
    }

    fn on_prompt(
        &self,
        message: &str,
        placeholder: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>> {
        let panel = self.panel.clone();
        let message = format!("{message} (e.g. {placeholder})");
        Box::pin(async move {
            panel
                .paste_prompt(&message, PastePromptTone::Text, PasteStyle::Visible)
                .await
                .filter(|line| !line.is_empty())
                .ok_or_else(|| anyhow!("Login cancelled"))
        })
    }

    fn on_manual_code_input(
        &self,
    ) -> Option<Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>> {
        let panel = self.panel.clone();
        Some(Box::pin(async move {
            panel
                .paste_prompt(
                    "Paste the redirect URL below, or complete login in the browser:",
                    PastePromptTone::Muted,
                    PasteStyle::Visible,
                )
                .await
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Arc;

    /// A scripted transport (exact URL -> response), mirroring the uh-core
    /// login tests' fixture: a plain origin-level authorization server.
    struct ScriptedHttp(HashMap<String, uh_core::mcp::OAuthHttpResponse>);

    impl ScriptedHttp {
        fn fixture() -> Self {
            let entry = |status: u16, body: &str| uh_core::mcp::OAuthHttpResponse {
                status,
                headers: vec![("content-type".to_string(), "application/json".to_string())],
                body: body.to_string(),
            };
            ScriptedHttp(
                vec![
                    ("https://fixture.example/mcp".to_string(), entry(404, "")),
                    (
                        "https://fixture.example/.well-known/oauth-protected-resource/mcp"
                            .to_string(),
                        entry(404, ""),
                    ),
                    (
                        "https://fixture.example/.well-known/oauth-authorization-server"
                            .to_string(),
                        entry(
                            200,
                            r#"{"issuer":"https://fixture.example","authorization_endpoint":"https://fixture.example/authorize","token_endpoint":"https://fixture.example/token","registration_endpoint":"https://fixture.example/register"}"#,
                        ),
                    ),
                    (
                        "https://fixture.example/register".to_string(),
                        entry(200, r#"{"client_id":"fixture-client"}"#),
                    ),
                    (
                        "https://fixture.example/token".to_string(),
                        entry(
                            200,
                            r#"{"access_token":"fixture-access","refresh_token":"fixture-refresh","expires_in":3600}"#,
                        ),
                    ),
                ]
                .into_iter()
                .collect(),
            )
        }
    }

    impl OAuthHttp for ScriptedHttp {
        fn request(
            &self,
            request: uh_core::mcp::OAuthHttpRequest,
        ) -> futures::future::BoxFuture<'_, Result<uh_core::mcp::OAuthHttpResponse>> {
            Box::pin(async move {
                self.0
                    .get(&request.url)
                    .cloned()
                    .ok_or_else(|| anyhow!("unexpected request: {}", request.url))
            })
        }
    }

    /// A paste UI that derives the redirect from the authorization URL
    /// (the uh-core login tests' `PasteUi` shape).
    struct PasteUi {
        auth_url: std::sync::Arc<std::sync::Mutex<String>>,
    }

    impl McpLoginUi for PasteUi {
        fn on_progress(&self, _message: &str) {}
        fn on_auth(&self, url: &str, _instructions: &str) {
            *self.auth_url.lock().unwrap() = url.to_string();
        }
        fn on_prompt(
            &self,
            _message: &str,
            _placeholder: &str,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<String>> + Send>> {
            Box::pin(async { Err(anyhow!("no prompt surface")) })
        }
        fn on_manual_code_input(
            &self,
        ) -> Option<Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>> {
            let auth_url = Arc::clone(&self.auth_url);
            Some(Box::pin(async move {
                let url = url::Url::parse(&auth_url.lock().unwrap()).ok()?;
                let redirect = url
                    .query_pairs()
                    .find(|(key, _)| key == "redirect_uri")
                    .map(|(_, value)| value.to_string())?;
                let state = url
                    .query_pairs()
                    .find(|(key, _)| key == "state")
                    .map(|(_, value)| value.to_string())?;
                Some(format!("{redirect}?code=the-code&state={state}"))
            }))
        }
    }

    fn settings_with_fixture_server(agent_dir: &std::path::Path) {
        std::fs::create_dir_all(agent_dir).expect("agent dir");
        std::fs::write(
            agent_dir.join("settings.json"),
            serde_json::json!({
                "mcpServers": {
                    "fixture": {
                        "type": "http",
                        "url": "https://fixture.example/mcp",
                        "oauth": true,
                    },
                },
            })
            .to_string(),
        )
        .expect("write settings.json");
    }

    #[tokio::test]
    async fn login_persists_endpoint_bound_creds_and_reports_connected() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let agent_dir = dir.path().join("agent");
        settings_with_fixture_server(&agent_dir);
        let auth = TerminalMcpAuth::new(dir.path().to_path_buf(), agent_dir.clone());
        let http = ScriptedHttp::fixture();
        let ui = PasteUi {
            auth_url: Arc::new(std::sync::Mutex::new(String::new())),
        };
        let status = auth.login_with("fixture", &ui, &http).await?;
        assert_eq!(
            status,
            "Connected fixture. Its skill activates in new sessions (/new)."
        );

        // The credential persisted in the TS McpCredentials shape.
        let stored: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("auth.json")).expect("auth.json"),
        )?;
        assert_eq!(stored["mcp:fixture"]["type"], "oauth");
        assert_eq!(stored["mcp:fixture"]["access"], "fixture-access");
        assert_eq!(
            stored["mcp:fixture"]["endpoint"],
            "https://fixture.example/mcp"
        );
        assert_eq!(
            stored["mcp:fixture"]["tokenEndpoint"],
            "https://fixture.example/token"
        );
        assert_eq!(stored["mcp:fixture"]["clientId"], "fixture-client");

        // A login through the hook path: unknown servers carry the TS
        // error wording.
        let error = auth
            .login_with("nope", &ui, &http)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "Unknown MCP integration: nope");
        Ok(())
    }

    #[tokio::test]
    async fn logout_removes_the_credential_with_ts_wording() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir)?;
        let mut auth = AuthStorage::create(&agent_dir);
        auth.set(
            "mcp:linear",
            uh_core::auth::AuthCredential::Oauth {
                access: "linear-access".to_string(),
                refresh: None,
                expires: i64::MAX,
                account_id: None,
                endpoint: Some("https://mcp.linear.app/mcp".to_string()),
                token_endpoint: None,
                client_id: None,
                resource: None,
                issuer: None,
                enterprise_url: None,
            },
        );

        let hook = TerminalMcpAuth::new(dir.path().to_path_buf(), agent_dir.clone());
        let status = hook.logout_inner("linear")?;
        assert_eq!(
            status,
            "Disconnected linear. Its skill deactivates in new sessions (/new)."
        );
        let stored: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(agent_dir.join("auth.json")).expect("auth.json"),
        )?;
        assert!(
            stored.get("mcp:linear").is_none(),
            "the credential was removed"
        );
        // A second logout reports the TS not-connected notice.
        let status = hook.logout_inner("linear")?;
        assert_eq!(status, "linear is not connected.");
        Ok(())
    }
}
