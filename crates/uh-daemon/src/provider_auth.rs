//! Provider auth management (`/login`, `/logout`) as a command contract a
//! frontend drives (TS `ProviderAuthFlows`: `getLoginProviderOptions` /
//! `getLogoutProviderOptions` / the login flows / `runLogout`). Moved from
//! the removed pa-tui crate, whose provider selector rendered these rows.
//! The ACP `_unharnessed/providers/*` methods drive it (`acp::providers`);
//! the implementation lives in uh-cli (`provider_login`), the composition
//! root, which hands it to the ACP mode through `AcpOptions`.
//!
//! Only API-key rows remain: the browser/panel login flows (OAuth, Prime,
//! MCP) were removed, along with the auth-panel channel that relayed them.

use std::pin::Pin;

/// The status indicator of one row (TS `formatStatusIndicator`: the label
/// plus its theme color).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthStatusIndicator {
    pub style: AuthStatusStyle,
    pub label: String,
}

/// The status label's color (TS `theme.fg` kinds).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStatusStyle {
    Success,
    Warning,
    Muted,
}

/// One provider row (TS `AuthSelectorProvider` plus its rendered
/// status): an API-key provider row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRow {
    pub id: String,
    pub name: String,
    /// The row's status indicator; `None` hides the trailing meta (TS's
    /// unconfigured non-stale inline case).
    pub status: Option<AuthStatusIndicator>,
    /// Whether a usable credential exists (TS
    /// `getProviderAuthStatus(id).configured`): the onboarding picker's
    /// connected check, distinct from the display indicator.
    pub configured: bool,
}

/// The outcome of one login/logout flow: the status row to show, the
/// error row, or a silent cancel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderAuthOutcome {
    Status(String),
    Error(String),
    /// The flow was cancelled (TS `AuthenticationResult`'s `cancelled`
    /// state): silent — no status row, no error row.
    Cancelled,
}

/// The boxed-future shape of the hook's methods.
pub type ProviderRowsFuture = Pin<Box<dyn std::future::Future<Output = Vec<ProviderRow>> + Send>>;
pub type ProviderAuthFuture =
    Pin<Box<dyn std::future::Future<Output = ProviderAuthOutcome> + Send>>;

/// `/login` + `/logout` provider auth, implemented by the composition
/// root (credential storage and the provider catalog stay above this
/// crate; the only login flow left is storing an API key).
pub trait ProviderAuthCommands: Send + Sync {
    /// TS `getLoginProviderOptions`: the provider rows sorted TS-style
    /// (configured first, then by name).
    fn login_options(&self) -> ProviderRowsFuture;
    /// TS `getLogoutProviderOptions`: one row per stored credential,
    /// sorted by name.
    fn logout_options(&self) -> ProviderRowsFuture;
    /// TS `loginProvider`: store the prompted API key.
    fn login(&self, provider: &ProviderRow, api_key: Option<&str>) -> ProviderAuthFuture;
    /// TS `runLogout`: remove the stored credential.
    fn logout(&self, provider: &ProviderRow) -> ProviderAuthFuture;
}
